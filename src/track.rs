//! A place painted in a video that follows what was painted, with Meta's SAM 3.1 in the user's
//! own ComfyUI. The painting is on the first frame of the piece to edit; the result is a video
//! as long as that piece, white where the subject is.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::animate;
use crate::comfy::{self, Comfy, TempFiles, with_server};
use crate::job::{Cancel, Progress};
use crate::tools::Tools;
use crate::video_edit::{Choices, V2vBackend, clip_window, frame_count_f64, prepare_clip_args};

pub const MODEL: &str = "sam3.1_multiplex_fp16.safetensors";
/// Maximum long-side pixel resolution for single-frame SAM 3.1 auto-mask segmentation.
pub const MAX_AUTO_MASK_SIDE: u32 = 1024;
/// The followed place is made larger by this part of the picture's height, so that what is new
/// has room at the edges.
const GROW: f64 = 0.02;
/// How wide the pictures of the followed place are that a window shows.
pub const SHOWN_WIDTH: u32 = 320;
/// Smaller than this part of what it was at first, or hidden for longer, it counts as lost.
const LOST_BELOW: f32 = 0.08;
const HIDDEN_FOR: f64 = 0.4;

/// Whether ComfyUI has the model.
pub fn available(comfy: &Comfy) -> bool {
    comfy.models.join("checkpoints").join(MODEL).is_file()
}

/// Where the followed place of an edit is kept: the same video, painting and piece give the same.
pub fn kept_at(dir: &Path, video_print: &str, painted_print: &str, c: &Choices) -> PathBuf {
    let mut h = Sha256::new();
    h.update(format!("{video_print} {painted_print} {:.3} {:.3}", c.start, c.duration));
    let name: String = h.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect();
    dir.join(format!("follow-{name}.mp4"))
}

/// Whether a mask is one of these rather than a picture.
pub fn moves(mask: &Path) -> bool {
    mask.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
}

fn workflow(clip: &str, painted: &str, fps: f32, prefix: &str) -> Value {
    json!({
        "1": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": MODEL}},
        "2": {"class_type": "LoadVideo", "inputs": {"file": clip}},
        "3": {"class_type": "GetVideoComponents", "inputs": {"video": ["2", 0]}},
        "4": {"class_type": "LoadImage", "inputs": {"image": painted}},
        "5": {"class_type": "ImageToMask", "inputs": {"image": ["4", 0], "channel": "red"}},
        "6": {"class_type": "SAM3_VideoTrack", "inputs": {
            "images": ["3", 0], "model": ["1", 0], "initial_mask": ["5", 0],
            "detection_threshold": 0.5, "max_objects": 1, "detect_interval": 1}},
        "7": {"class_type": "SAM3_TrackToMask", "inputs": {"track_data": ["6", 0], "object_indices": ""}},
        "8": {"class_type": "MaskToImage", "inputs": {"mask": ["7", 0]}},
        "9": {"class_type": "CreateVideo", "inputs": {"images": ["8", 0], "fps": fps}},
        "10": {"class_type": "SaveVideo", "inputs": {"video": ["9", 0], "filename_prefix": prefix, "format": "mp4"}},
    })
}

/// Clean black and white, a little larger than what was found.
fn tidy_args(found: &Path, height: u32, to: &Path) -> Vec<String> {
    let times = ((f64::from(height) * GROW).round() as usize).max(2);
    let grow = vec!["dilation"; times].join(",");
    let mut v: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).into();
    v.push(found.display().to_string());
    v.extend(["-vf".into(), format!("format=gray,lut=y='if(gt(val,110),255,0)',{grow},format=yuv420p")]);
    v.extend(["-an", "-c:v", "libx264", "-crf", "8", "-preset", "fast"].map(String::from));
    v.push(to.display().to_string());
    v
}

/// The followed place over time, small, for a window to show and to tell whether it was lost.
#[derive(Debug, Clone)]
pub struct Followed {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    /// How much each pixel may change, by row, for each frame.
    pub frames: Vec<Vec<u8>>,
}

impl Followed {
    pub fn read(tools: &Tools, mask: &Path) -> Result<Followed> {
        let media = crate::media::Media::probe(tools, mask)?;
        let width = SHOWN_WIDTH.min(media.video.width).max(2);
        let height = (u64::from(media.video.height) * u64::from(width) / u64::from(media.video.width.max(1))).max(2) as u32;
        let out = tools
            .ffmpeg()
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
            .arg(mask)
            .args(["-vf", &format!("scale={width}:{height},format=gray"), "-f", "rawvideo", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("starting FFmpeg")?;
        if !out.status.success() {
            bail!("FFmpeg could not read the followed place: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let frames = out.stdout.chunks_exact((width * height) as usize).map(<[u8]>::to_vec).collect();
        Ok(Followed { width, height, fps: media.video.fps as f32, frames })
    }

    /// The frame shown `seconds` into the piece, if it goes on that long.
    pub fn at(&self, seconds: f64) -> Option<&[u8]> {
        let n = (seconds.max(0.0) * f64::from(self.fps) + 0.01) as usize;
        self.frames.get(n).map(Vec::as_slice)
    }

    fn areas(&self) -> Vec<f32> {
        self.frames.iter().map(|f| f.iter().filter(|&&p| p > 127).count() as f32 / f.len().max(1) as f32).collect()
    }

    /// When it lost sight of the subject, in seconds into the piece.
    pub fn lost(&self) -> Option<f64> {
        lost(&self.areas(), self.fps)
    }
}

/// When the subject is gone for good or for a while. Its size at first says how small is too small.
fn lost(areas: &[f32], fps: f32) -> Option<f64> {
    let first = *areas.first()?;
    if first <= 0.0 {
        return Some(0.0);
    }
    let gone = |a: f32| a < first * LOST_BELOW;
    let long = ((HIDDEN_FOR * f64::from(fps)).round() as usize).max(1);
    let mut since = None;
    for (n, &a) in areas.iter().enumerate() {
        match (gone(a), since) {
            (true, None) => since = Some(n),
            (false, _) => since = None,
            _ => {}
        }
        if let Some(s) = since
            && (n + 1 - s >= long || n + 1 == areas.len())
        {
            return Some(s as f64 / f64::from(fps));
        }
    }
    None
}

/// What to tell the user about a lost subject.
pub fn lost_text(at: f64) -> String {
    if at < 0.05 {
        "There is nothing to follow in what you painted. Paint over all of one person, animal or thing on the first frame.".into()
    } else {
        format!("It loses sight of what you painted after {at:.1} s. Choose a shorter piece, or start later.")
    }
}

/// Follows what is `painted` on the first frame of the piece `c` names, and writes where it is to `to`.
#[allow(clippy::too_many_arguments)]
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, video: &Path, painted: &Path, c: &Choices, to: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Followed> {
    if !available(comfy) {
        bail!("To follow what you painted, ComfyUI needs {MODEL} in {}.", comfy.models.join("checkpoints").display());
    }
    let inv = comfy.v2v_inventory();
    let backend = inv.pick(c.backend_id.as_deref()).context("ComfyUI has no model for editing videos.")?;
    let media = crate::media::Media::probe(tools, video)?;
    let (start, duration) = clip_window(c.start, c.duration, media.duration);
    let size = animate::target_size(media.video.width, media.video.height, c.resolution.short_side(), backend.spatial_step());
    let fps = V2vBackend::fps(backend);
    let found = with_server(comfy, scratch, cancel, report, |server, report| {
        report(Progress { stage: "Preparing video clip".into(), ..Progress::default() });
        let key = crate::library::new_key();
        let (clip, mask) = (format!("follow-{key}.mp4"), format!("follow-{key}.png"));
        let (clip_path, mask_path) = (server.input_dir().join(&clip), server.input_dir().join(&mask));
        let mut temp = TempFiles::new();
        temp.push(clip_path.clone());
        temp.push(mask_path.clone());
        ffmpeg(tools, prepare_clip_args(video, start, duration, size, fps, frame_count_f64(duration, fps), &clip_path))?;
        comfy::prepare_png(tools, painted, &mask_path, Some(size), None, false)?;
        server.submit_and_wait(MODEL, workflow(&clip, &mask, fps, &format!("follow-{key}")), "Loading the model that follows", "Following it", cancel, report)
    })?;
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = to.with_extension("partial.mp4");
    let tidied = ffmpeg(tools, tidy_args(&found.path, size.1, &partial));
    let _ = std::fs::remove_file(&found.path);
    let followed = tidied.and_then(|()| Followed::read(tools, &partial));
    if followed.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    let followed = followed?;
    std::fs::rename(&partial, to).with_context(|| format!("renaming {} into place", partial.display()))?;
    Ok(followed)
}

fn image_mask_workflow(image: &str, seed_mask: &str, prefix: &str) -> Value {
    json!({
        "1": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": MODEL}},
        "2": {"class_type": "LoadImage", "inputs": {"image": image}},
        "3": {"class_type": "LoadImage", "inputs": {"image": seed_mask}},
        "4": {"class_type": "ImageToMask", "inputs": {"image": ["3", 0], "channel": "red"}},
        "5": {"class_type": "SAM3_VideoTrack", "inputs": {
            "images": ["2", 0], "model": ["1", 0], "initial_mask": ["4", 0],
            "detection_threshold": 0.5, "max_objects": 1, "detect_interval": 1}},
        "6": {"class_type": "SAM3_TrackToMask", "inputs": {"track_data": ["5", 0], "object_indices": ""}},
        "7": {"class_type": "MaskToImage", "inputs": {"mask": ["6", 0]}},
        "8": {"class_type": "SaveImage", "inputs": {"images": ["7", 0], "filename_prefix": prefix}},
    })
}

/// Converts normalized (`0.0..=1.0`) or pixel `point`/`box` coordinates into clamped pixel
/// bounding bounds `(x0, y0, x1, y1)` inside a `width × height` image.
pub fn resolve_mask_region(width: u32, height: u32, point: Option<[f32; 2]>, bbox: Option<[f32; 4]>) -> Result<(u32, u32, u32, u32)> {
    if width == 0 || height == 0 {
        bail!("image dimensions must be non-zero");
    }
    let to_px = |v: f32, max: u32| -> Result<u32> {
        if !v.is_finite() || v < 0.0 {
            bail!("invalid mask coordinate {v}");
        }
        let px = if v <= 1.0 { (v * max as f32).round() } else { v.round() };
        Ok((px as u32).min(max.saturating_sub(1)))
    };
    if let Some([ax, ay, bx, by]) = bbox {
        let (x0, x1) = (to_px(ax, width)?, to_px(bx, width)?);
        let (y0, y1) = (to_px(ay, height)?, to_px(by, height)?);
        let (lo_x, hi_x) = (x0.min(x1), x0.max(x1).max(x0.min(x1).saturating_add(1)).min(width));
        let (lo_y, hi_y) = (y0.min(y1), y0.max(y1).max(y0.min(y1).saturating_add(1)).min(height));
        return Ok((lo_x, lo_y, hi_x, hi_y));
    }
    if let Some([px, py]) = point {
        let cx = to_px(px, width)?;
        let cy = to_px(py, height)?;
        let r = ((width.min(height) as f32 * 0.03).round() as u32).clamp(4, 32);
        let x0 = cx.saturating_sub(r);
        let y0 = cy.saturating_sub(r);
        let x1 = cx.saturating_add(r).min(width).max(x0.saturating_add(1).min(width));
        let y1 = cy.saturating_add(r).min(height).max(y0.saturating_add(1).min(height));
        return Ok((x0, y0, x1, y1));
    }
    bail!("expected point or box coordinates for auto-mask");
}

fn seed_mask_gray(width: u32, height: u32, point: Option<[f32; 2]>, bbox: Option<[f32; 4]>) -> Result<Vec<u8>> {
    let (x0, y0, x1, y1) = resolve_mask_region(width, height, point, bbox)?;
    let mut buf = vec![0u8; (width as usize).saturating_mul(height as usize)];
    for y in y0..y1 {
        let row = y as usize * width as usize;
        for x in x0..x1 {
            buf[row + x as usize] = 255;
        }
    }
    Ok(buf)
}

fn write_gray_png(tools: &Tools, width: u32, height: u32, gray: &[u8], to: &Path) -> Result<()> {
    use std::io::Write as _;
    let mut child = tools
        .ffmpeg()
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-s",
            &format!("{width}x{height}"),
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-c:v",
            "png",
        ])
        .arg(to)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg for seed mask")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(gray).context("writing seed mask pixels to FFmpeg")?;
    }
    let out = child.wait_with_output().context("waiting for FFmpeg seed mask")?;
    if !out.status.success() {
        bail!("FFmpeg could not build seed mask: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Runs single-frame SAM 3.1 segmentation on `image` using `point` and/or `bbox` prompts,
/// returning a binary grayscale PNG mask (`<= 1024 px` on the longest side).
pub fn segment_image_mask(
    tools: &Tools,
    comfy: &Comfy,
    scratch: &Path,
    image: &Path,
    point: Option<[f32; 2]>,
    bbox: Option<[f32; 4]>,
    cancel: &Cancel,
) -> Result<Vec<u8>> {
    if !available(comfy) {
        bail!("SAM 3.1 auto-mask requires {MODEL} in {}.", comfy.models.join("checkpoints").display());
    }
    let _edit = crate::vram::claim_edit();
    let mut noop = |_: Progress| {};
    let found = with_server(comfy, scratch, cancel, &mut noop, |server, report| {
        let key = crate::library::new_key();
        let img_name = format!("sam-img-{key}.png");
        let seed_name = format!("sam-seed-{key}.png");
        let img_path = server.input_dir().join(&img_name);
        let seed_path = server.input_dir().join(&seed_name);
        let mut temp = TempFiles::new();
        temp.push(img_path.clone());
        temp.push(seed_path.clone());

        // Downscale input to <= 1024 px long side for fast interactive SAM segmentation.
        let scale_vf = format!("scale='min({MAX_AUTO_MASK_SIDE},iw)':'min({MAX_AUTO_MASK_SIDE},ih)':force_original_aspect_ratio=decrease");
        let args = vec![
            "-hide_banner".into(),
            "-nostdin".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            image.display().to_string(),
            "-vf".into(),
            scale_vf,
            "-frames:v".into(),
            "1".into(),
            "-c:v".into(),
            "png".into(),
            img_path.display().to_string(),
        ];
        ffmpeg(tools, args)?;
        let media = crate::media::Media::probe(tools, &img_path)?;
        let gray = seed_mask_gray(media.video.width, media.video.height, point, bbox)?;
        write_gray_png(tools, media.video.width, media.video.height, &gray, &seed_path)?;
        server.submit_and_wait(
            MODEL,
            image_mask_workflow(&img_name, &seed_name, &format!("sam-out-{key}")),
            "Loading SAM 3.1",
            "Segmenting mask",
            cancel,
            report,
        )
    })?;

    let clean_path = scratch.join(format!("sam-clean-{}.png", crate::library::new_key()));
    if let Some(p) = clean_path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let tidy_vf = format!(
        "format=gray,lut=y='if(gt(val,110),255,0)',scale='min({MAX_AUTO_MASK_SIDE},iw)':'min({MAX_AUTO_MASK_SIDE},ih)':force_original_aspect_ratio=decrease"
    );
    let tidy = ffmpeg(
        tools,
        vec![
            "-hide_banner".into(),
            "-nostdin".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            found.path.display().to_string(),
            "-vf".into(),
            tidy_vf,
            "-frames:v".into(),
            "1".into(),
            "-c:v".into(),
            "png".into(),
            clean_path.display().to_string(),
        ],
    );
    let _ = std::fs::remove_file(&found.path);
    tidy?;
    let bytes = std::fs::read(&clean_path).context("reading generated SAM mask PNG");
    let _ = std::fs::remove_file(&clean_path);
    bytes
}

fn ffmpeg(tools: &Tools, args: Vec<String>) -> Result<()> {
    let out = tools.ffmpeg().args(args).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not prepare the clip: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_lost_subject_but_not_a_blink() {
        let steady = vec![0.1; 48];
        assert_eq!(lost(&steady, 16.0), None);
        // Hidden for a quarter of a second, and growing smaller as it goes away.
        let mut blink = steady.clone();
        blink[10..14].fill(0.0);
        blink[30..].fill(0.02);
        assert_eq!(lost(&blink, 16.0), None);
        // Gone for longer, though it comes back.
        let mut away = steady.clone();
        away[16..30].fill(0.0);
        assert_eq!(lost(&away, 16.0), Some(1.0));
        // Out of the picture at the very end.
        let mut left = steady.clone();
        left[46..].fill(0.0);
        assert_eq!(lost(&left, 16.0), Some(2.875));
        assert_eq!(lost(&[0.0; 48], 16.0), Some(0.0));
        assert!(lost_text(0.0).contains("nothing to follow") && lost_text(1.0).contains("1.0 s"));
    }

    #[test]
    fn the_same_painting_of_the_same_piece_is_followed_once() {
        let c = Choices { start: 1.0, prompt: "a red coat".into(), ..Default::default() };
        let at = |c: &Choices, paint: &str| kept_at(Path::new("m"), "video", paint, c);
        assert_eq!(at(&c, "a"), at(&Choices { prompt: "a blue coat".into(), seed: 5, ..c.clone() }, "a"));
        assert_ne!(at(&c, "a"), at(&c, "b"));
        assert_ne!(at(&c, "a"), at(&Choices { start: 1.5, ..c.clone() }, "a"));
        assert!(moves(&at(&c, "a")) && !moves(Path::new("mask.png")));
    }

    #[test]
    fn shows_the_frame_of_the_moment() {
        let f = Followed { width: 1, height: 1, fps: 16.0, frames: (0..48).map(|n| vec![n]).collect() };
        assert_eq!((f.at(0.0), f.at(0.5), f.at(2.95), f.at(3.0)), (Some(&[0u8][..]), Some(&[8u8][..]), Some(&[47u8][..]), None));
    }

    #[test]
    fn single_frame_sam_mask_workflow_and_seed_region_handle_points_and_boxes() {
        let wf = image_mask_workflow("in.png", "seed.png", "sam-out");
        assert_eq!(wf["1"]["inputs"]["ckpt_name"], MODEL);
        assert_eq!(wf["2"]["class_type"], "LoadImage");
        assert_eq!(wf["5"]["class_type"], "SAM3_VideoTrack");
        assert_eq!(wf["8"]["class_type"], "SaveImage");

        // Normalized box.
        let (x0, y0, x1, y1) = resolve_mask_region(100, 100, None, Some([0.2, 0.3, 0.6, 0.8])).unwrap();
        assert_eq!((x0, y0, x1, y1), (20, 30, 60, 80));

        // Pixel point.
        let buf = seed_mask_gray(100, 100, Some([50.0, 50.0]), None).unwrap();
        assert_eq!(buf.len(), 10_000);
        assert_eq!(buf[50 * 100 + 50], 255);
        assert_eq!(buf[0], 0);

        // Missing both point and box or invalid coords fail cleanly.
        assert!(resolve_mask_region(100, 100, None, None).is_err());
        assert!(resolve_mask_region(100, 100, Some([-0.1, 0.5]), None).is_err());
        assert!(resolve_mask_region(100, 100, Some([f32::NAN, 0.5]), None).is_err());
    }
}
