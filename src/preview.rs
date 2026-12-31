//! Single frames for the window app: thumbnails, and a before/after still of one moment.
//!
//! FFmpeg writes raw RGBA to a pipe, so no image decoding is needed here. The after picture
//! is made the way the job makes it, except that the fast method's Lanczos scale runs on the
//! CPU (the same filter as CUDA's, give or take rounding), and the picture is not encoded:
//! it shows what the scaling does, not what compression adds.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};

use crate::job::{Cancel, Cancelled};
use crate::media::{Dynamic, Media};
use crate::onnx;
use crate::options::{AiEngine, AiStyle, Area, Method, Plan, Provider};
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

/// [`matrix`] for the source of `plan`, whose size says nothing without its black bars.
fn plan_matrix(plan: &Plan) -> &'static str {
    if plan.media.dynamic() != Dynamic::Sdr { "bt709" } else { plan.source_matrix() }
}

/// Whether the frames of `plan`'s source are made of two moments.
fn fields(plan: &Plan) -> bool {
    plan.choices.deinterlace || plan.choices.repair.film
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
    if crate::picture::is_heic_path(input) {
        let (sw, sh, rgb, _) = crate::picture::decode_heic_rgb24(input)?;
        return pipe_raw_to_rgba(tools, &rgb, "rgb24", (sw, sh), filter, scale, (width, height));
    }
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

/// Pipes a raw frame (`pix_fmt` at `in_size`) through optional `filter` + `scale` to RGBA `(ow, oh)`.
fn pipe_raw_to_rgba(tools: &Tools, raw: &[u8], pix_fmt: &str, (w, h): (u32, u32), filter: &str, scale: &str, (ow, oh): (u32, u32)) -> Result<Picture> {
    use std::io::Write;
    let mut vf = filter.to_string();
    if !vf.is_empty() {
        vf.push(',');
    }
    vf.push_str(&format!("{scale},format=rgba"));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", pix_fmt, "-s", &format!("{w}x{h}"), "-i", "pipe:0"]);
    cmd.args(["-frames:v", "1", "-vf", &vf, "-f", "rawvideo", "pipe:1"]);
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
        bail!("FFmpeg could not process the frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgba = out.stdout;
    rgba.truncate(need);
    Ok(Picture { width: ow, height: oh, rgba })
}

/// A small picture of the video at a tenth of its length, fitting in `max_w` × `max_h`.
pub fn thumbnail(tools: &Tools, media: &Media, max_w: u32, max_h: u32) -> Result<Picture> {
    let (w, h) = (media.video.width.max(1), media.video.height.max(1));
    let k = (f64::from(max_w) / f64::from(w)).min(f64::from(max_h) / f64::from(h));
    let (tw, th) = (((f64::from(w) * k) as u32).max(2) & !1, ((f64::from(h) * k) as u32).max(2) & !1);
    let scale = format!("scale={tw}:{th}:flags=bilinear:in_color_matrix={}:out_range=full", matrix(media));
    grab(tools, &media.path, moment(media, 0.1), &to_screen(media, media.video.interlaced), &scale, tw, th)
}

/// The source frame at `at` seconds, at its own size; without its black bars when they go, so
/// that it lies under the result.
pub fn before(tools: &Tools, plan: &Plan, at: f64) -> Result<Picture> {
    let m = &plan.media;
    let bars = plan.choices.repair.bars.map_or_else(String::new, |a| format!("crop={}:{}:{}:{},", a.w, a.h, a.x, a.y));
    let scale = format!("{bars}scale={}:{}:in_color_matrix={}:out_range=full", m.video.width, m.video.height, plan_matrix(plan));
    grab(tools, &m.path, at, &to_screen(m, fields(plan)), &scale, m.video.width, m.video.height)
}

/// One frame through SPAN, exactly as the job does it: the same RGB conversion, the same
/// model, then shown from the yuv444p it returns.
fn after_span(tools: &Tools, plan: &Plan, at: f64, provider: Provider, cancel: &Cancel) -> Result<Picture> {
    let m = &plan.media;
    let (sw, sh) = (m.video.width, m.video.height);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss", &format!("{at:.3}"), "-i"]);
    cmd.arg(&m.path);
    let deint = if fields(plan) { "bwdif=mode=send_frame," } else { "" };
    let vf = format!("{}{deint}{}scale=in_color_matrix={}:out_range=full,{}format=rgb24", plan.clean_filter(), plan.repair_filter(), plan.source_matrix(), plan.colour_filter());
    cmd.args(["-map", "0:v:0", "-frames:v", "1", "-vf", &vf, "-f", "rawvideo", "pipe:1"]);
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    let need = sw as usize * sh as usize * 3;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not read a frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut rgb = out.stdout;
    rgb.truncate(need);
    let (mw, mh) = plan.ai_out_size();
    // The model stays open between previews: moving along the video asks for one frame after
    // another with the same settings.
    let mut yuv = run_preview_onnx(provider, plan, onnx::Files::of(tools), (sw, sh), (mw, mh), &rgb)?;
    if let (Some(strength), Some(fm)) = (plan.choices.faces, tools.face.as_ref()) {
        crate::face::with_preview_restorer(fm, Some(provider), tools.tensorrt_rtx.as_deref(), |r| r.restore_yuv444_cancellable(&mut yuv, mw, mh, strength, cancel))?;
    }
    if (mw, mh) == (plan.width, plan.height) {
        return Ok(Picture { width: plan.width, height: plan.height, rgba: onnx::yuv444_to_rgba(&yuv, plan.width, plan.height) });
    }
    // Sharp gives 4x frames; resized to the output size as the job's encoder does.
    resize_raw_to_rgba(tools, &yuv, "yuv444p", (mw, mh), (plan.width, plan.height), "flags=lanczos:in_color_matrix=bt709:out_range=full")
}

/// Runs video preview inference while keeping the loaded ONNX session warm across scrubs,
/// delegating `Natural`/`LegacyX4` to `onnx::with_preview_model` and caching v1.0 styles locally.
fn run_preview_onnx(
    provider: Provider,
    plan: &Plan,
    files: onnx::Files,
    in_size: (u32, u32),
    out_size: (u32, u32),
    rgb: &[u8],
) -> Result<Vec<u8>> {
    let style = plan.ai_style;
    let sharp = plan.sharp();
    let scale = if plan.use_span2x() { onnx::SpanScale::X2 } else { onnx::SpanScale::X4 };
    if matches!(style, AiStyle::Natural | AiStyle::LegacyX4) {
        return onnx::with_preview_model(provider, sharp, scale, files, in_size, out_size, |model| model.run_ref(rgb));
    }
    type StylePreviewKey = (Provider, AiStyle, onnx::SpanScale, (u32, u32), (u32, u32));
    static STYLE_PREVIEW: Mutex<Option<(StylePreviewKey, onnx::Upscaler)>> = Mutex::new(None);
    let mut kept = STYLE_PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
    let key = (provider, style, scale, in_size, out_size);
    if kept.as_ref().is_none_or(|(k, _)| *k != key) {
        *kept = None;
        *kept = Some((key, onnx::Upscaler::open_style(provider, style, scale, onnx::Output::Yuv, files, in_size, out_size)?));
    }
    let (_, model) = kept.as_mut().expect("just loaded");
    model.run_ref(rgb)
}

// ---------------------------------------------------------------------------------------
// < 20 ms 1:1 Viewport-Cropped Video Preview

/// Mirror halo (in source pixels) added around each viewport crop to eliminate tile edge seams.
pub const VIEWPORT_HALO_PX: u32 = 32;

/// A pixel rectangle inside a video frame (source or output coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewportCrop {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl ViewportCrop {
    /// Converts normalized UV viewport bounds `[u0..u1, v0..v1]` into clamped source pixels.
    pub fn from_uv(u0: f32, v0: f32, u1: f32, v1: f32, src_w: u32, src_h: u32) -> Self {
        let (sw, sh) = (src_w.max(1), src_h.max(1));
        let (ax, bx) = (u0.min(u1).clamp(0.0, 1.0), u0.max(u1).clamp(0.0, 1.0));
        let (ay, by) = (v0.min(v1).clamp(0.0, 1.0), v0.max(v1).clamp(0.0, 1.0));
        let x0 = ((ax * sw as f32).floor() as u32).min(sw - 1);
        let y0 = ((ay * sh as f32).floor() as u32).min(sh - 1);
        let x1 = ((bx * sw as f32).ceil() as u32).clamp(x0 + 1, sw);
        let y1 = ((by * sh as f32).ceil() as u32).clamp(y0 + 1, sh);
        Self { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    }

    /// Clamps this rectangle to lie strictly within `src_w × src_h` with at least `1×1` size.
    pub fn clamped(self, src_w: u32, src_h: u32) -> Self {
        let (sw, sh) = (src_w.max(1), src_h.max(1));
        let x = self.x.min(sw - 1);
        let y = self.y.min(sh - 1);
        let w = self.w.clamp(1, sw - x);
        let h = self.h.clamp(1, sh - y);
        Self { x, y, w, h }
    }
}

/// Complete geometry for a 1:1 viewport-cropped AI preview tile, including clamped context halo,
/// border mirror padding, model I/O sizes, scaled halo trim, and destination output placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportPlan {
    pub visible: ViewportCrop,
    pub padded: ViewportCrop,
    /// Mirror padding `[left, top, right, bottom]` in source pixels when `visible` nears frame borders.
    pub mirror: [u32; 4],
    pub model_in: (u32, u32),
    pub model_out: (u32, u32),
    /// Scaled rectangle to trim out of `model_out` (discarding the halo).
    pub trim: ViewportCrop,
    /// Exact placement of the trimmed 1:1 patch in full output-frame coordinates.
    pub output_rect: ViewportCrop,
}

/// Immediate `< 20 ms` viewport-cropped AI preview patch and its exact placement metadata.
#[derive(Clone, Debug)]
pub struct ViewportPreview {
    pub patch: Picture,
    pub plan: ViewportPlan,
}

/// Computes exact source crop, `halo` expansion (clamped to source), border mirror margins,
/// model dimensions, scaled halo trim, and 1:1 output placement for a viewport preview.
pub fn plan_viewport_crop(
    src: (u32, u32),
    full_out: (u32, u32),
    crop: ViewportCrop,
    halo: u32,
    fixed_scale: Option<u32>,
) -> ViewportPlan {
    let (sw, sh) = (src.0.max(1), src.1.max(1));
    let (fw, fh) = (full_out.0.max(1), full_out.1.max(1));
    let visible = crop.clamped(sw, sh);

    let px0 = visible.x.saturating_sub(halo);
    let py0 = visible.y.saturating_sub(halo);
    let px1 = visible.x.saturating_add(visible.w).saturating_add(halo).min(sw);
    let py1 = visible.y.saturating_add(visible.h).saturating_add(halo).min(sh);
    let padded = ViewportCrop { x: px0, y: py0, w: px1 - px0, h: py1 - py0 };

    let m_left = halo.saturating_sub(visible.x - px0);
    let m_top = halo.saturating_sub(visible.y - py0);
    let m_right = halo.saturating_sub(px1 - (visible.x + visible.w));
    let m_bottom = halo.saturating_sub(py1 - (visible.y + visible.h));
    let mirror = [m_left, m_top, m_right, m_bottom];

    let in_w = padded.w + m_left + m_right;
    let in_h = padded.h + m_top + m_bottom;

    let scale_coord = |v: u32, num: u32, den: u32| -> u32 {
        ((u64::from(v) * u64::from(num) + u64::from(den) / 2) / u64::from(den)) as u32
    };
    let ox0 = scale_coord(visible.x, fw, sw).min(fw.saturating_sub(1));
    let oy0 = scale_coord(visible.y, fh, sh).min(fh.saturating_sub(1));
    let ox1 = scale_coord(visible.x + visible.w, fw, sw).clamp(ox0 + 1, fw);
    let oy1 = scale_coord(visible.y + visible.h, fh, sh).clamp(oy0 + 1, fh);
    let output_rect = ViewportCrop { x: ox0, y: oy0, w: ox1 - ox0, h: oy1 - oy0 };

    let (model_out, trim) = match fixed_scale {
        Some(s) => {
            let s = s.max(1);
            let mo = (in_w * s, in_h * s);
            let trim = ViewportCrop { x: halo * s, y: halo * s, w: visible.w * s, h: visible.h * s };
            (mo, trim)
        }
        None => {
            let mo_w = scale_coord(in_w, fw, sw).max(2);
            let mo_h = scale_coord(in_h, fh, sh).max(2);
            let tx = scale_coord(halo, mo_w, in_w).min(mo_w.saturating_sub(1));
            let ty = scale_coord(halo, mo_h, in_h).min(mo_h.saturating_sub(1));
            let tw = output_rect.w.min(mo_w.saturating_sub(tx)).max(1);
            let th = output_rect.h.min(mo_h.saturating_sub(ty)).max(1);
            ((mo_w, mo_h), ViewportCrop { x: tx, y: ty, w: tw, h: th })
        }
    };

    ViewportPlan {
        visible,
        padded,
        mirror,
        model_in: (in_w, in_h),
        model_out,
        trim,
        output_rect,
    }
}

fn reflect_index(idx: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let period = (2 * len - 2) as isize;
    let m = idx.rem_euclid(period);
    if (m as usize) < len { m as usize } else { (period - m) as usize }
}

/// Pads an `rgb24` crop with symmetric mirror reflection `[left, top, right, bottom]`.
pub fn mirror_pad_rgb(src_rgb: &[u8], src_w: u32, src_h: u32, pad: [u32; 4]) -> Vec<u8> {
    let [left, top, right, bottom] = pad;
    let (sw, sh) = (src_w as usize, src_h as usize);
    if sw == 0 || sh == 0 {
        return Vec::new();
    }
    if left == 0 && top == 0 && right == 0 && bottom == 0 {
        return src_rgb[..src_rgb.len().min(sw * sh * 3)].to_vec();
    }
    let dw = sw + left as usize + right as usize;
    let dh = sh + top as usize + bottom as usize;
    let mut out = vec![0u8; dw * dh * 3];
    for dy in 0..dh {
        let sy = reflect_index(dy as isize - top as isize, sh);
        for dx in 0..dw {
            let sx = reflect_index(dx as isize - left as isize, sw);
            let src_off = (sy * sw + sx) * 3;
            let dst_off = (dy * dw + dx) * 3;
            if src_off + 3 <= src_rgb.len() {
                out[dst_off..dst_off + 3].copy_from_slice(&src_rgb[src_off..src_off + 3]);
            }
        }
    }
    out
}

/// Trims `trim` out of an RGBA buffer of size `src_w × src_h`.
pub fn trim_rgba(src_rgba: &[u8], src_w: u32, src_h: u32, trim: ViewportCrop) -> Picture {
    let t = trim.clamped(src_w, src_h);
    let (sw, tw, th) = (src_w as usize, t.w as usize, t.h as usize);
    let mut out = vec![0u8; tw * th * 4];
    for row in 0..th {
        let src_start = ((t.y as usize + row) * sw + t.x as usize) * 4;
        let dst_start = row * tw * 4;
        let row_bytes = tw * 4;
        if src_start + row_bytes <= src_rgba.len() {
            out[dst_start..dst_start + row_bytes].copy_from_slice(&src_rgba[src_start..src_start + row_bytes]);
        }
    }
    Picture { width: t.w, height: t.h, rgba: out }
}

/// Blits `patch` into `base` at output coordinates `(dst_x, dst_y)`, clipping cleanly to `base`.
pub fn composite_patch(base: &mut Picture, patch: &Picture, dst_x: u32, dst_y: u32) {
    if dst_x >= base.width || dst_y >= base.height || patch.width == 0 || patch.height == 0 {
        return;
    }
    let copy_w = patch.width.min(base.width - dst_x) as usize;
    let copy_h = patch.height.min(base.height - dst_y) as usize;
    let bw = base.width as usize;
    let pw = patch.width as usize;
    for row in 0..copy_h {
        let src_off = row * pw * 4;
        let dst_off = ((dst_y as usize + row) * bw + dst_x as usize) * 4;
        let row_bytes = copy_w * 4;
        if src_off + row_bytes <= patch.rgba.len() && dst_off + row_bytes <= base.rgba.len() {
            base.rgba[dst_off..dst_off + row_bytes].copy_from_slice(&patch.rgba[src_off..src_off + row_bytes]);
        }
    }
}

/// Fast `< 20 ms` 1:1 viewport-cropped AI preview: crops the visible source region plus a
/// `32 px` mirror halo, runs ONNX inference on that tile alone, and trims the scaled halo so
/// the viewer shows crisp 1:1 AI pixels immediately while full-frame AI renders in the background.
pub fn ai_viewport_frame(
    tools: &Tools,
    plan: &Plan,
    at: f64,
    crop: ViewportCrop,
    cancel: &Cancel,
) -> Result<ViewportPreview> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let plan = &plan.with_table()?;
    let Some(AiEngine::Span(provider)) = plan.ai_engine else {
        bail!("no AI runtime was found on this PC");
    };
    let m = &plan.media;
    let (sw, sh) = (m.video.width, m.video.height);
    let fixed_scale = if plan.sharp() || !matches!(plan.ai_style, AiStyle::Natural) { Some(4) } else { None };
    let vp = plan_viewport_crop((sw, sh), (plan.width, plan.height), crop, VIEWPORT_HALO_PX, fixed_scale);

    crate::vram::claim_picture_ai();
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if at > 0.0 {
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    cmd.arg("-i").arg(&m.path);
    let deint = if fields(plan) { "bwdif=mode=send_frame," } else { "" };
    let crop_f = format!("crop={}:{}:{}:{}:exact=1", vp.padded.w, vp.padded.h, vp.padded.x, vp.padded.y);
    let vf = format!(
        "{}{deint}{}{crop_f},scale=in_color_matrix={}:out_range=full,{}format=rgb24",
        plan.clean_filter(),
        plan.repair_filter(),
        plan.source_matrix(),
        plan.colour_filter()
    );
    cmd.args(["-map", "0:v:0", "-frames:v", "1", "-vf", &vf, "-f", "rawvideo", "pipe:1"]);
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("starting FFmpeg for viewport crop")?;
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let need = vp.padded.w as usize * vp.padded.h as usize * 3;
    if !out.status.success() || out.stdout.len() < need {
        bail!("FFmpeg could not read viewport crop: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let raw_rgb = &out.stdout[..need];
    let padded_rgb = mirror_pad_rgb(raw_rgb, vp.padded.w, vp.padded.h, vp.mirror);

    let yuv = run_preview_onnx(provider, plan, onnx::Files::of(tools), vp.model_in, vp.model_out, &padded_rgb)?;
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let full_tile_rgba = onnx::yuv444_to_rgba(&yuv, vp.model_out.0, vp.model_out.1);
    let trimmed = trim_rgba(&full_tile_rgba, vp.model_out.0, vp.model_out.1, vp.trim);
    let patch = if (trimmed.width, trimmed.height) == (vp.output_rect.w, vp.output_rect.h) {
        trimmed
    } else {
        resize_raw_to_rgba(tools, &trimmed.rgba, "rgba", (trimmed.width, trimmed.height), (vp.output_rect.w, vp.output_rect.h), "flags=lanczos")?
    };
    Ok(ViewportPreview { patch, plan: vp })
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
    let mut lanczos = format!("scale={w}:{h}:flags=lanczos:in_color_matrix={}:out_range=full", plan_matrix(plan));
    if !plan.choices.colours.is_neutral() {
        lanczos = format!("scale=in_color_matrix={}:out_range=full,{}{lanczos}", plan_matrix(plan), plan.colour_filter());
    }
    if plan.choices.method == Method::Fast {
        let clean = plan.clean_filter();
        let screen = to_screen(m, fields(plan));
        let comma = if screen.is_empty() { "" } else { "," };
        let filter = format!("{clean}{screen}{comma}{}", plan.repair_filter());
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

/// Crops a `(x0, y0, cw, ch)` rectangle from an `rgb24` buffer of size `(src_w, src_h)`.
pub(crate) fn crop_rgb24(rgb: &[u8], src_w: u32, src_h: u32, x0: u32, y0: u32, cw: u32, ch: u32) -> Vec<u8> {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let x0 = (x0 as usize).min(sw);
    let y0 = (y0 as usize).min(sh);
    let cw = (cw as usize).min(sw.saturating_sub(x0));
    let ch = (ch as usize).min(sh.saturating_sub(y0));
    let mut out = vec![0u8; cw * ch * 3];
    let row_bytes = cw * 3;
    for row in 0..ch {
        let src_off = ((y0 + row) * sw + x0) * 3;
        let dst_off = row * row_bytes;
        if src_off + row_bytes <= rgb.len() {
            out[dst_off..dst_off + row_bytes].copy_from_slice(&rgb[src_off..src_off + row_bytes]);
        }
    }
    out
}

/// Fast 1:1 center-crop preview for a large picture: crops up to 768 × 768 source pixels from
/// the centre (about a second even for a large picture with Sharp) and returns `(before, after)` at the
/// chosen upscale ratio.
pub fn picture_crop_pair(tools: &Tools, plan: &crate::picture::Plan, cancel: &Cancel) -> Result<(Picture, Picture)> {
    let (before, mut after) = if plan.choices.old_photo { old_photo_pair(tools, plan, cancel)? } else { crop_pair(tools, plan, cancel)? };
    if let Some(table) = plan.choices.colours.table()? {
        table.paint(&mut after.rgba);
    }
    Ok((before, after))
}

/// The crop as it is, and what becomes of it once it is repaired.
fn old_photo_pair(tools: &Tools, plan: &crate::picture::Plan, cancel: &Cancel) -> Result<(Picture, Picture)> {
    let mut plain = plan.clone();
    (plain.choices.method, plain.choices.faces) = (Method::Fast, None);
    let (before, _) = crop_pair(tools, &plain, cancel)?;
    let (w, h) = (plan.media.video.width, plan.media.video.height);
    let part = middle(w, h);
    let copy = crate::old_photo::Copy::of_part(tools, &plan.input, (w, h), part, cancel)?;
    let mut small = plan.clone();
    small.input = copy.path().to_path_buf();
    (small.media.video.width, small.media.video.height) = (part.w, part.h);
    (small.width, small.height) = (before.width, before.height);
    Ok((before, crop_pair(tools, &small, cancel)?.1))
}

/// The part of a picture that the quick preview shows.
fn middle(width: u32, height: u32) -> Area {
    const SIDE: u32 = 768;
    let (w, h) = (width.min(SIDE), height.min(SIDE));
    // Even, as most pictures have their colours at half the size.
    Area { x: ((width - w) / 2) & !1, y: ((height - h) / 2) & !1, w, h }
}

fn crop_pair(tools: &Tools, plan: &crate::picture::Plan, cancel: &Cancel) -> Result<(Picture, Picture)> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let (sw, sh) = (plan.media.video.width, plan.media.video.height);
    let Area { x: x0, y: y0, w: cw, h: ch } = middle(sw, sh);
    let (ow, oh) = crop_out_size((sw, sh), (cw, ch), (plan.width, plan.height));

    let is_heic = crate::picture::is_heic_path(&plan.input);

    if !plan.ai() {
        let (before, mut after) = if is_heic {
            let (dw, dh, src_rgb, _) = crate::picture::decode_heic_rgb24(&plan.input)?;
            let Area { x: x0, y: y0, w: cw, h: ch } = middle(dw, dh);
            let cropped = crop_rgb24(&src_rgb, dw, dh, x0, y0, cw, ch);
            let before = resize_raw_to_rgba(tools, &cropped, "rgb24", (cw, ch), (ow, oh), "flags=bicubic:out_range=full")?;
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let after = resize_raw_to_rgba(tools, &cropped, "rgb24", (cw, ch), (ow, oh), "flags=lanczos+accurate_rnd+full_chroma_int:out_range=full")?;
            (before, after)
        } else {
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
            let after = show("lanczos+accurate_rnd+full_chroma_int")?;
            (before, after)
        };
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
            let has_alpha = plan.media.video.alpha && !is_heic;
            let (before, crop) = if is_heic {
                let (dw, dh, src_rgb, _) = crate::picture::decode_heic_rgb24(&plan.input)?;
                if cancel.is_cancelled() {
                    return Err(Cancelled.into());
                }
                let Area { x: x0, y: y0, w: cw, h: ch } = middle(dw, dh);
                let cropped = crop_rgb24(&src_rgb, dw, dh, x0, y0, cw, ch);
                let crop = crate::image::Rgb::new(cw, ch, cropped).context("HEIC picture crop had an unexpected size")?;
                (rgb_to_rgba(&crop), crop)
            } else {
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
                if has_alpha {
                    let mut rgb = Vec::with_capacity(cw as usize * ch as usize * 3);
                    for &[r, g, b, _] in raw.as_chunks::<4>().0 {
                        rgb.extend_from_slice(&[r, g, b]);
                    }
                    let crop = crate::image::Rgb::new(cw, ch, rgb).context("FFmpeg read the picture crop at an unexpected size")?;
                    (Picture { width: cw, height: ch, rgba: raw }, crop)
                } else {
                    let crop = crate::image::Rgb::new(cw, ch, raw).context("FFmpeg read the picture crop at an unexpected size")?;
                    (rgb_to_rgba(&crop), crop)
                }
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
    frames_of(tools, media, longest, None)
}

/// Like [`clip_frames`], for `seconds` of a longer video from `at` on.
pub fn clip_from(tools: &Tools, media: &Media, longest: u32, at: f64, seconds: f64) -> Result<Vec<Picture>> {
    frames_of(tools, media, longest, Some((at, seconds)))
}

fn frames_of(tools: &Tools, media: &Media, longest: u32, part: Option<(f64, f64)>) -> Result<Vec<Picture>> {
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
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if let Some((at, seconds)) = part {
        cmd.args(["-ss", &format!("{:.3}", at.max(0.0)), "-t", &format!("{seconds:.3}")]);
    }
    cmd.arg("-i").arg(&media.path);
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

/// Everything that makes a frame of `media` a picture of `w` × `h` for a screen.
pub(crate) fn screen_filter(media: &Media, w: u32, h: u32) -> String {
    let f = to_screen(media, media.video.interlaced);
    let comma = if f.is_empty() { "" } else { "," };
    format!("{f}{comma}{}", screen_scale(media, w, h))
}

/// A still picture pressed into a square, as rgb24.
pub(crate) fn square(tools: &Tools, media: &Media, side: u32) -> Result<Vec<u8>> {
    let p = grab(tools, &media.path, 0.0, &to_screen(media, false), &screen_scale(media, side, side), side, side)?;
    Ok(p.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect())
}

fn screen_scale(media: &Media, w: u32, h: u32) -> String {
    format!("scale={w}:{h}:flags=bilinear:in_color_matrix={}:out_range=full", matrix(media))
}

fn picture_at(tools: &Tools, input: &Path, (w, h): (u32, u32), flags: &str) -> Result<Picture> {
    let k = (f64::from(PICTURE_PREVIEW_MAX) / f64::from(w.max(h).max(1))).min(1.0);
    let (dw, dh) = (((f64::from(w) * k).round() as u32).max(1), ((f64::from(h) * k).round() as u32).max(1));
    if crate::picture::is_heic_path(input) {
        let (sw, sh, rgb, _) = crate::picture::decode_heic_rgb24(input)?;
        if (sw, sh) == (dw, dh) {
            let rgb = crate::image::Rgb::new(sw, sh, rgb).context("HEIC decode size mismatch")?;
            return Ok(rgb_to_rgba(&rgb));
        }
        return resize_raw_to_rgba(tools, &rgb, "rgb24", (sw, sh), (dw, dh), &format!("flags={flags}:out_range=full"));
    }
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

    /// The quick preview of an old photo is measured on the whole of it, so that it looks like the
    /// result. Needs FFmpeg: `UPSCALER_RELEASE=<its folder> UPSCALER_TEST_PICTURE=<a faded photo,
    /// larger than 768 pixels> cargo test --lib quick_preview_of_an_old_photo -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn quick_preview_of_an_old_photo_is_the_result() {
        let var = |n: &str| std::path::PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let release = var("UPSCALER_RELEASE");
        let mut tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        tools.ai = None;
        let dir = std::env::temp_dir().join(format!("upscaler-old-photo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let media = Media::probe(&tools, &var("UPSCALER_TEST_PICTURE")).unwrap();
        let offer = tools.picture_offer(&media).unwrap();
        let plan = offer.plan(&crate::picture::Choices { size: crate::picture::Size::Times(2), method: Method::Fast, old_photo: true, ..offer.recommended }, dir.join("o.png")).unwrap();
        let (before, crop) = picture_crop_pair(&tools, &plan, &Cancel::default()).unwrap();
        crate::job::run_picture(&crate::job::Settings { tools: &tools, work_dir: &dir }, &plan, &Cancel::default(), &mut |_| {}).unwrap();
        // Only the result is left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let mut cmd = tools.ffmpeg();
        cmd.args(["-hide_banner", "-loglevel", "error", "-i"]).arg(&plan.output).args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]);
        let whole = run_raw(cmd, plan.width, plan.height).unwrap();
        let off = |a: &Picture| {
            let part = middle(media.video.width, media.video.height);
            let (x0, y0) = (2 * part.x, 2 * part.y);
            // Away from the crop's own edges, where the filters see less.
            let inner = (64..a.height - 64).flat_map(|y| (64..a.width - 64).map(move |x| (x, y)));
            let (mut sum, mut n) = (0.0, 0.0);
            for (x, y) in inner {
                let (i, j) = ((y * a.width + x) as usize * 4, ((y + y0) * whole.width + x + x0) as usize * 4);
                sum += (0..3).map(|c| f64::from(a.rgba[i + c].abs_diff(whole.rgba[j + c]))).sum::<f64>();
                n += 3.0;
            }
            sum / n
        };
        println!("{:.2} off the result, {:.2} without the repair", off(&crop), off(&before));
        // The colour profile is still there, if there was one.
        let profile = |p: &Path| std::fs::read(p).unwrap().windows(4).any(|w| w == b"iCCP" || w == b"ICC_");
        assert_eq!(profile(&plan.input), profile(&plan.output));
        assert!(off(&crop) < 2.0 && off(&before) > 5.0 * off(&crop));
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

    #[test]
    fn viewport_crop_plan_handles_interior_and_border_clamping_with_1_to_1_alignment() {
        // Interior 448×320 crop on 960×540 -> 4K (4×): 32px halo on all 4 sides, zero mirror needed.
        let interior = plan_viewport_crop((960, 540), (3840, 2160), ViewportCrop { x: 200, y: 100, w: 448, h: 320 }, VIEWPORT_HALO_PX, Some(4));
        assert_eq!(interior.visible, ViewportCrop { x: 200, y: 100, w: 448, h: 320 });
        assert_eq!(interior.padded, ViewportCrop { x: 168, y: 68, w: 512, h: 384 });
        assert_eq!(interior.mirror, [0, 0, 0, 0]);
        assert_eq!(interior.model_in, (512, 384));
        assert_eq!(interior.model_out, (2048, 1536));
        assert_eq!(interior.trim, ViewportCrop { x: 128, y: 128, w: 1792, h: 1280 });
        assert_eq!(interior.output_rect, ViewportCrop { x: 800, y: 400, w: 1792, h: 1280 });

        // Top-left corner crop: padded clamps to (0,0) and mirror supplies [32, 32, 0, 0].
        let corner = plan_viewport_crop((1920, 1080), (3840, 2160), ViewportCrop { x: 0, y: 0, w: 448, h: 320 }, VIEWPORT_HALO_PX, None);
        assert_eq!(corner.padded, ViewportCrop { x: 0, y: 0, w: 480, h: 352 });
        assert_eq!(corner.mirror, [32, 32, 0, 0]);
        assert_eq!(corner.model_in, (512, 384));
        assert_eq!(corner.model_out, (1024, 768));
        assert_eq!(corner.trim, ViewportCrop { x: 64, y: 64, w: 896, h: 640 });
        assert_eq!(corner.output_rect, ViewportCrop { x: 0, y: 0, w: 896, h: 640 });

        // Bottom-right border clamping: overflowing crop clamps strictly inside frame.
        let br = plan_viewport_crop((1280, 720), (3840, 2160), ViewportCrop { x: 1200, y: 680, w: 200, h: 200 }, VIEWPORT_HALO_PX, None);
        assert_eq!(br.visible, ViewportCrop { x: 1200, y: 680, w: 80, h: 40 });
        assert_eq!(br.padded, ViewportCrop { x: 1168, y: 648, w: 112, h: 72 });
        assert_eq!(br.mirror, [0, 0, 32, 32]);
        assert_eq!(br.model_in, (144, 104));
        assert_eq!(br.model_out, (432, 312));
        assert_eq!(br.trim, ViewportCrop { x: 96, y: 96, w: 240, h: 120 });
        assert_eq!(br.output_rect, ViewportCrop { x: 3600, y: 2040, w: 240, h: 120 });

        // UV-to-source conversion.
        let uv_crop = ViewportCrop::from_uv(0.25, 0.25, 0.75, 0.75, 1920, 1080);
        assert_eq!(uv_crop, ViewportCrop { x: 480, y: 270, w: 960, h: 540 });
    }

    #[test]
    fn mirror_pad_trim_and_composite_preserve_exact_pixels() {
        // 3×2 RGB source with unique pixel values.
        let src: Vec<u8> = (0u8..18).collect();
        let padded = mirror_pad_rgb(&src, 3, 2, [2, 1, 1, 1]);
        assert_eq!(padded.len(), 6 * 4 * 3);
        // Original pixel (0,0) sits at (dx=2, dy=1); mirrored left by 1 is pixel (1,0).
        let px = |buf: &[u8], w: usize, x: usize, y: usize| -> [u8; 3] {
            let i = (y * w + x) * 3;
            [buf[i], buf[i + 1], buf[i + 2]]
        };
        assert_eq!(px(&padded, 6, 2, 1), [0, 1, 2]);
        assert_eq!(px(&padded, 6, 1, 1), [3, 4, 5]); // mirrored x=1
        assert_eq!(px(&padded, 6, 0, 1), [6, 7, 8]); // mirrored x=2
        assert_eq!(px(&padded, 6, 2, 0), [9, 10, 11]); // mirrored y=1

        // Trim RGBA recovers exact interior patch.
        let mut rgba = Vec::with_capacity(6 * 4 * 4);
        for &[r, g, b] in padded.as_chunks::<3>().0 {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        let trimmed = trim_rgba(&rgba, 6, 4, ViewportCrop { x: 2, y: 1, w: 3, h: 2 });
        assert_eq!((trimmed.width, trimmed.height), (3, 2));
        assert_eq!(&trimmed.rgba[0..4], &[0, 1, 2, 255]);
        assert_eq!(&trimmed.rgba[20..24], &[15, 16, 17, 255]);

        // Composite patch places pixels at exact (dst_x, dst_y) without disturbing surround.
        let mut base = Picture { width: 8, height: 6, rgba: vec![0u8; 8 * 6 * 4] };
        composite_patch(&mut base, &trimmed, 4, 3);
        let at = |x: usize, y: usize| -> &[u8] { &base.rgba[(y * 8 + x) * 4..(y * 8 + x) * 4 + 4] };
        assert_eq!(at(3, 3), &[0, 0, 0, 0]);
        assert_eq!(at(4, 3), &[0, 1, 2, 255]);
        assert_eq!(at(6, 4), &[15, 16, 17, 255]);
    }

    #[test]
    fn crop_rgb24_extracts_exact_subregion_for_heic_preview() {
        let (w, h) = (4u32, 3u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.extend_from_slice(&[x as u8, y as u8, (y * w + x) as u8]);
            }
        }
        let crop = crop_rgb24(&rgb, w, h, 1, 1, 2, 2);
        assert_eq!(crop, vec![1, 1, 5, 2, 1, 6, 1, 2, 9, 2, 2, 10]);
    }
}
