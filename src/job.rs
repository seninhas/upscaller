//! Running a [`Plan`]: FFmpeg (and Real-ESRGAN for the AI method), with progress reports and
//! cancellation, leaving either a finished output or nothing.
//!
//! Output is written to `<name>.partial.<ext>` and renamed when everything has succeeded, so
//! a crash, a cancel or a full disk never leaves a file that looks finished.
//!
//! No async runtime: each external program runs as a child process and this thread reads its
//! `-progress` lines. Cancelling kills the child and removes what it wrote.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::options::{Method, Plan, ai_scratch_bytes};
use crate::tools::{self, Tools};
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
}

#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// `out.mkv` → `out.partial.mkv`.
pub fn partial_path(output: &Path) -> PathBuf {
    let ext = output.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    output.with_extension(format!("partial.{ext}"))
}

pub struct Settings<'a> {
    pub tools: &'a Tools,
    pub realesrgan_model: &'a str,
    /// Where the AI method keeps frames. Empty: the system temp folder.
    pub work_dir: &'a Path,
}

pub fn run(settings: &Settings, plan: &Plan, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    // Windows would otherwise sleep after its idle timeout and kill a long job. The request
    // belongs to this thread and ends when `_awake` is dropped, i.e. when the job does.
    let _awake = keepawake::Builder::default().idle(true).reason("Upscaling a video").app_name("Video Upscaler").create();
    if let Err(e) = &_awake {
        tracing::warn!("could not keep the PC awake during the job: {e}");
    }
    if let Some(dir) = plan.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let partial = partial_path(&plan.output);
    let started = Instant::now();
    tracing::info!(input = %plan.input.display(), output = %plan.output.display(), encoder = plan.encoder_name(), "starting");
    let result = match plan.choices.method {
        Method::Fast => {
            let total = plan.media.video.frames;
            ffmpeg(settings.tools.ffmpeg().args(plan.fast_args(&partial)), "Upscaling", total, cancel, report)
        }
        Method::Ai => ai(settings, plan, &partial, cancel, report),
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, &plan.output).with_context(|| format!("renaming {} into place", partial.display()))?;
    tracing::info!(output = %plan.output.display(), seconds = started.elapsed().as_secs(), "done");
    Ok(plan.output.clone())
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
fn ffmpeg(cmd: &mut Command, stage: &str, total: Option<u64>, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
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

fn count_files(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map(|d| d.flatten().count() as u64).unwrap_or(0)
}

/// Decode to PNGs, upscale them with Real-ESRGAN, encode them back with the source's audio
/// and subtitles. Step 1 evens out a variable frame rate (see `Plan::extract_args`), so the
/// output is constant-rate at the source's average rate and stays in step with the audio.
fn ai(settings: &Settings, plan: &Plan, output: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let esrgan = settings.tools.realesrgan.as_ref().context("Real-ESRGAN is not installed")?;
    let base = scratch_dir(settings.work_dir);
    check_scratch_space(&base, ai_scratch_bytes(&plan.media, plan.esrgan_factor))?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let work = base.join(format!("video-upscaler-{}-{stamp}", std::process::id()));
    let (frames, upscaled) = (work.join("in"), work.join("out"));
    std::fs::create_dir_all(&frames).and_then(|()| std::fs::create_dir_all(&upscaled)).with_context(|| format!("creating {}", work.display()))?;
    let _cleanup = RemoveOnDrop(work);

    let total = plan.media.video.frames;
    ffmpeg(settings.tools.ffmpeg().args(plan.extract_args(&frames)), "Reading frames (step 1 of 3)", total, cancel, report)?;
    let count = count_files(&frames);
    if count == 0 {
        bail!("no frames came out of the video");
    }

    // Real-ESRGAN prints no usable progress, so count the files it has written.
    let mut child = tools::command(esrgan)
        .args(plan.esrgan_args(&frames, &upscaled, settings.realesrgan_model))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", esrgan.display()))?;
    let started = Instant::now();
    let stage = "AI upscaling (step 2 of 3)";
    loop {
        if cancel.is_cancelled() {
            kill(&mut child);
            return Err(Cancelled.into());
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!("Real-ESRGAN stopped with an error ({status}). Is the models folder next to it?");
            }
            break;
        }
        let done = count_files(&upscaled);
        let fps = (done > 0).then(|| done as f32 / started.elapsed().as_secs_f32());
        report(estimate(stage, done, Some(count), fps, None));
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = std::fs::remove_dir_all(&frames); // half the disk back before encoding

    ffmpeg(settings.tools.ffmpeg().args(plan.encode_args(&upscaled, output)), "Encoding (step 3 of 3)", Some(count), cancel, report)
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

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(dir = %self.0.display(), error = %e, "could not remove the scratch folder");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_files_keep_their_container() {
        assert_eq!(partial_path(Path::new("out/a (upscaled 3840x2160).mkv")), Path::new("out/a (upscaled 3840x2160).partial.mkv"));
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
}
