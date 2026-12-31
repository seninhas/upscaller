//! Chained post-generation AI finishing options for Cubiculum outputs:
//! optional AI upscaling (`2×` / `1080p` / `4K`), 2× motion smoothing (clips), and face
//! restoration, applied automatically before saving into the gallery.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::comfy;
use crate::gpu::Gpu;
use crate::job::{self, Cancel, Cancelled, Progress};
use crate::media::{Dynamic, Media};
use crate::options::{self, Choices as VideoChoices, Codec, Container, Method};
use crate::picture;
use crate::smooth;
use crate::studio::{Raw, Studio, scratch_file};
use crate::tools::Tools;

/// Target AI upscale pass chained after Cubiculum generation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishScale {
    #[default]
    Off,
    /// 2× for pictures, 1080p for clips.
    Hd,
    /// 4K (long side for pictures, 2160p short side for clips).
    Uhd4k,
}

impl FinishScale {
    pub const ALL: [FinishScale; 3] = [FinishScale::Off, FinishScale::Hd, FinishScale::Uhd4k];

    /// Parses CLI / API shorthand (`off`, `hd`, `2x`, `1080p`, `uhd4k`, `4k`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "raw" | "none" => Some(Self::Off),
            "hd" | "2x" | "1080p" => Some(Self::Hd),
            "uhd4k" | "4k" | "2160p" => Some(Self::Uhd4k),
            _ => None,
        }
    }

    pub fn label(self, is_clip: bool) -> &'static str {
        match (self, is_clip) {
            (Self::Off, _) => "Raw",
            (Self::Hd, true) => "1080p AI",
            (Self::Hd, false) => "2× AI",
            (Self::Uhd4k, _) => "4K AI",
        }
    }
}

/// Optional post-generation AI finishing steps chained onto a Cubiculum request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Finish {
    #[serde(default)]
    pub scale: FinishScale,
    #[serde(default)]
    pub smooth: bool,
    #[serde(default)]
    pub faces: Option<f32>,
}

impl Finish {
    pub fn is_active(&self) -> bool {
        self.scale != FinishScale::Off || self.smooth || self.faces.is_some()
    }

    /// Normalizes finish options for the target media kind (strips `smooth` for pictures and clamps face strength).
    pub fn for_kind(self, is_clip: bool) -> Self {
        Self {
            scale: self.scale,
            smooth: is_clip && self.smooth,
            faces: self.faces.map(|s| s.clamp(0.1, 1.0)),
        }
    }

    /// Human-readable summary of enabled finishing steps, e.g. `"4K AI · 2× FPS · Faces"`.
    pub fn summary(&self, is_clip: bool) -> String {
        let mut parts = Vec::new();
        if self.scale != FinishScale::Off {
            parts.push(self.scale.label(is_clip));
        }
        if is_clip && self.smooth {
            parts.push("2× FPS");
        }
        if self.faces.is_some() {
            parts.push("Faces");
        }
        parts.join(" · ")
    }

    /// Best-effort reconstruction of finishing choices from a saved work's `model` label
    /// (e.g. `"Wan 2.2 + RIFE 2× + SPAN 1080p + Faces"`).
    pub fn from_model_label(model: &str) -> Self {
        let scale = if model.contains("SPAN 4K") || model.contains("+ 4K") {
            FinishScale::Uhd4k
        } else if model.contains("SPAN 1080p") || model.contains("SPAN 2×") || model.contains("+ 1080p") || model.contains("+ 2×") {
            FinishScale::Hd
        } else {
            FinishScale::Off
        };
        let smooth = model.contains("RIFE 2×");
        let faces = model.contains("Faces").then_some(crate::face::DEFAULT_STRENGTH);
        Self { scale, smooth, faces }
    }
}

/// Availability of Cubiculum post-generation finishing capabilities on this PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishAvailability {
    pub ai_upscale: bool,
    pub smooth: Result<&'static str, String>,
    pub faces: bool,
}

impl FinishAvailability {
    /// Whether 2× motion smoothing uses native in-process ONNX `RIFE v4.25` (zero ComfyUI / zero `smoothed.mkv`).
    pub fn smooth_native(&self) -> bool {
        self.smooth.as_deref() == Ok(smooth::NATIVE_READY_LABEL)
    }
}

/// Resolves the preferred smoother for Cubiculum finishing: native ONNX `rife-v4.25.onnx`
/// first (zero ComfyUI dependency, zero `smoothed.mkv`), falling back to ComfyUI RIFE only
/// when the ONNX model is absent.
pub fn find_smoother(tools: &Tools, comfy: Result<&comfy::Comfy, &str>) -> Result<smooth::Smoother, String> {
    if let Some(native) = smooth::find_native(tools) {
        return Ok(native);
    }
    match comfy {
        Ok(c) => smooth::find(&c.root, &c.models),
        Err(why) => Err(why.to_string()),
    }
}

/// Reports whether 2× motion smoothing is ready (`"RIFE native ONNX ready"` vs
/// `"RIFE ready (ComfyUI)"`) or explains what is missing.
pub fn smooth_available(tools: &Tools, comfy: Result<&comfy::Comfy, &str>) -> Result<&'static str, String> {
    find_smoother(tools, comfy).map(|s| s.availability_label())
}

/// Reports availability of Cubiculum chained finishing options (`AI upscale`, `Smooth 2× FPS`, `Faces`).
pub fn available(tools: &Tools, comfy: Result<&comfy::Comfy, &str>) -> FinishAvailability {
    FinishAvailability {
        ai_upscale: tools.ai.is_some(),
        smooth: smooth_available(tools, comfy),
        faces: tools.face.is_some(),
    }
}

/// Process-wide cached GPU probe so `Studio` needs no extra field and detection runs once.
fn detected_gpu(tools: &Tools) -> &'static Gpu {
    static GPU: OnceLock<Gpu> = OnceLock::new();
    GPU.get_or_init(|| crate::gpu::detect(tools))
}

/// CPU/fallback H.264 encoder arguments respecting LGPL FFmpeg builds (`h264_mf` when `libx264` is absent).
fn h264_software_args(gpu: &Gpu) -> Vec<&'static str> {
    let enc = Codec::H264.software_for(gpu);
    if enc == "h264_mf" {
        vec!["-c:v", enc, "-rate_control", "quality", "-quality", "90", "-pix_fmt", "yuv420p"]
    } else {
        vec!["-c:v", enc, "-crf", "17", "-preset", "medium", "-pix_fmt", "yuv420p"]
    }
}

fn append_model_note(model: &mut String, note: &str) {
    if note.is_empty() {
        return;
    }
    if model.is_empty() {
        model.push_str(note);
    } else {
        model.push_str(" + ");
        model.push_str(note);
    }
}

pub(super) fn append_warning(warning: &mut Option<String>, note: String) {
    if note.is_empty() {
        return;
    }
    match warning {
        Some(existing) if !existing.is_empty() => {
            existing.push(' ');
            existing.push_str(&note);
        }
        _ => *warning = Some(note),
    }
}

fn replace_raw_file(raw: &mut Raw, next: PathBuf) {
    if raw.path != next {
        let _ = std::fs::remove_file(&raw.path);
        raw.path = next;
    }
}

/// Picks the target short-side resolution for a clip finish pass from `offer.resolutions`.
/// Never forces an upscale when `scale == FinishScale::Off` or the clip already meets the target.
fn pick_clip_resolution(scale: FinishScale, source_short: u32, resolutions: &[options::Resolution]) -> Option<u32> {
    match scale {
        FinishScale::Off => None,
        FinishScale::Hd => {
            if source_short >= 1080 {
                None
            } else {
                resolutions
                    .iter()
                    .find(|r| r.short == 1080)
                    .or_else(|| resolutions.iter().min_by_key(|r| r.short.abs_diff(1080)))
                    .map(|r| r.short)
            }
        }
        FinishScale::Uhd4k => {
            if source_short >= 2160 {
                None
            } else {
                resolutions.iter().find(|r| r.short == 2160).or_else(|| resolutions.last()).map(|r| r.short)
            }
        }
    }
}

/// Removes a per-run scratch work directory on drop so cancelled/failed finishes never orphan
/// un-resumable `upscaler-work-*` segment folders. Never deletes a live `upscaler-comfy-*` dir.
struct TempWorkDir(PathBuf);

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("upscaler-comfy-") {
                    continue;
                }
                let path = e.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Picks the target [`picture::Size`] for a picture finish pass from `offer.sizes`.
fn pick_picture_size(scale: FinishScale, w: u32, h: u32, sizes: &[picture::Size]) -> Option<picture::Size> {
    let find_matching = |wanted: picture::Size| -> Option<picture::Size> {
        let target = wanted.of(w, h);
        sizes.iter().copied().find(|s| s.of(w, h) == target)
    };
    match scale {
        FinishScale::Off => None,
        FinishScale::Hd => find_matching(picture::Size::Times(2)).or_else(|| sizes.first().copied()),
        FinishScale::Uhd4k => {
            if w.max(h) >= 3840 {
                None
            } else {
                find_matching(picture::Size::Long(3840)).or_else(|| {
                    sizes
                        .iter()
                        .copied()
                        .min_by_key(|s| {
                            let (ow, oh) = s.of(w, h);
                            ow.max(oh).abs_diff(3840)
                        })
                })
            }
        }
    }
}

/// Builds the human-readable model suffix for the applied finish steps.
fn model_suffix(is_clip: bool, used_smooth: bool, applied_scale: Option<(FinishScale, Method)>, applied_faces: bool) -> String {
    let mut parts: Vec<&'static str> = Vec::new();
    if is_clip && used_smooth {
        parts.push("RIFE 2×");
    }
    if let Some((scale, method)) = applied_scale {
        let tag = match (is_clip, scale, method) {
            (true, FinishScale::Hd, Method::Ai) => Some("SPAN 1080p"),
            (true, FinishScale::Hd, Method::Fast) => Some("1080p"),
            (true, FinishScale::Uhd4k, Method::Ai) => Some("SPAN 4K"),
            (true, FinishScale::Uhd4k, Method::Fast) => Some("4K"),
            (false, FinishScale::Hd, Method::Ai) => Some("SPAN 2×"),
            (false, FinishScale::Hd, Method::Fast) => Some("2×"),
            (false, FinishScale::Uhd4k, Method::Ai) => Some("SPAN 4K"),
            (false, FinishScale::Uhd4k, Method::Fast) => Some("4K"),
            (_, FinishScale::Off, _) => None,
        };
        if let Some(t) = tag {
            parts.push(t);
        }
    }
    if applied_faces {
        parts.push("Faces");
    }
    parts.join(" + ")
}

/// Applies optional post-generation finishing (RIFE 2× motion smoothing, SPAN AI upscaling,
/// and ONNX face restoration) to `raw` in place before it is saved into the gallery. A `clip` says
/// which format for an editing program it stays in, if any.
pub(crate) fn apply(
    s: &Studio<'_>,
    raw: &mut Raw,
    clip: Option<Option<Codec>>,
    finish: Finish,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let is_clip = clip.is_some();
    let finish = finish.for_kind(is_clip);
    if !finish.is_active() {
        return Ok(());
    }
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    if let Some(format) = clip {
        apply_clip(s, raw, format, finish, cancel, report)
    } else {
        apply_picture(s, raw, finish, cancel, report)
    }
}

fn apply_clip(
    s: &Studio<'_>,
    raw: &mut Raw,
    format: Option<Codec>,
    finish: Finish,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let media = Media::probe(s.tools, &raw.path)?;
    let want_smooth = finish.smooth;
    let want_scale = finish.scale != FinishScale::Off;
    let want_faces = finish.faces.filter(|_| s.tools.face.is_some());
    if finish.faces.is_some() && s.tools.face.is_none() {
        append_warning(&mut raw.warning, "Face restoration skipped: face models are not installed.".into());
    }
    if !want_smooth && !want_scale && want_faces.is_none() {
        return Ok(());
    }

    let gpu = detected_gpu(s.tools);
    let smoother = if want_smooth {
        find_smoother(s.tools, s.comfy)
    } else {
        Err(String::new())
    };

    let ext = if format.is_some() { Container::Mov } else { Container::Mp4 }.ext();

    let offer = match s.tools.video_offer(&media, gpu, smoother) {
        Ok(o) => o,
        Err(e) => {
            if options::is_largest_already(&format!("{e:#}")) {
                if want_smooth && media.video.fps < 40.0 {
                    append_warning(&mut raw.warning, "2× motion smoothing skipped: For video up to 1080p.".into());
                }
                if let Some(strength) = want_faces {
                    if media.dynamic() != Dynamic::Sdr {
                        append_warning(&mut raw.warning, "Face restoration skipped: HDR video is not supported.".into());
                        return Ok(());
                    }
                    if s.comfy.is_ok() {
                        comfy::free_vram();
                    }
                    let made_to = scratch_file(s.scratch, ext)?;
                    if let Err(err) = native_face_video(s.tools, &media, format, strength, &made_to, cancel, report) {
                        let _ = std::fs::remove_file(&made_to);
                        return Err(err);
                    }
                    replace_raw_file(raw, made_to);
                    append_model_note(&mut raw.model, &model_suffix(true, false, None, true));
                    return Ok(());
                }
                tracing::info!("clip finish skipped: {e:#}");
                return Ok(());
            }
            return Err(e);
        }
    };

    let can_smooth = if want_smooth {
        match offer.can_smooth() {
            Ok(()) => true,
            Err(why) => {
                if media.video.fps < 40.0 {
                    tracing::warn!("finish smooth skipped: {why}");
                    append_warning(&mut raw.warning, format!("2× motion smoothing skipped: {why}"));
                }
                false
            }
        }
    } else {
        false
    };

    let run_work = s.scratch.join(format!("cubiculum-finish-{}", crate::library::new_key()));
    std::fs::create_dir_all(&run_work).with_context(|| format!("creating {}", run_work.display()))?;
    let _work_guard = TempWorkDir(run_work.clone());
    let settings = job::Settings { tools: s.tools, work_dir: &run_work };

    let target_short = pick_clip_resolution(finish.scale, media.short_side(), &offer.resolutions);
    let using_native_smooth = can_smooth && offer.smoother.as_ref().is_ok_and(smooth::Smoother::is_native);

    // Native-resolution path (`Raw + Smooth`, `Raw + Faces`, `Raw + Smooth + Faces`, or `Hd` on >=1080p).
    if target_short.is_none() {
        if !can_smooth && want_faces.is_none() {
            return Ok(());
        }
        if using_native_smooth
            && let Ok(smooth::Smoother::Native { model, provider, tensorrt_rtx }) = offer.smoother.as_ref()
        {
            let face_strength = match want_faces {
                Some(strength) if media.dynamic() == Dynamic::Sdr => Some(strength),
                Some(_) => {
                    append_warning(&mut raw.warning, "Face restoration skipped: HDR video is not supported.".into());
                    None
                }
                None => None,
            };
            // Release ComfyUI's diffusion VRAM immediately before allocating ONNX RIFE / Face sessions.
            if s.comfy.is_ok() {
                comfy::free_vram();
            }
            let made_to = scratch_file(s.scratch, ext)?;
            if let Err(err) = native_smooth_video(s.tools, &media, format, model, *provider, tensorrt_rtx.as_deref(), face_strength, &made_to, cancel, report) {
                let _ = std::fs::remove_file(&made_to);
                return Err(err);
            }
            replace_raw_file(raw, made_to);
            append_model_note(&mut raw.model, &model_suffix(true, true, None, face_strength.is_some()));
            return Ok(());
        }
        let mut applied_smooth = false;
        let mut smoothed_guard = None;
        if can_smooth
            && let Ok(smoother_ref) = offer.smoother.as_ref()
        {
            // Keep ComfyUI's server directory in `s.scratch`, never inside `run_work`.
            if let Ok(comfy) = s.comfy {
                comfy::with_server(comfy, s.scratch, cancel, report, |_, _| Ok(()))?;
            }
            let dummy_out = run_work.join(format!("smooth-plan.{ext}"));
            let choices = VideoChoices {
                method: Method::Fast,
                container: Container::Mp4,
                smooth: true,
                faces: None,
                ..offer.recommended
            };
            let plan = offer.plan(&choices, dummy_out)?;
            let smoothed = smooth::run(&settings, &plan, smoother_ref, cancel, &mut |mut p| {
                p.stage = format!("Finish: {}", p.stage);
                report(p);
            })?;
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            applied_smooth = true;
            smoothed_guard = Some(smoothed);
        }

        let input_media = smoothed_guard.as_ref().map_or(&media, |sm| &sm.media);
        let made_to = scratch_file(s.scratch, ext)?;
        let mut applied_faces = false;

        if let Some(strength) = want_faces {
            if input_media.dynamic() != Dynamic::Sdr {
                append_warning(&mut raw.warning, "Face restoration skipped: HDR video is not supported.".into());
            } else {
                if s.comfy.is_ok() {
                    comfy::free_vram();
                }
                if let Err(err) = native_face_video(s.tools, input_media, format, strength, &made_to, cancel, report) {
                    let _ = std::fs::remove_file(&made_to);
                    return Err(err);
                }
                applied_faces = true;
            }
        }

        if !applied_faces {
            if !applied_smooth {
                let _ = std::fs::remove_file(&made_to);
                return Ok(());
            }
            if let Err(err) = package(s.tools, input_media, format, &made_to, cancel, report) {
                let _ = std::fs::remove_file(&made_to);
                return Err(err);
            }
        }

        if let Some(sm) = smoothed_guard {
            sm.finish();
        }
        replace_raw_file(raw, made_to);
        append_model_note(&mut raw.model, &model_suffix(true, applied_smooth, None, applied_faces));
        return Ok(());
    }

    // Upscale path (with optional chained RIFE 2× and ONNX face restoration).
    let target_short = target_short.expect("checked is_some above");
    let can_ai = offer.ai.is_ok();
    let method = if can_ai { Method::Ai } else { Method::Fast };
    let inline_faces = if method == Method::Ai && offer.can_faces().is_ok() {
        want_faces
    } else {
        None
    };
    let post_faces = if inline_faces.is_none() {
        want_faces.filter(|_| media.dynamic() == Dynamic::Sdr)
    } else {
        None
    };
    if want_faces.is_some() && inline_faces.is_none() && post_faces.is_none() {
        append_warning(&mut raw.warning, "Face restoration skipped: HDR video is not supported.".into());
    }

    if can_smooth && !using_native_smooth
        && let Ok(comfy) = s.comfy
    {
        // Legacy ComfyUI RIFE fallback: keep ComfyUI's server directory in `s.scratch`, never inside `run_work`.
        comfy::with_server(comfy, s.scratch, cancel, report, |_, _| Ok(()))?;
    }

    // Release ComfyUI's diffusion VRAM immediately before allocating ONNX RIFE / SPAN / PLKSR / Face sessions.
    if (using_native_smooth || !can_smooth) && s.comfy.is_ok() {
        comfy::free_vram();
    }

    let mut choices = VideoChoices {
        resolution: target_short,
        method,
        sharp: false,
        container: Container::Mp4,
        smooth: can_smooth,
        faces: inline_faces,
        ..offer.recommended
    };
    if let Some(res) = offer.resolution(target_short)
        && offer.why_not(choices.codec, res).is_some()
        && let Some(&fallback_codec) = offer.codecs_for(res).first()
    {
        choices.codec = fallback_codec;
    }
    choices.codec = format.unwrap_or(choices.codec);

    let made_to = scratch_file(s.scratch, ext)?;
    let plan = offer.plan(&choices, made_to.clone())?;
    let mut made = match job::run(&settings, &plan, cancel, &mut |mut p| {
        p.stage = format!("Finish: {}", p.stage);
        report(p);
    }) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_file(&made_to);
            return Err(e);
        }
    };

    let mut applied_faces = inline_faces.is_some();
    if let Some(strength) = post_faces {
        if s.comfy.is_ok() {
            comfy::free_vram();
        }
        let upscaled_media = Media::probe(s.tools, &made)?;
        let faced_to = scratch_file(s.scratch, ext)?;
        if let Err(err) = native_face_video(s.tools, &upscaled_media, format, strength, &faced_to, cancel, report) {
            let _ = std::fs::remove_file(&faced_to);
            let _ = std::fs::remove_file(&made);
            return Err(err);
        }
        let _ = std::fs::remove_file(&made);
        made = faced_to;
        applied_faces = true;
    }

    replace_raw_file(raw, made);
    let applied_scale = want_scale.then_some((finish.scale, method));
    append_model_note(&mut raw.model, &model_suffix(true, can_smooth, applied_scale, applied_faces));
    Ok(())
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated video frame from FFmpeg")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Runs native in-process ONNX `RIFE v4.25` 2× smoothing (plus optional ONNX face restoration)
/// at native resolution in a single streaming pass with `0 GB` of intermediate `smoothed.mkv`.
#[allow(clippy::too_many_arguments)]
fn native_smooth_video(
    tools: &Tools,
    media: &Media,
    format: Option<Codec>,
    model_path: &Path,
    provider: options::Provider,
    tensorrt_rtx: Option<&Path>,
    face_strength: Option<f32>,
    to: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let _turn = crate::vram::turn(cancel, report)?;
    let _gpu = crate::vram::claim_video_upscale();
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }

    let (w, h) = (media.video.width.max(2) & !1, media.video.height.max(2) & !1);
    let fps_valid = media.video.fps.is_finite() && (1.0..=120.0).contains(&media.video.fps);
    let src_fps = if fps_valid && !media.video.frame_rate.is_empty() { media.video.frame_rate.as_str() } else { "30" };
    let out_fps = smooth::doubled_rate(src_fps);
    let total = media.video.frames.or_else(|| media.duration.map(|d| (d * if fps_valid { media.video.fps } else { 30.0 }).round().max(1.0) as u64));

    report(Progress { stage: "Finish: Loading RIFE model".into(), ..Progress::default() });
    let mut rife = smooth::NativeRife::open(model_path, provider, tensorrt_rtx, (w, h))?;
    let mut restorer = match (face_strength, tools.face.as_ref()) {
        (Some(strength), Some(fm)) => {
            report(Progress { stage: "Finish: Loading face models".into(), ..Progress::default() });
            Some((crate::face::Restorer::open(fm, Some(provider), tensorrt_rtx)?, strength))
        }
        _ => None,
    };
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }

    let from_matrix = crate::preview::matrix(media);
    let mut dec_vf = Vec::new();
    if media.video.interlaced {
        dec_vf.push("bwdif=mode=send_frame".to_string());
    }
    if (media.video.width, media.video.height) != (w, h) {
        dec_vf.push(format!("scale={w}:{h}:flags=lanczos:in_color_matrix={from_matrix}:out_range=full"));
    } else {
        dec_vf.push(format!("scale=in_color_matrix={from_matrix}:out_range=full"));
    }
    dec_vf.push("format=rgb24".to_string());

    let partial = job::partial_path(to);
    let mut dec_cmd = tools.ffmpeg();
    dec_cmd
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
        .arg(&media.path)
        .args(["-map", "0:v:0", "-vf", &dec_vf.join(","), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]);

    let mut enc_cmd = tools.ffmpeg();
    enc_cmd
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{w}x{h}"), "-r", &out_fps, "-i", "-", "-i"])
        .arg(&media.path)
        .args(["-map", "0:v:0", "-map", "1:a?"]);
    let enc_vf = format!("scale=out_color_matrix=bt709:out_range=limited,{}", options::BT709_TAGS);
    if let Some(codec) = format {
        enc_cmd.args(["-vf", &enc_vf]).args(codec.editing_args()).args(["-c:a", "pcm_s16le", "-map_metadata", "-1", "-movflags", "+faststart"]);
    } else {
        enc_cmd.args(["-vf", &enc_vf]);
        if w.max(h) <= 4096 && crate::video_edit::has_h264_nvenc(tools) {
            enc_cmd.args(["-c:v", "h264_nvenc", "-preset", "p5", "-cq", "19", "-rc", "vbr", "-b:v", "0", "-pix_fmt", "yuv420p"]);
        } else {
            enc_cmd.args(h264_software_args(detected_gpu(tools)));
        }
        if media.audio.iter().all(|a| matches!(a.codec.as_str(), "aac" | "ac3" | "eac3" | "mp3" | "opus" | "flac" | "alac")) {
            enc_cmd.args(["-c:a", "copy"]);
        } else {
            enc_cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        enc_cmd.args(["-map_metadata", "-1", "-movflags", "+faststart"]);
    }
    enc_cmd.arg(&partial);

    let mut dec = dec_cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg decoder for native RIFE")?;
    let mut enc = match enc_cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = dec.kill();
            let _ = dec.wait();
            return Err(e).context("starting FFmpeg encoder for native RIFE");
        }
    };

    let (mut dec_out, dec_err, mut enc_in, enc_err) = (
        dec.stdout.take().context("decoder stdout")?,
        dec.stderr.take(),
        enc.stdin.take().context("encoder stdin")?,
        enc.stderr.take(),
    );
    let frame_len = w as usize * h as usize * 3;
    let stage = if restorer.is_some() { "Finish: Smoothing & restoring faces" } else { "Finish: Smoothing motion" };
    let started = Instant::now();
    let result = std::thread::scope(|scope| -> Result<u64> {
        let dec_err = scope.spawn(move || dec_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let enc_err = scope.spawn(move || enc_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());

        let mut curr = vec![0u8; frame_len];
        let mut next = vec![0u8; frame_len];
        let mut mid = Vec::with_capacity(frame_len);
        let mut curr_out = Vec::with_capacity(frame_len);
        let mut prev_moves = 0.0f32;
        let mut done = 0u64;
        let mut failed: Option<anyhow::Error> = None;

        if read_exact_or_eof(&mut dec_out, &mut curr)? {
            curr_out.clear();
            curr_out.extend_from_slice(&curr);
            if let Some((r, strength)) = restorer.as_mut()
                && let Err(e) = r.restore_rgb_cancellable(&mut curr_out, w, h, *strength, cancel)
            {
                failed = Some(e);
            }
            while failed.is_none() {
                if cancel.is_cancelled() {
                    failed = Some(Cancelled.into());
                    break;
                }
                if let Err(e) = enc_in.write_all(&curr_out) {
                    failed = Some(e.into());
                    break;
                }
                let has_next = match read_exact_or_eof(&mut dec_out, &mut next) {
                    Ok(v) => v,
                    Err(e) => {
                        failed = Some(e.into());
                        break;
                    }
                };
                if has_next {
                    if smooth::is_cut(&curr, &next, w as usize, h as usize, &mut prev_moves) {
                        if let Err(e) = enc_in.write_all(&curr_out) {
                            failed = Some(e.into());
                            break;
                        }
                    } else {
                        if let Err(e) = rife.interpolate_into(&curr, &next, w, h, &mut mid) {
                            failed = Some(e);
                            break;
                        }
                        if let Some((r, strength)) = restorer.as_mut()
                            && let Err(e) = r.restore_rgb_cancellable(&mut mid, w, h, *strength, cancel)
                        {
                            failed = Some(e);
                            break;
                        }
                        if let Err(e) = enc_in.write_all(&mid) {
                            failed = Some(e.into());
                            break;
                        }
                    }
                    std::mem::swap(&mut curr, &mut next);
                    curr_out.clear();
                    curr_out.extend_from_slice(&curr);
                    if let Some((r, strength)) = restorer.as_mut()
                        && let Err(e) = r.restore_rgb_cancellable(&mut curr_out, w, h, *strength, cancel)
                    {
                        failed = Some(e);
                        break;
                    }
                    done += 1;
                } else {
                    if let Err(e) = enc_in.write_all(&curr_out) {
                        failed = Some(e.into());
                        break;
                    }
                    done += 1;
                    break;
                }
                let elapsed = started.elapsed().as_secs_f32();
                let fps = (done > 0 && elapsed > 0.01).then(|| done as f32 / elapsed);
                let fraction = total.map(|t| (done as f32 / t.max(1) as f32).clamp(0.0, 1.0));
                report(Progress { stage: stage.into(), fraction, frames_done: done, fps, speed: None, eta: None });
            }
        }

        drop(enc_in);
        drop(dec_out);
        if failed.is_some() {
            let _ = dec.kill();
            let _ = enc.kill();
        }
        let dec_status = dec.wait()?;
        let enc_status = enc.wait()?;
        let dec_msg = dec_err.join().unwrap_or_default();
        let enc_msg = enc_err.join().unwrap_or_default();

        if let Some(e) = failed {
            return Err(e);
        }
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        if !dec_status.success() {
            bail!("FFmpeg decoder stopped during motion smoothing: {}", dec_msg.trim());
        }
        if !enc_status.success() {
            bail!("FFmpeg encoder stopped during motion smoothing: {}", enc_msg.trim());
        }
        Ok(done)
    });

    match result {
        Ok(0) => {
            let _ = std::fs::remove_file(&partial);
            bail!("no frames came out of the video during motion smoothing");
        }
        Ok(_) => {
            if let Err(e) = std::fs::rename(&partial, to) {
                let _ = std::fs::remove_file(&partial);
                return Err(e).with_context(|| format!("renaming {} into place", partial.display()));
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
        }
    }
}

/// Runs ONNX face restoration at native resolution (`yuv444p` pipe → `Restorer::restore_yuv444` →
/// FFmpeg encode) with cancellation, audio preservation, and `+faststart`, without upscaling.
fn native_face_video(
    tools: &Tools,
    media: &Media,
    format: Option<Codec>,
    strength: f32,
    to: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let fm = tools.face.as_ref().context("Face restoration models are not installed.")?;
    let _turn = crate::vram::turn(cancel, report)?;
    let _gpu = crate::vram::claim_video_upscale();
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }

    let (w, h) = (media.video.width.max(2) & !1, media.video.height.max(2) & !1);
    let fps_valid = media.video.fps.is_finite() && (1.0..=120.0).contains(&media.video.fps);
    let fps_str = if fps_valid && !media.video.frame_rate.is_empty() { media.video.frame_rate.as_str() } else { "30" };
    let total = media.video.frames.or_else(|| media.duration.map(|d| (d * if fps_valid { media.video.fps } else { 30.0 }).round().max(1.0) as u64));

    let provider = tools.ai.map(|options::AiEngine::Span(p)| p);
    report(Progress { stage: "Finish: Loading face models".into(), ..Progress::default() });
    let mut restorer = crate::face::Restorer::open(fm, provider, tools.tensorrt_rtx.as_deref())?;
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }

    let from_matrix = crate::preview::matrix(media);
    let mut dec_vf = Vec::new();
    if media.video.interlaced {
        dec_vf.push("bwdif=mode=send_frame".to_string());
    }
    if (media.video.width, media.video.height) != (w, h) {
        dec_vf.push(format!("scale={w}:{h}:flags=lanczos:in_color_matrix={from_matrix}:out_color_matrix=bt709:out_range=limited"));
    } else {
        dec_vf.push(format!("scale=in_color_matrix={from_matrix}:out_color_matrix=bt709:out_range=limited"));
    }
    dec_vf.push("format=yuv444p".to_string());

    let partial = job::partial_path(to);
    let mut dec_cmd = tools.ffmpeg();
    dec_cmd
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
        .arg(&media.path)
        .args(["-map", "0:v:0", "-vf", &dec_vf.join(","), "-f", "rawvideo", "-pix_fmt", "yuv444p", "-"]);

    let mut enc_cmd = tools.ffmpeg();
    enc_cmd
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "yuv444p", "-s", &format!("{w}x{h}"), "-r", fps_str, "-i", "-", "-i"])
        .arg(&media.path)
        .args(["-map", "0:v:0", "-map", "1:a?"]);
    if let Some(codec) = format {
        enc_cmd.args(["-vf", options::BT709_TAGS]).args(codec.editing_args()).args(["-c:a", "pcm_s16le", "-map_metadata", "-1", "-movflags", "+faststart"]);
    } else {
        enc_cmd.args(["-vf", options::BT709_TAGS]);
        if w.max(h) <= 4096 && crate::video_edit::has_h264_nvenc(tools) {
            enc_cmd.args(["-c:v", "h264_nvenc", "-preset", "p5", "-cq", "19", "-rc", "vbr", "-b:v", "0", "-pix_fmt", "yuv420p"]);
        } else {
            enc_cmd.args(h264_software_args(detected_gpu(tools)));
        }
        if media.audio.iter().all(|a| matches!(a.codec.as_str(), "aac" | "ac3" | "eac3" | "mp3" | "opus" | "flac" | "alac")) {
            enc_cmd.args(["-c:a", "copy"]);
        } else {
            enc_cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        enc_cmd.args(["-map_metadata", "-1", "-movflags", "+faststart"]);
    }
    enc_cmd.arg(&partial);

    let mut dec = dec_cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg decoder for face restoration")?;
    let mut enc = match enc_cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = dec.kill();
            let _ = dec.wait();
            return Err(e).context("starting FFmpeg encoder for face restoration");
        }
    };

    let (mut dec_out, dec_err, mut enc_in, enc_err) = (
        dec.stdout.take().context("decoder stdout")?,
        dec.stderr.take(),
        enc.stdin.take().context("encoder stdin")?,
        enc.stderr.take(),
    );
    let frame_len = w as usize * h as usize * 3;
    let started = Instant::now();
    let result = std::thread::scope(|scope| -> Result<u64> {
        let dec_err = scope.spawn(move || dec_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let enc_err = scope.spawn(move || enc_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());

        let mut frame = vec![0u8; frame_len];
        let mut done = 0u64;
        let mut failed: Option<anyhow::Error> = None;
        loop {
            if cancel.is_cancelled() {
                failed = Some(Cancelled.into());
                break;
            }
            match read_exact_or_eof(&mut dec_out, &mut frame) {
                Ok(false) => break,
                Ok(true) => {}
                Err(e) => {
                    failed = Some(e.into());
                    break;
                }
            }
            if let Err(e) = restorer.restore_yuv444_cancellable(&mut frame, w, h, strength, cancel) {
                failed = Some(e);
                break;
            }
            if let Err(e) = enc_in.write_all(&frame) {
                failed = Some(e.into());
                break;
            }
            done += 1;
            let elapsed = started.elapsed().as_secs_f32();
            let fps = (done > 0 && elapsed > 0.01).then(|| done as f32 / elapsed);
            let fraction = total.map(|t| (done as f32 / t.max(1) as f32).clamp(0.0, 1.0));
            report(Progress { stage: "Finish: Restoring faces".into(), fraction, frames_done: done, fps, speed: None, eta: None });
        }

        drop(enc_in);
        drop(dec_out);
        if failed.is_some() {
            let _ = dec.kill();
            let _ = enc.kill();
        }
        let dec_status = dec.wait()?;
        let enc_status = enc.wait()?;
        let dec_msg = dec_err.join().unwrap_or_default();
        let enc_msg = enc_err.join().unwrap_or_default();

        if let Some(e) = failed {
            return Err(e);
        }
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        if !dec_status.success() {
            bail!("FFmpeg decoder stopped during face restoration: {}", dec_msg.trim());
        }
        if !enc_status.success() {
            bail!("FFmpeg encoder stopped during face restoration: {}", enc_msg.trim());
        }
        Ok(done)
    });

    match result {
        Ok(0) => {
            let _ = std::fs::remove_file(&partial);
            bail!("no frames came out of the video during face restoration");
        }
        Ok(_) => {
            if let Err(e) = std::fs::rename(&partial, to) {
                let _ = std::fs::remove_file(&partial);
                return Err(e).with_context(|| format!("renaming {} into place", partial.display()));
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
        }
    }
}

/// Puts a smoothed clip into the kind of file it is kept in (with cancellation and progress).
fn package(tools: &Tools, media: &Media, format: Option<Codec>, to: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let partial = job::partial_path(to);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-progress", "pipe:1", "-i"])
        .arg(&media.path)
        .args(["-map", "0:v:0", "-map", "0:a?"]);
    if let Some(codec) = format {
        cmd.args(["-vf", &format!("fps={}:start_time=0,{}", media.video.frame_rate, options::BT709_TAGS)]);
        cmd.args(codec.editing_args()).args(["-c:a", "pcm_s16le", "-movflags", "+faststart"]);
    } else {
        cmd.args(["-c:v", "copy", "-tag:v", "hvc1"]);
        if media.audio.iter().all(|a| matches!(a.codec.as_str(), "aac" | "ac3" | "eac3" | "mp3" | "opus" | "flac" | "alac")) {
            cmd.args(["-c:a", "copy"]);
        } else {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        cmd.args(["-movflags", "+faststart"]);
    }
    if let Err(e) = job::ffmpeg(cmd.arg(&partial), "Finish: Packaging clip", media.video.frames, cancel, report) {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&partial, to) {
        let _ = std::fs::remove_file(&partial);
        return Err(e).with_context(|| format!("renaming {} into place", partial.display()));
    }
    Ok(())
}

fn apply_picture(
    s: &Studio<'_>,
    raw: &mut Raw,
    finish: Finish,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let media = Media::probe(s.tools, &raw.path)?;
    let want_scale = finish.scale != FinishScale::Off;
    let want_faces = finish.faces.filter(|_| s.tools.face.is_some());
    if finish.faces.is_some() && s.tools.face.is_none() {
        append_warning(&mut raw.warning, "Face restoration skipped: face models are not installed.".into());
    }
    if !want_scale && want_faces.is_none() {
        return Ok(());
    }

    // Release ComfyUI's VRAM before ONNX SPAN / Face models load.
    if s.comfy.is_ok() {
        comfy::free_vram();
    }

    let settings = job::Settings { tools: s.tools, work_dir: s.scratch };
    let out_png = scratch_file(s.scratch, "png")?;

    let (plan, applied_scale, applied_faces) = if want_scale {
        let offer = match s.tools.picture_offer(&media) {
            Ok(o) => o,
            Err(e) => {
                if options::is_largest_already(&format!("{e:#}")) {
                    tracing::info!("picture finish skipped: {e:#}");
                    return Ok(());
                }
                return Err(e);
            }
        };
        if let Some(size) = pick_picture_size(finish.scale, media.video.width, media.video.height, &offer.sizes) {
            let method = if offer.ai.is_ok() { Method::Ai } else { Method::Fast };
            let faces = want_faces.filter(|_| offer.can_faces().is_ok());
            let choices = picture::Choices {
                size,
                method,
                sharp: false,
                strength: 0,
                format: picture::Format::Png,
                faces,
                colours: Default::default(),
                old_photo: false,
            };
            let plan = offer.plan(&choices, out_png.clone())?;
            (plan, Some((finish.scale, method)), faces.is_some())
        } else if let Some(strength) = want_faces {
            // Already at or past requested scale; run a native-resolution face-only pass.
            let plan = native_face_picture_plan(&media, out_png.clone(), strength, s.tools.ai);
            (plan, None, true)
        } else {
            return Ok(());
        }
    } else if let Some(strength) = want_faces {
        // Face-only pass at native resolution (`Method::Fast` + `faces` in `job::run_picture`).
        let plan = native_face_picture_plan(&media, out_png.clone(), strength, s.tools.ai);
        (plan, None, true)
    } else {
        return Ok(());
    };

    let made = match job::run_picture(&settings, &plan, cancel, &mut |mut p| {
        p.stage = format!("Finish: {}", p.stage);
        report(p);
    }) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_file(&out_png);
            return Err(e);
        }
    };

    replace_raw_file(raw, made);
    append_model_note(&mut raw.model, &model_suffix(false, false, applied_scale, applied_faces));
    Ok(())
}

fn native_face_picture_plan(media: &Media, output: PathBuf, strength: f32, ai_engine: Option<options::AiEngine>) -> picture::Plan {
    picture::Plan {
        input: media.path.clone(),
        output,
        media: media.clone(),
        choices: picture::Choices {
            size: picture::Size::Times(1),
            method: Method::Fast,
            sharp: false,
            strength: 0,
            format: picture::Format::Png,
            faces: Some(strength),
            colours: Default::default(),
            old_photo: false,
        },
        width: media.video.width,
        height: media.video.height,
        ai_engine,
        table: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Resolution;

    #[test]
    fn finish_scale_parse_and_labels() {
        assert_eq!(FinishScale::parse("off"), Some(FinishScale::Off));
        assert_eq!(FinishScale::parse(" RAW "), Some(FinishScale::Off));
        assert_eq!(FinishScale::parse("hd"), Some(FinishScale::Hd));
        assert_eq!(FinishScale::parse("2x"), Some(FinishScale::Hd));
        assert_eq!(FinishScale::parse("1080p"), Some(FinishScale::Hd));
        assert_eq!(FinishScale::parse("uhd4k"), Some(FinishScale::Uhd4k));
        assert_eq!(FinishScale::parse("4K"), Some(FinishScale::Uhd4k));
        assert_eq!(FinishScale::parse("bogus"), None);

        assert_eq!(FinishScale::Off.label(false), "Raw");
        assert_eq!(FinishScale::Off.label(true), "Raw");
        assert_eq!(FinishScale::Hd.label(false), "2× AI");
        assert_eq!(FinishScale::Hd.label(true), "1080p AI");
        assert_eq!(FinishScale::Uhd4k.label(false), "4K AI");
        assert_eq!(FinishScale::Uhd4k.label(true), "4K AI");
    }

    #[test]
    fn finish_active_and_summary() {
        let off = Finish::default();
        assert!(!off.is_active());
        assert_eq!(off.summary(true), "");
        assert_eq!(off.summary(false), "");

        let full = Finish { scale: FinishScale::Uhd4k, smooth: true, faces: Some(0.8) };
        assert!(full.is_active());
        assert_eq!(full.summary(true), "4K AI · 2× FPS · Faces");
        assert_eq!(full.summary(false), "4K AI · Faces");
        assert_eq!(full.for_kind(false), Finish { scale: FinishScale::Uhd4k, smooth: false, faces: Some(0.8) });

        let hd_pic = Finish { scale: FinishScale::Hd, smooth: false, faces: None };
        assert!(hd_pic.is_active());
        assert_eq!(hd_pic.summary(false), "2× AI");
        assert_eq!(hd_pic.summary(true), "1080p AI");

        let faces_only = Finish { scale: FinishScale::Off, smooth: false, faces: Some(0.6) };
        assert!(faces_only.is_active());
        assert_eq!(faces_only.summary(true), "Faces");

        let smooth_only = Finish { scale: FinishScale::Off, smooth: true, faces: None };
        assert!(smooth_only.is_active());
        assert_eq!(smooth_only.summary(true), "2× FPS");
        assert!(!smooth_only.for_kind(false).is_active());
    }

    #[test]
    fn finish_serde_round_trip_and_default_omission() {
        let f = Finish { scale: FinishScale::Uhd4k, smooth: true, faces: Some(0.75) };
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"uhd4k\""), "{json}");
        assert_eq!(serde_json::from_str::<Finish>(&json).unwrap(), f);

        assert_eq!(serde_json::from_str::<Finish>("{}").unwrap(), Finish::default());
        assert_eq!(
            serde_json::from_str::<Finish>(r#"{"scale":"hd"}"#).unwrap(),
            Finish { scale: FinishScale::Hd, smooth: false, faces: None }
        );
    }

    #[test]
    fn target_pickers_and_model_labels() {
        let res = vec![
            Resolution { short: 720, width: 1280, height: 720, name: "720p HD" },
            Resolution { short: 1080, width: 1920, height: 1080, name: "1080p Full HD" },
            Resolution { short: 1440, width: 2560, height: 1440, name: "1440p QHD" },
            Resolution { short: 2160, width: 3840, height: 2160, name: "4K UHD" },
        ];
        assert_eq!(pick_clip_resolution(FinishScale::Hd, 480, &res), Some(1080));
        assert_eq!(pick_clip_resolution(FinishScale::Uhd4k, 480, &res), Some(2160));
        assert_eq!(pick_clip_resolution(FinishScale::Off, 480, &res), None);
        assert_eq!(pick_clip_resolution(FinishScale::Hd, 1080, &res[2..]), None);
        assert_eq!(pick_clip_resolution(FinishScale::Uhd4k, 2160, &res), None);

        // TempWorkDir cleans orphaned segment dirs on drop while preserving live upscaler-comfy-* dirs.
        let tmp = std::env::temp_dir().join(format!("cubiculum-tempwork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("upscaler-work-abc")).unwrap();
        std::fs::write(tmp.join("upscaler-work-abc/seg-00000.mkv"), b"seg").unwrap();
        {
            let _guard = TempWorkDir(tmp.clone());
        }
        assert!(!tmp.exists(), "TempWorkDir must remove orphaned scratch work dirs on drop");

        let sizes = [picture::Size::Times(2), picture::Size::Times(3), picture::Size::Times(4), picture::Size::Long(3840)];
        assert_eq!(pick_picture_size(FinishScale::Hd, 1024, 1024, &sizes), Some(picture::Size::Times(2)));
        assert_eq!(pick_picture_size(FinishScale::Uhd4k, 1024, 1024, &sizes), Some(picture::Size::Long(3840)));
        assert_eq!(pick_picture_size(FinishScale::Uhd4k, 4096, 2160, &sizes), None);
        assert_eq!(pick_picture_size(FinishScale::Off, 1024, 1024, &sizes), None);

        assert_eq!(model_suffix(true, true, Some((FinishScale::Hd, Method::Ai)), true), "RIFE 2× + SPAN 1080p + Faces");
        assert_eq!(model_suffix(true, false, Some((FinishScale::Uhd4k, Method::Ai)), false), "SPAN 4K");
        assert_eq!(model_suffix(false, false, Some((FinishScale::Hd, Method::Ai)), false), "SPAN 2×");
        assert_eq!(model_suffix(false, false, None, true), "Faces");

        let mut model = "Wan 2.2".to_string();
        append_model_note(&mut model, &model_suffix(true, true, Some((FinishScale::Uhd4k, Method::Ai)), true));
        assert_eq!(model, "Wan 2.2 + RIFE 2× + SPAN 4K + Faces");
        assert_eq!(
            Finish::from_model_label(&model),
            Finish { scale: FinishScale::Uhd4k, smooth: true, faces: Some(crate::face::DEFAULT_STRENGTH) }
        );
        assert_eq!(Finish::from_model_label("Qwen-Image-2.1 + SPAN 2×"), Finish { scale: FinishScale::Hd, smooth: false, faces: None });
        assert_eq!(Finish::from_model_label("Qwen-Image-2.1"), Finish::default());

        // A work knows it exactly; one from before 0.6.1 only what its model says.
        let asked = Finish { scale: FinishScale::Hd, smooth: false, faces: Some(0.3) };
        let old = crate::studio::gallery::Work { model: "Qwen-Image-2.1 + Faces".into(), ..crate::studio::gallery::tests::work("a", false, false) };
        assert_eq!(old.finishing(), Finish { faces: Some(crate::face::DEFAULT_STRENGTH), ..Finish::default() });
        let new = crate::studio::gallery::Work { finish: Some(asked), ..old };
        let back: crate::studio::gallery::Work = serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        assert_eq!(back.finishing(), asked);
    }

    #[test]
    fn smooth_availability_prefers_native_onnx_and_falls_back_to_comfyui() {
        let mut tools = Tools::none();
        // Neither native ONNX nor ComfyUI available.
        assert!(smooth_available(&tools, Err("ComfyUI missing")).is_err());

        // Native ONNX RIFE v4.25 ready even without ComfyUI!
        tools.rife_onnx = Some(PathBuf::from("models/rife-v4.25.onnx"));
        tools.ai = Some(options::AiEngine::Span(options::Provider::TensorRtRtx));
        assert_eq!(smooth_available(&tools, Err("ComfyUI missing")), Ok("RIFE native ONNX ready"));
        let avail = available(&tools, Err("ComfyUI missing"));
        assert!(avail.ai_upscale && avail.smooth_native() && !avail.faces);

        // Without native ONNX, falls back to ComfyUI RIFE when installed.
        let dir = std::env::temp_dir().join(format!("cubiculum-smooth-avail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("ComfyUI");
        let models = root.join("models");
        std::fs::create_dir_all(root.join("comfy_extras")).unwrap();
        std::fs::create_dir_all(models.join("frame_interpolation")).unwrap();
        std::fs::write(root.join("main.py"), b"").unwrap();
        std::fs::write(root.join("comfy_extras/nodes_frame_interpolation.py"), b"").unwrap();
        std::fs::write(models.join("frame_interpolation/rife_v4.26.safetensors"), b"weights").unwrap();
        std::fs::create_dir_all(root.join(".venv").join("Scripts")).unwrap();
        let py = root.join(".venv").join("Scripts").join("python.exe");
        std::fs::write(&py, b"").unwrap();
        let comfy = comfy::Comfy { root: root.clone(), python: py, models: models.clone() };
        tools.rife_onnx = None;
        assert_eq!(smooth_available(&tools, Ok(&comfy)), Ok("RIFE ready (ComfyUI)"));
        let avail_comfy = available(&tools, Ok(&comfy));
        assert!(!avail_comfy.smooth_native() && avail_comfy.smooth == Ok("RIFE ready (ComfyUI)"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finish_h264_software_fallback_uses_h264_mf_on_lgpl_builds() {
        let lgpl = Gpu { h264_mf: true, has_libx264: false, ..Default::default() };
        let mf_args = h264_software_args(&lgpl).join(" ");
        assert!(mf_args.contains("-c:v h264_mf") && !mf_args.contains("libx264"), "{mf_args}");

        let gpl = Gpu { h264_mf: true, has_libx264: true, ..Default::default() };
        let x264_args = h264_software_args(&gpl).join(" ");
        assert!(x264_args.contains("-c:v libx264"), "{x264_args}");
    }

    /// Finishes a picture and a clip for real, both with a face or without:
    /// `UPSCALER_RELEASE=<folder with ffmpeg.exe and models> UPSCALER_TEST_IMAGE=<picture>
    /// cargo test --lib finishes_a_picture_and_a_clip -- --ignored`
    #[test]
    #[ignore]
    fn finishes_a_picture_and_a_clip() {
        let release = std::env::var_os("UPSCALER_RELEASE").map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/release"), PathBuf::from);
        let image = PathBuf::from(std::env::var("UPSCALER_TEST_IMAGE").expect("UPSCALER_TEST_IMAGE"));
        let config = crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), models: release.join("models"), ..Default::default() };
        let tools = Tools::find(&config).unwrap();
        let dir = std::env::temp_dir().join(format!("cubiculum-finish-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gallery = crate::studio::gallery::Gallery::at(dir.join("gallery.json"));
        let s = Studio { tools: &tools, comfy: Err("not needed"), scratch: &dir, gallery: &gallery, folder: &dir, adult: false };
        for is_clip in [false, true] {
            let source = dir.join(if is_clip { "raw.mp4" } else { "raw.png" });
            let mut cmd = tools.ffmpeg();
            cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
            if is_clip {
                cmd.args(["-loop", "1", "-r", "16"]);
            }
            cmd.arg("-i").arg(&image);
            if is_clip {
                cmd.args(["-frames:v", "8", "-c:v", "libx264"]);
            }
            assert!(cmd.args(["-vf", "scale=832:480:force_original_aspect_ratio=increase,crop=832:480,setsar=1,format=yuv420p"]).arg(&source).status().unwrap().success());
            let mut raw = Raw { path: source.clone(), model: "Test".into(), warning: None, span: None, place: None };
            let finish = Finish { scale: FinishScale::Hd, smooth: false, faces: Some(0.8) };
            apply(&s, &mut raw, is_clip.then_some(None), finish, &Cancel::default(), &mut |_| {}).unwrap();
            let made = Media::probe(&tools, &raw.path).unwrap();
            assert_eq!(made.short_side(), if is_clip { 1080 } else { 960 }, "{}", raw.model);
            assert_eq!((raw.warning.as_deref(), raw.model.as_str()), (None, if is_clip { "Test + SPAN 1080p + Faces" } else { "Test + SPAN 2× + Faces" }));
            assert!(!source.exists(), "the unfinished one is gone");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On the processor only: the AI is switched off.
    #[test]
    #[ignore = "needs FFmpeg; run with --ignored"]
    fn a_film_for_editing_stays_one_when_finished() {
        let release = PathBuf::from(std::env::var_os("UPSCALER_RELEASE").expect("UPSCALER_RELEASE isn't set"));
        let mut tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        (tools.ai, tools.face) = (None, None);
        let dir = std::env::temp_dir().join(format!("cubiculum-finish-editing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gallery = crate::studio::gallery::Gallery::at(dir.join("gallery.json"));
        let s = Studio { tools: &tools, comfy: Err("not needed"), scratch: &dir, gallery: &gallery, folder: &dir, adult: false };
        let lavfi = |args: &[&str], to: &std::path::Path| assert!(tools.ffmpeg().args(["-v", "error", "-y"]).args(args).arg(to).status().unwrap().success());
        for codec in Codec::EDITING {
            let film = dir.join("film.mov");
            let args: Vec<String> = ["-f", "lavfi", "-i", "testsrc2=s=832x480:r=24:d=1", "-f", "lavfi", "-i", "sine=d=1:r=48000", "-vf", options::BT709_TAGS, "-c:a", "pcm_s16le"].map(String::from).into_iter().chain(codec.editing_args()).collect();
            lavfi(&args.iter().map(String::as_str).collect::<Vec<_>>(), &film);
            let mut raw = Raw { path: film.clone(), model: "Test".into(), warning: None, span: None, place: None };
            apply(&s, &mut raw, Some(Some(codec)), Finish { scale: FinishScale::Hd, ..Default::default() }, &Cancel::default(), &mut |_| {}).unwrap();
            assert!(!film.exists() && raw.warning.is_none(), "{:?}", raw.warning);
            // What the smoother makes: HEVC in Matroska, whose times are rounded.
            let (smooth, packed) = (dir.join("smooth.mkv"), dir.join("packed.mov"));
            lavfi(&["-f", "lavfi", "-i", "testsrc2=s=832x480:r=48000/1001:d=1", "-f", "lavfi", "-i", "sine=d=1:r=48000", "-pix_fmt", "yuv420p10le", "-c:v", "libx265", "-x265-params", "log-level=error", "-c:a", "aac"], &smooth);
            let mut media = Media::probe(&tools, &smooth).unwrap();
            media.video.frame_rate = "48000/1001".into();
            package(&tools, &media, Some(codec), &packed, &Cancel::default(), &mut |_| {}).unwrap();
            for (file, size, rate, frames) in [(&raw.path, 1080, "24/1", 24), (&packed, 480, "48000/1001", 48)] {
                let m = Media::probe(&tools, file).unwrap();
                assert_eq!((m.short_side(), m.video.frame_rate.as_str(), m.video.frames), (size, rate, Some(frames)), "{codec:?}");
                assert_eq!((m.video.pix_fmt.as_str(), m.video.color.space.as_deref(), file.extension().unwrap().to_str()), ("yuv422p10le", Some("bt709"), Some("mov")));
                assert!(m.audio.len() == 1 && m.audio[0].codec.starts_with("pcm_"), "{:?}", m.audio);
            }
            // Without a format it is as before.
            package(&tools, &media, None, &dir.join("packed.mp4"), &Cancel::default(), &mut |_| {}).unwrap();
            assert_eq!(Media::probe(&tools, &dir.join("packed.mp4")).unwrap().video.codec, "hevc");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
