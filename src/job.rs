//! Running a [`Plan`]: FFmpeg (and ONNX Runtime for the AI method), with progress reports and
//! cancellation, leaving either a finished output or nothing.
//!
//! Output is written to `<name>.partial.<ext>` and renamed when everything has succeeded, so
//! a crash, a cancel or a full disk never leaves a file that looks finished.
//!
//! No async runtime: each external program runs as a child process and this thread reads its
//! `-progress` lines. Cancelling kills the child and removes what it wrote.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
#[cfg(windows)]
use ort::ep;
use ort::session::Session;
use ort::value::TensorRef;
use sha2::{Digest, Sha256};

use crate::estimate;
use crate::hdr;
use crate::image;
use crate::onnx::{self, Upscaler};
use crate::options::{AiEngine, AiStyle, Codec, Engine, Method, Plan, Provider};
use crate::picture::{self, AiPicture};
use crate::repair;
use crate::smooth;
use crate::sound;
use crate::tools::Tools;
use crate::units;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    /// What is happening, e.g. "Upscaling" or "AI upscaling (step 2 of 3)".
    pub stage: String,
    /// 0.0 to 1.0 when known.
    pub fraction: Option<f32>,
    pub frames_done: u64,
    pub fps: Option<f32>,
    /// Encoding speed relative to real time, e.g. 4.2 for "4.2x".
    pub speed: Option<f32>,
    pub eta: Option<Duration>,
}

#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Cancelled.into()) } else { Ok(()) }
    }
}

#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// `out.mkv` → `out.partial.mkv`, `out` → `out.partial`.
pub fn partial_path(output: &Path) -> PathBuf {
    let mut name = match output.file_stem() {
        Some(stem) => stem.to_os_string(),
        None => return output.with_extension("partial"),
    };
    name.push(".partial");
    if let Some(ext) = output.extension() {
        name.push(".");
        name.push(ext);
    }
    output.with_file_name(name)
}

pub struct Settings<'a> {
    pub tools: &'a Tools,
    /// Where the AI method keeps its work. Empty: beside the output.
    pub work_dir: &'a Path,
}

pub fn run(settings: &Settings, plan: &Plan, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    let _turn = crate::vram::turn(cancel, report)?;
    // Free cached picture/preview models and ask ComfyUI to unload VRAM so the video job gets
    // the full card.
    let _gpu = crate::vram::claim_video_upscale();
    // Windows would otherwise sleep after its idle timeout and kill a long job. The request
    // belongs to this thread and ends when `_awake` is dropped, i.e. when the job does.
    let _awake = keepawake::Builder::default().idle(true).reason("Upscaling").app_name(crate::APP_NAME).create();
    if let Err(e) = &_awake {
        tracing::warn!("could not keep the PC awake during the job: {e}");
    }
    if let Some(dir) = plan.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut plan = plan.with_table()?;
    if !plan.choices.sound.is_none() {
        // The settings of the filters come from the source, before anything else is made of it.
        plan.sounds = sound::measure(settings.tools, &plan, cancel, &mut |p| report(Progress { fraction: None, ..p }))?;
    }
    let plan = &plan;
    let partial = partial_path(&plan.output);
    let started = Instant::now();
    tracing::info!(input = %plan.input.display(), output = %plan.output.display(), encoder = plan.encoder_name(), "starting");
    // Steadying and undoing the conversion for TV take the whole video first (see `repair`).
    let repaired = match plan.repairs_first() {
        true => {
            let upscale = plan.repaired(plan.repaired_media());
            let (first, then) = (repair::time(plan), estimate::estimate(&upscale).map_or(Duration::ZERO, |e| e.time));
            let share = first.as_secs_f32() / (first + then).as_secs_f32();
            let made = repair::run(settings, plan, cancel, &mut |p| {
                report(Progress { fraction: p.fraction.map(|f| f * share), eta: p.eta.map(|e| e + then), ..p });
            });
            Some((made?, share))
        }
        false => None,
    };
    let upscale = repaired.as_ref().map(|(made, _)| plan.repaired(made.media.clone()));
    let done = repaired.as_ref().map_or(0.0, |(_, share)| *share);
    let plan = upscale.as_ref().unwrap_or(plan);
    let report: &mut dyn FnMut(Progress) = &mut |p: Progress| report(Progress { fraction: p.fraction.map(|f| done + f * (1.0 - done)), ..p });
    // Legacy ComfyUI RIFE writes an intermediate `smoothed.mkv` first; native ONNX RIFE runs
    // in-memory in a single fused pass (`0 GB` of `smoothed.mkv` on disk).
    let smoothed = match &plan.smoother {
        Some(smoother @ smooth::Smoother::Comfy { .. }) => {
            let upscale = plan.smoothed(plan.smoothed_media());
            let (first, then) = (smooth::time(plan), estimate::estimate(&upscale).map_or(Duration::ZERO, |e| e.time));
            let share = first.as_secs_f32() / (first + then).as_secs_f32();
            let made = smooth::run(settings, plan, smoother, cancel, &mut |p| {
                report(Progress { fraction: p.fraction.map(|f| f * share), eta: p.eta.map(|e| e + then), ..p });
            });
            Some((made?, share))
        }
        Some(smooth::Smoother::Native { .. }) | None => None,
    };
    let orig_plan = plan;
    let upscale = smoothed.as_ref().map(|(made, _)| plan.smoothed(made.media.clone()));
    let done = smoothed.as_ref().map_or(0.0, |(_, share)| *share);
    let plan = upscale.as_ref().unwrap_or(plan);
    let report: &mut dyn FnMut(Progress) = &mut |p: Progress| report(Progress { fraction: p.fraction.map(|f| done + f * (1.0 - done)), ..p });
    let result = match plan.choices.method {
        Method::Fast => match &plan.smoother {
            Some(smooth::Smoother::Native { model, provider, tensorrt_rtx }) => {
                fast_native_smooth(settings.tools, plan, model, *provider, tensorrt_rtx.as_deref(), &partial, cancel, report)
            }
            _ => {
                let total = plan.out_frames();
                ffmpeg(settings.tools.ffmpeg().args(plan.fast_args(&partial)), "Upscaling", total, cancel, report)
            }
        },
        Method::Ai => match plan.ai_engine {
            Some(AiEngine::Span(provider)) => ai_span(settings, plan, provider, &partial, cancel, report),
            None => Err(anyhow::anyhow!("no AI runtime was found on this PC")),
        },
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    if should_multiplex_dynamic_hdr(orig_plan)
        && let Err(e) = multiplex_dynamic_hdr(settings, orig_plan, &partial, cancel, report)
    {
        if e.is::<Cancelled>() {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        tracing::warn!(error = %e, "dynamic HDR bitstream multiplexing skipped; keeping HDR10 output");
    }
    std::fs::rename(&partial, &plan.output).with_context(|| format!("renaming {} into place", partial.display()))?;
    if let Some((made, _)) = smoothed {
        made.finish();
    }
    if let Some((made, _)) = repaired {
        made.finish();
    }
    tracing::info!(output = %plan.output.display(), seconds = started.elapsed().as_secs(), "done");
    Ok(plan.output.clone())
}

static DYNAMIC_HDR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether post-encode dynamic HDR bitstream multiplexing (Dolby Vision / HDR10+) applies to `plan`.
pub(crate) fn should_multiplex_dynamic_hdr(plan: &Plan) -> bool {
    plan.media.has_dynamic_hdr() && matches!(plan.choices.codec, Codec::Hevc | Codec::Av1)
}

/// Copies the source's dynamic HDR metadata (Dolby Vision as Profile 8.1, HDR10+) into `partial`,
/// each frame's to the frame shown at the same time. Streams go through FFmpeg and this program a
/// few seconds at a time, however long the video is.
fn multiplex_dynamic_hdr(
    settings: &Settings,
    plan: &Plan,
    partial: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let start = plan.choices.trim_start.unwrap_or(0.0).max(0.0);
    let mut stage = |s: &str| report(Progress { stage: s.into(), fraction: Some(0.98), ..Progress::default() });
    stage("Reading the dynamic HDR metadata");
    let mut source = Piped::start(settings.tools.ffmpeg().args(hdr::read_video_args(&plan.input, (start, plan.choices.trim_end))))?;
    let track = hdr::DynamicHdrTrack::read(source.output()?, plan.media.video.codec.as_str(), || cancel.check());
    let track = source.finish("read the dynamic HDR metadata", track)?;
    if track.is_empty() {
        tracing::warn!(input = %plan.input.display(), "the video has no dynamic HDR metadata; keeping HDR10 output");
        return Ok(());
    }

    let seq = DYNAMIC_HDR_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = partial.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let hdr_work = base.join(format!("upscaler-part-hdr-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&hdr_work).with_context(|| format!("creating {}", hdr_work.display()))?;
    let _cleanup = RemoveOnDrop::temp(hdr_work.clone());

    stage("Adding the dynamic HDR metadata");
    let (codec, container) = (plan.choices.codec, plan.choices.container());
    let (start, out_rate, ai) = (plan.media.start_time + start, plan.ai_rate(), plan.choices.method == Method::Ai);
    let to = hdr::Timeline {
        codec,
        // See `Plan::pipe_read_args`: the AI's pictures sit at whole numbers of the frame rate, and
        // the frames before the trim are read too.
        start: if ai { (start * out_rate).round() / out_rate } else { start },
        cut: !ai,
        rate: out_rate,
        repeats: if plan.choices.smooth { 2 } else { 1 },
    };
    let rate = if plan.choices.smooth { smooth::doubled_rate(&plan.out_frame_rate()) } else { plan.out_frame_rate() };
    let remuxed_path = hdr_work.join(format!("remuxed.{}", container.ext()));
    let mut encoded = Piped::start(settings.tools.ffmpeg().args(hdr::read_video_args(partial, (0.0, None))))?;
    let mut join = Piped::start(settings.tools.ffmpeg().args(hdr::join_args(partial, codec, container, track.has_dovi(), &rate, &remuxed_path)))?;
    let written = track.write(encoded.output()?, std::io::BufWriter::new(join.input()?), &to, || cancel.check());
    // When joining fails, writing to it does too, and it is the one that knows why.
    join.finish("add the dynamic HDR metadata", written)?;
    encoded.finish("read the encoded video", Ok(()))?;

    // Atomically swap remuxed dynamic-HDR file into `partial` on the same drive.
    let backup_path = hdr_work.join(format!("backup.{}", plan.choices.container().ext()));
    std::fs::rename(partial, &backup_path).with_context(|| format!("backing up {}", partial.display()))?;
    if let Err(e) = std::fs::rename(&remuxed_path, partial) {
        let _ = std::fs::rename(&backup_path, partial);
        return Err(e).with_context(|| format!("moving remuxed dynamic HDR file to {}", partial.display()));
    }
    tracing::info!(
        dolby_vision = track.has_dovi(),
        hdr10plus = track.has_hdr10plus(),
        codec = ?plan.choices.codec,
        "multiplexed dynamic HDR metadata"
    );
    Ok(())
}

/// The models' results for the last preview, Natural and Sharp, and a hash of what they were
/// made from. Moving the strength then only mixes them again.
type Seen = ([u8; 32], [Option<Arc<image::Rgb>>; 2]);
static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
/// The largest picture whose results are kept, in source pixels: 16 times as many come out.
const SEEN_MAX: usize = 4_200_000;

/// Forgets the results kept for the preview.
pub fn forget_seen() {
    *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// `rgb` through the AI, four times as big, in the plan's style and strength. A preview keeps
/// the results for the next one.
pub fn picture_ai(provider: Provider, plan: &picture::Plan, files: onnx::Files, rgb: &image::Rgb, preview: bool, cancel: &Cancel, report: &mut dyn FnMut(f32)) -> Result<image::Rgb> {
    let keep = preview && rgb.width as usize * rgb.height as usize <= SEEN_MAX;
    let key: Option<[u8; 32]> = keep.then(|| {
        Sha256::new()
            .chain_update(format!("{provider:?} {}x{} ", rgb.width, rgb.height))
            .chain_update(&rgb.data)
            .finalize()
            .into()
    });
    let mixed = plan.mixed();
    let run = |sharp: bool, report: &mut dyn FnMut(f32)| -> Result<Arc<image::Rgb>> {
        if let Some(key) = key {
            let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(k, _)| *k == key).and_then(|(_, r)| r[usize::from(sharp)].clone());
            if let Some(r) = seen {
                return Ok(r);
            }
        }
        let made = Arc::new(onnx::with_tiles(provider, sharp, mixed.is_some(), files, |model| image::upscale(model, rgb, cancel, &mut |f| report(f as f32)))?);
        if let Some(key) = key {
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            if seen.as_ref().is_none_or(|(k, _)| *k != key) {
                *seen = Some((key, [None, None]));
            }
            if let Some((_, results)) = &mut *seen {
                results[usize::from(sharp)] = Some(Arc::clone(&made));
            }
        }
        Ok(made)
    };
    let mut out = match mixed {
        None => Arc::unwrap_or_clone(run(plan.sharp(), report)?),
        Some(strength) => {
            // Natural is about a tenth of the work.
            let natural = run(false, &mut |f| report(f * 0.1))?;
            let sharp = run(true, &mut |f| report(0.1 + f * 0.9))?;
            if cancel.is_cancelled() {
                bail!(Cancelled);
            }
            image::mix(&natural, Arc::unwrap_or_clone(sharp), strength)
        }
    };
    if let (Some(face_strength), Some(fm)) = (plan.choices.faces, files.face) {
        if cancel.is_cancelled() {
            bail!(Cancelled);
        }
        if preview {
            crate::face::with_preview_restorer(fm, Some(provider), files.tensorrt_rtx, |r| {
                r.restore_rgb_cancellable(&mut out.data, out.width, out.height, face_strength, cancel)
            })?;
        } else {
            let mut restorer = crate::face::Restorer::open(fm, Some(provider), files.tensorrt_rtx)?;
            restorer.restore_rgb_cancellable(&mut out.data, out.width, out.height, face_strength, cancel)?;
        }
    }
    Ok(out)
}

/// Upscales one picture: FFmpeg alone for Fast; for AI, FFmpeg decodes it, the model upscales
/// it in tiles, and FFmpeg writes the result. Written to `<name>.partial.<ext>` and renamed,
/// like videos.
pub fn run_picture(settings: &Settings, plan: &picture::Plan, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    make_picture(settings, plan, false, cancel, report)
}

/// [`run_picture`], for the preview: what the AI made is kept, as the strength may be changed.
pub fn preview_picture(settings: &Settings, plan: &picture::Plan, cancel: &Cancel) -> Result<PathBuf> {
    make_picture(settings, plan, true, cancel, &mut |_| {})
}

/// Whether a finished JPEG picture output should check for and reassemble a dual-plane UltraHDR
/// gain map from the source picture.
pub(crate) fn should_reassemble_ultrahdr(plan: &picture::Plan, preview: bool) -> bool {
    !preview && plan.choices.format == picture::Format::Jpeg
}

/// Checks `plan.input` for an ISO 21496-1 / MPF / `hdrgm:` UltraHDR gain map and, if present,
/// upsamples it using the zero-halo monotone clamped guided upsampler and rewrites `partial` as
/// a dual-plane UltraHDR JPEG.
fn maybe_reassemble_ultrahdr(
    tools: &Tools,
    plan: &picture::Plan,
    partial: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let Some(uhdr) = picture::detect_ultrahdr(&plan.input)? else {
        return Ok(());
    };
    cancel.check()?;
    report(Progress { stage: "Preserving UltraHDR gain map".into(), fraction: Some(0.95), ..Progress::default() });
    let sdr_jpeg = std::fs::read(partial).with_context(|| format!("reading upscaled SDR JPEG {}", partial.display()))?;
    let mut dec_cmd = tools.ffmpeg();
    dec_cmd
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(partial)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]);
    let mut sdr_rgb = run_capture(&mut dec_cmd, None, cancel, "read upscaled SDR JPEG for UltraHDR guide")?;
    let need = plan.width as usize * plan.height as usize * 3;
    if sdr_rgb.len() < need {
        bail!("upscaled SDR JPEG decoded to {} bytes, expected {need}", sdr_rgb.len());
    }
    sdr_rgb.truncate(need);
    cancel.check()?;
    let gamut = picture::ultrahdr_gamut(&plan.media);
    let reassembled = picture::reassemble_ultrahdr_jpeg(tools, &uhdr, &sdr_jpeg, &sdr_rgb, plan.width as usize, plan.height as usize, gamut)?;
    std::fs::write(partial, &reassembled).with_context(|| format!("writing UltraHDR JPEG {}", partial.display()))?;
    tracing::info!(output = %plan.output.display(), bytes = reassembled.len(), "preserved dual-plane UltraHDR gain map");
    Ok(())
}

fn make_picture(settings: &Settings, plan: &picture::Plan, preview: bool, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    if let Some(dir) = plan.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut plan = plan.with_table()?;
    let repaired = if plan.choices.old_photo {
        report(Progress { stage: "Repairing the photo".into(), ..Progress::default() });
        let size = (plan.media.video.width, plan.media.video.height);
        Some(crate::old_photo::Copy::make(settings.tools, &plan.input, size, &plan.output, cancel)?)
    } else {
        None
    };
    if let Some(copy) = &repaired {
        plan.input = copy.path().to_path_buf();
    }
    let plan = &plan;
    let partial = partial_path(&plan.output);
    let started = Instant::now();
    let is_heic = picture::is_heic_path(&plan.input);
    tracing::info!(input = %plan.input.display(), output = %plan.output.display(), ai = plan.ai(), sharp = plan.sharp(), is_heic, "starting a picture");
    let stage = |s: &str, fraction: Option<f32>| Progress { stage: s.into(), fraction, ..Progress::default() };
    let result = (|| -> Result<()> {
        if cancel.is_cancelled() {
            bail!(Cancelled);
        }
        match (plan.ai(), plan.ai_engine) {
            (false, _) => {
                if let (Some(face_strength), Some(fm)) = (plan.choices.faces, settings.tools.face.as_ref()) {
                    let _turn = crate::vram::turn(cancel, report)?;
                    report(stage("Upscaling", None));
                    let mut rgb = if is_heic {
                        let (sw, sh, src_rgb, _) = picture::decode_heic_rgb24(&plan.input)?;
                        let mut cmd = settings.tools.ffmpeg();
                        cmd.args([
                            "-hide_banner",
                            "-v",
                            "error",
                            "-f",
                            "rawvideo",
                            "-pix_fmt",
                            "rgb24",
                            "-s",
                            &format!("{sw}x{sh}"),
                            "-i",
                            "-",
                            "-frames:v",
                            "1",
                            "-vf",
                            &format!("scale={}:{}:flags=lanczos+accurate_rnd+full_chroma_int", plan.width, plan.height),
                            "-f",
                            "rawvideo",
                            "-pix_fmt",
                            "rgb24",
                            "-",
                        ]);
                        run_capture(&mut cmd, Some(src_rgb), cancel, "scale the HEIC picture")?
                    } else {
                        let mut cmd = settings.tools.ffmpeg();
                        cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
                            .arg(&plan.input)
                            .args([
                                "-frames:v",
                                "1",
                                "-vf",
                                &format!("scale={}:{}:flags=lanczos+accurate_rnd+full_chroma_int", plan.width, plan.height),
                                "-f",
                                "rawvideo",
                                "-pix_fmt",
                                "rgb24",
                                "-",
                            ]);
                        run_capture(&mut cmd, None, cancel, "read the picture")?
                    };
                    let need = plan.width as usize * plan.height as usize * 3;
                    if rgb.len() < need {
                        bail!("FFmpeg read the picture at an unexpected size");
                    }
                    rgb.truncate(need);
                    if cancel.is_cancelled() {
                        bail!(Cancelled);
                    }
                    report(stage("Restoring faces", Some(0.5)));
                    let provider = settings.tools.ai.map(|AiEngine::Span(p)| p);
                    if preview {
                        crate::face::with_preview_restorer(fm, provider, settings.tools.tensorrt_rtx.as_deref(), |r| {
                            r.restore_rgb_cancellable(&mut rgb, plan.width, plan.height, face_strength, cancel)
                        })?;
                    } else {
                        let mut restorer = crate::face::Restorer::open(fm, provider, settings.tools.tensorrt_rtx.as_deref())?;
                        restorer.restore_rgb_cancellable(&mut rgb, plan.width, plan.height, face_strength, cancel)?;
                    }
                    if cancel.is_cancelled() {
                        bail!(Cancelled);
                    }
                    report(stage("Saving", Some(1.0)));
                    if is_heic {
                        run_capture(
                            settings.tools.ffmpeg().args(plan.encode_raw_pipe_args(plan.width, plan.height, &partial)),
                            Some(rgb),
                            cancel,
                            "write the picture",
                        )?;
                    } else {
                        let ai = AiPicture::Pipe(plan.width, plan.height);
                        run_capture(settings.tools.ffmpeg().args(plan.encode_args(Some(&ai), &partial)), Some(rgb), cancel, "write the picture")?;
                    }
                } else if is_heic {
                    report(stage("Upscaling", None));
                    let (sw, sh, src_rgb, _) = picture::decode_heic_rgb24(&plan.input)?;
                    if cancel.is_cancelled() {
                        bail!(Cancelled);
                    }
                    run_capture(
                        settings.tools.ffmpeg().args(plan.encode_raw_pipe_args(sw, sh, &partial)),
                        Some(src_rgb),
                        cancel,
                        "write the picture",
                    )?;
                } else {
                    report(stage("Upscaling", None));
                    run_capture(settings.tools.ffmpeg().args(plan.encode_args(None, &partial)), None, cancel, "write the picture")?;
                }
            }
            (true, Some(AiEngine::Span(provider))) => {
                let _turn = crate::vram::turn(cancel, report)?;
                crate::vram::claim_picture_ai();
                report(stage("Reading the picture", None));
                let rgb = if is_heic {
                    let (w, h, data, _) = picture::decode_heic_rgb24(&plan.input)?;
                    image::Rgb::new(w, h, data).context("HEIC decoder returned an unexpected size")?
                } else {
                    let (w, h) = (plan.media.video.width, plan.media.video.height);
                    let rgb = run_capture(settings.tools.ffmpeg().args(plan.decode_args()), None, cancel, "read the picture")?;
                    image::Rgb::new(w, h, rgb).context("FFmpeg read the picture at an unexpected size")?
                };
                report(stage("Loading the AI model", None));
                let up = picture_ai(provider, plan, onnx::Files::of(settings.tools), &rgb, preview, cancel, &mut |f| report(stage("AI upscaling", Some(f))))?;
                drop(rgb);
                if cancel.is_cancelled() {
                    bail!(Cancelled);
                }
                report(stage("Saving", Some(1.0)));
                if is_heic {
                    run_capture(
                        settings.tools.ffmpeg().args(plan.encode_raw_pipe_args(up.width, up.height, &partial)),
                        Some(up.data),
                        cancel,
                        "write the picture",
                    )?;
                } else {
                    let ai = AiPicture::Pipe(up.width, up.height);
                    run_capture(settings.tools.ffmpeg().args(plan.encode_args(Some(&ai), &partial)), Some(up.data), cancel, "write the picture")?;
                }
            }
            (true, None) => bail!("no AI runtime was found on this PC"),
        }
        if should_reassemble_ultrahdr(plan, preview)
            && let Err(e) = maybe_reassemble_ultrahdr(settings.tools, plan, &partial, cancel, report)
        {
            if e.is::<Cancelled>() {
                return Err(e);
            }
            tracing::warn!(error = %e, "UltraHDR gain-map reassembly skipped; keeping SDR JPEG output");
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, &plan.output).with_context(|| format!("renaming {} into place", partial.display()))?;
    tracing::info!(output = %plan.output.display(), seconds = started.elapsed().as_secs_f32(), "picture done");
    Ok(plan.output.clone())
}

/// Runs a program to the end, feeding it `stdin` if given, stopping promptly on `cancel`,
/// and returns what it wrote to stdout. `what` finishes "could not …" in the error.
pub(crate) fn run_capture(cmd: &mut Command, stdin: Option<Vec<u8>>, cancel: &Cancel, what: &str) -> Result<Vec<u8>> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let mut child = cmd
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not start the program to {what}"))?;
    let writer = child.stdin.take().zip(stdin).map(|(mut w, data)| std::thread::spawn(move || w.write_all(&data)));
    let stdout = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    let status = loop {
        if cancel.is_cancelled() {
            kill(&mut child);
            let _ = writer.map(|t| t.join());
            let _ = stdout.map(|t| t.join());
            let _ = stderr.map(|t| t.join());
            return Err(Cancelled.into());
        }
        match child.try_wait().with_context(|| format!("could not {what}"))? {
            Some(s) => break s,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let wrote = writer.map(|t| t.join().unwrap_or(Ok(()))).unwrap_or(Ok(()));
    let out = stdout.and_then(|t| t.join().ok()).unwrap_or_default();
    let err = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if !status.success() || wrote.is_err() {
        bail!("could not {what}: {}", err.trim());
    }
    Ok(out)
}

/// One `-progress` block's worth of state.
#[derive(Default)]
struct Block {
    frame: Option<u64>,
    fps: Option<f32>,
    speed: Option<f32>,
}

impl Block {
    fn take(&mut self, line: &str) -> bool {
        let Some((k, v)) = line.split_once('=') else { return false };
        match k {
            "frame" => self.frame = v.trim().parse().ok(),
            "fps" => self.fps = v.trim().parse().ok().filter(|f: &f32| *f > 0.0),
            "speed" => self.speed = v.trim().trim_end_matches('x').parse().ok(),
            "progress" => return true,
            _ => {}
        }
        false
    }
}

fn estimate(stage: &str, done: u64, total: Option<u64>, fps: Option<f32>, speed: Option<f32>) -> Progress {
    let fraction = total.filter(|&t| t > 0).map(|t| (done as f32 / t as f32).clamp(0.0, 1.0));
    let eta = match (total, fps) {
        (Some(t), Some(f)) if f > 0.0 && t > done => Some(Duration::from_secs_f32((t - done) as f32 / f)),
        _ => None,
    };
    Progress { stage: stage.into(), fraction, frames_done: done, fps, speed, eta }
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// A program at work on a stream that this one reads or writes; stopped when dropped.
struct Piped {
    child: Child,
    said: Option<std::thread::JoinHandle<String>>,
}

impl Piped {
    fn start(cmd: &mut Command) -> Result<Self> {
        tracing::debug!("ffmpeg {}", cmd.get_args().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" "));
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("could not start FFmpeg")?;
        let said = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
        Ok(Self { child, said })
    }

    fn output(&mut self) -> Result<std::process::ChildStdout> {
        self.child.stdout.take().context("FFmpeg has no output")
    }

    fn input(&mut self) -> Result<std::process::ChildStdin> {
        self.child.stdin.take().context("FFmpeg has no input")
    }

    /// What came of the work with its stream. If that failed, or FFmpeg did, it says what both know.
    fn finish<T>(mut self, what: &str, done: Result<T>) -> Result<T> {
        if done.as_ref().is_err_and(|e| e.is::<Cancelled>()) {
            return done;
        }
        // Closed by now, or nothing it needs.
        drop((self.child.stdin.take(), self.child.stdout.take()));
        let status = self.child.wait().with_context(|| format!("could not {what}"))?;
        let said = self.said.take().and_then(|t| t.join().ok()).unwrap_or_default();
        match done {
            Ok(done) if status.success() => Ok(done),
            Ok(_) => bail!("could not {what}: {}", said.trim()),
            Err(e) => bail!("could not {what}: {e:#}. {}", said.trim()),
        }
    }
}

impl Drop for Piped {
    fn drop(&mut self) {
        kill(&mut self.child);
    }
}

/// Runs FFmpeg started with `-progress pipe:1`, reporting after each progress block
/// (FFmpeg writes one every half second).
pub(crate) fn ffmpeg(cmd: &mut Command, stage: &str, total: Option<u64>, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    tracing::debug!("ffmpeg {}", cmd.get_args().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" "));
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    // stderr on its own thread so a chatty FFmpeg cannot fill the pipe and stall.
    let stderr = child.stderr.take().and_then(|e| {
        std::thread::Builder::new().name("upscaler-ffmpeg-stderr".into()).spawn(move || std::io::read_to_string(e).unwrap_or_default()).ok()
    });
    report(estimate(stage, 0, total, None, None));
    let mut block = Block::default();
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if cancel.is_cancelled() {
                kill(&mut child);
                return Err(Cancelled.into());
            }
            if block.take(&line) {
                report(estimate(stage, block.frame.unwrap_or(0), total, block.fps, block.speed));
            }
        }
    }
    let status = child.wait()?;
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let errors = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if !status.success() {
        bail!("FFmpeg stopped with an error: {}", errors.trim());
    }
    Ok(())
}

/// The last AI step: the finished segments joined, with the source's audio and subtitles.
pub(crate) fn join_segments(settings: &Settings, plan: &Plan, work: &Path, chunks: u64, output: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let segment = |k: u64| format!("seg-{k:05}.{}", plan.segment_ext());
    let list = work.join("segments.txt");
    let names: String = (0..chunks).map(segment).filter(|s| work.join(s).exists()).map(|s| format!("file '{s}'\n")).collect();
    if names.is_empty() {
        bail!("no frames came out of the video");
    }
    std::fs::write(&list, names).with_context(|| format!("writing {}", list.display()))?;
    ffmpeg(settings.tools.ffmpeg().args(plan.mux_args(&list, output)), "Finishing", None, cancel, report)
}

/// Frame message handed to the encoder pipe thread: `Duplicate` writes the exact same buffer
/// twice without cloning or re-allocating multi-megabyte 4K frames on scene cuts / static frames.
enum OutMsg {
    Single(Vec<u8>),
    Duplicate(Vec<u8>),
}

/// Optional 1× SD pre-cleaner (`preclean-sd-1x.onnx`: `rgb24` -> `rgb24` at source size).
struct Precleaner {
    session: Session,
    in_len: usize,
    in_shape: [usize; 3],
    out_name: String,
    scratch: Vec<u8>,
}

impl Precleaner {
    fn open(path: &Path, provider: Provider, tensorrt_rtx: Option<&Path>, (w, h): (u32, u32)) -> Result<Self> {
        let env = onnx::environment()?;
        let err = |e: ort::Error<_>| anyhow::anyhow!("{e}");
        let mut builder = Session::builder(&env).map_err(|e| anyhow::anyhow!("{e}"))?;
        builder = match provider {
            Provider::TensorRtRtx => {
                let dir = tensorrt_rtx.context("TensorRT-RTX's files were not found")?;
                onnx::register_tensorrt(&env, dir)?;
                let devices: Vec<_> = env.devices().filter(|d| d.ep().is_ok_and(|e| e == "NvTensorRtRtx")).collect();
                if devices.is_empty() {
                    bail!("TensorRT-RTX found no usable graphics card");
                }
                let cache = onnx::cache_dir();
                let _ = std::fs::create_dir_all(&cache);
                let opts = onnx::nvrtx_options(&cache, "rgb", (w, h), false);
                builder.with_devices(devices, Some(&opts)).map_err(err)?
            }
            #[cfg(windows)]
            Provider::DirectMl => builder.with_execution_providers([ep::DirectML::default().build().error_on_failure()]).map_err(err)?,
            #[cfg(not(windows))]
            Provider::DirectMl => bail!("DirectML is only on Windows"),
        };
        let session = builder
            .commit_from_file(path)
            .map_err(|e| anyhow::anyhow!("loading 1× SD pre-cleaner {} on {}: {e}", path.display(), provider.label()))?;
        let out_name = session
            .outputs()
            .iter()
            .find(|o| o.name() == onnx::Output::Rgb.name())
            .or_else(|| session.outputs().first())
            .map(|o| o.name().to_string())
            .context("1× SD pre-cleaner model has no outputs")?;
        let (wu, hu) = (w as usize, h as usize);
        let in_len = wu * hu * 3;
        Ok(Self { session, in_len, in_shape: [hu, wu, 3], out_name, scratch: Vec::with_capacity(in_len) })
    }

    fn clean_in_place(&mut self, rgb: &mut Vec<u8>) -> Result<()> {
        if rgb.len() != self.in_len {
            bail!("pre-cleaner frame length mismatch: got {}, expected {}", rgb.len(), self.in_len);
        }
        let input = TensorRef::from_array_view((self.in_shape, rgb.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
        let outputs = self.session.run(ort::inputs![input]).map_err(|e| anyhow::anyhow!("running 1× SD pre-cleaner: {e}"))?;
        let val = outputs.get(self.out_name.as_str()).with_context(|| format!("pre-cleaner output `{}` missing", self.out_name))?;
        let (_, data) = val.try_extract_tensor::<u8>().map_err(|e| anyhow::anyhow!("extracting pre-cleaner output: {e}"))?;
        if data.len() != self.in_len {
            bail!("1× SD pre-cleaner gave {} bytes, expected {}", data.len(), self.in_len);
        }
        self.scratch.clear();
        self.scratch.extend_from_slice(data);
        std::mem::swap(rgb, &mut self.scratch);
        Ok(())
    }
}

fn preclean_enabled(plan: &Plan, tools: &Tools) -> bool {
    plan.preclean && plan.media.short_side() <= 576 && tools.preclean_sd.is_some()
}

fn model_has_sentinel(path: &Path) -> bool {
    let Ok(raw) = std::fs::read(path) else { return false };
    let find: Vec<u8> = onnx::OUT_SIZE_SENTINEL.iter().flat_map(|v| v.to_le_bytes()).collect();
    raw.windows(find.len()).any(|w| w == find.as_slice())
}

/// Resolves the output dimensions produced directly by the ONNX super-resolution model
/// (accounting for fixed-4× models without an internal resize node).
fn resolve_model_out_size(plan: &Plan, files: onnx::Files) -> (u32, u32) {
    let (in_w, in_h) = (plan.media.video.width, plan.media.video.height);
    match plan.ai_style {
        AiStyle::Natural => (plan.width, plan.height),
        AiStyle::Sharp | AiStyle::LegacyX4 => (in_w * 4, in_h * 4),
        AiStyle::Balanced => {
            if files.srvgg_balanced.is_some_and(model_has_sentinel) {
                (plan.width, plan.height)
            } else {
                (in_w * 4, in_h * 4)
            }
        }
        AiStyle::Temporal => {
            if files.temporal_span.is_some_and(model_has_sentinel) {
                (plan.width, plan.height)
            } else {
                (in_w * 4, in_h * 4)
            }
        }
    }
}

fn model_style_tag(plan: &Plan, files: onnx::Files) -> &'static str {
    match plan.ai_style {
        AiStyle::Natural if plan.use_span2x() => "span2x-nomos",
        AiStyle::Natural => "span4x-nomos",
        AiStyle::Balanced => "srvgg-balanced",
        AiStyle::Sharp if files.plksr_tiny.is_some() => "plksr-tiny",
        AiStyle::Sharp | AiStyle::LegacyX4 => "realesrgan-x4plus",
        AiStyle::Temporal => "temporal-span",
    }
}

/// Adjusts [`Plan::pipe_segment_args`] for the resolved ONNX output pixel format (`nv12` / `p010le`
/// / `yuv444p`), actual model output dimensions, HDR `ICtCp` `p010le` mode (with BT.2020 PQ/HLG
/// color tags via `plan.color_args(false)`), and doubled framerate when native RIFE is fused.
fn segment_encode_args(plan: &Plan, segment: &Path, active_output: onnx::Output, model_out: (u32, u32), doubled_fps: bool) -> Vec<String> {
    let mut args = plan.pipe_segment_args(segment);
    let input_end = args.iter().position(|a| a == "-i").unwrap_or(args.len());
    let pix_fmt = if plan.uses_hdr_ictcp_ai() { "p010le" } else { active_output.pix_fmt() };
    if let Some(pos) = args[..input_end].windows(2).position(|w| w[0] == "-pix_fmt") {
        args[pos + 1] = pix_fmt.to_string();
    }
    if doubled_fps
        && let Some(pos) = args[..input_end].windows(2).position(|w| w[0] == "-framerate")
    {
        args[pos + 1] = smooth::doubled_rate(&args[pos + 1]);
    }
    if model_out != plan.ai_out_size() {
        let size = format!("{}x{}", model_out.0, model_out.1);
        if let Some(pos) = args[..input_end].windows(2).position(|w| w[0] == "-s") {
            args[pos + 1] = size;
        }
        let resize = model_out != (plan.width, plan.height);
        if resize && let Some(vf_pos) = args.windows(2).position(|w| w[0] == "-vf") {
            let vf = &args[vf_pos + 1];
            if vf.contains("scale_cuda=format=") {
                args[vf_pos + 1] = vf.replace(
                    "scale_cuda=format=",
                    &format!("scale_cuda=w={}:h={}:interp_algo=lanczos:format=", plan.width, plan.height),
                );
            } else if !vf.contains("scale=") {
                args[vf_pos + 1] = vf.replace("format=", &format!("scale={}:{}:flags=lanczos,format=", plan.width, plan.height));
            }
        }
    }
    args
}

fn fast_native_smooth_decode_args(plan: &Plan) -> Vec<String> {
    if plan.trimmed_duration().is_some() || plan.out_frames().is_some() {
        return plan.pipe_read_args(0, plan.ai_frame_slots());
    }
    let mut args = plan.pipe_read_args(0, 1);
    if let Some(vf_pos) = args.windows(2).position(|w| w[0] == "-vf") {
        let vf = args[vf_pos + 1].clone();
        if let Some(sel) = vf.find("select='")
            && let Some(end) = vf[sel..].find("',")
        {
            args[vf_pos + 1] = format!("{}{}", &vf[..sel], &vf[sel + end + 2..]);
        }
    }
    if let Some(pos) = args.windows(2).position(|w| w[0] == "-frames:v") {
        args.drain(pos..=pos + 1);
    }
    args
}

/// Encoder arguments for standalone native ONNX RIFE + `Method::Fast`: streams doubled RGB24
/// frames directly into GPU `scale_cuda` + Dual NVENC (or CPU Lanczos) with zero `smoothed.mkv`.
fn fast_native_smooth_encode_args(plan: &Plan, output: &Path) -> Vec<String> {
    let (src_w, src_h) = (plan.media.video.width, plan.media.video.height);
    let out_fmt = if plan.choices.codec.for_editing() {
        "yuv422p10le"
    } else {
        match (plan.engine, plan.choices.codec.ten_bit()) {
            (Engine::Nvidia, true) => "p010le",
            (Engine::Nvidia, false) => "nv12",
            (Engine::Cpu, true) => "yuv420p10le",
            (Engine::Cpu, false) => "yuv420p",
        }
    };
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats"].iter().map(|s| (*s).into()).collect();
    if plan.engine == Engine::Nvidia {
        a.extend(["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"].iter().map(|s| (*s).into()));
    }
    let size = format!("{src_w}x{src_h}");
    let rate = smooth::doubled_rate(&plan.out_frame_rate());
    a.extend(["-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &size, "-framerate", &rate, "-i", "pipe:0"].iter().map(|s| (*s).into()));
    if let Some(start) = plan.choices.trim_start.filter(|&s| s > 0.0) {
        a.push("-ss".into());
        a.push(format!("{start:.3}"));
    }
    if let Some(end) = plan.choices.trim_end {
        a.push("-to".into());
        a.push(format!("{end:.3}"));
    }
    a.push("-i".into());
    a.push(plan.input.display().to_string());
    a.extend(plan.stream_args_with(0, 1));
    let vf = match plan.engine {
        Engine::Nvidia => format!(
            "scale=out_color_matrix=bt709:out_range=limited,format=nv12,hwupload,scale_cuda=w={}:h={}:interp_algo=lanczos:format={out_fmt}",
            plan.width, plan.height
        ),
        Engine::Cpu if plan.choices.codec.for_editing() => format!(
            "scale={}:{}:flags=lanczos:out_color_matrix=bt709:out_range=limited,{},format={out_fmt}",
            plan.width,
            plan.height,
            crate::options::BT709_TAGS
        ),
        Engine::Cpu => format!("scale={}:{}:flags=lanczos:out_color_matrix=bt709:out_range=limited,format={out_fmt}", plan.width, plan.height),
    };
    a.extend(["-vf".into(), vf]);
    a.extend(plan.encoder_args());
    a.extend(["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709", "-color_range", "tv"].iter().map(|s| (*s).into()));
    a.push("-shortest".into());
    a.push(output.display().to_string());
    a
}

/// Standalone native ONNX RIFE + `Method::Fast`: streams source `rgb24` frames through
/// `NativeRife` (with `is_cut` bypass) directly into GPU `scale_cuda` + Dual NVENC (`0 GB` of
/// `smoothed.mkv` on disk).
#[allow(clippy::too_many_arguments)]
fn fast_native_smooth(
    tools: &Tools,
    plan: &Plan,
    model_path: &Path,
    provider: Provider,
    tensorrt_rtx: Option<&Path>,
    output: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let (src_w, src_h) = (plan.media.video.width, plan.media.video.height);
    let total = plan.out_frames().or_else(|| plan.trimmed_duration().map(|_| plan.ai_frame_slots()));
    report(estimate("Loading RIFE model", 0, total, None, None));
    let mut rife = smooth::NativeRife::open(model_path, provider, tensorrt_rtx, (src_w, src_h))?;
    let mut dec = tools
        .ffmpeg()
        .args(fast_native_smooth_decode_args(plan))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg decoder for native RIFE")?;
    let mut enc = match tools
        .ffmpeg()
        .args(fast_native_smooth_encode_args(plan, output))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            kill(&mut dec);
            return Err(e).context("starting FFmpeg encoder for native RIFE");
        }
    };

    let frame_len = src_w as usize * src_h as usize * 3;
    let (dec_out, dec_err, enc_in, enc_err) = (dec.stdout.take(), dec.stderr.take(), enc.stdin.take(), enc.stderr.take());
    let started = Instant::now();
    std::thread::scope(|scope| -> Result<()> {
        let dec_err = scope.spawn(move || dec_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let enc_err = scope.spawn(move || enc_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        const FRAME_POOL: usize = 4;
        let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        for _ in 0..FRAME_POOL {
            let _ = free_tx.send(vec![0u8; frame_len]);
        }
        let (in_tx, in_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        let (out_free_tx, out_free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        for _ in 0..FRAME_POOL {
            let _ = out_free_tx.send(Vec::with_capacity(frame_len));
        }
        let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<OutMsg>(FRAME_POOL);
        scope.spawn(move || {
            let Some(mut r) = dec_out else { return };
            while let Ok(mut buf) = free_rx.recv() {
                if r.read_exact(&mut buf).is_err() || in_tx.send(buf).is_err() {
                    return;
                }
            }
        });
        let writer = scope.spawn(move || -> std::io::Result<()> {
            let Some(mut w) = enc_in else { return Ok(()) };
            for msg in out_rx {
                match msg {
                    OutMsg::Single(frame) => {
                        w.write_all(&frame)?;
                        let _ = out_free_tx.send(frame);
                    }
                    OutMsg::Duplicate(frame) => {
                        w.write_all(&frame)?;
                        w.write_all(&frame)?;
                        let _ = out_free_tx.send(frame);
                    }
                }
            }
            Ok(())
        });

        let mut failed: Option<anyhow::Error> = None;
        let mut n = 0u64;
        if let Ok(mut curr) = in_rx.recv() {
            let mut prev_moves = 0.0f32;
            loop {
                if cancel.is_cancelled() {
                    failed = Some(Cancelled.into());
                    break;
                }
                let next_opt = in_rx.recv().ok();
                match next_opt {
                    Some(next) => {
                        let cut = smooth::is_cut(&curr, &next, src_w as usize, src_h as usize, &mut prev_moves);
                        let mut out0 = match recv_out_buf(&out_free_rx, cancel) {
                            Ok(Some(b)) => b,
                            Ok(None) => break,
                            Err(e) => {
                                failed = Some(e);
                                break;
                            }
                        };
                        out0.clear();
                        out0.extend_from_slice(&curr);
                        if cut {
                            let _ = free_tx.send(curr);
                            if out_tx.send(OutMsg::Duplicate(out0)).is_err() {
                                break;
                            }
                        } else {
                            if out_tx.send(OutMsg::Single(out0)).is_err() {
                                break;
                            }
                            let mut mid = match recv_out_buf(&out_free_rx, cancel) {
                                Ok(Some(b)) => b,
                                Ok(None) => break,
                                Err(e) => {
                                    failed = Some(e);
                                    break;
                                }
                            };
                            match rife.interpolate_into(&curr, &next, src_w, src_h, &mut mid) {
                                Ok(()) => {
                                    let _ = free_tx.send(curr);
                                }
                                Err(e) => {
                                    failed = Some(e);
                                    break;
                                }
                            }
                            if out_tx.send(OutMsg::Single(mid)).is_err() {
                                break;
                            }
                        }
                        curr = next;
                        n += 1;
                    }
                    None => {
                        let mut out0 = match recv_out_buf(&out_free_rx, cancel) {
                            Ok(Some(b)) => b,
                            Ok(None) => break,
                            Err(e) => {
                                failed = Some(e);
                                break;
                            }
                        };
                        out0.clear();
                        out0.extend_from_slice(&curr);
                        let _ = free_tx.send(curr);
                        let _ = out_tx.send(OutMsg::Duplicate(out0));
                        n += 1;
                        break;
                    }
                }
                if n.is_multiple_of(15) {
                    let fps = (n > 0).then(|| n as f32 / started.elapsed().as_secs_f32().max(0.001));
                    report(estimate("Smoothing & upscaling", n, total, fps, None));
                }
            }
        }
        drop(out_free_rx);
        drop(free_tx);
        drop(out_tx);
        if failed.is_some() {
            kill(&mut dec);
            kill(&mut enc);
        }
        let wrote = writer.join().unwrap_or(Ok(()));
        let dec_status = dec.wait();
        let enc_status = enc.wait();
        let (dec_err, enc_err) = (dec_err.join().unwrap_or_default(), enc_err.join().unwrap_or_default());
        if let Some(e) = failed {
            return Err(e);
        }
        if !dec_status.as_ref().is_ok_and(|s| s.success()) {
            bail!("FFmpeg could not read the video: {}", dec_err.trim());
        }
        if n == 0 {
            bail!("no frames came out of the video");
        }
        if wrote.is_err() || !enc_status.as_ref().is_ok_and(|s| s.success()) {
            bail!("FFmpeg could not encode the smoothed frames: {}", enc_err.trim());
        }
        let fps = Some(n as f32 / started.elapsed().as_secs_f32().max(0.001));
        report(estimate("Smoothing & upscaling", n, total.or(Some(n)), fps, None));
        Ok(())
    })
}

fn recv_out_buf(rx: &std::sync::mpsc::Receiver<Vec<u8>>, cancel: &Cancel) -> Result<Option<Vec<u8>>> {
    loop {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(buf) => return Ok(Some(buf)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

/// The AI method with ONNX Runtime ([`crate::onnx`]): per chunk, one FFmpeg decodes frames onto
/// a pipe as `rgb24` on a constant-rate grid, optional 1× SD pre-cleaning + native ONNX RIFE v4.25
/// 2× interpolation + AI SR (`SPAN` / `SRVGG` / `PLKSR-tiny` / `TemporalSPAN` / `LegacyX4`) +
/// optional face restoration all run in one in-memory streaming pass (`0 GB` of `smoothed.mkv`),
/// and a second FFmpeg encodes them directly to a resumable segment.
fn ai_span(settings: &Settings, plan: &Plan, provider: Provider, output: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let base = ai_work_base(settings.work_dir, plan);
    check_scratch_space(&base, ai_space_needed(&base, plan))?;
    let files = onnx::Files::of(settings.tools);
    let model_tag = model_style_tag(plan, files);
    let preclean = preclean_enabled(plan, settings.tools);
    let name = format!("{SEGMENTS_PREFIX}{:016x}", job_key(plan, &format!("{model_tag}/{}", provider.label())));
    remove_stale_work_dirs(&base, &name);
    let tmp = std::env::temp_dir();
    if base != tmp {
        remove_stale_work_dirs(&tmp, &name);
    }
    let work = base.join(name);
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    // Keep completed segments on cancel/error so restarting the job carries on where it left
    // off; partial files are swept on drop, and the whole folder is removed once
    // `join_segments` succeeds.
    let mut cleanup = RemoveOnDrop::resumable(work.clone());

    let chunk = plan.ai_chunk();
    let total = plan.ai_frame_slots();
    let chunks = total.div_ceil(chunk);
    let ext = plan.segment_ext();
    let segment = |k: u64| work.join(format!("seg-{k:05}.{ext}"));
    let empty = |k: u64| work.join(format!("seg-{k:05}.empty"));
    let todo: Vec<u64> = (0..chunks).filter(|&k| !segment(k).exists() && !empty(k).exists()).collect();
    let resumed = (chunks - todo.len() as u64) * chunk;
    if resumed > 0 {
        tracing::info!(chunks = chunks - todo.len() as u64, "carrying on from an earlier run");
    }

    report(estimate("Loading the AI model", 0, None, None, None));
    let size = (plan.media.video.width, plan.media.video.height);
    let scale = if plan.use_span2x() { onnx::SpanScale::X2 } else { onnx::SpanScale::X4 };
    let hdr_ictcp = plan.uses_hdr_ictcp_ai();
    let want_faces = plan.choices.faces.is_some() && settings.tools.face.is_some();
    let requested_output = if hdr_ictcp || (!want_faces && !plan.choices.codec.for_editing()) {
        onnx::Output::Nv12
    } else {
        onnx::Output::Yuv
    };
    let model_out_size = resolve_model_out_size(plan, files);
    let mut model = Upscaler::open_style(provider, plan.ai_style, scale, requested_output, files, size, model_out_size)?;
    tracing::info!(
        provider = provider.label(),
        style = ?plan.ai_style,
        scale = ?scale,
        output = ?model.active_output(),
        hdr_ictcp,
        preclean = preclean && !hdr_ictcp,
        native_rife = plan.smoother.as_ref().is_some_and(smooth::Smoother::is_native),
        "AI model loaded"
    );
    let mut precleaner = if preclean && !hdr_ictcp && !todo.is_empty() {
        match settings.tools.preclean_sd.as_deref() {
            Some(path) => Some(Precleaner::open(path, provider, settings.tools.tensorrt_rtx.as_deref(), size)?),
            None => None,
        }
    } else {
        None
    };
    let mut native_rife = match (&plan.smoother, todo.is_empty() || hdr_ictcp) {
        (Some(smooth::Smoother::Native { model: rife_path, provider: rife_provider, tensorrt_rtx }), false) => {
            Some(smooth::NativeRife::open(rife_path, *rife_provider, tensorrt_rtx.as_deref(), size)?)
        }
        _ => None,
    };
    let mut faces = match (plan.choices.faces, settings.tools.face.as_ref()) {
        (Some(strength), Some(fm)) if !todo.is_empty() => Some((crate::face::Restorer::open(fm, Some(model.provider), settings.tools.tensorrt_rtx.as_deref())?, strength)),
        _ => None,
    };

    let stage_name = if hdr_ictcp {
        "HDR AI upscaling (ICtCp)"
    } else if native_rife.is_some() {
        "AI upscaling & smoothing"
    } else {
        "AI upscaling"
    };
    let started = Instant::now();
    let mut upscaled = 0u64; // in this run
    for &k in &todo {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let part = work.join(format!("seg-{k:05}.partial.{ext}"));
        let mut on_tick = |n: u64| {
            let done = upscaled + n;
            let fps = (done > 0).then(|| done as f32 / started.elapsed().as_secs_f32());
            report(estimate(stage_name, (resumed + done).min(total), Some(total), fps, None));
        };
        let made = if hdr_ictcp {
            span_chunk_hdr_ictcp(settings.tools, plan, &mut model, model_out_size, &mut faces, k * chunk, chunk, &part, cancel, &mut on_tick)?
        } else {
            span_chunk(settings.tools, plan, &mut model, model_out_size, &mut precleaner, &mut native_rife, &mut faces, k * chunk, chunk, &part, cancel, &mut on_tick)?
        };
        if made == 0 {
            // A chunk past the end of the video (its length is rounded up).
            let _ = std::fs::remove_file(&part);
            std::fs::write(empty(k), b"").with_context(|| format!("writing {}", empty(k).display()))?;
        } else {
            std::fs::rename(&part, segment(k)).with_context(|| format!("renaming {}", part.display()))?;
        }
        // A short chunk is no sign of the end: the video may go on after a gap.
        upscaled += made;
    }
    join_segments(settings, plan, &work, chunks, output, cancel, report)?;
    cleanup.finish();
    Ok(())
}

/// One chunk through the pipes: frames `first..first + count` decoded, optionally pre-cleaned,
/// optionally 2× smoothed via in-memory native ONNX RIFE v4.25 (reading `count + 1` overlap frames
/// and upscaling/face-restoring each source frame exactly once), upscaled, optionally face-restored,
/// and encoded directly to `part`. Returns how many source frames were processed.
#[allow(clippy::too_many_arguments)]
fn span_chunk(
    tools: &Tools,
    plan: &Plan,
    model: &mut Upscaler,
    model_out_size: (u32, u32),
    precleaner: &mut Option<Precleaner>,
    rife: &mut Option<smooth::NativeRife>,
    faces: &mut Option<(crate::face::Restorer, f32)>,
    first: u64,
    count: u64,
    part: &Path,
    cancel: &Cancel,
    tick: &mut dyn FnMut(u64),
) -> Result<u64> {
    let (src_w, src_h) = (plan.media.video.width, plan.media.video.height);
    let (mw, mh) = model_out_size;
    let fused_rife = rife.is_some();
    let read_count = if fused_rife { count + 1 } else { count };
    let mut dec = tools
        .ffmpeg()
        .args(plan.pipe_read_args(first, read_count))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg")?;
    let mut enc = match tools
        .ffmpeg()
        .args(segment_encode_args(plan, part, model.active_output(), model_out_size, fused_rife))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            kill(&mut dec);
            return Err(e).context("starting FFmpeg");
        }
    };
    let frame_len = model.in_len();
    let out_len = model.out_len();
    let (dec_out, dec_err, enc_in, enc_err) = (dec.stdout.take(), dec.stderr.take(), enc.stdin.take(), enc.stderr.take());
    let result = std::thread::scope(|scope| -> Result<u64> {
        let dec_err = scope.spawn(move || dec_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let enc_err = scope.spawn(move || enc_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        // Preallocate small pools of input and output frame buffers and recycle them back once
        // consumed, avoiding repeated multi-megabyte heap allocations per frame.
        const FRAME_POOL: usize = 4;
        let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        for _ in 0..FRAME_POOL {
            let _ = free_tx.send(vec![0u8; frame_len]);
        }
        let (in_tx, in_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        let (out_free_tx, out_free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        for _ in 0..FRAME_POOL {
            let _ = out_free_tx.send(Vec::with_capacity(out_len));
        }
        let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<OutMsg>(FRAME_POOL);
        scope.spawn(move || {
            let Some(mut r) = dec_out else { return };
            while let Ok(mut buf) = free_rx.recv() {
                if r.read_exact(&mut buf).is_err() || in_tx.send(buf).is_err() {
                    return;
                }
            }
        });
        let writer = scope.spawn(move || -> std::io::Result<()> {
            let Some(mut w) = enc_in else { return Ok(()) };
            for msg in out_rx {
                match msg {
                    OutMsg::Single(frame) => {
                        w.write_all(&frame)?;
                        let _ = out_free_tx.send(frame);
                    }
                    OutMsg::Duplicate(frame) => {
                        w.write_all(&frame)?;
                        w.write_all(&frame)?;
                        let _ = out_free_tx.send(frame);
                    }
                }
            }
            Ok(()) // dropping `w` closes the pipe, which ends the encoder
        });

        let mut sr_and_face = |rgb: &[u8], out: &mut Vec<u8>| -> Result<()> {
            model.run_ref_into(rgb, out)?;
            if let Some((restorer, strength)) = faces.as_mut() {
                restorer.restore_yuv444_cancellable(out, mw, mh, *strength, cancel)?;
            }
            Ok(())
        };

        let mut n = 0u64;
        let mut failed: Option<anyhow::Error> = None;

        if let Some(rife_model) = rife.as_mut() {
            // Single-pass fused `[Preclean] -> Native RIFE v4.25 -> AI SR -> Face Restoration`.
            // Each source frame `F_t -> U'_t` is upscaled & face-restored exactly once.
            if let Ok(mut curr_src) = in_rx.recv() {
                let mut mid_rgb = Vec::with_capacity(frame_len);
                let mut prev_moves = 0.0f32;
                if let Some(pc) = precleaner.as_mut()
                    && let Err(e) = pc.clean_in_place(&mut curr_src)
                {
                    failed = Some(e);
                }
                let mut curr_up = if failed.is_none() {
                    match recv_out_buf(&out_free_rx, cancel) {
                        Ok(Some(mut buf)) => match sr_and_face(&curr_src, &mut buf) {
                            Ok(()) => Some(buf),
                            Err(e) => {
                                failed = Some(e);
                                None
                            }
                        },
                        Ok(None) => None,
                        Err(e) => {
                            failed = Some(e);
                            None
                        }
                    }
                } else {
                    None
                };

                while failed.is_none() && n < count {
                    let Some(up_now) = curr_up.take() else { break };
                    if cancel.is_cancelled() {
                        failed = Some(Cancelled.into());
                        break;
                    }
                    match in_rx.recv() {
                        Ok(mut next_src) => {
                            if let Some(pc) = precleaner.as_mut()
                                && let Err(e) = pc.clean_in_place(&mut next_src)
                            {
                                failed = Some(e);
                                break;
                            }
                            let cut = smooth::is_cut(&curr_src, &next_src, src_w as usize, src_h as usize, &mut prev_moves);
                            if cut {
                                // Scene cut or static frame: duplicate `U'_{t-1}` without running
                                // RIFE or a second 4K upscale/face pass.
                                let _ = free_tx.send(curr_src);
                                if out_tx.send(OutMsg::Duplicate(up_now)).is_err() {
                                    break;
                                }
                            } else {
                                // Smooth motion: push `U'_{t-1}` now, interpolate `M_{t-0.5}` in
                                // memory, upscale & face-restore `M_{t-0.5} -> U'_{t-0.5}`, push it.
                                if out_tx.send(OutMsg::Single(up_now)).is_err() {
                                    break;
                                }
                                if let Err(e) = rife_model.interpolate_into(&curr_src, &next_src, src_w, src_h, &mut mid_rgb) {
                                    failed = Some(e);
                                    break;
                                }
                                let _ = free_tx.send(curr_src);
                                let mut mid_up = match recv_out_buf(&out_free_rx, cancel) {
                                    Ok(Some(b)) => b,
                                    Ok(None) => break,
                                    Err(e) => {
                                        failed = Some(e);
                                        break;
                                    }
                                };
                                if let Err(e) = sr_and_face(&mid_rgb, &mut mid_up) {
                                    failed = Some(e);
                                    break;
                                }
                                if out_tx.send(OutMsg::Single(mid_up)).is_err() {
                                    break;
                                }
                            }
                            curr_src = next_src;
                            n += 1;
                            if n.is_multiple_of(15) {
                                tick(n);
                            }
                            // Only upscale the next frame if it belongs to this chunk (skip the
                            // `count + 1` overlap frame, which is owned by the following chunk).
                            if n < count {
                                curr_up = match recv_out_buf(&out_free_rx, cancel) {
                                    Ok(Some(mut buf)) => match sr_and_face(&curr_src, &mut buf) {
                                        Ok(()) => Some(buf),
                                        Err(e) => {
                                            failed = Some(e);
                                            None
                                        }
                                    },
                                    Ok(None) => None,
                                    Err(e) => {
                                        failed = Some(e);
                                        None
                                    }
                                };
                            } else {
                                let _ = free_tx.send(curr_src);
                                break;
                            }
                        }
                        Err(_) => {
                            // End of video reached mid-chunk: emit final frame twice.
                            let _ = free_tx.send(curr_src);
                            let _ = out_tx.send(OutMsg::Duplicate(up_now));
                            n += 1;
                            break;
                        }
                    }
                }
            }
        } else {
            for mut frame in in_rx {
                if cancel.is_cancelled() {
                    failed = Some(Cancelled.into());
                    break;
                }
                if let Some(pc) = precleaner.as_mut()
                    && let Err(e) = pc.clean_in_place(&mut frame)
                {
                    failed = Some(e);
                    break;
                }
                let mut out = match recv_out_buf(&out_free_rx, cancel) {
                    Ok(Some(buf)) => buf,
                    Ok(None) => break,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                };
                match sr_and_face(&frame, &mut out) {
                    Ok(()) => {
                        let _ = free_tx.send(frame);
                    }
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
                if out_tx.send(OutMsg::Single(out)).is_err() {
                    break; // the encoder stopped; its error is reported below
                }
                n += 1;
                if n.is_multiple_of(15) {
                    tick(n);
                }
            }
        }
        drop(out_free_rx);
        drop(free_tx);
        drop(out_tx);
        if failed.is_some() {
            kill(&mut dec);
            kill(&mut enc);
        }
        let wrote = writer.join().unwrap_or(Ok(()));
        let dec_status = dec.wait();
        let enc_status = enc.wait();
        let (dec_err, enc_err) = (dec_err.join().unwrap_or_default(), enc_err.join().unwrap_or_default());
        if let Some(e) = failed {
            return Err(e);
        }
        tick(n);
        if !dec_status.as_ref().is_ok_and(|s| s.success()) {
            bail!("FFmpeg could not read the video: {}", dec_err.trim());
        }
        if n > 0 && (wrote.is_err() || !enc_status.as_ref().is_ok_and(|s| s.success())) {
            bail!("FFmpeg could not encode the upscaled frames: {}", enc_err.trim());
        }
        Ok(n)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

/// Frequency-decoupled BT.2100 `ICtCp` HDR AI chunk: decodes 10-bit `p010le` source frames,
/// extracts perceptual intensity `[I, I, I]` `rgb24`, runs ONNX super-resolution, injects
/// high-pass `I` detail onto upscaled `(I, Ct, Cp)` clamped to source peak intensity, runs
/// optional HDR `ICtCp` face restoration (`restore_p010_hdr_cancellable`), and pipes 10-bit
/// `p010le` into the BT.2020 PQ/HLG segment encoder.
#[allow(clippy::too_many_arguments)]
fn span_chunk_hdr_ictcp(
    tools: &Tools,
    plan: &Plan,
    model: &mut Upscaler,
    model_out_size: (u32, u32),
    faces: &mut Option<(crate::face::Restorer, f32)>,
    first: u64,
    count: u64,
    part: &Path,
    cancel: &Cancel,
    tick: &mut dyn FnMut(u64),
) -> Result<u64> {
    let (src_w, src_h) = (plan.media.video.width, plan.media.video.height);
    let (mw, mh) = model_out_size;
    let transfer = hdr::HdrTransfer::from_dynamic(plan.media.dynamic()).unwrap_or(hdr::HdrTransfer::Pq);
    let mut dec = tools
        .ffmpeg()
        .args(plan.hdr_pipe_read_args(first, count))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg HDR decoder")?;
    let mut enc = match tools
        .ffmpeg()
        .args(segment_encode_args(plan, part, onnx::Output::P010, model_out_size, false))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            kill(&mut dec);
            return Err(e).context("starting FFmpeg HDR encoder");
        }
    };
    let in_frame_len = hdr::p010_frame_bytes(src_w, src_h);
    let y_plane_len = mw as usize * mh as usize;
    let (dec_out, dec_err, enc_in, enc_err) = (dec.stdout.take(), dec.stderr.take(), enc.stdin.take(), enc.stderr.take());
    let result = std::thread::scope(|scope| -> Result<u64> {
        let dec_err = scope.spawn(move || dec_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let enc_err = scope.spawn(move || enc_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        const FRAME_POOL: usize = 4;
        let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        for _ in 0..FRAME_POOL {
            let _ = free_tx.send(vec![0u8; in_frame_len]);
        }
        let (in_tx, in_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(FRAME_POOL);
        scope.spawn(move || {
            let Some(mut r) = dec_out else { return };
            while let Ok(mut buf) = free_rx.recv() {
                if r.read_exact(&mut buf).is_err() || in_tx.send(buf).is_err() {
                    return;
                }
            }
        });
        let writer = scope.spawn(move || -> std::io::Result<()> {
            let Some(mut w) = enc_in else { return Ok(()) };
            for frame in out_rx {
                w.write_all(&frame)?;
            }
            Ok(())
        });

        let mut sr_out = Vec::with_capacity(model.out_len());
        let mut n = 0u64;
        let mut failed: Option<anyhow::Error> = None;

        for frame in in_rx {
            if cancel.is_cancelled() {
                failed = Some(Cancelled.into());
                break;
            }
            let (i_rgb24, base_frame) = match hdr::ictcp_extract_intensity_rgb24(&frame, src_w, src_h, transfer) {
                Ok(v) => {
                    let _ = free_tx.send(frame);
                    v
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            };
            if let Err(e) = model.run_ref_into(&i_rgb24, &mut sr_out) {
                failed = Some(e);
                break;
            }
            if sr_out.len() < y_plane_len {
                failed = Some(anyhow::anyhow!("HDR AI model returned {} bytes, expected at least {y_plane_len}", sr_out.len()));
                break;
            }
            let mut p010_out = match hdr::ictcp_reconstruct_p010_from_y_plane(&base_frame, &sr_out[..y_plane_len], mw, mh) {
                Ok(v) => v,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            };
            if let Some((restorer, strength)) = faces.as_mut()
                && let Err(e) = restorer.restore_p010_hdr_cancellable(&mut p010_out, mw, mh, transfer, *strength, cancel)
            {
                failed = Some(e);
                break;
            }
            if out_tx.send(p010_out).is_err() {
                break;
            }
            n += 1;
            if n.is_multiple_of(15) {
                tick(n);
            }
        }
        drop(free_tx);
        drop(out_tx);
        if failed.is_some() {
            kill(&mut dec);
            kill(&mut enc);
        }
        let wrote = writer.join().unwrap_or(Ok(()));
        let dec_status = dec.wait();
        let enc_status = enc.wait();
        let (dec_err, enc_err) = (dec_err.join().unwrap_or_default(), enc_err.join().unwrap_or_default());
        if let Some(e) = failed {
            return Err(e);
        }
        tick(n);
        if !dec_status.as_ref().is_ok_and(|s| s.success()) {
            bail!("FFmpeg could not read the HDR video: {}", dec_err.trim());
        }
        if n > 0 && (wrote.is_err() || !enc_status.as_ref().is_ok_and(|s| s.success())) {
            bail!("FFmpeg could not encode the HDR upscaled frames: {}", enc_err.trim());
        }
        Ok(n)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

/// Names the scratch folder for a job, so a job started again finds its finished segments,
/// and a changed source or setting starts afresh.
fn job_key(plan: &Plan, model: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    plan.input.hash(&mut h);
    plan.media.file_size.hash(&mut h);
    std::fs::metadata(&plan.input).and_then(|m| m.modified()).ok().hash(&mut h);
    model.hash(&mut h);
    plan.ai_style.hash(&mut h);
    plan.use_span2x().hash(&mut h);
    plan.preclean.hash(&mut h);
    plan.choices.smooth.hash(&mut h);
    plan.smoother.as_ref().map(smooth::Smoother::model_fingerprint).hash(&mut h);
    plan.ai_chunk().hash(&mut h);
    plan.pipe_segment_args(Path::new("out")).hash(&mut h);
    // The table's file has another name each time; what is in it counts.
    let no_table = Plan { table: None, ..plan.clone() };
    if plan.uses_hdr_ictcp_ai() {
        no_table.hdr_pipe_read_args(0, 1).hash(&mut h);
    } else {
        no_table.pipe_read_args(0, 1).hash(&mut h);
    }
    plan.choices.colours.mark().hash(&mut h);
    plan.choices.faces.map(|s| (s.clamp(0.0, 1.0) * 100.0).round() as u8).hash(&mut h);
    h.finish()
}

const STALE_CRASH_PREFIXES: &[&str] = &[
    "upscaler-comfy-",
    "upscaler-part-",
    "upscaler-fill-",
    "upscaler-picture-",
    "upscaler-crop-preview-",
    "cubiculum-",
];

/// Scratch folders left by jobs that died and were not started again within three days,
/// plus stale crash temp folders older than 24 hours.
pub(crate) fn remove_stale_work_dirs(base: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    let own_comfy = format!("upscaler-comfy-{}", std::process::id());
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == keep || name == own_comfy {
            continue;
        }
        let Some(age) = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()) else {
            continue;
        };
        let stale_work = (name.starts_with("video-upscaler-") || name.starts_with(SEGMENTS_PREFIX)) && age > Duration::from_secs(3 * 24 * 3600);
        let stale_crash = STALE_CRASH_PREFIXES.iter().any(|p| name.starts_with(p)) && age > Duration::from_secs(24 * 3600);
        if stale_work || stale_crash {
            tracing::info!("removing an old scratch folder: {name}");
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The folder SPAN's segments for one job go in, named for the job so a restarted job finds
/// them.
pub const SEGMENTS_PREFIX: &str = "upscaler-work-";

/// Where the AI method keeps its work for `plan`: `work_dir` when set, else a folder beside
/// the output (same drive, so joining them into the finished video never copies across drives).
pub fn ai_work_base(work_dir: &Path, plan: &Plan) -> PathBuf {
    if !work_dir.as_os_str().is_empty() {
        return work_dir.to_path_buf();
    }
    plan.output.parent().filter(|d| !d.as_os_str().is_empty()).map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// The space the AI method needs on the drive of `base`: its work, plus the finished video
/// when that goes to the same drive (the segments are joined into it before they're removed).
pub fn ai_space_needed(base: &Path, plan: &Plan) -> u64 {
    let bytes = estimate::estimate(plan).map_or(0, |e| e.bytes);
    if same_drive(base, &plan.output) { bytes.saturating_mul(2) } else { bytes }
}

/// Whether two paths are on the same drive (by drive letter or share; relative paths are on
/// the current one).
pub fn same_drive(a: &Path, b: &Path) -> bool {
    let root = |p: &Path| std::path::absolute(p).ok().and_then(|p| p.components().next().map(|c| c.as_os_str().to_ascii_lowercase()));
    root(a) == root(b)
}

/// Where the AI method keeps its frames: `work_dir`, or the system temp folder when unset.
pub fn scratch_dir(work_dir: &Path) -> PathBuf {
    if work_dir.as_os_str().is_empty() { std::env::temp_dir() } else { work_dir.to_path_buf() }
}

/// Free space on the drive holding `dir`, or `None` if it can't be read.
pub fn free_space(dir: &Path) -> Option<u64> {
    // The folder may not exist yet; its nearest existing parent is on the same drive.
    let existing = dir.ancestors().find(|d| d.exists())?;
    fs4::available_space(existing).ok()
}

/// Refuses to start when the frames would not fit, instead of failing hours in with a full
/// disk. An unreadable free-space figure lets the job go ahead.
fn check_scratch_space(dir: &Path, need: u64) -> Result<()> {
    match free_space(dir) {
        Some(free) if !scratch_fits(need, free) => bail!(
            "the AI method needs about {} of temporary space for this video, but only {} is free in {}. \
             Free some space, set work_dir in officina.toml to a bigger drive, or use the Fast method.",
            units::bytes(need),
            units::bytes(free),
            dir.display()
        ),
        _ => Ok(()),
    }
}

/// The estimate is rough, so keep a 10% margin, and never fill the drive to the last 2 GB.
pub fn scratch_fits(need: u64, free: u64) -> bool {
    need.saturating_add(need / 10).saturating_add(2 << 30) <= free
}

/// Cleans temporary files inside a resumable AI work folder: removes PNG frame folders
/// (`in-*`, `out-*`) and `.partial.mkv` files, while preserving finished `seg-*.mkv` and
/// `seg-*.empty` markers so a later run resumes from the last completed chunk.
pub fn clean_incomplete_work(work: &Path) {
    let Ok(entries) = std::fs::read_dir(work) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() && (name.starts_with("in-") || name.starts_with("out-")) {
            let _ = std::fs::remove_dir_all(&path);
        } else if path.is_file() && (name.contains(".partial.") || name == "segments.txt") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub(crate) struct RemoveOnDrop {
    path: PathBuf,
    remove_all: bool,
}

impl RemoveOnDrop {
    pub(crate) fn resumable(path: PathBuf) -> Self {
        Self { path, remove_all: false }
    }

    pub(crate) fn temp(path: PathBuf) -> Self {
        Self { path, remove_all: true }
    }

    pub(crate) fn finish(&mut self) {
        self.remove_all = true;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if self.remove_all {
            if let Err(e) = std::fs::remove_dir_all(&self.path) {
                tracing::warn!(dir = %self.path.display(), error = %e, "could not remove the scratch folder");
            }
        } else {
            clean_incomplete_work(&self.path);
            let has_segments = std::fs::read_dir(&self.path).into_iter().flatten().flatten().next().is_some();
            if !has_segments {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Container;

    #[test]
    fn partial_files_keep_their_container_and_handle_dots_or_no_ext() {
        assert_eq!(partial_path(Path::new("out/a (upscaled 3840x2160).mkv")), Path::new("out/a (upscaled 3840x2160).partial.mkv"));
        assert_eq!(partial_path(Path::new("out/clip.v1.2.mp4")), Path::new("out/clip.v1.2.partial.mp4"));
        assert_eq!(partial_path(Path::new("dir.1/noext")), Path::new("dir.1/noext.partial"));
        assert_eq!(partial_path(Path::new("noext")), Path::new("noext.partial"));
    }

    #[test]
    fn span_keeps_its_segments_beside_the_output_unless_work_dir_is_set() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Offer, Provider};
        let o = Offer::new(&media(1280, 720), &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        let c = crate::options::Choices { method: Method::Ai, ..o.recommended };
        let span = o.plan(&c, PathBuf::from("D:/Videos/out.mkv")).unwrap();
        assert_eq!(ai_work_base(Path::new(""), &span), Path::new("D:/Videos"));
        assert_eq!(ai_work_base(Path::new("E:/scratch"), &span), Path::new("E:/scratch"));
        // Beside the output, the space counts the segments and the joined video; elsewhere only the segments.
        let work = estimate::ai_scratch_bytes(&span);
        let video = estimate::estimate(&span).unwrap().bytes;
        assert_eq!(ai_space_needed(Path::new("D:/Videos"), &span), work + video);
        assert_eq!(ai_space_needed(Path::new("E:/scratch"), &span), work);
    }

    #[test]
    fn drives_are_compared_by_letter() {
        assert!(same_drive(Path::new("D:/a/b"), Path::new("d:/c")));
        assert!(!same_drive(Path::new("C:/a"), Path::new("D:/a")));
    }

    #[test]
    fn scratch_space_keeps_a_margin() {
        const GB: u64 = 1 << 30;
        assert!(scratch_fits(100 * GB, 200 * GB));
        assert!(!scratch_fits(100 * GB, 111 * GB)); // 10% margin + 2 GB
        assert!(scratch_fits(100 * GB, 112 * GB));
        assert!(!scratch_fits(0, GB)); // the last 2 GB stay free
    }

    #[test]
    fn free_space_is_read_for_a_folder_that_does_not_exist_yet() {
        assert!(free_space(&std::env::temp_dir().join("video-upscaler-not-created-yet/in")).is_some());
    }

    #[test]
    fn progress_blocks_are_read() {
        let mut b = Block::default();
        for line in ["frame=120", "fps=240.5", "out_time_us=5000000", "speed=10.0x"] {
            assert!(!b.take(line));
        }
        assert!(b.take("progress=continue"));
        let p = estimate("Upscaling", b.frame.unwrap(), Some(1200), b.fps, b.speed);
        assert_eq!(p.fraction, Some(0.1));
        assert_eq!(p.speed, Some(10.0));
        assert_eq!(p.eta.map(|d| d.as_secs()), Some(4));
    }

    #[test]
    fn resumable_work_keeps_finished_segments_on_cancel_and_removes_all_on_finish() {
        let dir = std::env::temp_dir().join(format!("upscaler-resume-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("in-00001")).unwrap();
        std::fs::create_dir_all(dir.join("out-00001")).unwrap();
        std::fs::write(dir.join("seg-00000.mkv"), b"done").unwrap();
        std::fs::write(dir.join("seg-00001.partial.mkv"), b"half").unwrap();
        std::fs::write(dir.join("in-00001/00000001.png"), b"png").unwrap();

        {
            let _guard = RemoveOnDrop::resumable(dir.clone());
        }
        assert!(dir.join("seg-00000.mkv").is_file(), "finished segments survive cancel/error");
        assert!(!dir.join("seg-00001.partial.mkv").exists(), "partial segment removed");
        assert!(!dir.join("in-00001").exists(), "temp PNG dir removed");
        assert!(!dir.join("out-00001").exists(), "temp PNG dir removed");

        {
            let mut guard = RemoveOnDrop::resumable(dir.clone());
            guard.finish();
        }
        assert!(!dir.exists(), "finished job cleans the entire work folder");
    }

    #[test]
    fn a_job_with_other_colours_starts_afresh_and_the_same_goes_on() {
        use crate::look::Grade;
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer};
        let o = Offer::new(&media(1280, 720), &rtx(), None).unwrap();
        let plan = |brightness| o.plan(&Choices { colours: Grade { brightness, ..Default::default() }, ..o.recommended }, "o.mkv".into()).unwrap().with_table().unwrap();
        assert_eq!(job_key(&plan(5), "m"), job_key(&plan(5), "m"));
        assert_ne!(job_key(&plan(5), "m"), job_key(&plan(6), "m"));
        assert_ne!(job_key(&plan(5), "m"), job_key(&plan(0), "m"));
    }

    #[test]
    fn segment_and_fast_native_smooth_args_and_job_key_invalidation() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer, PlanOverrides};

        let native_a = smooth::Smoother::Native {
            model: PathBuf::from("models/rife-v4.25.onnx"),
            provider: Provider::TensorRtRtx,
            tensorrt_rtx: None,
        };
        let native_b = smooth::Smoother::Native {
            model: PathBuf::from("models/rife-v4.26.onnx"),
            provider: Provider::DirectMl,
            tensorrt_rtx: None,
        };
        let offer = Offer::new(&media(854, 480), &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx)))
            .unwrap()
            .with_v1_models(true, true, false, true)
            .with_smoother(Ok(native_a.clone()));
        let base_choices = Choices { method: Method::Ai, smooth: false, ..offer.recommended };
        let plan_no_smooth = offer.plan(&base_choices, "o.mkv".into()).unwrap();
        let plan_smooth = offer.plan(&Choices { smooth: true, ..base_choices }, "o.mkv".into()).unwrap();
        let plan_preclean = offer
            .plan_with(&base_choices, PlanOverrides { preclean: true, ..Default::default() }, "o.mkv".into())
            .unwrap();
        let plan_balanced = offer
            .plan_with(&base_choices, PlanOverrides { style: Some(AiStyle::Balanced), ..Default::default() }, "o.mkv".into())
            .unwrap();
        let plan_smooth_b = Offer::new(&media(854, 480), &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx)))
            .unwrap()
            .with_smoother(Ok(native_b))
            .plan(&Choices { smooth: true, ..base_choices }, "o.mkv".into())
            .unwrap();

        // Segment cache keys invalidate cleanly when smoothing, native RIFE model, style, or preclean change.
        assert_ne!(job_key(&plan_no_smooth, "span"), job_key(&plan_smooth, "span"));
        assert_ne!(job_key(&plan_smooth, "span"), job_key(&plan_smooth_b, "span"));
        assert_ne!(job_key(&plan_no_smooth, "span"), job_key(&plan_preclean, "span"));
        assert_ne!(job_key(&plan_no_smooth, "span"), job_key(&plan_balanced, "span"));

        // `segment_encode_args` switches `-pix_fmt` to `nv12` and doubles `-framerate` when fused.
        let nv12_fused = segment_encode_args(&plan_smooth, Path::new("seg.mkv"), onnx::Output::Nv12, plan_smooth.ai_out_size(), true).join(" ");
        assert!(nv12_fused.contains("-pix_fmt nv12"), "{nv12_fused}");
        assert!(nv12_fused.contains("-framerate 48000/1001 -i pipe:0"), "{nv12_fused}");
        assert!(nv12_fused.contains("-split_encode_mode 2"), "{nv12_fused}");

        // Fixed-4× model output size updates `-s` and inserts `scale_cuda` resize.
        let balanced_4x = segment_encode_args(&plan_balanced, Path::new("seg.mkv"), onnx::Output::Yuv, (854 * 4, 480 * 4), false).join(" ");
        assert!(balanced_4x.contains("-s 3416x1920"), "{balanced_4x}");
        assert!(balanced_4x.contains("scale_cuda=w="), "{balanced_4x}");

        // Standalone native RIFE + Method::Fast streams straight into `scale_cuda` + Dual NVENC.
        let fast_plan = offer.plan(&Choices { method: Method::Fast, smooth: true, ..offer.recommended }, "o.mkv".into()).unwrap();
        let fast_enc = fast_native_smooth_encode_args(&fast_plan, Path::new("o.partial.mkv")).join(" ");
        assert!(fast_enc.contains("-pix_fmt rgb24 -s 854x480 -framerate 48000/1001 -i pipe:0"), "{fast_enc}");
        assert!(fast_enc.contains("scale_cuda=w="), "{fast_enc}");
        assert!(fast_enc.contains("-split_encode_mode 2"), "{fast_enc}");
    }

    /// Processor only. Every picture shows its number as white squares, and its metadata says the
    /// same number. FFmpeg reads both back from the result.
    #[test]
    #[ignore = "needs FFmpeg; run with --ignored"]
    fn dynamic_hdr_metadata_stays_with_its_picture() {
        use crate::media::Media;
        use crate::options::Offer;
        let release = PathBuf::from(std::env::var_os("UPSCALER_RELEASE").expect("UPSCALER_RELEASE isn't set"));
        let tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        let dir = std::env::temp_dir().join(format!("upscaler-hdr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = RemoveOnDrop::temp(dir.clone());
        let settings = Settings { tools: &tools, work_dir: Path::new("") };
        let run = |args: &[String]| run_capture(tools.ffmpeg().args(["-v", "error", "-y"]).args(args), None, &Cancel::default(), "make a test video").unwrap();
        let words = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let hdr = "-pix_fmt yuv420p10le -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv";
        let x265 = |b: &str| format!("-c:v libx265 -preset ultrafast -x265-params log-level=error:{b}");
        let av1 = "-c:v libsvtav1 -preset 12 -svtav1-params lookahead=20".to_string();
        let squares = (0..6).map(|k| format!("drawbox=x={}:y=0:w=80:h=180:c=white:t=fill:enable='mod(floor(n/{}),2)'", k * 100 + 10, 1 << k)).collect::<Vec<_>>().join(",")
            + ",setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv";

        let source = |codec: Codec, enc: &str, ext: &str| {
            let (raw, tagged, whole) = (dir.join("raw.mkv"), dir.join("tagged.mkv"), dir.join(format!("source-{ext}.{ext}")));
            let mut a = words("-f lavfi -i color=black:s=640x360:r=24000/1001:d=2.5 -f lavfi -i sine=d=1.5 -vf");
            a.push(squares.clone());
            a.extend(words(&format!("{hdr} {enc} -c:a aac")));
            a.push(raw.display().to_string());
            run(&a);
            let mut read = Piped::start(tools.ffmpeg().args(hdr::read_video_args(&raw, (0.0, None)))).unwrap();
            let done = hdr::tests::number_frames(read.output().unwrap(), std::fs::File::create(&tagged).unwrap(), codec, 24000.0 / 1001.0);
            read.finish("number the frames", done).unwrap();
            let mut a = words("-i TAGGED -i RAW -map 0:v -map 1:a -c copy");
            (a[1], a[3]) = (tagged.display().to_string(), raw.display().to_string());
            // Limited: leaves out what is as in the frame before.
            a.extend(words(&format!("-bsf:v dovi_rpu=compression={}", if ext == "mkv" { "none" } else { "limited" })));
            a.extend(words("-strict unofficial"));
            a.push(whole.display().to_string());
            run(&a);
            whole
        };
        // (number shown, HDR10+ number, Dolby Vision number) of each picture, in the order shown.
        let look = |file: &Path| -> Vec<(u32, u32, u32)> {
            let small = run(&[words("-i"), vec![file.display().to_string()], words("-map 0:v:0 -fps_mode passthrough -vf crop=iw*6/6.4:ih/4:0:0,scale=6:1:flags=area,format=gray -f rawvideo -")].concat());
            let shown = small.chunks(6).map(|p| p.iter().enumerate().map(|(k, &v)| u32::from(v > 80) << k).sum::<u32>());
            let json = run_capture(tools.ffprobe().args(["-v", "error", "-select_streams", "v:0", "-show_frames", "-of", "json"]).arg(file), None, &Cancel::default(), "read the frames").unwrap();
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            let find = |f: &serde_json::Value, key: &str| {
                let mut found = None;
                let mut todo = vec![f];
                while let Some(v) = todo.pop() {
                    match v {
                        serde_json::Value::Object(m) => {
                            found = found.or_else(|| m.get(key).map(|v| v.as_str().map_or(v.to_string(), |s| s.split('/').next().unwrap_or(s).to_string())));
                            todo.extend(m.values());
                        }
                        serde_json::Value::Array(l) => todo.extend(l),
                        _ => {}
                    }
                }
                found.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0)
            };
            let frames = json["frames"].as_array().unwrap();
            assert_eq!(frames.len(), small.len() / 6);
            shown.zip(frames).map(|(n, f)| (n, find(f, "targeted_system_display_maximum_luminance"), find(f, "source_max_pq"))).collect()
        };

        let deep = x265("bframes=4:b-adapt=0:b-pyramid=1");
        let sources = [
            source(Codec::Hevc, &deep, "mkv"),
            source(Codec::Hevc, &deep, "mp4"),
            source(Codec::Hevc, &format!("{deep}:keyint=12"), "ts"),
            source(Codec::Av1, &av1, "webm.mkv"),
        ];
        for file in &sources {
            let seen = look(file);
            assert!(seen.len() == 60 && seen.iter().all(|&(n, plus, dovi)| plus == 100 + n && dovi == 100 + n), "{}: {seen:?}", file.display());
        }
        let cases = [
            (0, Codec::Hevc, "mkv", x265("bframes=0"), None, false),
            (0, Codec::Hevc, "mp4", deep.clone(), None, false),
            (1, Codec::Hevc, "mkv", deep.clone(), Some((0.7, 1.9)), false),
            (2, Codec::Hevc, "mp4", x265("bframes=2:b-adapt=0"), Some((0.5, 1.5)), false),
            (2, Codec::Av1, "mkv", av1.clone(), None, false),
            (0, Codec::Av1, "mp4", av1.clone(), None, true),
            (3, Codec::Hevc, "mkv", deep.clone(), None, true),
            (3, Codec::Av1, "mkv", av1.clone(), Some((0.9, 2.0)), false),
            // As the AI gets its pictures.
            (2, Codec::Hevc, "mkv", deep.clone(), Some((0.52, 1.7)), false),
            (1, Codec::Hevc, "mp4", x265("bframes=0"), Some((1.19, 2.1)), false),
        ];
        for (i, (from, codec, ext, enc, part, smooth)) in cases.into_iter().enumerate() {
            let name = format!("{i}: {} to {codec:?} {ext} {part:?} smooth {smooth}", sources[from].display());
            let media = Media::probe(&tools, &sources[from]).unwrap();
            assert!(media.has_dynamic_hdr(), "{name}");
            let o = Offer::new(&media, &crate::options::tests::rtx(), None).unwrap();
            let mut plan = o.plan(&o.recommended, dir.join(format!("out-{i}.{ext}"))).unwrap();
            (plan.input, plan.choices.codec, plan.choices.smooth) = (sources[from].clone(), codec, smooth);
            plan.choices.container = if ext == "mp4" { Container::Mp4 } else { Container::Mkv };
            (plan.choices.trim_start, plan.choices.trim_end) = (part.map(|p| p.0), part.map(|p| p.1));

            // As the job encodes it, but for the card.
            let mut a = part.map_or(Vec::new(), |(from, to)| words(&format!("-ss {from:.3} -to {to:.3}")));
            a.extend(["-i".to_string(), plan.input.display().to_string()]);
            if i < 8 {
                let again = if smooth { ",fps=48000/1001" } else { "" };
                a.extend(words(&format!("-map 0:v:0 -map 0:a? -c:a copy -vf fps=24000/1001:start_time=0{again} {hdr} {enc}")));
            } else {
                plan.choices.method = Method::Ai;
                let read = plan.pipe_read_args(0, 1000);
                let at = |k: &str| read.iter().position(|x| x == k).unwrap();
                let (pick, _) = read[at("-vf") + 1].split_once(",scale=").unwrap();
                let pictures = dir.join("pictures.mkv");
                run(&[&read[at("-noaccurate_seek")..at("-map")], &words("-map 0:v:0 -fps_mode passthrough -vf"), &[format!("{pick},setpts=N/(24000/1001)/TB")], &words(&format!("{hdr} -c:v ffv1")), &[pictures.display().to_string()]].concat());
                a.extend(["-i".to_string(), pictures.display().to_string()]);
                a.extend(words(&format!("-map 1:v:0 -map 0:a? -c:a copy {hdr} {enc}")));
            }
            a.push(plan.output.display().to_string());
            run(&a);
            let frames = look(&plan.output).len();
            let begins = |file: &Path| {
                ["v:0", "a:0"].map(|t| {
                    let out = run_capture(tools.ffprobe().args(["-v", "error", "-select_streams", t, "-show_entries", "packet=pts_time", "-of", "csv=p=0"]).arg(file), None, &Cancel::default(), "read the times").unwrap();
                    String::from_utf8_lossy(&out).lines().filter_map(|l| l.trim_end_matches(',').parse::<f64>().ok()).fold(f64::MAX, f64::min)
                })
            };
            let before = begins(&plan.output);
            multiplex_dynamic_hdr(&settings, &plan, &plan.output, &Cancel::default(), &mut |_| {}).unwrap_or_else(|e| panic!("{name}: {e:#}"));

            let seen = look(&plan.output);
            assert_eq!(seen.len(), frames, "{name}: frames were lost");
            let after = begins(&plan.output);
            assert!(before.iter().zip(after).all(|(b, a)| (b - a).abs() < 0.002), "{name}: picture and sound started at {before:?}, now at {after:?}");
            let wrong = seen.iter().filter(|&&(n, plus, dovi)| plus != 100 + n || dovi != 100 + n).count();
            assert_eq!(wrong, 0, "{name}: {seen:?}");
            let after = Media::probe(&tools, &plan.output).unwrap();
            assert_eq!(after.dv_profile(), Some(if codec == Codec::Av1 { 10 } else { 8 }), "{name}");
            assert_eq!(after.video.color, media.video.color, "{name}");
            assert_eq!(after.audio.len(), 1, "{name}");
            assert!((after.video.fps - if smooth { 47.952 } else { 23.976 }).abs() < 0.01, "{name}: {}", after.video.fps);
            println!("{name}: {frames} pictures");
        }
    }

    #[test]
    fn hdr_ictcp_segment_args_dynamic_hdr_gating_and_ultrahdr_gating() {
        use crate::media::Color;
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer};

        let mut hdr_media = media(1920, 1080);
        hdr_media.video.pix_fmt = "yuv420p10le".into();
        hdr_media.video.bit_depth = 10;
        hdr_media.video.color = Color {
            primaries: Some("bt2020".into()),
            transfer: Some("smpte2084".into()),
            space: Some("bt2020nc".into()),
            range: Some("tv".into()),
        };
        hdr_media.video.dv_profile = Some(7);
        hdr_media.video.has_hdr10plus = true;

        let o = Offer::new(&hdr_media, &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        let hdr_ai_plan = o.plan(&Choices { method: Method::Ai, codec: Codec::Hevc, ..o.recommended }, "o.mkv".into()).unwrap();
        assert!(hdr_ai_plan.uses_hdr_ictcp_ai());
        assert!(should_multiplex_dynamic_hdr(&hdr_ai_plan));

        let seg_args = segment_encode_args(&hdr_ai_plan, Path::new("seg.mkv"), onnx::Output::Nv12, hdr_ai_plan.ai_out_size(), false).join(" ");
        assert!(seg_args.contains("-pix_fmt p010le"), "HDR ICtCp segment encoder must accept p010le: {seg_args}");
        assert!(
            seg_args.contains("-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv"),
            "HDR ICtCp segment encoder must preserve BT.2020 PQ tags: {seg_args}"
        );
        assert!(!seg_args.contains("-color_primaries bt709"), "must not emit SDR BT.709 tags: {seg_args}");

        // SDR video does not trigger dynamic HDR multiplexing.
        let sdr_o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let sdr_plan = sdr_o.plan(&sdr_o.recommended, "o.mkv".into()).unwrap();
        assert!(!should_multiplex_dynamic_hdr(&sdr_plan));

        // UltraHDR reassembly triggers for non-preview JPEG outputs only.
        let pic_json = br#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","width":800,"height":600,"pix_fmt":"yuvj420p"}],"format":{"format_name":"image2"}}"#;
        let pic_media = crate::media::Media::parse(pic_json).unwrap();
        let po = picture::Offer::new(&pic_media, None).unwrap();
        let jpg_plan = po.plan(&picture::Choices { format: picture::Format::Jpeg, ..po.recommended }, "out.jpg".into()).unwrap();
        let png_plan = po.plan(&picture::Choices { format: picture::Format::Png, ..po.recommended }, "out.png".into()).unwrap();
        assert!(should_reassemble_ultrahdr(&jpg_plan, false));
        assert!(!should_reassemble_ultrahdr(&jpg_plan, true));
        assert!(!should_reassemble_ultrahdr(&png_plan, false));
    }

    /// The AI's frames as it hands them over, without a graphics card: encoded in two segments and
    /// joined with the sound of UPSCALER_TEST_CLIP.
    #[test]
    #[ignore = "needs FFmpeg and test files; run with --ignored"]
    fn segments_for_editing_join_without_a_seam() {
        use crate::media::Media;
        use crate::options::{Choices, Codec};
        use std::io::Write;
        let var = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let release = var("UPSCALER_RELEASE");
        let tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        let media = Media::probe(&tools, &var("UPSCALER_TEST_CLIP")).unwrap();
        let offer = tools.video_offer(&media, &crate::gpu::detect(&tools), Err(String::new())).unwrap();
        for codec in Codec::EDITING {
            assert!(offer.codecs.contains(&codec), "{codec:?}");
            let dir = std::env::temp_dir().join(format!("upscaler-segments-{}-{codec:?}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let out = dir.join("o.mov");
            let plan = offer.plan(&Choices { codec, ..offer.recommended }, out.clone()).unwrap();
            let (w, h) = plan.ai_out_size();
            let px = (w * h) as usize;
            // Limited-range BT.709, the first segment greyer than the second.
            let shades = [[81u8, 90, 200], [145, 60, 50]];
            for (k, shade) in shades.iter().enumerate() {
                let mut enc = tools.ffmpeg().args(plan.pipe_segment_args(&dir.join(format!("seg-{k:05}.{}", plan.segment_ext())))).stdin(Stdio::piped()).spawn().unwrap();
                let frame: Vec<u8> = shade.iter().flat_map(|v| std::iter::repeat_n(*v, px)).collect();
                let mut pipe = enc.stdin.take().unwrap();
                for _ in 0..12 {
                    pipe.write_all(&frame).unwrap();
                }
                drop(pipe);
                assert!(enc.wait().unwrap().success());
            }
            let settings = Settings { tools: &tools, work_dir: &dir };
            join_segments(&settings, &plan, &dir, 2, &out, &Cancel::default(), &mut |_| {}).unwrap();
            let made = Media::probe(&tools, &out).unwrap();
            assert_eq!((made.video.frame_rate.as_str(), made.video.frames), (plan.out_frame_rate().as_str(), Some(24)), "{codec:?}");
            assert_eq!((made.video.pix_fmt.as_str(), made.video.color.space.as_deref()), ("yuv422p10le", Some("bt709")));
            assert!(made.audio.iter().all(|a| a.codec == "pcm_s24le") && !made.audio.is_empty());
            // One pixel of the middle of each frame, as it was put in (times four for 10 bits).
            let raw = tools.ffmpeg().args(["-v", "error", "-i"]).arg(&out).args(["-vf", "crop=2:2", "-f", "rawvideo", "-pix_fmt", "yuv444p10le", "-"]).output().unwrap().stdout;
            for (n, frame) in raw.chunks(24).enumerate() {
                let at = |p: usize| i32::from(u16::from_le_bytes([frame[p * 8], frame[p * 8 + 1]]));
                for (p, want) in shades[n / 12].iter().enumerate() {
                    assert!((at(p) - i32::from(*want) * 4).abs() <= 6, "{codec:?} frame {n} plane {p}: {} for {want}", at(p));
                }
            }
            assert_eq!(raw.len(), 24 * 24);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
