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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::estimate;
use crate::image;
use crate::onnx::{self, Upscaler};
use crate::options::{AiEngine, Method, Plan, Provider};
use crate::picture::{self, AiPicture};
use crate::smooth;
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
    let plan = &plan.with_table()?;
    let partial = partial_path(&plan.output);
    let started = Instant::now();
    tracing::info!(input = %plan.input.display(), output = %plan.output.display(), encoder = plan.encoder_name(), "starting");
    // Smoother motion comes first, into a video of its own that is then upscaled.
    let smoothed = match &plan.smoother {
        Some(smoother) => {
            let upscale = plan.smoothed(plan.smoothed_media());
            let (first, then) = (smooth::time(plan), estimate::estimate(&upscale).map_or(Duration::ZERO, |e| e.time));
            let share = first.as_secs_f32() / (first + then).as_secs_f32();
            let made = smooth::run(settings, plan, smoother, cancel, &mut |p| {
                report(Progress { fraction: p.fraction.map(|f| f * share), eta: p.eta.map(|e| e + then), ..p });
            });
            Some((made?, share))
        }
        None => None,
    };
    let upscale = smoothed.as_ref().map(|(made, _)| plan.smoothed(made.media.clone()));
    let done = smoothed.as_ref().map_or(0.0, |(_, share)| *share);
    let plan = upscale.as_ref().unwrap_or(plan);
    let report: &mut dyn FnMut(Progress) = &mut |p: Progress| report(Progress { fraction: p.fraction.map(|f| done + f * (1.0 - done)), ..p });
    let result = match plan.choices.method {
        Method::Fast => {
            let total = plan.out_frames();
            ffmpeg(settings.tools.ffmpeg().args(plan.fast_args(&partial)), "Upscaling", total, cancel, report)
        }
        Method::Ai => match plan.ai_engine {
            Some(AiEngine::Span(provider)) => ai_span(settings, plan, provider, &partial, cancel, report),
            None => Err(anyhow::anyhow!("no AI runtime was found on this PC")),
        },
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, &plan.output).with_context(|| format!("renaming {} into place", partial.display()))?;
    if let Some((made, _)) = smoothed {
        made.finish();
    }
    tracing::info!(output = %plan.output.display(), seconds = started.elapsed().as_secs(), "done");
    Ok(plan.output.clone())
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

fn make_picture(settings: &Settings, plan: &picture::Plan, preview: bool, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    if let Some(dir) = plan.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let plan = &plan.with_table()?;
    let partial = partial_path(&plan.output);
    let started = Instant::now();
    tracing::info!(input = %plan.input.display(), output = %plan.output.display(), ai = plan.ai(), sharp = plan.sharp(), "starting a picture");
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
                    let mut rgb = run_capture(&mut cmd, None, cancel, "read the picture")?;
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
                    let ai = AiPicture::Pipe(plan.width, plan.height);
                    run_capture(settings.tools.ffmpeg().args(plan.encode_args(Some(&ai), &partial)), Some(rgb), cancel, "write the picture")?;
                } else {
                    report(stage("Upscaling", None));
                    run_capture(settings.tools.ffmpeg().args(plan.encode_args(None, &partial)), None, cancel, "write the picture")?;
                }
            }
            (true, Some(AiEngine::Span(provider))) => {
                let _turn = crate::vram::turn(cancel, report)?;
                crate::vram::claim_picture_ai();
                report(stage("Reading the picture", None));
                let (w, h) = (plan.media.video.width, plan.media.video.height);
                let rgb = run_capture(settings.tools.ffmpeg().args(plan.decode_args()), None, cancel, "read the picture")?;
                let rgb = image::Rgb::new(w, h, rgb).context("FFmpeg read the picture at an unexpected size")?;
                report(stage("Loading the AI model", None));
                let up = picture_ai(provider, plan, onnx::Files::of(settings.tools), &rgb, preview, cancel, &mut |f| report(stage("AI upscaling", Some(f))))?;
                drop(rgb);
                if cancel.is_cancelled() {
                    bail!(Cancelled);
                }
                report(stage("Saving", Some(1.0)));
                let ai = AiPicture::Pipe(up.width, up.height);
                run_capture(settings.tools.ffmpeg().args(plan.encode_args(Some(&ai), &partial)), Some(up.data), cancel, "write the picture")?;
            }
            (true, None) => bail!("no AI runtime was found on this PC"),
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

/// The AI method with SPAN in ONNX Runtime ([`crate::onnx`]): per chunk, one FFmpeg decodes
/// frames onto a pipe as rgb24 on a constant-rate grid, the model turns each into the
/// final-size yuv444p frame on the graphics card, and a second FFmpeg encodes them from a pipe
/// to a segment. No frames touch the disk, so the scratch space is only the finished segments.
/// Finished segments are named for the job (source and settings), so a restarted job carries on
/// from the last completed chunk.
fn ai_span(settings: &Settings, plan: &Plan, provider: Provider, output: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let base = ai_work_base(settings.work_dir, plan);
    check_scratch_space(&base, ai_space_needed(&base, plan))?;
    let model = if plan.sharp() {
        "realesrgan-x4plus"
    } else if plan.use_span2x() {
        "span2x-nomos"
    } else {
        "span4x-nomos"
    };
    let name = format!("{SEGMENTS_PREFIX}{:016x}", job_key(plan, &format!("{model}/{}", provider.label())));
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
    let mut model = Upscaler::open(provider, plan.sharp(), scale, onnx::Output::Yuv, onnx::Files::of(settings.tools), size, plan.ai_out_size())?;
    tracing::info!(provider = provider.label(), scale = ?scale, "AI model loaded");
    let mut faces = match (plan.choices.faces, settings.tools.face.as_ref()) {
        (Some(strength), Some(fm)) if !todo.is_empty() => Some((crate::face::Restorer::open(fm, Some(model.provider), settings.tools.tensorrt_rtx.as_deref())?, strength)),
        _ => None,
    };

    let started = Instant::now();
    let mut upscaled = 0u64; // in this run
    for &k in &todo {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let part = work.join(format!("seg-{k:05}.partial.{ext}"));
        let made = span_chunk(settings.tools, plan, &mut model, &mut faces, k * chunk, chunk, &part, cancel, &mut |n| {
            let done = upscaled + n;
            let fps = (done > 0).then(|| done as f32 / started.elapsed().as_secs_f32());
            report(estimate("AI upscaling", (resumed + done).min(total), Some(total), fps, None));
        })?;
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

/// One chunk through the pipes: frames `first..first + count` decoded, upscaled and encoded to
/// `part`. Returns how many frames there were (fewer than `count` at the end of the video).
#[allow(clippy::too_many_arguments)]
fn span_chunk(
    tools: &Tools,
    plan: &Plan,
    model: &mut Upscaler,
    faces: &mut Option<(crate::face::Restorer, f32)>,
    first: u64,
    count: u64,
    part: &Path,
    cancel: &Cancel,
    tick: &mut dyn FnMut(u64),
) -> Result<u64> {
    let (mw, mh) = plan.ai_out_size();
    let mut dec = tools.ffmpeg().args(plan.pipe_read_args(first, count)).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    let mut enc = match tools.ffmpeg().args(plan.pipe_segment_args(part)).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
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
                let _ = out_free_tx.send(frame);
            }
            Ok(()) // dropping `w` closes the pipe, which ends the encoder
        });
        let mut n = 0u64;
        let mut failed: Option<anyhow::Error> = None;
        for frame in in_rx {
            if cancel.is_cancelled() {
                failed = Some(Cancelled.into());
                break;
            }
            let mut encoder_stopped = false;
            let mut out = loop {
                if cancel.is_cancelled() {
                    failed = Some(Cancelled.into());
                    break Vec::new();
                }
                match out_free_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(buf) => break buf,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        encoder_stopped = true;
                        break Vec::new();
                    }
                }
            };
            if failed.is_some() || encoder_stopped {
                break;
            }
            match model.run_ref_into(&frame, &mut out) {
                Ok(()) => {
                    let _ = free_tx.send(frame);
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
            if let Some((restorer, strength)) = faces.as_mut()
                && let Err(e) = restorer.restore_yuv444_cancellable(&mut out, mw, mh, *strength, cancel)
            {
                failed = Some(e);
                break;
            }
            if out_tx.send(out).is_err() {
                break; // the encoder stopped; its error is reported below
            }
            n += 1;
            if n.is_multiple_of(15) {
                tick(n);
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

/// Names the scratch folder for a job, so a job started again finds its finished segments,
/// and a changed source or setting starts afresh.
fn job_key(plan: &Plan, model: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    plan.input.hash(&mut h);
    plan.media.file_size.hash(&mut h);
    std::fs::metadata(&plan.input).and_then(|m| m.modified()).ok().hash(&mut h);
    model.hash(&mut h);
    plan.use_span2x().hash(&mut h);
    plan.ai_chunk().hash(&mut h);
    plan.pipe_segment_args(Path::new("out")).hash(&mut h);
    // The table's file has another name each time; what is in it counts.
    Plan { table: None, ..plan.clone() }.pipe_read_args(0, 1).hash(&mut h);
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
             Free some space, set work_dir in upscaler.toml to a bigger drive, or use the Fast method.",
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
