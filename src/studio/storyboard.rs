//! Seamless clip extension and multi-shot storyboards via chained Wan 2.2 generation.
//!
//! Runs shots sequentially on the shared kept-alive ComfyUI server (so Wan 2.2 stays hot in
//! VRAM across shots with zero reload), extracting each shot's exact final frame as the next
//! shot's starting frame and joining every segment with FFmpeg while dropping the duplicate
//! boundary frame 0 on continuations.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::comfy::{Comfy, Lora, TempFiles};
use crate::job::{Cancel, Cancelled, Progress};
use crate::tools::Tools;
use crate::{animate, create, video_edit};

/// Maximum number of chained shots in a single storyboard.
pub const MAX_SHOTS: usize = 8;

fn default_negative() -> String {
    animate::DEFAULT_NEGATIVE.into()
}

fn default_shape() -> create::Shape {
    create::Shape::Wide
}

fn default_seed() -> u64 {
    42
}

/// One shot in a multi-shot storyboard or clip extension.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Shot {
    pub prompt: String,
    #[serde(default)]
    pub length: animate::Length,
    #[serde(default)]
    pub end_frame: Option<PathBuf>,
}

/// User choices for a seamless clip extension (`prepend_clip.is_some()`) or multi-shot storyboard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoryboardChoices {
    pub shots: Vec<Shot>,
    #[serde(default = "default_negative")]
    pub negative_prompt: String,
    #[serde(default = "default_shape")]
    pub shape: create::Shape,
    #[serde(default)]
    pub resolution: animate::Resolution,
    #[serde(default)]
    pub quality: animate::Quality,
    #[serde(default = "default_seed")]
    pub seed: u64,
    #[serde(default)]
    pub lora: Option<Lora>,
    #[serde(default)]
    pub backend_id: Option<String>,
    /// Optional existing clip to prepend seamlessly ahead of Shot 1 (used by 1-click EXTEND).
    #[serde(default)]
    pub prepend_clip: Option<PathBuf>,
}

impl Default for StoryboardChoices {
    fn default() -> Self {
        Self {
            shots: Vec::new(),
            negative_prompt: default_negative(),
            shape: default_shape(),
            resolution: animate::Resolution::default(),
            quality: animate::Quality::default(),
            seed: default_seed(),
            lora: None,
            backend_id: None,
            prepend_clip: None,
        }
    }
}

impl StoryboardChoices {
    /// Total requested generation duration across all shots (excluding any prepended clip).
    pub fn total_seconds(&self) -> u32 {
        self.shots.iter().map(|s| s.length.seconds()).sum()
    }

    /// Joins every non-empty shot prompt for gallery titles, search, and content checks.
    pub fn joined_prompts(&self) -> String {
        self.shots
            .iter()
            .map(|s| s.prompt.trim())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// Checks shot count, non-empty prompts, and existence of any referenced files.
    pub fn validate(&self) -> Result<()> {
        if self.shots.is_empty() {
            bail!("Add at least one shot first.");
        }
        if self.shots.len() > MAX_SHOTS {
            bail!("A storyboard can have at most {MAX_SHOTS} shots.");
        }
        for (idx, shot) in self.shots.iter().enumerate() {
            if shot.prompt.trim().is_empty() {
                bail!("Shot {} needs a prompt.", idx + 1);
            }
            if let Some(end) = &shot.end_frame
                && !end.is_file()
            {
                bail!("End-frame picture {} for shot {} does not exist.", end.display(), idx + 1);
            }
        }
        if let Some(clip) = &self.prepend_clip
            && !clip.is_file()
        {
            bail!("Clip {} does not exist.", clip.display());
        }
        Ok(())
    }
}

/// Clamps/falls back frame rate to `1.0..=120.0` (matching `cut.rs`) so VFR containers don't
/// explode into absurd frame rates.
fn safe_fps(fps: f64) -> f64 {
    if fps.is_finite() && (1.0..=120.0).contains(&fps) { fps } else { 16.0 }
}

/// Computes even display-aspect `(width, height)` taking non-square SAR and rotation into account.
fn display_size(media: &crate::media::Media) -> (u32, u32) {
    let mut w = f64::from(media.video.width);
    let mut h = f64::from(media.video.height);
    if let Some((n, d)) = media
        .video
        .pixel_aspect
        .as_deref()
        .and_then(|p| p.split_once('/'))
        .and_then(|(n, d)| Some((n.parse::<f64>().ok()?, d.parse::<f64>().ok()?)))
        .filter(|&(n, d)| n > 0.0 && d > 0.0)
    {
        if media.video.rotated {
            h *= n / d;
        } else {
            w *= n / d;
        }
    }
    ((w.round() as u32).max(2) & !1, (h.round() as u32).max(2) & !1)
}

/// Builds FFmpeg arguments to seamlessly concatenate `segments` into `out`, dropping the duplicate
/// boundary frame 0 on every continuation shot (`drop_first_frame == true`), normalizing SAR, frame
/// size and frame rate across segments, and optionally preserving/padding audio from segment 0.
pub fn join_shots_args(
    segments: &[(&Path, bool)],
    (width, height): (u32, u32),
    fps: f32,
    first_has_audio: bool,
    total_duration: f64,
    use_nvenc: bool,
    out: &Path,
) -> Vec<String> {
    let (width, height) = (width.max(2) & !1, height.max(2) & !1);
    let fps = safe_fps(f64::from(fps)) as f32;
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-progress", "pipe:1"].map(String::from).into();
    for (path, _) in segments {
        args.extend(["-i".into(), path.display().to_string()]);
    }

    let mut filter = String::new();
    let mut concat_inputs = String::new();
    for (i, &(_, drop_first_frame)) in segments.iter().enumerate() {
        if drop_first_frame {
            filter.push_str(&format!(
                "[{i}:v]trim=start_frame=1,setpts=PTS-STARTPTS,scale=trunc(iw*sar/2)*2:ih,setsar=1,scale={width}:{height}:flags=lanczos:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,fps={fps:.4},setsar=1,format=yuv420p[v{i}];"
            ));
        } else {
            filter.push_str(&format!(
                "[{i}:v]scale=trunc(iw*sar/2)*2:ih,setsar=1,scale={width}:{height}:flags=lanczos:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,fps={fps:.4},setpts=PTS-STARTPTS,setsar=1,format=yuv420p[v{i}];"
            ));
        }
        concat_inputs.push_str(&format!("[v{i}]"));
    }
    filter.push_str(&format!("{concat_inputs}concat=n={}:v=1:a=0[vout]", segments.len()));
    if first_has_audio {
        filter.push_str(&format!(";[0:a]apad=whole_dur={total_duration:.3}[aout]"));
    }

    args.extend(["-filter_complex".into(), filter, "-map".into(), "[vout]".into()]);
    if first_has_audio {
        args.extend(["-map".into(), "[aout]".into()]);
    }
    if use_nvenc {
        args.extend(["-c:v", "h264_nvenc", "-preset", "p5", "-cq", "19", "-rc", "vbr", "-b:v", "0"].map(String::from));
    } else {
        args.extend(["-c:v", "libx264", "-crf", "17", "-preset", "medium"].map(String::from));
    }
    if first_has_audio {
        args.extend(["-c:a", "aac", "-b:a", "192k", "-shortest"].map(String::from));
    } else {
        args.push("-an".into());
    }
    args.extend(["-movflags".into(), "+faststart".into(), out.display().to_string()]);
    args
}

/// Finished multi-shot storyboard or extended clip in the scratch folder.
#[derive(Debug, Clone)]
pub struct StoryboardOut {
    pub path: PathBuf,
    pub model: String,
    pub warning: Option<String>,
}

/// Runs all storyboard shots sequentially on the hot ComfyUI server and seamlessly joins them
/// (along with any `prepend_clip`) into a scratch `.mp4`.
pub fn run(
    tools: &Tools,
    comfy: &Comfy,
    scratch: &Path,
    source: Option<&Path>,
    choices: &StoryboardChoices,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<StoryboardOut> {
    choices.validate()?;
    if let Some(src) = source
        && !src.is_file()
    {
        bail!("Starting picture {} does not exist.", src.display());
    }
    crate::comfy::check_lora(comfy, choices.lora.as_ref())?;

    let starts_from_t2v = choices.prepend_clip.is_none() && source.is_none();
    let needs_i2v = !starts_from_t2v || choices.shots.len() > 1;
    if starts_from_t2v && comfy.clip_models().is_empty() {
        bail!("None of the video models in ComfyUI can make a clip from a description alone. Wan 2.2 Fun VACE or TI2V-5B can.");
    }
    if needs_i2v {
        let inv = comfy.wan_inventory();
        if inv.pick(choices.backend_id.as_deref()).is_none() {
            bail!("Wan 2.2 I2V models missing in {}: {}", comfy.models.display(), inv.missing.join("; "));
        }
    }

    std::fs::create_dir_all(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let mut temp = TempFiles::new();
    let will_join = choices.shots.len() > 1 || choices.prepend_clip.is_some();

    let mut segments: Vec<(PathBuf, bool)> = Vec::with_capacity(choices.shots.len() + usize::from(choices.prepend_clip.is_some()));
    let mut current_start: Option<PathBuf> = if let Some(prepend) = &choices.prepend_clip {
        segments.push((prepend.clone(), false));
        let frame = scratch.join(format!("sb-frame-0-{}.png", crate::library::new_key()));
        temp.push(frame.clone());
        report(Progress { stage: "Extracting last frame".into(), fraction: Some(0.0), ..Progress::default() });
        video_edit::extract_last_frame(tools, prepend, &frame)?;
        Some(frame)
    } else {
        source.map(Path::to_path_buf)
    };

    let total_shots = choices.shots.len();
    let mut model_label = String::new();
    let mut warnings: Vec<String> = Vec::new();

    for (idx, shot) in choices.shots.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let shot_num = idx + 1;
        let shot_seed = choices.seed.wrapping_add(idx as u64);
        let mut shot_report = |p: Progress| {
            let frac = (idx as f32 + p.fraction.unwrap_or(0.0).clamp(0.0, 1.0)) / total_shots as f32;
            let stage = if p.stage.is_empty() {
                format!("Shot {shot_num} of {total_shots}")
            } else {
                format!("Shot {shot_num} of {total_shots}: {}", p.stage)
            };
            report(Progress { stage, fraction: Some(frac), ..p });
        };

        let seg_path = if let Some(start_img) = &current_start {
            let anim = animate::Choices {
                prompt: shot.prompt.clone(),
                negative_prompt: choices.negative_prompt.clone(),
                length: shot.length,
                resolution: choices.resolution,
                quality: choices.quality,
                seed: shot_seed,
                end_frame: shot.end_frame.clone(),
                lora: choices.lora.clone(),
                backend_id: choices.backend_id.clone(),
                from: None,
                ..Default::default()
            };
            let made = animate::run(tools, comfy, scratch, start_img, &anim, cancel, &mut shot_report)?;
            model_label = made.backend_label;
            if let Some(w) = made.warning {
                warnings.push(w);
            }
            made.path
        } else {
            let clip = create::ClipChoices {
                prompt: shot.prompt.clone(),
                negative_prompt: choices.negative_prompt.clone(),
                shape: choices.shape,
                length: shot.length,
                resolution: choices.resolution,
                quality: choices.quality,
                seed: shot_seed,
                lora: choices.lora.clone(),
                model: choices.backend_id.clone(),
                ..Default::default()
            };
            let made = create::clip(comfy, scratch, &clip, cancel, &mut shot_report)?;
            model_label = made.model;
            if let Some(w) = made.warning {
                warnings.push(w);
            }
            made.path
        };

        if will_join {
            temp.push(seg_path.clone());
        }
        let drop_first = !segments.is_empty();
        segments.push((seg_path.clone(), drop_first));

        if idx + 1 < total_shots {
            let next_frame = scratch.join(format!("sb-frame-{shot_num}-{}.png", crate::library::new_key()));
            temp.push(next_frame.clone());
            video_edit::extract_last_frame(tools, &seg_path, &next_frame)?;
            current_start = Some(next_frame);
        }
    }

    warnings.dedup();
    let warning = (!warnings.is_empty()).then(|| warnings.join(" "));

    if segments.len() == 1 {
        let path = segments.into_iter().next().context("no storyboard segment produced")?.0;
        return Ok(StoryboardOut { path, model: model_label, warning });
    }

    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }

    let first_media = crate::media::Media::probe(tools, &segments[0].0)?;
    let size = display_size(&first_media);
    let fps = safe_fps(first_media.video.fps) as f32;
    let first_has_audio = !first_media.audio.is_empty();
    let mut total_duration = first_media.duration.unwrap_or(0.0);
    for (path, drop_first) in segments.iter().skip(1) {
        let d = crate::media::Media::probe(tools, path).ok().and_then(|m| m.duration).unwrap_or(0.0);
        total_duration += if *drop_first { (d - 1.0 / f64::from(fps)).max(0.0) } else { d };
    }
    let total_frames = (total_duration > 0.0).then(|| (total_duration * f64::from(fps)).round().max(1.0) as u64);

    let out = scratch.join(format!("storyboard-{}.mp4", crate::library::new_key()));
    let partial = crate::job::partial_path(&out);
    let seg_refs: Vec<(&Path, bool)> = segments.iter().map(|(p, d)| (p.as_path(), *d)).collect();
    let run_join = |use_nvenc: bool, report: &mut dyn FnMut(Progress)| -> Result<()> {
        let args = join_shots_args(&seg_refs, size, fps, first_has_audio, total_duration, use_nvenc, &partial);
        crate::job::ffmpeg(tools.ffmpeg().args(args), "Joining shots", total_frames, cancel, report)
    };

    let res = if video_edit::has_h264_nvenc(tools) {
        match run_join(true, report) {
            Ok(()) => Ok(()),
            Err(e) if e.is::<Cancelled>() => Err(e),
            Err(e) => {
                tracing::warn!("h264_nvenc storyboard join failed ({e:#}); falling back to libx264");
                let _ = std::fs::remove_file(&partial);
                run_join(false, report)
            }
        }
    } else {
        run_join(false, report)
    };
    if let Err(e) = res {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&partial, &out) {
        let _ = std::fs::remove_file(&partial);
        return Err(e).with_context(|| format!("renaming {} into place", partial.display()));
    }
    Ok(StoryboardOut { path: out, model: model_label, warning })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_shots_args_drops_boundary_frame_on_continuations_and_preserves_audio() {
        let segs = [(Path::new("orig.mp4"), false), (Path::new("shot1.mp4"), true), (Path::new("shot2.mp4"), true)];
        let with_audio = join_shots_args(&segs, (848, 480), 16.0, true, 9.0, false, Path::new("out.mp4")).join(" ");
        assert!(with_audio.contains("[0:v]scale=trunc(iw*sar/2)*2:ih,setsar=1,scale=848:480"), "{with_audio}");
        assert!(!with_audio.contains("[0:v]trim=start_frame=1"), "{with_audio}");
        assert!(with_audio.contains("[1:v]trim=start_frame=1,setpts=PTS-STARTPTS,scale=trunc(iw*sar/2)*2:ih,setsar=1,scale=848:480"), "{with_audio}");
        assert!(with_audio.contains("[2:v]trim=start_frame=1,setpts=PTS-STARTPTS,scale=trunc(iw*sar/2)*2:ih,setsar=1,scale=848:480"), "{with_audio}");
        assert!(with_audio.contains("[v0][v1][v2]concat=n=3:v=1:a=0[vout]"), "{with_audio}");
        assert!(with_audio.contains("[0:a]apad=whole_dur=9.000[aout]"), "{with_audio}");
        assert!(with_audio.contains("-map [vout] -map [aout]"), "{with_audio}");
        assert!(with_audio.contains("-c:v libx264 -crf 17 -preset medium"), "{with_audio}");
        assert!(with_audio.contains("-movflags +faststart"), "{with_audio}");

        // Odd sizes round down to even and unbounded VFR fps falls back to 16.0.
        let vfr_odd = join_shots_args(&segs[..2], (849, 481), 1000.0, false, 6.0, false, Path::new("out.mp4")).join(" ");
        assert!(vfr_odd.contains("scale=848:480") && vfr_odd.contains("fps=16.0000"), "{vfr_odd}");
        // Non-square SAR (DVD 720x480 @ 8:9) computes display aspect 640x480.
        let dvd = crate::media::Media::parse(br#"{"streams":[{"codec_type":"video","codec_name":"mpeg2video","width":720,"height":480,"pix_fmt":"yuv420p","sample_aspect_ratio":"8:9","avg_frame_rate":"30/1"}]}"#).unwrap();
        assert_eq!(display_size(&dvd), (640, 480));

        let nvenc_silent = join_shots_args(&segs[..2], (1280, 720), 24.0, false, 6.0, true, Path::new("out.mp4")).join(" ");
        assert!(nvenc_silent.contains("concat=n=2:v=1:a=0[vout]"), "{nvenc_silent}");
        assert!(!nvenc_silent.contains("apad"), "{nvenc_silent}");
        assert!(nvenc_silent.contains("-an"), "{nvenc_silent}");
        assert!(nvenc_silent.contains("-c:v h264_nvenc"), "{nvenc_silent}");
    }

    #[test]
    fn storyboard_validation_and_serde_round_trip() {
        let empty = StoryboardChoices::default();
        assert!(empty.validate().is_err());

        let too_many = StoryboardChoices {
            shots: (0..=MAX_SHOTS).map(|i| Shot { prompt: format!("shot {i}"), ..Default::default() }).collect(),
            ..Default::default()
        };
        assert!(too_many.validate().is_err());

        let blank_shot = StoryboardChoices {
            shots: vec![Shot { prompt: "sunrise".into(), ..Default::default() }, Shot { prompt: "   ".into(), ..Default::default() }],
            ..Default::default()
        };
        assert!(blank_shot.validate().is_err());

        let missing_prepend = StoryboardChoices {
            shots: vec![Shot { prompt: "continue camera pan".into(), ..Default::default() }],
            prepend_clip: Some(PathBuf::from("nonexistent-clip-xyz.mp4")),
            ..Default::default()
        };
        assert!(missing_prepend.validate().is_err());

        let valid = StoryboardChoices {
            shots: vec![
                Shot { prompt: "dawn breaks over snowy mountains".into(), length: animate::Length::S3, end_frame: None },
                Shot { prompt: "camera glides down into the misty pine valley".into(), length: animate::Length::S5, end_frame: None },
            ],
            shape: create::Shape::Tall,
            resolution: animate::Resolution::P720,
            quality: animate::Quality::Best,
            seed: 123,
            lora: Some(Lora { name: "cinematic.safetensors".into(), strength: 0.75 }),
            ..Default::default()
        };
        valid.validate().unwrap();
        assert_eq!(valid.total_seconds(), 8);
        assert_eq!(valid.joined_prompts(), "dawn breaks over snowy mountains · camera glides down into the misty pine valley");

        let json = serde_json::to_string(&valid).unwrap();
        let back: StoryboardChoices = serde_json::from_str(&json).unwrap();
        assert_eq!(back, valid);

        // Minimal JSON uses defaults for negative prompt, shape, resolution, quality, and seed.
        let minimal: StoryboardChoices = serde_json::from_str(r#"{"shots":[{"prompt":"ocean waves"}]}"#).unwrap();
        assert_eq!(minimal.seed, 42);
        assert_eq!(minimal.shape, create::Shape::Wide);
        assert_eq!(minimal.negative_prompt, animate::DEFAULT_NEGATIVE);
        assert_eq!(minimal.total_seconds(), 3);
    }
}
