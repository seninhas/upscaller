//! Chained post-generation AI finishing options for Cubiculum outputs:
//! optional AI upscaling (`2×` / `1080p` / `4K`), 2× motion smoothing (clips), and face
//! restoration, applied automatically before saving into the gallery.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::comfy;
use crate::gpu::Gpu;
use crate::job::{self, Cancel, Cancelled, Progress};
use crate::media::Media;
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

/// Process-wide cached GPU probe so `Studio` needs no extra field and detection runs once.
fn detected_gpu(tools: &Tools) -> &'static Gpu {
    static GPU: OnceLock<Gpu> = OnceLock::new();
    GPU.get_or_init(|| crate::gpu::detect(tools))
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
fn pick_clip_resolution(scale: FinishScale, source_short: u32, resolutions: &[options::Resolution], force_for_faces: bool) -> Option<u32> {
    match scale {
        FinishScale::Off => force_for_faces.then(|| resolutions.first().map(|r| r.short)).flatten(),
        FinishScale::Hd => {
            if let Some(r) = resolutions.iter().find(|r| r.short == 1080) {
                Some(r.short)
            } else if source_short < 1080 {
                resolutions.iter().min_by_key(|r| r.short.abs_diff(1080)).map(|r| r.short)
            } else if force_for_faces {
                resolutions.first().map(|r| r.short)
            } else {
                None
            }
        }
        FinishScale::Uhd4k => resolutions.iter().find(|r| r.short == 2160).or_else(|| resolutions.last()).map(|r| r.short),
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
        match s.comfy {
            Ok(c) => smooth::find(&c.root, &c.models),
            Err(why) => Err(why.to_string()),
        }
    } else {
        Err(String::new())
    };

    let offer = match s.tools.video_offer(&media, gpu, smoother) {
        Ok(o) => o,
        Err(e) => {
            if options::is_largest_already(&format!("{e:#}")) {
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

    let settings = job::Settings { tools: s.tools, work_dir: s.scratch };
    let ext = if format.is_some() { Container::Mov } else { Container::Mp4 }.ext();

    // Smooth-only path: run RIFE 2× at native resolution without upscaling, then package it.
    if !want_scale && want_faces.is_none() {
        if !can_smooth {
            return Ok(());
        }
        let Some(smoother_ref) = offer.smoother.as_ref().ok() else { return Ok(()) };
        let made_to = scratch_file(s.scratch, ext)?;
        let choices = VideoChoices {
            method: Method::Fast,
            container: Container::Mp4,
            smooth: true,
            faces: None,
            ..offer.recommended
        };
        let plan = offer.plan(&choices, made_to.clone())?;
        let smoothed = smooth::run(&settings, &plan, smoother_ref, cancel, &mut |mut p| {
            p.stage = format!("Finish: {}", p.stage);
            report(p);
        })?;
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        report(Progress { stage: "Finish: Packaging clip".into(), fraction: Some(1.0), ..Progress::default() });
        package(s.tools, &smoothed.media, format, &made_to)?;
        smoothed.finish();
        replace_raw_file(raw, made_to);
        append_model_note(&mut raw.model, &model_suffix(true, true, None, false));
        return Ok(());
    }

    // Upscale and/or face-restoration path (with optional chained RIFE 2× inside `job::run`).
    let can_ai = offer.ai.is_ok();
    let method = if can_ai { Method::Ai } else { Method::Fast };
    let applied_faces = if method == Method::Ai && offer.can_faces().is_ok() {
        want_faces
    } else {
        if want_faces.is_some() {
            append_warning(&mut raw.warning, "Face restoration skipped: AI runtime is unavailable.".into());
        }
        None
    };

    let Some(target_short) = pick_clip_resolution(finish.scale, media.short_side(), &offer.resolutions, applied_faces.is_some()) else {
        if can_smooth {
            // Target scale already met, but smooth was still asked for.
            return apply_clip(s, raw, format, Finish { scale: FinishScale::Off, smooth: true, faces: None }, cancel, report);
        }
        return Ok(());
    };

    // Release ComfyUI's 11-14 GB VRAM before ONNX SPAN / Face models load.
    if s.comfy.is_ok() {
        comfy::free_vram();
    }

    let mut choices = VideoChoices {
        resolution: target_short,
        method,
        sharp: false,
        container: Container::Mp4,
        smooth: can_smooth,
        faces: applied_faces,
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
    let made = match job::run(&settings, &plan, cancel, &mut |mut p| {
        p.stage = format!("Finish: {}", p.stage);
        report(p);
    }) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_file(&made_to);
            return Err(e);
        }
    };

    replace_raw_file(raw, made);
    let applied_scale = want_scale.then_some((finish.scale, method));
    append_model_note(&mut raw.model, &model_suffix(true, can_smooth, applied_scale, applied_faces.is_some()));
    Ok(())
}

/// Puts a smoothed clip into the kind of file it is kept in.
fn package(tools: &Tools, media: &Media, format: Option<Codec>, to: &std::path::Path) -> Result<()> {
    let partial = job::partial_path(to);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"]).arg(&media.path).args(["-map", "0:v:0", "-map", "0:a?"]);
    if let Some(codec) = format {
        cmd.args(["-vf", &format!("fps={}:start_time=0,{}", media.video.frame_rate, options::BT709_TAGS)]);
        cmd.args(codec.editing_args()).args(["-c:a", "pcm_s16le"]);
    } else {
        cmd.args(["-c:v", "copy", "-tag:v", "hvc1"]);
        if media.audio.iter().all(|a| matches!(a.codec.as_str(), "aac" | "ac3" | "eac3" | "mp3" | "opus" | "flac" | "alac")) {
            cmd.args(["-c:a", "copy"]);
        } else {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        cmd.args(["-movflags", "+faststart"]);
    }
    let out = cmd.arg(&partial).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg to package smoothed clip")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&partial);
        bail!("FFmpeg could not package smoothed clip: {}", String::from_utf8_lossy(&out.stderr).trim());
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
        assert_eq!(pick_clip_resolution(FinishScale::Hd, 480, &res, false), Some(1080));
        assert_eq!(pick_clip_resolution(FinishScale::Uhd4k, 480, &res, false), Some(2160));
        assert_eq!(pick_clip_resolution(FinishScale::Off, 480, &res, false), None);
        assert_eq!(pick_clip_resolution(FinishScale::Off, 480, &res, true), Some(720));
        assert_eq!(pick_clip_resolution(FinishScale::Hd, 1080, &res[2..], false), None);
        assert_eq!(pick_clip_resolution(FinishScale::Hd, 1080, &res[2..], true), Some(1440));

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
            package(&tools, &media, Some(codec), &packed).unwrap();
            for (file, size, rate, frames) in [(&raw.path, 1080, "24/1", 24), (&packed, 480, "48000/1001", 48)] {
                let m = Media::probe(&tools, file).unwrap();
                assert_eq!((m.short_side(), m.video.frame_rate.as_str(), m.video.frames), (size, rate, Some(frames)), "{codec:?}");
                assert_eq!((m.video.pix_fmt.as_str(), m.video.color.space.as_deref(), file.extension().unwrap().to_str()), ("yuv422p10le", Some("bt709"), Some("mov")));
                assert!(m.audio.len() == 1 && m.audio[0].codec.starts_with("pcm_"), "{:?}", m.audio);
            }
            // Without a format it is as before.
            package(&tools, &media, None, &dir.join("packed.mp4")).unwrap();
            assert_eq!(Media::probe(&tools, &dir.join("packed.mp4")).unwrap().video.codec, "hevc");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
