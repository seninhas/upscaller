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
use crate::options::{AiEngine, Method, Plan, Provider};
use crate::tools::Tools;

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

pub(crate) fn matrix(media: &Media) -> &'static str {
    // HDR frames have already been tone-mapped to BT.709 by `to_screen`.
    if media.dynamic() != Dynamic::Sdr {
        "bt709"
    } else {
        Plan::source_matrix_for(media)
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
fn after_span(tools: &Tools, plan: &Plan, at: f64, provider: Provider, cancel: &Cancel) -> Result<Picture> {
    let m = &plan.media;
    let (sw, sh) = (m.video.width, m.video.height);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss", &format!("{at:.3}"), "-i"]);
    cmd.arg(&m.path);
    let deint = if plan.choices.deinterlace { "bwdif=mode=send_frame," } else { "" };
    let vf = format!("{}{deint}scale=in_color_matrix={}:out_range=full,{}format=rgb24", plan.clean_filter(), plan.source_matrix(), plan.colour_filter());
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
    let mut yuv = onnx::with_preview_model(provider, plan.sharp(), scale, onnx::Files::of(tools), (sw, sh), (mw, mh), |model| model.run_ref(&rgb))?;
    if let (Some(strength), Some(fm)) = (plan.choices.faces, tools.face.as_ref()) {
        crate::face::with_preview_restorer(fm, Some(provider), tools.tensorrt_rtx.as_deref(), |r| r.restore_yuv444_cancellable(&mut yuv, mw, mh, strength, cancel))?;
    }
    if (mw, mh) == (plan.width, plan.height) {
        return Ok(Picture { width: plan.width, height: plan.height, rgba: onnx::yuv444_to_rgba(&yuv, plan.width, plan.height) });
    }
    // Sharp gives 4x frames; resized to the output size as the job's encoder does.
    resize_raw_to_rgba(tools, &yuv, "yuv444p", (mw, mh), (plan.width, plan.height), "flags=lanczos:in_color_matrix=bt709:out_range=full")
}

/// Resizes a raw video frame (`pix_fmt` at `w` × `h`) to `(ow, oh)` as RGBA via FFmpeg.
fn resize_raw_to_rgba(tools: &Tools, raw: &[u8], pix_fmt: &str, (w, h): (u32, u32), (ow, oh): (u32, u32), scale_opts: &str) -> Result<Picture> {
    use std::io::Write;
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", pix_fmt, "-s", &format!("{w}x{h}"), "-i", "pipe:0"]);
    cmd.args(["-vf", &format!("scale={ow}:{oh}:{scale_opts},format=rgba"), "-f", "rawvideo", "pipe:1"]);
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    let mut stdin = child.stdin.take().context("FFmpeg's input")?;
    let out = std::thread::scope(|s| {
        let writer = s.spawn(move || stdin.write_all(raw));
        let out = child.wait_with_output().context("running FFmpeg");
        let _ = writer.join();
        out
    })?;
    let need = ow as usize * oh as usize * 4;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not resize the frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgba = out.stdout;
    rgba.truncate(need);
    Ok(Picture { width: ow, height: oh, rgba })
}

/// The same frame upscaled with `plan`'s method, at the output size.
pub fn after(tools: &Tools, plan: &Plan, at: f64, cancel: &Cancel) -> Result<Picture> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let plan = &plan.with_table()?;
    let m = &plan.media;
    let (w, h) = (plan.width, plan.height);
    let mut lanczos = format!("scale={w}:{h}:flags=lanczos:in_color_matrix={}:out_range=full", matrix(m));
    if !plan.choices.colours.is_neutral() {
        lanczos = format!("scale=in_color_matrix={}:out_range=full,{}{lanczos}", matrix(m), plan.colour_filter());
    }
    if plan.choices.method == Method::Fast {
        let clean = plan.clean_filter();
        let filter = format!("{clean}{}", to_screen(m, plan.choices.deinterlace));
        return grab(tools, &m.path, at, filter.trim_end_matches(','), &lanczos, w, h);
    }
    crate::vram::claim_picture_ai();
    match plan.ai_engine {
        Some(AiEngine::Span(provider)) => after_span(tools, plan, at, provider, cancel),
        None => bail!("no AI runtime was found on this PC"),
    }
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

/// Fast 1:1 center-crop preview for a large picture: crops up to 768 × 768 source pixels from
/// the centre (about a second even for a large picture with Sharp) and returns `(before, after)` at the
/// chosen upscale ratio.
pub fn picture_crop_pair(tools: &Tools, plan: &crate::picture::Plan, cancel: &Cancel) -> Result<(Picture, Picture)> {
    let (before, mut after) = crop_pair(tools, plan, cancel)?;
    if let Some(table) = plan.choices.colours.table()? {
        table.paint(&mut after.rgba);
    }
    Ok((before, after))
}

fn crop_pair(tools: &Tools, plan: &crate::picture::Plan, cancel: &Cancel) -> Result<(Picture, Picture)> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let (sw, sh) = (plan.media.video.width, plan.media.video.height);
    const SIDE: u32 = 768;
    let cw = sw.min(SIDE);
    let ch = sh.min(SIDE);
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
                &format!("crop={cw}:{ch}:{x0}:{y0}:exact=1,scale={ow}:{oh}:flags={flags}:out_range=full,format=rgba"),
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
        let mut after = show("lanczos+accurate_rnd+full_chroma_int")?;
        if let (Some(strength), Some(fm)) = (plan.choices.faces, tools.face.as_ref()) {
            let mut rgb = Vec::with_capacity(ow as usize * oh as usize * 3);
            for &[r, g, b, _] in after.rgba.as_chunks::<4>().0 {
                rgb.extend_from_slice(&[r, g, b]);
            }
            let provider = tools.ai.map(|AiEngine::Span(p)| p);
            crate::face::with_preview_restorer(fm, provider, tools.tensorrt_rtx.as_deref(), |r| r.restore_rgb_cancellable(&mut rgb, ow, oh, strength, cancel))?;
            for (dst, &[r, g, b]) in after.rgba.as_chunks_mut::<4>().0.iter_mut().zip(rgb.as_chunks::<3>().0) {
                dst[0] = r;
                dst[1] = g;
                dst[2] = b;
            }
        }
        return Ok((before, after));
    }

    match plan.ai_engine {
        Some(AiEngine::Span(provider)) => {
            let _turn = crate::vram::turn(cancel, &mut |_| {})?;
            crate::vram::claim_picture_ai();
            let has_alpha = plan.media.video.alpha;
            let pix_fmt = if has_alpha { "rgba" } else { "rgb24" };
            let bpp = if has_alpha { 4 } else { 3 };
            let mut cmd = tools.ffmpeg();
            cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]);
            cmd.arg(&plan.input);
            cmd.args(["-frames:v", "1", "-vf", &format!("crop={cw}:{ch}:{x0}:{y0}:exact=1"), "-f", "rawvideo", "-pix_fmt", pix_fmt, "pipe:1"]);
            let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let need = cw as usize * ch as usize * bpp;
            if !out.status.success() || out.stdout.len() < need {
                bail!("FFmpeg could not read the picture: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            let mut raw = out.stdout;
            raw.truncate(need);
            let (before, crop) = if has_alpha {
                let mut rgb = Vec::with_capacity(cw as usize * ch as usize * 3);
                for &[r, g, b, _] in raw.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&[r, g, b]);
                }
                let crop = crate::image::Rgb::new(cw, ch, rgb).context("FFmpeg read the picture crop at an unexpected size")?;
                (Picture { width: cw, height: ch, rgba: raw }, crop)
            } else {
                let crop = crate::image::Rgb::new(cw, ch, raw).context("FFmpeg read the picture crop at an unexpected size")?;
                (rgb_to_rgba(&crop), crop)
            };
            let up = crate::job::picture_ai(provider, plan, onnx::Files::of(tools), &crop, true, cancel, &mut |_| {})?;
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let mut after = if (up.width, up.height) == (ow, oh) {
                rgb_to_rgba(&up)
            } else {
                resize_raw_to_rgba(tools, &up.data, "rgb24", (up.width, up.height), (ow, oh), "flags=lanczos+accurate_rnd+full_chroma_int")?
            };
            if has_alpha {
                let alpha_src = if (cw, ch) == (ow, oh) {
                    before.rgba.clone()
                } else {
                    resize_raw_to_rgba(tools, &before.rgba, "rgba", (cw, ch), (ow, oh), "flags=lanczos+accurate_rnd+full_chroma_int")?.rgba
                };
                for (dst, src) in after.rgba.as_chunks_mut::<4>().0.iter_mut().zip(alpha_src.as_chunks::<4>().0) {
                    dst[3] = src[3];
                }
            }
            Ok((before, after))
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

/// Every frame of a short clip (capped at 24 fps and 240 frames), at most `longest` pixels on its longer side.
pub fn clip_frames(tools: &Tools, media: &Media, longest: u32) -> Result<Vec<Picture>> {
    use std::io::Read;
    const MAX_FRAMES: usize = 240;
    let (w, h) = shrunk(media, longest);
    let mut vf = to_screen(media, media.video.interlaced);
    if media.video.fps > 24.0 {
        if !vf.is_empty() {
            vf.push(',');
        }
        vf.push_str("fps=24");
    }
    if !vf.is_empty() {
        vf.push(',');
    }
    vf.push_str(&format!("{},format=rgba", screen_scale(media, w, h)));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]).arg(&media.path);
    let mut child = cmd
        .args(["-map", "0:v:0", "-vf", &vf, "-fps_mode", "passthrough", "-frames:v", "240", "-f", "rawvideo", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg")?;
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    let size = w as usize * h as usize * 4;
    let mut frames = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        while frames.len() < MAX_FRAMES {
            let mut rgba = vec![0u8; size];
            match stdout.read_exact(&mut rgba) {
                Ok(()) => frames.push(Picture { width: w, height: h, rgba }),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stderr.map(|t| t.join());
                    return Err(e).context("reading clip frames from FFmpeg");
                }
            }
        }
    }
    let status = child.wait().context("waiting for FFmpeg")?;
    let err = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if !status.success() || frames.is_empty() {
        bail!("FFmpeg could not read the clip: {}", err.trim());
    }
    Ok(frames)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The colours in a preview are those of the finished file. On the processor alone, with
    /// UPSCALER_TEST_CLIP, UPSCALER_TEST_PICTURE and UPSCALER_TEST_CUBE (and UPSCALER_RELEASE).
    #[test]
    #[ignore = "needs FFmpeg and test files; run with --ignored"]
    fn a_preview_has_the_colours_of_the_result() {
        use crate::look::{Cube, Grade};
        use crate::options::{Choices, Codec};
        let var = |n: &str| std::path::PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let release = var("UPSCALER_RELEASE");
        let mut tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        tools.ai = None;
        let colours = Grade { brightness: 35, contrast: 40, saturation: -40, temperature: 60, cube: Some(Cube::at(&var("UPSCALER_TEST_CUBE"))) };
        let dir = std::env::temp_dir().join(format!("upscaler-preview-colours-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = crate::job::Settings { tools: &tools, work_dir: &dir };
        let off = |a: &Picture, b: &Picture| {
            assert_eq!((a.width, a.height), (b.width, b.height));
            a.rgba.iter().zip(&b.rgba).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / a.rgba.len() as f64
        };

        let media = Media::probe(&tools, &var("UPSCALER_TEST_CLIP")).unwrap();
        let gpu = crate::gpu::detect(&tools);
        let offer = tools.video_offer(&media, &gpu, Err(String::new())).unwrap();
        let choices = Choices { method: Method::Fast, codec: Codec::H264, resolution: 1080, trim_end: Some(0.5), colours, ..offer.recommended };
        let plan = offer.plan(&choices, dir.join("o.mkv")).unwrap();
        crate::job::run(&settings, &plan, &Cancel::default(), &mut |_| {}).unwrap();
        let made = Media::probe(&tools, &plan.output).unwrap();
        let shown = after(&tools, &plan, 0.0, &Cancel::default()).unwrap();
        let result = before(&tools, &Plan { media: made, ..plan.clone() }, 0.0).unwrap();
        let plain = after(&tools, &offer.plan(&Choices { colours: Grade::default(), ..choices }, dir.join("p.mkv")).unwrap(), 0.0, &Cancel::default()).unwrap();
        println!("video: {:.2} off the result, {:.2} without the colours", off(&shown, &result), off(&plain, &result));
        assert!(off(&shown, &result) < 2.5 && off(&plain, &result) > 4.0 * off(&shown, &result));

        let media = Media::probe(&tools, &var("UPSCALER_TEST_PICTURE")).unwrap();
        let offer = tools.picture_offer(&media).unwrap();
        let plan = offer.plan(&crate::picture::Choices { size: crate::picture::Size::Times(2), colours, ..offer.recommended }, dir.join("o.png")).unwrap();
        crate::job::run_picture(&settings, &plan, &Cancel::default(), &mut |_| {}).unwrap();
        let (_, crop) = picture_crop_pair(&tools, &plan, &Cancel::default()).unwrap();
        let (_, whole) = picture_pair(&tools, &plan.input, &plan.output, (plan.width, plan.height)).unwrap();
        println!("picture: {:.2} off the result", off(&crop, &whole));
        assert!(off(&crop, &whole) < 0.6);
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
        let offer = tools.video_offer(&media, &crate::gpu::detect(&tools), Err(String::new())).unwrap();
        let choices = crate::options::Choices { method: Method::Ai, sharp: true, ..offer.recommended };
        let plan = offer.plan(&choices, std::env::temp_dir().join("o.mkv")).unwrap();
        for k in 0..10 {
            let t = std::time::Instant::now();
            after(&tools, &plan, moment(&media, 0.05 + 0.09 * f64::from(k)), &Cancel::default()).unwrap();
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
