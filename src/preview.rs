//! Single frames for the window app: thumbnails, and a before/after still of one moment.
//!
//! FFmpeg writes raw RGBA to a pipe, so no image decoding is needed here. The after picture
//! is made the way the job makes it, except that the fast method's Lanczos scale runs on the
//! CPU (the same filter as CUDA's, give or take rounding), and the picture is not encoded:
//! it shows what the scaling does, not what compression adds.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::job::{Cancel, Cancelled};
use crate::media::{Dynamic, Media};
use crate::onnx;
use crate::options::{AiEngine, Method, Plan, Provider, fit};
use crate::tools::{self, Tools};

/// An 8-bit RGBA picture, row by row.
#[derive(Clone)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture({} × {})", self.width, self.height)
    }
}

/// Filters that turn a frame of `media` into full-range RGB for showing on screen: tone
/// mapping for HDR (a plain SDR look, not a faithful one), deinterlacing when asked.
fn to_screen(media: &Media, deinterlace: bool) -> String {
    let mut f = Vec::new();
    if deinterlace {
        f.push("bwdif=mode=send_frame".to_string());
    }
    if media.dynamic() != Dynamic::Sdr {
        f.push("zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p".into());
    }
    f.join(",")
}

fn matrix(media: &Media) -> &'static str {
    match media.video.color.space.as_deref() {
        Some("bt470bg" | "smpte170m") => "bt601",
        Some("bt2020nc" | "bt2020c") if media.dynamic() == Dynamic::Sdr => "bt2020",
        _ if media.short_side() < 720 && media.video.color.space.is_none() => "bt601",
        _ => "bt709",
    }
}

/// Seconds into the video for a fraction of its length, kept off the very end.
pub fn moment(media: &Media, fraction: f64) -> f64 {
    let d = media.duration.unwrap_or(0.0);
    (d * fraction.clamp(0.0, 1.0)).min((d - 0.5).max(0.0))
}

fn run_raw(mut cmd: Command, width: u32, height: u32) -> Result<Picture> {
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    let need = width as usize * height as usize * 4;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not read a frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgba = out.stdout;
    rgba.truncate(need);
    Ok(Picture { width, height, rgba })
}

/// One frame of `input` at `at` seconds through `filter`, scaled to `width` × `height`.
fn grab(tools: &Tools, input: &Path, at: f64, filter: &str, scale: &str, width: u32, height: u32) -> Result<Picture> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    // A seek, even to 0, leaves FFmpeg with no frame from a JPEG.
    if at > 0.0 {
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    cmd.arg("-i").arg(input);
    let mut vf = filter.to_string();
    if !vf.is_empty() {
        vf.push(',');
    }
    vf.push_str(&format!("{scale},format=rgba"));
    cmd.args(["-map", "0:v:0", "-frames:v", "1", "-vf", &vf, "-f", "rawvideo", "pipe:1"]);
    run_raw(cmd, width, height)
}

/// A small picture of the video at a tenth of its length, fitting in `max_w` × `max_h`.
pub fn thumbnail(tools: &Tools, media: &Media, max_w: u32, max_h: u32) -> Result<Picture> {
    let (w, h) = (media.video.width.max(1), media.video.height.max(1));
    let k = (f64::from(max_w) / f64::from(w)).min(f64::from(max_h) / f64::from(h));
    let (tw, th) = (((f64::from(w) * k) as u32).max(2) & !1, ((f64::from(h) * k) as u32).max(2) & !1);
    let scale = format!("scale={tw}:{th}:flags=bilinear:in_color_matrix={}:out_range=full", matrix(media));
    grab(tools, &media.path, moment(media, 0.1), &to_screen(media, media.video.interlaced), &scale, tw, th)
}

/// The source frame at `at` seconds, at its own size.
pub fn before(tools: &Tools, plan: &Plan, at: f64) -> Result<Picture> {
    let m = &plan.media;
    let scale = format!("scale={}:{}:in_color_matrix={}:out_range=full", m.video.width, m.video.height, matrix(m));
    grab(tools, &m.path, at, &to_screen(m, plan.choices.deinterlace), &scale, m.video.width, m.video.height)
}

/// One frame through SPAN, exactly as the job does it: the same RGB conversion, the same
/// model, then shown from the yuv444p it returns.
fn after_span(tools: &Tools, plan: &Plan, at: f64, provider: Provider) -> Result<Picture> {
    let m = &plan.media;
    let (sw, sh) = (m.video.width, m.video.height);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss", &format!("{at:.3}"), "-i"]);
    cmd.arg(&m.path);
    let deint = if plan.choices.deinterlace { "bwdif=mode=send_frame," } else { "" };
    let vf = format!("{}{deint}scale=in_color_matrix={}:out_range=full,format=rgb24", plan.clean_filter(), plan.source_matrix());
    cmd.args(["-map", "0:v:0", "-frames:v", "1", "-vf", &vf, "-f", "rawvideo", "pipe:1"]);
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    let need = sw as usize * sh as usize * 3;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not read a frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgb = out.stdout;
    rgb.truncate(need);
    let (mw, mh) = plan.ai_out_size();
    let scale = if plan.use_span2x() { onnx::SpanScale::X2 } else { onnx::SpanScale::X4 };
    // The model stays open between previews: moving along the video asks for one frame after
    // another with the same settings.
    let yuv = onnx::with_preview_model(provider, plan.sharp(), scale, onnx::Files::of(tools), (sw, sh), (mw, mh), |model| model.run_ref(&rgb))?;
    if (mw, mh) == (plan.width, plan.height) {
        return Ok(Picture { width: plan.width, height: plan.height, rgba: onnx::yuv444_to_rgba(&yuv, plan.width, plan.height) });
    }
    // Sharp gives 4x frames; resized to the output size as the job's encoder does.
    resize_yuv(tools, &yuv, (mw, mh), (plan.width, plan.height))
}

/// A yuv444p frame (BT.709, limited range) resized with Lanczos, as RGBA.
fn resize_yuv(tools: &Tools, yuv: &[u8], (w, h): (u32, u32), (ow, oh): (u32, u32)) -> Result<Picture> {
    use std::io::Write;
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "yuv444p", "-s", &format!("{w}x{h}"), "-i", "pipe:0"]);
    cmd.args(["-vf", &format!("scale={ow}:{oh}:flags=lanczos:in_color_matrix=bt709:out_range=full,format=rgba"), "-f", "rawvideo", "pipe:1"]);
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    let mut stdin = child.stdin.take().context("FFmpeg's input")?;
    let frame = yuv.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&frame));
    let out = child.wait_with_output().context("running FFmpeg")?;
    let _ = writer.join();
    let need = ow as usize * oh as usize * 4;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not resize the frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgba = out.stdout;
    rgba.truncate(need);
    Ok(Picture { width: ow, height: oh, rgba })
}

/// The same frame upscaled with `plan`'s method, at the output size. For the AI method,
/// Real-ESRGAN runs on that one frame in a folder under `scratch`.
pub fn after(tools: &Tools, plan: &Plan, at: f64, model: &str, scratch: &Path, cancel: &Cancel) -> Result<Picture> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let m = &plan.media;
    let (w, h) = (plan.width, plan.height);
    let lanczos = format!("scale={w}:{h}:flags=lanczos:in_color_matrix={}:out_range=full", matrix(m));
    if plan.choices.method == Method::Fast {
        let clean = plan.clean_filter();
        let filter = format!("{clean}{}", to_screen(m, plan.choices.deinterlace));
        return grab(tools, &m.path, at, filter.trim_end_matches(','), &lanczos, w, h);
    }
    crate::vram::claim_picture_ai();
    if let Some(AiEngine::Span(provider)) = plan.ai_engine {
        return after_span(tools, plan, at, provider);
    }
    let esrgan = tools.realesrgan.as_ref().context("Real-ESRGAN is not installed")?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = scratch.join(format!("video-upscaler-preview-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let result = (|| {
        let (src, big) = (dir.join("in.png"), dir.join("out.png"));
        // The same RGB conversion as the job's (Plan::extract_chunk_args).
        let mut cmd = tools.ffmpeg();
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-ss", &format!("{at:.3}"), "-i"]);
        cmd.arg(&m.path);
        let deint = if plan.choices.deinterlace { "bwdif=mode=send_frame," } else { "" };
        let vf = format!("{}{deint}scale=in_color_matrix={}:out_range=full,format=rgb24", plan.clean_filter(), plan.source_matrix());
        cmd.args(["-map", "0:v:0", "-frames:v", "1", "-vf", &vf]);
        cmd.arg(&src);
        let out = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
        if !out.status.success() {
            bail!("FFmpeg could not read a frame: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let status = tools::command(esrgan)
            .args(plan.esrgan_args(&src, &big, model))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| format!("starting {}", esrgan.display()))?;
        if !status.success() || !big.exists() {
            bail!("Real-ESRGAN could not upscale the frame ({status})");
        }
        // The upscaled PNG is full-range RGB already.
        let mut cmd = tools.ffmpeg();
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]);
        cmd.arg(&big);
        cmd.args(["-vf", &format!("scale={w}:{h}:flags=lanczos,format=rgba"), "-f", "rawvideo", "pipe:1"]);
        run_raw(cmd, w, h)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// The largest side a picture's before/after is shown at: bigger textures cost the window a
/// lot of memory, and the viewer's zoom stops being 1:1 only past this.
pub const PICTURE_PREVIEW_MAX: u32 = 4096;

/// Pictures above this pixel count (4 MP) default to a fast single-tile 1:1 center-crop
/// preview so a 12 MP photo previews in under a second even with Sharp.
pub const LARGE_PICTURE_PX: u64 = 4_000_000;

/// Whether a `width` × `height` picture is large enough to default to quick center-crop preview.
pub fn is_large_picture(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) > LARGE_PICTURE_PX
}

/// Output dimensions for a `crop` taken from a `src` picture whose full output is `full_out`,
/// shrunk proportionally if needed so the largest side fits [`PICTURE_PREVIEW_MAX`].
pub fn crop_out_size((sw, sh): (u32, u32), (cw, ch): (u32, u32), (fw, fh): (u32, u32)) -> (u32, u32) {
    let round = |num: u64, den: u64| ((num + den / 2) / den).max(1) as u32;
    let ow = round(u64::from(cw) * u64::from(fw), u64::from(sw.max(1)));
    let oh = round(u64::from(ch) * u64::from(fh), u64::from(sh.max(1)));
    let k = (f64::from(PICTURE_PREVIEW_MAX) / f64::from(ow.max(oh).max(1))).min(1.0);
    (((f64::from(ow) * k).round() as u32).max(1), ((f64::from(oh) * k).round() as u32).max(1))
}

fn rgb_to_rgba(rgb: &crate::image::Rgb) -> Picture {
    let mut rgba = Vec::with_capacity(rgb.width as usize * rgb.height as usize * 4);
    for &[r, g, b] in rgb.data.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    Picture { width: rgb.width, height: rgb.height, rgba }
}

/// Resizes an in-memory rgb24 picture to `(ow, oh)` as RGBA via FFmpeg.
fn resize_rgb_to_rgba(tools: &Tools, rgb: &crate::image::Rgb, (ow, oh): (u32, u32), flags: &str) -> Result<Picture> {
    if (rgb.width, rgb.height) == (ow, oh) {
        return Ok(rgb_to_rgba(rgb));
    }
    use std::io::Write;
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{}x{}", rgb.width, rgb.height), "-i", "pipe:0"]);
    cmd.args(["-vf", &format!("scale={ow}:{oh}:flags={flags},format=rgba"), "-f", "rawvideo", "pipe:1"]);
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    let mut stdin = child.stdin.take().context("FFmpeg's input")?;
    let frame = rgb.data.clone();
    let writer = std::thread::spawn(move || stdin.write_all(&frame));
    let out = child.wait_with_output().context("running FFmpeg")?;
    let _ = writer.join();
    let need = ow as usize * oh as usize * 4;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not resize the preview crop: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgba = out.stdout;
    rgba.truncate(need);
    Ok(Picture { width: ow, height: oh, rgba })
}

/// Fast 1:1 center-crop preview for a large picture: crops up to 768 × 768 source pixels from
/// the centre (1 AI tile = < 1 s even for 12 MP Sharp) and returns `(before, after)` at the
/// chosen upscale ratio.
pub fn picture_crop_pair(tools: &Tools, plan: &crate::picture::Plan, scratch: &Path, cancel: &Cancel) -> Result<(Picture, Picture)> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let (sw, sh) = (plan.media.video.width, plan.media.video.height);
    let tile = match plan.ai_engine {
        Some(AiEngine::Span(p)) => onnx::tile_size(p),
        _ => 768,
    };
    let cw = sw.min(tile);
    let ch = sh.min(tile);
    let x0 = (sw - cw) / 2;
    let y0 = (sh - ch) / 2;
    let (ow, oh) = crop_out_size((sw, sh), (cw, ch), (plan.width, plan.height));

    if !plan.ai() {
        let show = |flags: &str| {
            let mut cmd = tools.ffmpeg();
            cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]);
            cmd.arg(&plan.input);
            cmd.args([
                "-frames:v",
                "1",
                "-vf",
                &format!("crop={cw}:{ch}:{x0}:{y0},scale={ow}:{oh}:flags={flags}:out_range=full,format=rgba"),
                "-f",
                "rawvideo",
                "pipe:1",
            ]);
            run_raw(cmd, ow, oh)
        };
        let before = show("bicubic")?;
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let after = show("lanczos+accurate_rnd+full_chroma_int")?;
        return Ok((before, after));
    }

    match plan.ai_engine {
        Some(AiEngine::Span(provider)) => {
            crate::vram::claim_picture_ai();
            let out = tools.ffmpeg().args(plan.decode_args()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            if !out.status.success() {
                bail!("FFmpeg could not read the picture: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            let rgb = crate::image::Rgb::new(sw, sh, out.stdout).context("FFmpeg read the picture at an unexpected size")?;
            let (crop, _, _) = crate::image::crop_center(&rgb, tile);
            drop(rgb);
            let up = onnx::with_tiles(provider, plan.sharp(), onnx::Files::of(tools), |model| {
                crate::image::upscale(model, &crop, cancel, &mut |_| {})
            })?;
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let before = resize_rgb_to_rgba(tools, &crop, (ow, oh), "bicubic")?;
            let after = resize_rgb_to_rgba(tools, &up, (ow, oh), "lanczos+accurate_rnd+full_chroma_int")?;
            Ok((before, after))
        }
        Some(AiEngine::RealEsrgan) => {
            crate::vram::claim_picture_ai();
            let esrgan = tools.realesrgan.as_ref().context("Real-ESRGAN is not installed")?;
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let dir = scratch.join(format!("upscaler-crop-preview-{}-{stamp}", std::process::id()));
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            let result = (|| {
                let (src, big) = (dir.join("in.png"), dir.join("out.png"));
                let mut cmd = tools.ffmpeg();
                cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"]);
                cmd.arg(&plan.input);
                cmd.args(["-frames:v", "1", "-vf", &format!("crop={cw}:{ch}:{x0}:{y0}"), "-pix_fmt", "rgb24", "-f", "image2", "-update", "1"]);
                cmd.arg(&src);
                let out = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
                if !out.status.success() {
                    bail!("FFmpeg could not crop the picture: {}", String::from_utf8_lossy(&out.stderr).trim());
                }
                if cancel.is_cancelled() {
                    return Err(Cancelled.into());
                }
                let status = tools::command(esrgan)
                    .args(plan.esrgan_args(&src, &big))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .with_context(|| format!("starting {}", esrgan.display()))?;
                if !status.success() || !big.exists() {
                    bail!("Real-ESRGAN could not upscale the crop ({status})");
                }
                if cancel.is_cancelled() {
                    return Err(Cancelled.into());
                }
                picture_pair(tools, &src, &big, (ow, oh))
            })();
            let _ = std::fs::remove_dir_all(&dir);
            result
        }
        None => bail!("no AI runtime was found on this PC"),
    }
}

/// Before and after for a picture: the original enlarged (bicubic, as a viewer would) and the
/// finished result in `made`, both at the output size or shrunk to fit
/// [`PICTURE_PREVIEW_MAX`].
pub fn picture_pair(tools: &Tools, original: &Path, made: &Path, size: (u32, u32)) -> Result<(Picture, Picture)> {
    let shrunk = size.0.max(size.1) > PICTURE_PREVIEW_MAX;
    Ok((picture_at(tools, original, size, "bicubic")?, picture_at(tools, made, size, if shrunk { "area" } else { "neighbor" })?))
}

/// A picture as it is, `size` being its own size, shrunk like [`picture_pair`]'s.
pub fn original_picture(tools: &Tools, path: &Path, size: (u32, u32)) -> Result<Picture> {
    picture_at(tools, path, size, "area")
}

/// A picture at `size`, enlarged as a viewer would, shrunk like [`picture_pair`]'s.
pub fn at_size(tools: &Tools, path: &Path, size: (u32, u32)) -> Result<Picture> {
    picture_at(tools, path, size, "bicubic")
}

/// The frame at `at` seconds, at most `longest` pixels on its longer side.
pub fn frame(tools: &Tools, media: &Media, at: f64, longest: u32) -> Result<Picture> {
    let (w, h) = shrunk(media, longest);
    let last = media.duration.map_or(0.0, |d| (d - 0.1).max(0.0));
    grab(tools, &media.path, at.clamp(0.0, last), &to_screen(media, media.video.interlaced), &screen_scale(media, w, h), w, h)
}

/// Every frame of a short clip, at most `longest` pixels on its longer side.
pub fn clip_frames(tools: &Tools, media: &Media, longest: u32) -> Result<Vec<Picture>> {
    let (w, h) = shrunk(media, longest);
    let mut vf = to_screen(media, media.video.interlaced);
    if !vf.is_empty() {
        vf.push(',');
    }
    vf.push_str(&format!("{},format=rgba", screen_scale(media, w, h)));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]).arg(&media.path);
    let out = cmd.args(["-map", "0:v:0", "-vf", &vf, "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"]).stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    let size = w as usize * h as usize * 4;
    if !out.status.success() || out.stdout.len() < size {
        bail!("FFmpeg could not read the clip: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout.chunks_exact(size).map(|f| Picture { width: w, height: h, rgba: f.to_vec() }).collect())
}

fn shrunk(media: &Media, longest: u32) -> (u32, u32) {
    let (w, h) = (media.video.width.max(1), media.video.height.max(1));
    let k = (f64::from(longest) / f64::from(w.max(h))).min(1.0);
    let side = |v: u32| ((f64::from(v) * k) as u32).max(2) & !1;
    (side(w), side(h))
}

fn screen_scale(media: &Media, w: u32, h: u32) -> String {
    format!("scale={w}:{h}:flags=bilinear:in_color_matrix={}:out_range=full", matrix(media))
}

fn picture_at(tools: &Tools, input: &Path, (w, h): (u32, u32), flags: &str) -> Result<Picture> {
    let k = (f64::from(PICTURE_PREVIEW_MAX) / f64::from(w.max(h).max(1))).min(1.0);
    let (dw, dh) = (((f64::from(w) * k).round() as u32).max(1), ((f64::from(h) * k).round() as u32).max(1));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]);
    cmd.arg(input);
    cmd.args(["-frames:v", "1", "-vf", &format!("scale={dw}:{dh}:flags={flags}:out_range=full,format=rgba"), "-f", "rawvideo", "pipe:1"]);
    run_raw(cmd, dw, dh)
}

/// Size of a picture `media` would show at, fitting a box, for laying out a preview.
pub fn fit_box(width: u32, height: u32, box_w: f32, box_h: f32) -> (f32, f32) {
    let k = (box_w / width.max(1) as f32).min(box_h / height.max(1) as f32);
    (width as f32 * k, height as f32 * k)
}

/// The output size for the short side `short`, as the job would make it.
pub fn output_size(media: &Media, short: u32) -> (u32, u32) {
    fit(media.video.width, media.video.height, short)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Times ten Sharp previews along a video, as moving the preview slider does. Needs the
    /// release build's tools: `UPSCALER_PREVIEW_CLIP=<video> cargo test --release --lib
    /// preview_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn preview_speed() {
        let clip = std::env::var("UPSCALER_PREVIEW_CLIP").expect("set UPSCALER_PREVIEW_CLIP to a video");
        let release = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release");
        let release = std::env::var_os("UPSCALER_RELEASE").map_or(release, std::path::PathBuf::from);
        let config = crate::config::Config {
            ffmpeg: release.join("ffmpeg.exe"),
            ffprobe: release.join("ffprobe.exe"),
            tensorrt_rtx: release.join("tensorrt-rtx"),
            models: release.join("models"),
            ..Default::default()
        };
        let tools = Tools::find(&config).unwrap();
        let media = Media::probe(&tools, Path::new(&clip)).unwrap();
        let offer = crate::options::Offer::new(&media, &crate::gpu::detect(&tools), tools.ai)
            .unwrap()
            .with_sharp_model(tools.x4plus.is_some())
            .with_span2x_model(tools.span2x.is_some());
        let choices = crate::options::Choices { method: Method::Ai, sharp: true, ..offer.recommended };
        let plan = offer.plan(&choices, std::env::temp_dir().join("o.mkv"), "").unwrap();
        for k in 0..10 {
            let t = std::time::Instant::now();
            after(&tools, &plan, moment(&media, 0.05 + 0.09 * f64::from(k)), "", &std::env::temp_dir(), &Cancel::default()).unwrap();
            println!("preview {k}: {:.2} s", t.elapsed().as_secs_f64());
        }
    }

    #[test]
    fn pictures_fit_their_box() {
        assert_eq!(fit_box(1920, 1080, 960.0, 960.0), (960.0, 540.0));
        assert_eq!(fit_box(1080, 1920, 960.0, 540.0), (303.75, 540.0));
    }

    #[test]
    fn large_picture_threshold_and_crop_output_size() {
        assert!(!is_large_picture(2000, 2000));
        assert!(is_large_picture(4000, 3000));
        assert_eq!(crop_out_size((4000, 3000), (768, 768), (8000, 6000)), (1536, 1536));
        assert_eq!(crop_out_size((4000, 3000), (768, 768), (16000, 12000)), (3072, 3072));
        assert_eq!(crop_out_size((6000, 4000), (768, 768), (7680, 5120)), (983, 983));
    }
}
