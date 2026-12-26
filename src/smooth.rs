//! Smoother motion: twice the frame rate, by making a frame between every two.
//!
//! The frames are made by a RIFE model in the user's own ComfyUI, before upscaling, so it only
//! has to work at the source's size. ComfyUI's stock nodes hold a whole clip in memory and
//! save it with a slow encoder (23 fps for 1080p here), so the app's server gets a small node
//! of our own (`assets/comfy/upscaler_smooth.py`) that streams frames through FFmpeg instead.
//!
//! The video is done in pieces, each a segment on disk, so a stopped job carries on. A piece
//! also reads the first frame of the next one, so nothing shows where they meet. The segments
//! are joined with the source's sound and subtitles into one file, and that file is upscaled
//! like any other. Where the picture cuts to another scene, or doesn't move, a frame is shown
//! twice rather than blended.

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::comfy::{self, Comfy};
use crate::estimate;
use crate::job::{self, Cancel, Progress, RemoveOnDrop, Settings};
use crate::media::Media;
use crate::options::{Codec, Container, Method, Plan};
use crate::units;

/// The node, put next to the app's own ComfyUI server.
pub const NODE: &str = include_str!("../assets/comfy/upscaler_smooth.py");
const MODEL: &str = "rife_v4.26.safetensors";
const FOLDER: &str = "frame_interpolation";

/// The ComfyUI and model that make the frames.
#[derive(Debug, Clone)]
pub struct Smoother {
    comfy: Comfy,
    model: String,
}

/// Finds them, or says in plain words what is missing.
pub fn find(root: &Path, models: &Path) -> Result<Smoother, String> {
    let comfy = Comfy::find(root, models).map_err(|e| format!("{e:#}"))?;
    if !comfy.root.join("comfy_extras").join("nodes_frame_interpolation.py").is_file() {
        return Err("Your ComfyUI is too old for this. Update it to 0.43 or later.".into());
    }
    let mut found: Vec<String> = [&comfy.models, &comfy.root.join("models")].iter().flat_map(|m| comfy::list_safetensors(&m.join(FOLDER))).filter(|n| n.starts_with("rife")).collect();
    found.sort();
    let model = found.iter().find(|n| *n == MODEL).or(found.last()).cloned();
    match model {
        Some(model) => Ok(Smoother { comfy, model }),
        None => Err(format!("Needs {MODEL} (22.7 MB) in {}. It is on Hugging Face, in Comfy-Org/frame_interpolation.", comfy.models.join(FOLDER).display())),
    }
}

/// Frames per piece: half a minute of video.
fn piece_frames(rate: f64) -> u64 {
    ((rate * 30.0).round() as u64).clamp(300, 1800)
}

/// Rough time to make the frames. Measured on the RTX 5070 Ti: 480 frames in 12.5 s at 1080p
/// and 6.4 s at 720p, and about 10 s to start ComfyUI.
pub fn time(plan: &Plan) -> Duration {
    let px = f64::from(plan.media.video.width) * f64::from(plan.media.video.height);
    Duration::from_secs_f64(10.0 + plan.ai_frame_slots() as f64 * (0.0032 + 11e-9 * px))
}

/// Rough size of the smoothed video at the source's size: a quarter of a bit per pixel.
fn bytes(plan: &Plan) -> u64 {
    let v = &plan.media.video;
    plan.ai_frame_slots() * 2 * u64::from(v.width) * u64::from(v.height) / 32
}

/// A smoothed video, ready to upscale. Its folder stays when the upscaling is stopped, and
/// goes when [`Smoothed::finish`] says it worked.
pub struct Smoothed {
    pub media: Media,
    cleanup: RemoveOnDrop,
}

impl Smoothed {
    pub fn finish(mut self) {
        self.cleanup.finish();
    }
}

/// Names the work folder, by what the smoothed video depends on and nothing else: another
/// output size can use the same one.
fn key(plan: &Plan, model: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    NODE.hash(&mut h);
    model.hash(&mut h);
    plan.media.file_size.hash(&mut h);
    std::fs::metadata(&plan.input).and_then(|m| m.modified()).ok().hash(&mut h);
    Plan { table: None, ..plan.clone() }.smooth_read_args(0, piece_frames(plan.ai_rate())).hash(&mut h);
    plan.choices.colours.mark().hash(&mut h);
    plan.choices.trim_end.map(f64::to_bits).hash(&mut h);
    plan.smooth_write_args(Path::new("out")).hash(&mut h);
    h.finish()
}

struct FreeVramOnDrop;

impl Drop for FreeVramOnDrop {
    fn drop(&mut self) {
        comfy::free_vram();
    }
}

pub fn run(settings: &Settings, plan: &Plan, smoother: &Smoother, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Smoothed> {
    let base = job::ai_work_base(settings.work_dir, plan);
    let job_hash = key(plan, &smoother.model);
    let name = format!("{}{:016x}", job::SEGMENTS_PREFIX, job_hash);
    let work = base.join(&name);
    let smoothed = work.join("smoothed.mkv");
    if !smoothed.is_file() {
        // The pieces and the file they are joined into, then the finished video.
        let need = bytes(plan) * 2 + if job::same_drive(&base, &plan.output) { estimate::estimate(plan).map_or(0, |e| e.bytes) } else { 0 };
        if let Some(free) = job::free_space(&base).filter(|&f| !job::scratch_fits(need, f)) {
            bail!(
                "Smoother motion needs about {} of temporary space for this video, but only {} is free in {}. Free some space, or set work_dir in upscaler.toml to a bigger drive.",
                units::bytes(need),
                units::bytes(free),
                base.display()
            );
        }
    }
    job::remove_stale_work_dirs(&base, &name);
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let cleanup = RemoveOnDrop::resumable(work.clone());
    if !smoothed.is_file() {
        {
            let _free_vram = FreeVramOnDrop;
            make_pieces(settings, plan, smoother, job_hash, &work, cancel, report)?;
        }
        let mut join = plan.clone();
        // The source's sound and subtitles as they are; what the output needs is up to the
        // upscaling after this.
        (join.choices.method, join.choices.container, join.choices.codec) = (Method::Ai, Container::Mkv, Codec::Hevc);
        let made = work.join("smoothed.partial.mkv");
        job::join_segments(settings, &join, &work, plan.ai_frame_slots().div_ceil(piece_frames(plan.ai_rate())), &made, cancel, &mut |_| report(Progress { stage: "Smoothing motion".into(), fraction: Some(1.0), ..Progress::default() }))?;
        std::fs::rename(&made, &smoothed).with_context(|| format!("renaming {}", made.display()))?;
        for f in std::fs::read_dir(&work)?.flatten() {
            if f.file_name().to_string_lossy().starts_with("seg-") {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
    let mut media = Media::probe(settings.tools, &smoothed)?;
    // Matroska rounds times to milliseconds, so the rate read back is a little off.
    let exact = plan.smoothed_media().video;
    (media.video.frame_rate, media.video.fps) = (exact.frame_rate, exact.fps);
    Ok(Smoothed { media, cleanup })
}

fn make_pieces(settings: &Settings, plan: &Plan, smoother: &Smoother, job_hash: u64, work: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let total = plan.ai_frame_slots();
    let piece = piece_frames(plan.ai_rate());
    let file = |k: u64, end: &str| work.join(format!("seg-{k:05}.{end}"));
    let todo: Vec<u64> = (0..total.div_ceil(piece)).filter(|&k| !file(k, "mkv").exists() && !file(k, "empty").exists()).collect();
    if todo.is_empty() {
        return Ok(());
    }
    let resumed = (total.div_ceil(piece) - todo.len() as u64) * piece;
    let deep = plan.media.video.bit_depth > 8;
    let folder = std::env::current_dir().context("the current folder")?;
    let ffmpeg = settings.tools.ffmpeg.display().to_string();
    let program = |args: Vec<String>| std::iter::once(ffmpeg.clone()).chain(args).collect::<Vec<_>>();
    comfy::with_server(&smoother.comfy, &job::scratch_dir(settings.work_dir), cancel, report, |server, report| {
        let started = Instant::now();
        let mut done = 0u64; // in this run
        for (i, &k) in todo.iter().enumerate() {
            let part = file(k, "partial.mkv");
            let id = format!("smooth{}x{job_hash:x}x{k}", std::process::id());
            let order = server.node_dir().join(format!("{id}.json"));
            let what = json!({
                "width": plan.media.video.width, "height": plan.media.video.height, "count": piece, "deep": deep,
                // Paths may be relative to where this program runs.
                "folder": folder,
                "decode": program(plan.smooth_read_args(k * piece, piece + 1)),
                "encode": program(plan.smooth_write_args(&part)),
            });
            std::fs::write(&order, what.to_string()).with_context(|| format!("writing {}", order.display()))?;
            let workflow = json!({
                "1": {"class_type": "FrameInterpolationModelLoader", "inputs": {"model_name": smoother.model}},
                // A number that differs each time, or ComfyUI would skip a piece it remembers.
                "2": {"class_type": "UpscalerSmooth", "inputs": {"interp_model": ["1", 0], "job": id, "run": started.elapsed().as_nanos() as u64 as f64}},
            });
            let result = server.submit_and_wait(&smoother.model, workflow, "Smoothing motion", "Smoothing motion", cancel, &mut |p| {
                let made = done as f64 + f64::from(p.fraction.unwrap_or(0.0)) * piece as f64;
                let fraction = ((resumed as f64 + made) / total as f64).min(1.0);
                let rate = made / started.elapsed().as_secs_f64().max(0.001);
                let left = (total as f64 - resumed as f64 - made).max(0.0);
                report(Progress {
                    stage: "Smoothing motion".into(),
                    fraction: Some(fraction as f32),
                    fps: (made > 0.0).then_some(rate as f32),
                    eta: (made > 0.0).then(|| Duration::from_secs_f64(left / rate)),
                    ..Progress::default()
                });
            });
            let _ = std::fs::remove_file(&order);
            let _ = std::fs::remove_file(order.with_extension("log"));
            let frames = match result {
                // The node answers with how many frames it read.
                Ok(r) => r.path.file_name().and_then(|n| n.to_str()?.parse::<u64>().ok()).context("ComfyUI didn't say how many frames it made")?,
                Err(e) => {
                    remove_when_free(&part);
                    return Err(e);
                }
            };
            if frames == 0 {
                // Past the end of the video (its length is rounded up).
                let _ = std::fs::remove_file(&part);
                std::fs::write(file(k, "empty"), b"")?;
            } else {
                std::fs::rename(&part, file(k, "mkv")).with_context(|| format!("renaming {}", part.display()))?;
                if frames < piece && i + 1 < todo.len() {
                    // Not a reason to stop: there may be more after a gap.
                    tracing::info!(piece = k, frames, "the video is shorter than it says");
                }
            }
            done += piece;
        }
        Ok(())
    })
}

/// ComfyUI takes a moment to stop, and the file can't go before.
fn remove_when_free(file: &Path) {
    let since = Instant::now();
    while file.exists() && std::fs::remove_file(file).is_err() && since.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::options::tests::{media, rtx};
    use crate::options::{Choices, Offer, Quality};

    fn smoother() -> Smoother {
        Smoother { comfy: Comfy { root: PathBuf::new(), python: PathBuf::new(), models: PathBuf::new() }, model: MODEL.into() }
    }

    #[test]
    fn a_preset_gives_each_video_what_fits_it() {
        use crate::look::Grade;
        use crate::options::{AiEngine, Codec, Container, Method, Preferred, Provider, Saved};
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        let full = |w, h| Offer::new(&media(w, h), &rtx(), span).unwrap().with_smoother(Ok(smoother())).with_face_models(true);
        let from = full(854, 480);
        let set = Choices { resolution: 1080, method: Method::Ai, sharp: true, codec: Codec::Hevc, quality: Quality::Maximum, container: Container::Mp4, smooth: true, faces: Some(0.4), trim_end: Some(3.0), colours: Grade { contrast: 15, ..Default::default() }, ..from.recommended };
        let saved = from.to_save(&set);
        // The same again on such a video, but for what is about one video alone.
        assert_eq!(from.choices_saved(&saved), Choices { trim_end: None, ..set });
        assert_eq!(from.choices_saved(&saved).keeping(&set), set);
        assert!(saved.missed(&set).is_empty());
        assert_eq!(saved.describe(), "1080p, AI detail (Sharp), HEVC (H.265), Maximum, MP4, smoother motion, faces 40%, contrast +15");
        // On others whatever is possible, never something that can't be done.
        let hdr = { let mut m = media(1280, 720); m.video.color.transfer = Some("smpte2084".into()); Offer::new(&m, &rtx(), span).unwrap() };
        for (o, want) in [
            (full(1280, 720), vec![]),
            (full(1920, 1080), vec!["the size", "the Sharp style"]),
            (Offer::new(&media(640, 360), &rtx(), None).unwrap(), vec!["AI detail", "smoother motion", "restored faces"]),
            (hdr, vec!["AI detail", "smoother motion", "restored faces", "the colours"]),
        ] {
            for method in [None, Some(Method::Fast), Some(Method::Ai)] {
                for sharp in [None, Some(false), Some(true)] {
                    let s = Saved { method, sharp, ..saved };
                    let c = o.choices_saved(&s);
                    assert!(o.plan(&c, PathBuf::from("o")).is_ok(), "{s:?} on {:?}", o.media.video);
                }
            }
            assert_eq!(saved.missed(&o.choices_saved(&saved)), want);
        }
        // Only the usual settings: as ever.
        let usual = Preferred { codec: Some(Codec::Hevc), ..Default::default() };
        assert_eq!(from.choices_saved(&usual.into()), from.choices_for(&usual));
    }

    #[test]
    fn what_was_set_before_loses_only_what_is_gone() {
        use crate::options::{AiEngine, Method, Provider};
        let offer = || Offer::new(&media(1280, 720), &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        let was = Choices { method: Method::Ai, smooth: true, faces: Some(0.4), ..offer().recommended };
        let again = |o: Offer| o.choices_again(&was).map(|c| (c.smooth, c.faces));
        assert_eq!(again(offer().with_smoother(Ok(smoother())).with_face_models(true)), Some((true, Some(0.4))));
        assert_eq!(again(offer().with_smoother(Ok(smoother()))), Some((true, None)), "the face models are gone, the smoother isn't");
        assert_eq!(again(offer().with_face_models(true)), Some((false, Some(0.4))));
        assert_eq!(again(offer()), Some((false, None)));
    }

    #[test]
    fn the_frame_rate_doubles_and_the_rest_is_done_first() {
        let o = Offer::new(&media(1280, 720), &rtx(), None).unwrap().with_smoother(Ok(smoother()));
        assert!(o.can_smooth().is_ok());
        let c = Choices { smooth: true, trim_start: Some(2.0), trim_end: Some(6.0), ..o.recommended };
        let plan = o.plan(&c, "o.mp4".into()).unwrap();
        let read = plan.smooth_read_args(720, 721).join(" ");
        assert!(read.contains("fps=24000/1001") && read.contains("format=rgb24") && read.ends_with("-frames:v 721 -f rawvideo pipe:1"), "{read}");
        let write = plan.smooth_write_args(Path::new("s.mkv")).join(" ");
        assert!(write.contains("-framerate 48000/1001 -i pipe:0") && write.contains("format=nv12") && write.contains("-c:v hevc_nvenc"), "{write}");

        let after = plan.smoothed(plan.smoothed_media());
        assert!(after.smoother.is_none() && !after.choices.smooth && after.choices.trim_start.is_none() && after.gpu_decode);
        assert_eq!((after.out_frame_rate().as_str(), after.width, after.height), ("48000/1001", plan.width, plan.height));
        assert_eq!(after.trimmed_duration(), Some(4.0));
        let (with, without) = (estimate::estimate(&plan).unwrap(), estimate::estimate(&o.plan(&Choices { smooth: false, ..c }, "o.mp4".into()).unwrap()).unwrap());
        assert!(with.time > without.time + Duration::from_secs(10) && with.bytes > without.bytes);

        // Another output size or quality uses the same smoothed video, another trim doesn't.
        let other = |c: Choices| key(&o.plan(&c, "o.mkv".into()).unwrap(), MODEL);
        assert_eq!(key(&plan, MODEL), other(Choices { resolution: 1440, quality: Quality::Balanced, ..c }));
        assert_ne!(key(&plan, MODEL), other(Choices { trim_end: Some(5.0), ..c }));
        assert_ne!(key(&plan, MODEL), other(Choices { trim_start: None, ..c }));
    }

    #[test]
    fn not_for_video_that_is_big_or_smooth_already_or_hdr() {
        let can = |m: &Media| Offer::new(m, &rtx(), None).unwrap().with_smoother(Ok(smoother())).can_smooth();
        let mut m = media(1920, 1080);
        assert!(can(&m).is_ok());
        assert!(can(&media(2560, 1440)).is_err());
        m.video.fps = 59.94;
        m.video.frame_rate = "60000/1001".into();
        assert!(can(&m).is_err());
        let mut m = media(1920, 1080);
        m.video.color.transfer = Some("smpte2084".into());
        assert!(can(&m).is_err());
        let o = Offer::new(&media(1280, 720), &rtx(), None).unwrap();
        assert!(o.can_smooth().is_err() && o.plan(&Choices { smooth: true, ..o.recommended }, "o.mkv".into()).is_err());
    }
}
