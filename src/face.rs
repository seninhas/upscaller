//! Pure-Rust ONNX face detection, 5-point Umeyama alignment, restoration (GFPGAN 1.4 / CodeFormer),
//! feathered paste-back, and verified 1-click model installation.
//!
//! Zero unsafe code and zero extra crates: shares ONNX Runtime's environment with [`crate::onnx`].

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
#[cfg(windows)]
use ort::ep;
use ort::session::{Session, SessionInputValue};
use ort::value::{TensorElementType, TensorRef};

use crate::job::{Cancel, Cancelled, Progress, free_space};
use crate::options::Provider;
use crate::units;

/// YuNet face detector file name in `models/`.
pub const YUNET_FILE: &str = "face_detection_yunet_2023mar.onnx";
/// CodeFormer restorer file name in `models/` (preferred if manually installed).
pub const CODEFORMER_FILE: &str = "codeformer.onnx";
/// Default GFPGAN v1.4 restorer file name in `models/`.
pub const GFPGAN_FILE: &str = "gfpgan_1.4.onnx";
const GFPGAN_ALIASES: &[&str] = &[GFPGAN_FILE, "gfpgan-1.4.onnx", "GFPGANv1.4.onnx"];

/// Default restoration blend strength when enabled.
pub const DEFAULT_STRENGTH: f32 = 0.65;

/// A pinned ONNX model file with its verified size and SHA-256 digest.
#[derive(Debug, Clone, Copy)]
pub struct ModelFile {
    pub file: &'static str,
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// OpenCV Zoo YuNet face detector (MIT license).
pub const YUNET_MODEL: ModelFile = ModelFile {
    file: YUNET_FILE,
    url: "https://huggingface.co/opencv/face_detection_yunet/resolve/main/face_detection_yunet_2023mar.onnx",
    bytes: 232_589,
    sha256: "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4",
};

/// GFPGAN v1.4 face restorer (Apache-2.0 license, FaceFusion official mirror).
pub const GFPGAN_MODEL: ModelFile = ModelFile {
    file: GFPGAN_FILE,
    url: "https://huggingface.co/facefusion/models-3.0.0/resolve/main/gfpgan_1.4.onnx",
    bytes: 340_299_087,
    sha256: "accc4757b26bdb89b32b4d3500d4f79c9dff97c1dd7c7104bf9dcb95e3311385",
};

/// Models installed by the 1-click installer.
pub const INSTALL_MODELS: [ModelFile; 2] = [YUNET_MODEL, GFPGAN_MODEL];
/// Combined download size of the default face restoration models.
pub const INSTALL_BYTES: u64 = YUNET_MODEL.bytes + GFPGAN_MODEL.bytes;

const WORK: &str = "face.partial";
const DETECT_MAX_SIDE: f32 = 640.0;
const SCORE_THRESHOLD: f32 = 0.65;
const NMS_IOU_THRESHOLD: f32 = 0.3;
const MIN_FACE_PX: f32 = 24.0;
const PATCH: usize = 512;
const FEATHER_RIM: f32 = 48.0;
const CODEFORMER_FIDELITY: f64 = 0.5;

/// Canonical FFHQ 512×512 5-point facial landmark template:
/// right eye (viewer's left), left eye (viewer's right), nose tip,
/// right mouth corner (viewer's left), left mouth corner (viewer's right).
const FFHQ_TEMPLATE: [(f32, f32); 5] = [
    (192.98138, 239.94708),
    (318.90277, 240.1936),
    (256.63416, 314.01935),
    (201.26117, 371.41043),
    (313.08905, 371.15118),
];

/// Which face restoration architecture was discovered in `models/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RestorerKind {
    CodeFormer,
    Gfpgan14,
}

impl RestorerKind {
    pub fn label(self) -> &'static str {
        match self {
            RestorerKind::CodeFormer => "CodeFormer",
            RestorerKind::Gfpgan14 => "GFPGAN 1.4",
        }
    }
}

/// Discovered face detector and restorer model files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaceModels {
    pub detector: PathBuf,
    pub restorer: PathBuf,
    pub kind: RestorerKind,
}

/// Looks up the YuNet detector and a face restorer (CodeFormer preferred, else GFPGAN 1.4).
pub fn find(models_dir: &Path) -> Option<FaceModels> {
    let detector = crate::tools::find_model(models_dir, YUNET_FILE)?;
    if let Some(restorer) = crate::tools::find_model(models_dir, CODEFORMER_FILE) {
        return Some(FaceModels { detector, restorer, kind: RestorerKind::CodeFormer });
    }
    for name in GFPGAN_ALIASES {
        if let Some(restorer) = crate::tools::find_model(models_dir, name) {
            return Some(FaceModels { detector, restorer, kind: RestorerKind::Gfpgan14 });
        }
    }
    None
}

/// Default `models/` folder next to this executable.
pub fn default_models_dir() -> Result<PathBuf> {
    let me = std::env::current_exe().context("finding the app's folder")?;
    Ok(me.parent().context("finding the app's folder")?.join(crate::tools::MODELS_FOLDER))
}

/// Configured models folder if set, else [`default_models_dir`].
pub fn models_dir_for(configured: &Path) -> Result<PathBuf> {
    if configured.as_os_str().is_empty() {
        default_models_dir()
    } else {
        Ok(std::path::absolute(configured).unwrap_or_else(|_| configured.to_path_buf()))
    }
}

/// Downloads and verifies the default face models (YuNet + GFPGAN 1.4) into `folder`.
pub fn install(folder: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    install_files("face models", &INSTALL_MODELS, folder, cancel, report)
}

/// Downloads each missing [`ModelFile`] of `what` into `folder`, checks its SHA-256 digest, and atomically
/// moves all verified files into place. Leaves nothing behind on error or cancellation.
pub fn install_files(what: &str, files: &[ModelFile], folder: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let missing: Vec<&ModelFile> = files.iter().filter(|m| !folder.join(m.file).is_file()).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let needed: u64 = missing.iter().map(|m| m.bytes).sum();
    if let Some(free) = free_space(folder).filter(|&free| free < needed) {
        bail!(
            "Not enough space in {}: this needs {}, and {} is free.",
            folder.display(),
            units::bytes(needed),
            units::bytes(free)
        );
    }
    let cannot_write = || {
        format!(
            "The app can't write to {}. Move the app to a folder of your own, such as Documents, and try again.",
            folder.display()
        )
    };
    std::fs::create_dir_all(folder).with_context(cannot_write)?;
    let work = folder.join(WORK);
    std::fs::create_dir_all(&work).with_context(cannot_write)?;
    let lock = std::fs::File::create(work.join("lock")).with_context(cannot_write)?;
    if lock.try_lock().is_err() {
        bail!("Another window is downloading models already. Check again when it is done.");
    }
    let result = fetch_files(what, &missing, folder, &work, needed, cancel, report);
    drop(lock);
    crate::ffmpeg::remove_dir_when_free(&work);
    result
}

fn fetch_files(
    what: &str,
    missing: &[&ModelFile],
    folder: &Path,
    work: &Path,
    total_bytes: u64,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let started = Instant::now();
    let mut done_before = 0u64;
    let total_f = total_bytes.max(1) as f64;
    for (idx, model) in missing.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let dest = work.join(model.file);
        let stage = format!("Downloading {what} ({}/{})", idx + 1, missing.len());
        let mut curl = crate::ffmpeg::windows_tool("curl.exe", work);
        curl.args(["-q", "--fail", "--silent", "--show-error", "--location", "--proto-redir", "=https", "--ssl-revoke-best-effort"])
            .args(["--retry", "3", "--connect-timeout", "20", "--speed-limit", "1000", "--speed-time", "60", "--output", model.file, model.url]);
        crate::ffmpeg::run(curl, cancel, &mut || {
            let have = std::fs::metadata(&dest).map_or(0, |m| m.len()).min(model.bytes);
            let fraction = ((done_before + have) as f64 / total_f).min(1.0);
            let spent = started.elapsed().as_secs_f64();
            let eta = (fraction > 0.01 && spent > 2.0).then(|| Duration::from_secs_f64(spent * (1.0 - fraction) / fraction));
            report(Progress { stage: stage.clone(), fraction: Some(fraction as f32), eta, ..Default::default() });
        })
        .with_context(|| format!("The download failed for {}", model.file))?;

        report(Progress { stage: format!("Verifying {}", model.file), fraction: None, ..Default::default() });
        if crate::ffmpeg::checksum(&dest, cancel)? != model.sha256 {
            bail!("The download for {} isn't the file it should be, so it was thrown away. Try again.", model.file);
        }
        done_before += model.bytes;
    }
    for model in missing {
        crate::ffmpeg::move_into_place(&work.join(model.file), &folder.join(model.file))?;
    }
    Ok(())
}

/// One detected face in original image coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub score: f32,
    pub landmarks: [(f32, f32); 5],
}

/// Raw YuNet output slices for a single feature-map stride (`8`, `16`, or `32`).
pub(crate) struct StrideTensors<'a> {
    pub stride: usize,
    pub cls: &'a [f32],
    pub obj: &'a [f32],
    pub bbox: &'a [f32],
    pub kps: &'a [f32],
}

/// Decodes YuNet multi-stride heads, rescales boxes & 5-point landmarks to `orig`, filters out
/// tiny faces (`< 24 px`), and suppresses overlapping duplicates via IoU NMS (`0.3`).
pub(crate) fn decode_yunet(
    strides: &[StrideTensors<'_>],
    (pad_w, pad_h): (usize, usize),
    (rw, rh): (usize, usize),
    (orig_w, orig_h): (u32, u32),
) -> Vec<Detection> {
    if rw == 0 || rh == 0 || orig_w == 0 || orig_h == 0 {
        return Vec::new();
    }
    let sx = orig_w as f32 / rw as f32;
    let sy = orig_h as f32 / rh as f32;
    let mut candidates = Vec::new();
    for st in strides {
        let s = st.stride;
        if s == 0 {
            continue;
        }
        let cols = pad_w / s;
        let rows = pad_h / s;
        let cells = rows * cols;
        if st.cls.len() < cells || st.obj.len() < cells || st.bbox.len() < cells * 4 || st.kps.len() < cells * 10 {
            continue;
        }
        let sf = s as f32;
        for row in 0..rows {
            for col in 0..cols {
                let idx = row * cols + col;
                let cls = st.cls[idx].clamp(0.0, 1.0);
                let obj = st.obj[idx].clamp(0.0, 1.0);
                let score = (cls * obj).sqrt();
                if score < SCORE_THRESHOLD {
                    continue;
                }
                let b = &st.bbox[idx * 4..idx * 4 + 4];
                let cx = (col as f32 + b[0]) * sf;
                let cy = (row as f32 + b[1]) * sf;
                let bw = b[2].exp() * sf;
                let bh = b[3].exp() * sf;
                let x1 = (cx - bw * 0.5) * sx;
                let y1 = (cy - bh * 0.5) * sy;
                let x2 = (cx + bw * 0.5) * sx;
                let y2 = (cy + bh * 0.5) * sy;
                if (x2 - x1) < MIN_FACE_PX || (y2 - y1) < MIN_FACE_PX {
                    continue;
                }
                let kp = &st.kps[idx * 10..idx * 10 + 10];
                let mut landmarks = [(0.0f32, 0.0f32); 5];
                for (k, lm) in landmarks.iter_mut().enumerate() {
                    let lx = (col as f32 + kp[k * 2]) * sf * sx;
                    let ly = (row as f32 + kp[k * 2 + 1]) * sf * sy;
                    *lm = (lx, ly);
                }
                candidates.push(Detection { x1, y1, x2, y2, score, landmarks });
            }
        }
    }
    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::new();
    for det in candidates {
        if kept.iter().all(|k| iou(&det, k) <= NMS_IOU_THRESHOLD) {
            kept.push(det);
        }
    }
    kept
}

fn iou(a: &Detection, b: &Detection) -> f32 {
    let ix1 = a.x1.max(b.x1);
    let iy1 = a.y1.max(b.y1);
    let ix2 = a.x2.min(b.x2);
    let iy2 = a.y2.min(b.y2);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let inter = iw * ih;
    let area_a = (a.x2 - a.x1).max(0.0) * (a.y2 - a.y1).max(0.0);
    let area_b = (b.x2 - b.x1).max(0.0) * (b.y2 - b.y1).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 1e-6 { 0.0 } else { inter / union }
}

/// Closed-form 2D Umeyama proper similarity transform (rotation + uniform scale + translation,
/// no reflection) mapping `src` points to `dst` points.
pub(crate) fn estimate_similarity(src: &[(f32, f32); 5], dst: &[(f32, f32); 5]) -> Option<[[f64; 3]; 2]> {
    let n = src.len() as f64;
    let (mut sx, mut sy, mut dx, mut dy) = (0.0, 0.0, 0.0, 0.0);
    for (&(x, y), &(u, v)) in src.iter().zip(dst.iter()) {
        sx += f64::from(x);
        sy += f64::from(y);
        dx += f64::from(u);
        dy += f64::from(v);
    }
    let (mx, my, ux, uy) = (sx / n, sy / n, dx / n, dy / n);

    let (mut var, mut c_sum, mut s_sum) = (0.0, 0.0, 0.0);
    for (&(x, y), &(u, v)) in src.iter().zip(dst.iter()) {
        let px = f64::from(x) - mx;
        let py = f64::from(y) - my;
        let qx = f64::from(u) - ux;
        let qy = f64::from(v) - uy;
        var += px * px + py * py;
        c_sum += px * qx + py * qy;
        s_sum += px * qy - py * qx;
    }
    if var < 1e-12 {
        return None;
    }
    let a = c_sum / var;
    let b = s_sum / var;
    if a * a + b * b < 1e-12 {
        return None;
    }
    let tx = ux - (a * mx - b * my);
    let ty = uy - (b * mx + a * my);
    Some([[a, -b, tx], [b, a, ty]])
}

/// Inverts a 2×3 2D affine matrix.
pub(crate) fn invert_affine(m: [[f64; 3]; 2]) -> Option<[[f64; 3]; 2]> {
    let det = m[0][0] * m[1][1] - m[0][1] * m[1][0];
    if det.abs() < 1e-12 {
        return None;
    }
    let i00 = m[1][1] / det;
    let i01 = -m[0][1] / det;
    let i10 = -m[1][0] / det;
    let i11 = m[0][0] / det;
    let i02 = -(i00 * m[0][2] + i01 * m[1][2]);
    let i12 = -(i10 * m[0][2] + i11 * m[1][2]);
    Some([[i00, i01, i02], [i10, i11, i12]])
}

#[inline]
fn apply_affine(m: &[[f64; 3]; 2], x: f64, y: f64) -> (f64, f64) {
    (m[0][0] * x + m[0][1] * y + m[0][2], m[1][0] * x + m[1][1] * y + m[1][2])
}

#[inline]
fn sample_rgb_bilinear(rgb: &[u8], w: usize, h: usize, x: f64, y: f64) -> [f32; 3] {
    let cx = x.clamp(0.0, (w - 1) as f64);
    let cy = y.clamp(0.0, (h - 1) as f64);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = (cx - x0 as f64) as f32;
    let fy = (cy - y0 as f64) as f32;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    let i00 = (y0 * w + x0) * 3;
    let i10 = (y0 * w + x1) * 3;
    let i01 = (y1 * w + x0) * 3;
    let i11 = (y1 * w + x1) * 3;
    [
        f32::from(rgb[i00]) * w00 + f32::from(rgb[i10]) * w10 + f32::from(rgb[i01]) * w01 + f32::from(rgb[i11]) * w11,
        f32::from(rgb[i00 + 1]) * w00 + f32::from(rgb[i10 + 1]) * w10 + f32::from(rgb[i01 + 1]) * w01 + f32::from(rgb[i11 + 1]) * w11,
        f32::from(rgb[i00 + 2]) * w00 + f32::from(rgb[i10 + 2]) * w10 + f32::from(rgb[i01 + 2]) * w01 + f32::from(rgb[i11 + 2]) * w11,
    ]
}

#[inline]
fn sample_f32_plane_bilinear(plane: &[f32], w: usize, h: usize, x: f64, y: f64) -> f32 {
    let cx = x.clamp(0.0, (w - 1) as f64);
    let cy = y.clamp(0.0, (h - 1) as f64);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = (cx - x0 as f64) as f32;
    let fy = (cy - y0 as f64) as f32;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    plane[y0 * w + x0] * w00 + plane[y0 * w + x1] * w10 + plane[y1 * w + x0] * w01 + plane[y1 * w + x1] * w11
}

/// Precomputed 512×512 cosine-feathered interior mask (`FEATHER_RIM` px soft border, 0 at edges,
/// 1 in interior) for seamless paste-back.
pub(crate) fn feather_mask() -> &'static [f32] {
    static MASK: OnceLock<Vec<f32>> = OnceLock::new();
    MASK.get_or_init(|| {
        let ramp = |i: usize| -> f32 {
            let d = i.min(PATCH - 1 - i) as f32;
            if d >= FEATHER_RIM {
                1.0
            } else {
                0.5 - 0.5 * (std::f32::consts::PI * d / FEATHER_RIM).cos()
            }
        };
        let mut mask = vec![0.0f32; PATCH * PATCH];
        for y in 0..PATCH {
            let ry = ramp(y);
            for x in 0..PATCH {
                mask[y * PATCH + x] = ramp(x) * ry;
            }
        }
        mask
    })
}

/// Bilinearly aligns a face from `rgb` into a 512×512 NCHW `[-1.0, 1.0]` tensor buffer.
pub(crate) fn align_512_into(rgb: &[u8], w: u32, h: u32, inv_m: &[[f64; 3]; 2], nchw: &mut Vec<f32>) {
    let (wu, hu) = (w as usize, h as usize);
    let plane = PATCH * PATCH;
    nchw.resize(3 * plane, 0.0);
    for v in 0..PATCH {
        for u in 0..PATCH {
            let (sx, sy) = apply_affine(inv_m, u as f64, v as f64);
            let px = sample_rgb_bilinear(rgb, wu, hu, sx, sy);
            let idx = v * PATCH + u;
            nchw[idx] = (px[0] / 255.0 - 0.5) * 2.0;
            nchw[plane + idx] = (px[1] / 255.0 - 0.5) * 2.0;
            nchw[2 * plane + idx] = (px[2] / 255.0 - 0.5) * 2.0;
        }
    }
}

/// Warps `restored_rgb` (`512×512×3`) directly into `dst_rgb` (`w × h × 3`) using the precomputed
/// cosine-feathered mask scaled by `strength`, avoiding double-bilinear resampling of original pixels.
pub(crate) fn paste_back_feathered(
    dst_rgb: &mut [u8],
    (w, h): (u32, u32),
    m: &[[f64; 3]; 2],
    inv_m: &[[f64; 3]; 2],
    restored_rgb: &[u8],
    strength: f32,
) {
    let s = strength.clamp(0.0, 1.0);
    if s <= 0.0 || w == 0 || h == 0 {
        return;
    }
    let (wu, hu) = (w as usize, h as usize);
    let max_p = (PATCH - 1) as f64;
    let corners = [(0.0, 0.0), (max_p, 0.0), (0.0, max_p), (max_p, max_p)];
    let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
    let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (cu, cv) in corners {
        let (dx, dy) = apply_affine(inv_m, cu, cv);
        min_x = min_x.min(dx);
        min_y = min_y.min(dy);
        max_x = max_x.max(dx);
        max_y = max_y.max(dy);
    }
    let x0 = (min_x.floor() as isize).clamp(0, (wu - 1) as isize) as usize;
    let y0 = (min_y.floor() as isize).clamp(0, (hu - 1) as isize) as usize;
    let x1 = (max_x.ceil() as isize).clamp(0, (wu - 1) as isize) as usize;
    let y1 = (max_y.ceil() as isize).clamp(0, (hu - 1) as isize) as usize;
    let mask = feather_mask();

    for dy in y0..=y1 {
        for dx in x0..=x1 {
            let (u, v) = apply_affine(m, dx as f64, dy as f64);
            if !(0.0..=max_p).contains(&u) || !(0.0..=max_p).contains(&v) {
                continue;
            }
            let alpha = sample_f32_plane_bilinear(mask, PATCH, PATCH, u, v) * s;
            if alpha <= 1e-4 {
                continue;
            }
            let patch = sample_rgb_bilinear(restored_rgb, PATCH, PATCH, u, v);
            let idx = (dy * wu + dx) * 3;
            let inv = 1.0 - alpha;
            dst_rgb[idx] = (f32::from(dst_rgb[idx]) * inv + patch[0] * alpha).round().clamp(0.0, 255.0) as u8;
            dst_rgb[idx + 1] = (f32::from(dst_rgb[idx + 1]) * inv + patch[1] * alpha).round().clamp(0.0, 255.0) as u8;
            dst_rgb[idx + 2] = (f32::from(dst_rgb[idx + 2]) * inv + patch[2] * alpha).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// BT.709 limited-range YUV to full-range RGB (matches [`crate::onnx::yuv444_to_rgba`]).
#[inline]
fn yuv_pixel_to_rgb(yv: u8, uv: u8, vv: u8) -> [u8; 3] {
    const C_Y: i32 = 76_309;
    const C_RV: i32 = 117_489;
    const C_GU: i32 = 13_976;
    const C_GV: i32 = 34_925;
    const C_BU: i32 = 138_440;
    let yy = C_Y * (i32::from(yv) - 16) + 32_768;
    let cb = i32::from(uv) - 128;
    let cr = i32::from(vv) - 128;
    [
        ((yy + C_RV * cr) >> 16).clamp(0, 255) as u8,
        ((yy - C_GU * cb - C_GV * cr) >> 16).clamp(0, 255) as u8,
        ((yy + C_BU * cb) >> 16).clamp(0, 255) as u8,
    ]
}

/// Full-range RGB to BT.709 limited-range YUV (`Y` in `16..=235`, `Cb/Cr` in `16..=240`).
#[inline]
fn rgb_pixel_to_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (ri, gi, bi) = (i32::from(r), i32::from(g), i32::from(b));
    let y = 16 + ((11_966 * ri + 40_255 * gi + 4_063 * bi + 32_768) >> 16);
    let u = 128 + ((-6_596 * ri - 22_188 * gi + 28_784 * bi + 32_768) >> 16);
    let v = 128 + ((28_784 * ri - 26_145 * gi - 2_639 * bi + 32_768) >> 16);
    (y.clamp(16, 235) as u8, u.clamp(16, 240) as u8, v.clamp(16, 240) as u8)
}

/// Projects the 4 corners of the `512×512` aligned patch through `inv_m` (plus a 2 px bilinear
/// sampling margin, clamped to `0..w, 0..h`) so tilted or 3/4-profile faces never clip the
/// feathered paste-back patch.
pub(crate) fn roi_for_affine(inv_m: &[[f64; 3]; 2], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let max_p = (PATCH - 1) as f64;
    let corners = [(0.0, 0.0), (max_p, 0.0), (0.0, max_p), (max_p, max_p)];
    let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
    let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (cu, cv) in corners {
        let (dx, dy) = apply_affine(inv_m, cu, cv);
        min_x = min_x.min(dx);
        min_y = min_y.min(dy);
        max_x = max_x.max(dx);
        max_y = max_y.max(dy);
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let x0 = (min_x.floor() as isize - 2).clamp(0, w as isize) as u32;
    let y0 = (min_y.floor() as isize - 2).clamp(0, h as isize) as u32;
    let x1 = (max_x.ceil() as isize + 2).clamp(0, w as isize) as u32;
    let y1 = (max_y.ceil() as isize + 2).clamp(0, h as isize) as u32;
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// Converts ONLY the `(x0, y0, rw, rh)` ROI of planar `yuv444p` into `rgb` (reusing its buffer).
pub(crate) fn extract_yuv_roi_into(yuv: &[u8], (w, h): (u32, u32), (x0, y0, rw, rh): (u32, u32, u32, u32), rgb: &mut Vec<u8>) {
    let n = w as usize * h as usize;
    let y_plane = &yuv[..n];
    let u_plane = &yuv[n..2 * n];
    let v_plane = &yuv[2 * n..3 * n];
    rgb.resize(rw as usize * rh as usize * 3, 0);
    for ry in 0..rh as usize {
        let sy = y0 as usize + ry;
        for rx in 0..rw as usize {
            let sx = x0 as usize + rx;
            let si = sy * w as usize + sx;
            let c = yuv_pixel_to_rgb(y_plane[si], u_plane[si], v_plane[si]);
            let di = (ry * rw as usize + rx) * 3;
            rgb[di..di + 3].copy_from_slice(&c);
        }
    }
}

/// Writes an RGB24 ROI back into ONLY the `(x0, y0, rw, rh)` region of planar `yuv444p`.
pub(crate) fn write_yuv_roi(yuv: &mut [u8], (w, h): (u32, u32), (x0, y0, rw, rh): (u32, u32, u32, u32), rgb: &[u8]) {
    let n = w as usize * h as usize;
    let (y_plane, rest) = yuv.split_at_mut(n);
    let (u_plane, v_plane) = rest.split_at_mut(n);
    for ry in 0..rh as usize {
        let sy = y0 as usize + ry;
        for rx in 0..rw as usize {
            let sx = x0 as usize + rx;
            let si = (ry * rw as usize + rx) * 3;
            let (yv, uv, vv) = rgb_pixel_to_yuv(rgb[si], rgb[si + 1], rgb[si + 2]);
            let di = sy * w as usize + sx;
            y_plane[di] = yv;
            u_plane[di] = uv;
            v_plane[di] = vv;
        }
    }
}

/// Snaps an ROI `(x0, y0, rw, rh)` outward to even 2×2 chroma boundaries within `(w, h)` so
/// 4:2:0 `p010le` chroma cells are never split across ROI edges.
fn align_roi_even((x0, y0, rw, rh): (u32, u32, u32, u32), w: u32, h: u32) -> (u32, u32, u32, u32) {
    let ex0 = x0 & !1;
    let ey0 = y0 & !1;
    let ex1 = ((x0 + rw + 1) & !1).min(w);
    let ey1 = ((y0 + rh + 1) & !1).min(h);
    (ex0, ey0, ex1.saturating_sub(ex0), ey1.saturating_sub(ey0))
}

/// Applies frequency-decoupled BT.2100 `ICtCp` `I`-channel detail transfer from a restored
/// `512×512` RGB24 face patch inside the 4-corner Umeyama ROI of a 10-bit BT.2020 `p010le` HDR
/// frame.
///
/// Only high-pass intensity details (`I_restored - G_sigma(I_restored)`) are transferred through
/// the cosine-feathered mask and clamped to `[0.0, source_max_i]`. BT.2020 chroma (`Ct`, `Cp`),
/// peak luminance, and all non-face pixels remain untouched.
pub fn restore_roi_ictcp_hdr(
    p010: &mut [u8],
    (w, h): (u32, u32),
    transfer: crate::hdr::HdrTransfer,
    m: &[[f64; 3]; 2],
    inv_m: &[[f64; 3]; 2],
    restored_patch_rgb: &[u8],
    strength: f32,
) -> Result<bool> {
    let s = strength.clamp(0.0, 1.0);
    if s <= 0.0 || w == 0 || h == 0 || restored_patch_rgb.len() < PATCH * PATCH * 3 {
        return Ok(false);
    }
    let Some(raw_roi) = roi_for_affine(inv_m, w, h) else {
        return Ok(false);
    };
    let roi @ (x0, y0, rw, rh) = align_roi_even(raw_roi, w, h);
    if rw == 0 || rh == 0 {
        return Ok(false);
    }

    let mut base = crate::hdr::ictcp_from_p010_roi(p010, (w, h), roi, transfer)?;
    let source_max_i = base.max_intensity();

    // Extract normalized [0, 1] intensity from the 512x512 restored patch and compute its
    // frequency-decoupled high-pass component (sigma = 3.0) so flat/low-frequency tones stay locked.
    let patch_i = crate::hdr::rgb24_to_intensity(&restored_patch_rgb[..PATCH * PATCH * 3]);
    let patch_low = crate::hdr::gaussian_blur_f32(&patch_i, PATCH, PATCH, crate::hdr::ICTCP_HIGHPASS_SIGMA);
    let patch_hp: Vec<f32> = patch_i.iter().zip(&patch_low).map(|(hi, lo)| hi - lo).collect();

    let (ox, oy) = (f64::from(x0), f64::from(y0));
    let m_roi = [
        [m[0][0], m[0][1], m[0][0] * ox + m[0][1] * oy + m[0][2]],
        [m[1][0], m[1][1], m[1][0] * ox + m[1][1] * oy + m[1][2]],
    ];
    let mask = feather_mask();
    let max_p = (PATCH - 1) as f64;
    let (rwu, rhu) = (rw as usize, rh as usize);
    let mut active_mask = vec![0.0f32; rwu * rhu];
    let mut any_changed = false;

    for ry in 0..rhu {
        for rx in 0..rwu {
            let (u, v) = apply_affine(&m_roi, rx as f64, ry as f64);
            if !(0.0..=max_p).contains(&u) || !(0.0..=max_p).contains(&v) {
                continue;
            }
            let alpha = sample_f32_plane_bilinear(mask, PATCH, PATCH, u, v) * s;
            if alpha <= 1e-4 {
                continue;
            }
            let hp = sample_f32_plane_bilinear(&patch_hp, PATCH, PATCH, u, v);
            let idx = ry * rwu + rx;
            let new_i = (base.i[idx] + alpha * hp).clamp(0.0, source_max_i);
            if (new_i - base.i[idx]).abs() > 1e-6 {
                base.i[idx] = new_i;
                active_mask[idx] = alpha;
                any_changed = true;
            }
        }
    }

    if any_changed {
        crate::hdr::write_ictcp_to_p010_roi(p010, (w, h), (x0, y0), &base, Some(&active_mask));
    }
    Ok(true)
}

/// Box-averages 10-bit `p010le` luma into YuNet's `[1, 3, 640, 640]` BGR `f32` input tensor for
/// HDR face detection.
fn prepare_yunet_input_p010_into(p010: &[u8], w: u32, h: u32, tensor: &mut Vec<f32>) -> ((usize, usize), (usize, usize)) {
    let scale = (DETECT_MAX_SIDE / w.max(h).max(1) as f32).min(1.0);
    let (pad_w, pad_h) = (DETECT_MAX_SIDE as usize, DETECT_MAX_SIDE as usize);
    let rw = ((w as f32 * scale).round() as usize).clamp(1, pad_w);
    let rh = ((h as f32 * scale).round() as usize).clamp(1, pad_h);
    let plane = pad_w * pad_h;
    tensor.resize(3 * plane, 0.0);
    tensor.fill(0.0);
    let (wu, hu) = (w as usize, h as usize);
    for y in 0..rh {
        let sy0 = y * hu / rh;
        let sy1 = ((y + 1) * hu / rh).max(sy0 + 1).min(hu);
        for x in 0..rw {
            let sx0 = x * wu / rw;
            let sx1 = ((x + 1) * wu / rw).max(sx0 + 1).min(wu);
            let mut sum = 0u64;
            for sy in sy0..sy1 {
                let row = sy * wu;
                for sx in sx0..sx1 {
                    let off = (row + sx) * 2;
                    let y10 = u16::from_le_bytes([p010[off], p010[off + 1]]) >> 6;
                    sum += u64::from(y10);
                }
            }
            let count = ((sy1 - sy0) * (sx1 - sx0)) as u64;
            let y_avg = (sum as f32 / count as f32 - 64.0).clamp(0.0, 876.0) / 876.0 * 255.0;
            let idx = y * pad_w + x;
            tensor[idx] = y_avg;
            tensor[plane + idx] = y_avg;
            tensor[2 * plane + idx] = y_avg;
        }
    }
    ((pad_w, pad_h), (rw, rh))
}

/// Fills `tensor` with the NCHW BGR `[1, 3, 640, 640]` `f32` input (`[0.0, 255.0]`) for YuNet:
/// the picture in the top left corner, black beside it. The model takes no other size.
fn prepare_yunet_input_into(rgb: &[u8], w: u32, h: u32, tensor: &mut Vec<f32>) -> ((usize, usize), (usize, usize)) {
    let scale = (DETECT_MAX_SIDE / w.max(h).max(1) as f32).min(1.0);
    let (pad_w, pad_h) = (DETECT_MAX_SIDE as usize, DETECT_MAX_SIDE as usize);
    let rw = ((w as f32 * scale).round() as usize).clamp(1, pad_w);
    let rh = ((h as f32 * scale).round() as usize).clamp(1, pad_h);
    let plane = pad_w * pad_h;
    tensor.resize(3 * plane, 0.0);
    tensor.fill(0.0);
    let (wu, hu) = (w as usize, h as usize);
    for y in 0..rh {
        let sy = ((y as f64 + 0.5) * hu as f64 / rh as f64 - 0.5).clamp(0.0, (hu - 1) as f64);
        for x in 0..rw {
            let sx = ((x as f64 + 0.5) * wu as f64 / rw as f64 - 0.5).clamp(0.0, (wu - 1) as f64);
            let px = sample_rgb_bilinear(rgb, wu, hu, sx, sy);
            let idx = y * pad_w + x;
            // YuNet expects BGR in [0, 255].
            tensor[idx] = px[2];
            tensor[plane + idx] = px[1];
            tensor[2 * plane + idx] = px[0];
        }
    }
    ((pad_w, pad_h), (rw, rh))
}

/// Box-averages planar BT.709 `yuv444p` directly into YuNet's `[1, 3, 640, 640]` BGR `f32`
/// input tensor without allocating a separate preview image.
fn prepare_yunet_input_yuv444_into(yuv: &[u8], w: u32, h: u32, tensor: &mut Vec<f32>) -> ((usize, usize), (usize, usize)) {
    let scale = (DETECT_MAX_SIDE / w.max(h).max(1) as f32).min(1.0);
    let (pad_w, pad_h) = (DETECT_MAX_SIDE as usize, DETECT_MAX_SIDE as usize);
    let rw = ((w as f32 * scale).round() as usize).clamp(1, pad_w);
    let rh = ((h as f32 * scale).round() as usize).clamp(1, pad_h);
    let plane = pad_w * pad_h;
    tensor.resize(3 * plane, 0.0);
    tensor.fill(0.0);
    let (wu, hu) = (w as usize, h as usize);
    let n = wu * hu;
    let y_plane = &yuv[..n];
    let u_plane = &yuv[n..2 * n];
    let v_plane = &yuv[2 * n..3 * n];
    for y in 0..rh {
        let sy0 = y * hu / rh;
        let sy1 = ((y + 1) * hu / rh).max(sy0 + 1).min(hu);
        for x in 0..rw {
            let sx0 = x * wu / rw;
            let sx1 = ((x + 1) * wu / rw).max(sx0 + 1).min(wu);
            let (mut ys, mut us, mut vs) = (0u64, 0u64, 0u64);
            for sy in sy0..sy1 {
                let row = sy * wu;
                for sx in sx0..sx1 {
                    let si = row + sx;
                    ys += u64::from(y_plane[si]);
                    us += u64::from(u_plane[si]);
                    vs += u64::from(v_plane[si]);
                }
            }
            let count = ((sy1 - sy0) * (sx1 - sx0)) as u64;
            let half = count / 2;
            let px = yuv_pixel_to_rgb(((ys + half) / count) as u8, ((us + half) / count) as u8, ((vs + half) / count) as u8);
            let idx = y * pad_w + x;
            // YuNet expects BGR in [0, 255].
            tensor[idx] = f32::from(px[2]);
            tensor[plane + idx] = f32::from(px[1]);
            tensor[2 * plane + idx] = f32::from(px[0]);
        }
    }
    ((pad_w, pad_h), (rw, rh))
}

/// Metadata for an optional second scalar input (CodeFormer's `w` fidelity weight).
struct WeightInput {
    name: String,
    is_f64: bool,
    shape: Vec<usize>,
}

/// Loaded YuNet face detector and GFPGAN 1.4 / CodeFormer face restorer sessions.
pub struct Restorer {
    detector: Session,
    restorer: Session,
    image_input_name: String,
    weight_input: Option<WeightInput>,
    pub kind: RestorerKind,
    yunet_input: Vec<f32>,
    align_nchw: Vec<f32>,
    patch_rgb: Vec<u8>,
    roi_rgb: Vec<u8>,
}

impl Restorer {
    /// Opens YuNet (on the CPU, where it takes a few milliseconds) and the fixed `512×512`
    /// face restorer (on DirectML on Windows when a GPU provider is available, with automatic
    /// CPU fallback).
    pub fn open(models: &FaceModels, provider: Option<Provider>, tensorrt_rtx: Option<&Path>) -> Result<Self> {
        let _ = tensorrt_rtx;
        let env = crate::onnx::environment()?;
        let detector = Session::builder(&env)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .commit_from_file(&models.detector)
            .map_err(|e| anyhow::anyhow!("loading YuNet detector {}: {e}", models.detector.display()))?;

        let restorer = open_restorer_session(&env, &models.restorer, models.kind, provider)?;
        let image_input_name = restorer
            .inputs()
            .first()
            .map(|o| o.name().to_string())
            .context("face restorer model has no inputs")?;
        let weight_input = restorer.inputs().get(1).map(|o| {
            let is_f64 = o.dtype().tensor_type() == Some(TensorElementType::Float64);
            let rank = o.dtype().tensor_shape().map_or(0, |s| s.len());
            let shape = vec![1usize; rank];
            WeightInput { name: o.name().to_string(), is_f64, shape }
        });
        let yunet_len = 3 * (DETECT_MAX_SIDE as usize) * (DETECT_MAX_SIDE as usize);
        Ok(Self {
            detector,
            restorer,
            image_input_name,
            weight_input,
            kind: models.kind,
            yunet_input: vec![0.0f32; yunet_len],
            align_nchw: Vec::new(),
            patch_rgb: Vec::new(),
            roi_rgb: Vec::new(),
        })
    }

    fn run_yunet_on_scratch(&mut self, (pad_w, pad_h): (usize, usize), (rw, rh): (usize, usize), orig: (u32, u32)) -> Result<Vec<Detection>> {
        let input = TensorRef::from_array_view(([1usize, 3, pad_h, pad_w], self.yunet_input.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
        let outputs = self.detector.run(ort::inputs![input]).map_err(|e| anyhow::anyhow!("running YuNet face detector: {e}"))?;

        let extract = |name: &str| -> Result<&[f32]> {
            let val = outputs.get(name).with_context(|| format!("YuNet output `{name}` missing"))?;
            let (_, data) = val.try_extract_tensor::<f32>().map_err(|e| anyhow::anyhow!("extracting YuNet `{name}`: {e}"))?;
            Ok(data)
        };
        let strides = [
            StrideTensors { stride: 8, cls: extract("cls_8")?, obj: extract("obj_8")?, bbox: extract("bbox_8")?, kps: extract("kps_8")? },
            StrideTensors { stride: 16, cls: extract("cls_16")?, obj: extract("obj_16")?, bbox: extract("bbox_16")?, kps: extract("kps_16")? },
            StrideTensors { stride: 32, cls: extract("cls_32")?, obj: extract("obj_32")?, bbox: extract("bbox_32")?, kps: extract("kps_32")? },
        ];
        Ok(decode_yunet(&strides, (pad_w, pad_h), (rw, rh), orig))
    }

    /// Detects faces in an RGB24 image.
    pub fn detect_rgb(&mut self, rgb: &[u8], w: u32, h: u32) -> Result<Vec<Detection>> {
        if w == 0 || h == 0 || rgb.len() < w as usize * h as usize * 3 {
            return Ok(Vec::new());
        }
        let (pad, fit) = prepare_yunet_input_into(rgb, w, h, &mut self.yunet_input);
        self.run_yunet_on_scratch(pad, fit, (w, h))
    }

    /// Detects faces directly in a planar BT.709 `yuv444p` frame, returning boxes and landmarks in
    /// full `(w, h)` output coordinates with zero per-frame heap allocations on 0-face frames.
    fn detect_yuv444(&mut self, yuv: &[u8], w: u32, h: u32) -> Result<Vec<Detection>> {
        if w == 0 || h == 0 || yuv.len() < w as usize * h as usize * 3 {
            return Ok(Vec::new());
        }
        let (pad, fit) = prepare_yunet_input_yuv444_into(yuv, w, h, &mut self.yunet_input);
        self.run_yunet_on_scratch(pad, fit, (w, h))
    }

    /// Runs the 512×512 face restorer on `self.align_nchw` and writes RGB24 into `self.patch_rgb`.
    fn restore_patch_into(&mut self) -> Result<()> {
        let img = TensorRef::from_array_view(([1usize, 3, PATCH, PATCH], self.align_nchw.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
        let outputs = match &self.weight_input {
            None => self.restorer.run(ort::inputs![self.image_input_name.as_str() => img]),
            Some(w) if w.is_f64 => {
                let w_val = [CODEFORMER_FIDELITY];
                let w_tensor = TensorRef::from_array_view((w.shape.as_slice(), w_val.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = vec![
                    (Cow::Borrowed(self.image_input_name.as_str()), img.into()),
                    (Cow::Borrowed(w.name.as_str()), w_tensor.into()),
                ];
                self.restorer.run(inputs)
            }
            Some(w) => {
                let w_val = [CODEFORMER_FIDELITY as f32];
                let w_tensor = TensorRef::from_array_view((w.shape.as_slice(), w_val.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = vec![
                    (Cow::Borrowed(self.image_input_name.as_str()), img.into()),
                    (Cow::Borrowed(w.name.as_str()), w_tensor.into()),
                ];
                self.restorer.run(inputs)
            }
        }
        .map_err(|e| anyhow::anyhow!("running {}: {e}", self.kind.label()))?;

        let (_, data) = outputs[0].try_extract_tensor::<f32>().map_err(|e| anyhow::anyhow!("extracting {} output: {e}", self.kind.label()))?;
        let plane = PATCH * PATCH;
        if data.len() < 3 * plane {
            bail!("{} gave {} values, expected {}", self.kind.label(), data.len(), 3 * plane);
        }
        self.patch_rgb.resize(plane * 3, 0);
        let to_u8 = |v: f32| ((v.clamp(-1.0, 1.0) * 0.5 + 0.5) * 255.0).round() as u8;
        for (px, ((&r, &g), &b)) in self.patch_rgb
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(data[..plane].iter().zip(&data[plane..2 * plane]).zip(&data[2 * plane..3 * plane]))
        {
            px[0] = to_u8(r);
            px[1] = to_u8(g);
            px[2] = to_u8(b);
        }
        Ok(())
    }

    fn restore_face_in_rgb(&mut self, rgb: &mut [u8], w: u32, h: u32, landmarks: &[(f32, f32); 5], strength: f32) -> Result<bool> {
        let Some(m) = estimate_similarity(landmarks, &FFHQ_TEMPLATE) else { return Ok(false) };
        let Some(inv_m) = invert_affine(m) else { return Ok(false) };
        align_512_into(rgb, w, h, &inv_m, &mut self.align_nchw);
        self.restore_patch_into()?;
        paste_back_feathered(rgb, (w, h), &m, &inv_m, &self.patch_rgb, strength);
        Ok(true)
    }

    /// Detects and restores every face in an RGB24 buffer in place. Returns the number of restored faces.
    pub fn restore_rgb(&mut self, rgb: &mut [u8], w: u32, h: u32, strength: f32) -> Result<usize> {
        self.restore_rgb_cancellable(rgb, w, h, strength, &Cancel::default())
    }

    /// Like [`Restorer::restore_rgb`], checking `cancel` before detection and before each face.
    pub fn restore_rgb_cancellable(&mut self, rgb: &mut [u8], w: u32, h: u32, strength: f32, cancel: &Cancel) -> Result<usize> {
        let s = strength.clamp(0.0, 1.0);
        if s <= 0.0 || w == 0 || h == 0 {
            return Ok(0);
        }
        cancel.check()?;
        let faces = self.detect_rgb(rgb, w, h)?;
        let mut restored = 0usize;
        for face in &faces {
            cancel.check()?;
            if self.restore_face_in_rgb(rgb, w, h, &face.landmarks, s)? {
                restored += 1;
            }
        }
        Ok(restored)
    }

    /// Fast ROI-accelerated face restoration directly on a planar BT.709 limited-range `yuv444p`
    /// video frame. Frames with zero detected faces return immediately without touching full-res
    /// pixels; when faces are present, only each face's projected `512×512` ROI is converted
    /// to/from RGB.
    pub fn restore_yuv444(&mut self, yuv: &mut [u8], w: u32, h: u32, strength: f32) -> Result<usize> {
        self.restore_yuv444_cancellable(yuv, w, h, strength, &Cancel::default())
    }

    /// Like [`Restorer::restore_yuv444`], checking `cancel` before detection and before each face.
    pub fn restore_yuv444_cancellable(&mut self, yuv: &mut [u8], w: u32, h: u32, strength: f32, cancel: &Cancel) -> Result<usize> {
        let s = strength.clamp(0.0, 1.0);
        let need = w as usize * h as usize * 3;
        if s <= 0.0 || w == 0 || h == 0 || yuv.len() < need {
            return Ok(0);
        }
        cancel.check()?;
        let faces = self.detect_yuv444(yuv, w, h)?;
        if faces.is_empty() {
            return Ok(0);
        }
        let mut restored = 0usize;
        for face in &faces {
            cancel.check()?;
            let Some(m) = estimate_similarity(&face.landmarks, &FFHQ_TEMPLATE) else { continue };
            let Some(inv_m) = invert_affine(m) else { continue };
            let Some(roi @ (x0, y0, rw, rh)) = roi_for_affine(&inv_m, w, h) else { continue };
            let (ox, oy) = (f64::from(x0), f64::from(y0));
            let m_roi = [
                [m[0][0], m[0][1], m[0][0] * ox + m[0][1] * oy + m[0][2]],
                [m[1][0], m[1][1], m[1][0] * ox + m[1][1] * oy + m[1][2]],
            ];
            let inv_m_roi = [
                [inv_m[0][0], inv_m[0][1], inv_m[0][2] - ox],
                [inv_m[1][0], inv_m[1][1], inv_m[1][2] - oy],
            ];
            extract_yuv_roi_into(yuv, (w, h), roi, &mut self.roi_rgb);
            align_512_into(&self.roi_rgb, rw, rh, &inv_m_roi, &mut self.align_nchw);
            self.restore_patch_into()?;
            paste_back_feathered(&mut self.roi_rgb, (rw, rh), &m_roi, &inv_m_roi, &self.patch_rgb, s);
            write_yuv_roi(yuv, (w, h), roi, &self.roi_rgb);
            restored += 1;
        }
        Ok(restored)
    }

    /// Frequency-decoupled BT.2100 `ICtCp` face restoration directly on a 10-bit `p010le` HDR
    /// video frame, preserving BT.2020 chroma and peak luminance with zero clipping.
    pub fn restore_p010_hdr(
        &mut self,
        p010: &mut [u8],
        w: u32,
        h: u32,
        transfer: crate::hdr::HdrTransfer,
        strength: f32,
    ) -> Result<usize> {
        self.restore_p010_hdr_cancellable(p010, w, h, transfer, strength, &Cancel::default())
    }

    /// Like [`Restorer::restore_p010_hdr`], checking `cancel` before detection and before each face.
    pub fn restore_p010_hdr_cancellable(
        &mut self,
        p010: &mut [u8],
        w: u32,
        h: u32,
        transfer: crate::hdr::HdrTransfer,
        strength: f32,
        cancel: &Cancel,
    ) -> Result<usize> {
        let s = strength.clamp(0.0, 1.0);
        let need = crate::hdr::p010_frame_bytes(w, h);
        if s <= 0.0 || w == 0 || h == 0 || p010.len() < need {
            return Ok(0);
        }
        cancel.check()?;
        let (pad, fit) = prepare_yunet_input_p010_into(p010, w, h, &mut self.yunet_input);
        let faces = self.run_yunet_on_scratch(pad, fit, (w, h))?;
        if faces.is_empty() {
            return Ok(0);
        }
        let mut restored = 0usize;
        for face in &faces {
            cancel.check()?;
            let Some(m) = estimate_similarity(&face.landmarks, &FFHQ_TEMPLATE) else { continue };
            let Some(inv_m) = invert_affine(m) else { continue };
            let Some(raw_roi) = roi_for_affine(&inv_m, w, h) else { continue };
            let roi @ (x0, y0, rw, rh) = align_roi_even(raw_roi, w, h);
            let (ox, oy) = (f64::from(x0), f64::from(y0));
            let inv_m_roi = [
                [inv_m[0][0], inv_m[0][1], inv_m[0][2] - ox],
                [inv_m[1][0], inv_m[1][1], inv_m[1][2] - oy],
            ];
            let ictcp_roi = crate::hdr::ictcp_from_p010_roi(p010, (w, h), roi, transfer)?;
            self.roi_rgb = crate::hdr::ictcp_intensity_to_rgb24(&ictcp_roi);
            align_512_into(&self.roi_rgb, rw, rh, &inv_m_roi, &mut self.align_nchw);
            self.restore_patch_into()?;
            if restore_roi_ictcp_hdr(p010, (w, h), transfer, &m, &inv_m, &self.patch_rgb, s)? {
                restored += 1;
            }
        }
        Ok(restored)
    }
}

fn open_restorer_session(env: &ort::environment::Environment, path: &Path, kind: RestorerKind, provider: Option<Provider>) -> Result<Session> {
    #[cfg(windows)]
    if provider.is_some() {
        let attempt = (|| -> Result<Session> {
            let mut builder = Session::builder(env)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .with_execution_providers([ep::DirectML::default().build().error_on_failure()])
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            builder.commit_from_file(path).map_err(|e| anyhow::anyhow!("{e}"))
        })();
        match attempt {
            Ok(session) => return Ok(session),
            Err(e) => tracing::warn!("DirectML failed for {}, falling back to CPU: {e}", kind.label()),
        }
    }
    #[cfg(not(windows))]
    let _ = provider;
    Session::builder(env)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .commit_from_file(path)
        .map_err(|e| anyhow::anyhow!("loading {} {}: {e}", kind.label(), path.display()))
}

type PreviewCacheKey = (FaceModels, Option<Provider>, Option<PathBuf>);
static PREVIEW_RESTORER: Mutex<Option<(PreviewCacheKey, Restorer)>> = Mutex::new(None);

/// Runs `f` with a cached preview [`Restorer`] so scrubbing frames or dragging the strength slider
/// does not reload the 340 MB model every time.
pub fn with_preview_restorer<T>(
    models: &FaceModels,
    provider: Option<Provider>,
    tensorrt_rtx: Option<&Path>,
    f: impl FnOnce(&mut Restorer) -> Result<T>,
) -> Result<T> {
    let mut kept = PREVIEW_RESTORER.lock().unwrap_or_else(|e| e.into_inner());
    let key = (models.clone(), provider, tensorrt_rtx.map(Path::to_path_buf));
    if kept.as_ref().is_none_or(|(k, _)| *k != key) {
        *kept = None;
        *kept = Some((key, Restorer::open(models, provider, tensorrt_rtx)?));
    }
    let (_, restorer) = kept.as_mut().expect("just loaded");
    f(restorer)
}

/// Whether a cached preview [`Restorer`] is currently loaded or busy.
pub(crate) fn keeps_any() -> bool {
    PREVIEW_RESTORER.try_lock().map_or(true, |k| k.is_some())
}

/// Frees the cached preview [`Restorer`] (called alongside [`crate::onnx::release_kept`]).
pub fn release_kept() {
    *PREVIEW_RESTORER.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yunet_decode_and_nms_extracts_boxes_and_landmarks() {
        let (pad_w, pad_h) = (64usize, 64usize);
        let (rw, rh) = (64usize, 64usize);
        let (orig_w, orig_h) = (640u32, 640u32); // 10x scale back

        // Stride 8 -> 8x8 = 64 cells; Stride 16 -> 4x4 = 16 cells; Stride 32 -> 2x2 = 4 cells
        let mut cls8 = vec![0.0f32; 64];
        let mut obj8 = vec![0.0f32; 64];
        let mut bbox8 = vec![0.0f32; 64 * 4];
        let mut kps8 = vec![0.0f32; 64 * 10];

        // Strong face at cell (row=3, col=4) -> cx = (4 + 0.5)*8 = 36, cy = (3 + 0.5)*8 = 28
        // w = exp(ln(2))*8 = 16 -> 160 px in orig; h = 16 -> 160 px in orig
        let idx_a = 3 * 8 + 4;
        cls8[idx_a] = 0.95;
        obj8[idx_a] = 0.90;
        bbox8[idx_a * 4..idx_a * 4 + 4].copy_from_slice(&[0.5, 0.5, 2.0f32.ln(), 2.0f32.ln()]);
        for k in 0..5 {
            kps8[idx_a * 10 + k * 2] = 0.2 + k as f32 * 0.1;
            kps8[idx_a * 10 + k * 2 + 1] = 0.3 + k as f32 * 0.1;
        }

        // Overlapping duplicate at adjacent cell (row=3, col=4) -> use stride 16 cell (row=1, col=2)
        // with lower score that overlaps strongly with idx_a and should be suppressed by NMS.
        let mut cls16 = vec![0.0f32; 16];
        let mut obj16 = vec![0.0f32; 16];
        let mut bbox16 = vec![0.0f32; 16 * 4];
        let kps16 = vec![0.0f32; 16 * 10];
        let idx_dup = 4 + 2; // col=2, row=1 -> cx = (2+0.25)*16 = 36, cy = (1+0.75)*16 = 28
        cls16[idx_dup] = 0.75;
        obj16[idx_dup] = 0.75;
        bbox16[idx_dup * 4..idx_dup * 4 + 4].copy_from_slice(&[0.25, 0.75, 0.0, 0.0]); // w=16, h=16

        // Separate face on stride 32 at cell (row=0, col=0) -> cx=8, cy=8, w=16, h=16 -> [0,0,160,160]
        let mut cls32 = vec![0.0f32; 4];
        let mut obj32 = vec![0.0f32; 4];
        let mut bbox32 = vec![0.0f32; 4 * 4];
        let kps32 = vec![0.0f32; 4 * 10];
        cls32[0] = 0.85;
        obj32[0] = 0.80;
        bbox32[0..4].copy_from_slice(&[0.25, 0.25, 0.5f32.ln(), 0.5f32.ln()]);

        let strides = [
            StrideTensors { stride: 8, cls: &cls8, obj: &obj8, bbox: &bbox8, kps: &kps8 },
            StrideTensors { stride: 16, cls: &cls16, obj: &obj16, bbox: &bbox16, kps: &kps16 },
            StrideTensors { stride: 32, cls: &cls32, obj: &obj32, bbox: &bbox32, kps: &kps32 },
        ];
        let dets = decode_yunet(&strides, (pad_w, pad_h), (rw, rh), (orig_w, orig_h));
        assert_eq!(dets.len(), 2, "overlapping duplicate should be suppressed: {dets:?}");
        let top = &dets[0];
        assert!((top.score - (0.95f32 * 0.90).sqrt()).abs() < 1e-4);
        assert!((top.x1 - 280.0).abs() < 1e-2 && (top.y1 - 200.0).abs() < 1e-2, "{top:?}");
        assert!((top.x2 - 440.0).abs() < 1e-2 && (top.y2 - 360.0).abs() < 1e-2, "{top:?}");
        // Landmark 0: (4 + 0.2)*8*10 = 336.0, (3 + 0.3)*8*10 = 264.0
        assert!((top.landmarks[0].0 - 336.0).abs() < 1e-2 && (top.landmarks[0].1 - 264.0).abs() < 1e-2, "{:?}", top.landmarks[0]);
    }

    /// The model file refuses every other size.
    #[test]
    fn the_detector_always_gets_640_by_640() {
        let mut tensor = Vec::new();
        for (w, h, fits) in [(1280, 720, (640, 360)), (480, 640, (480, 640)), (100, 40, (100, 40)), (3000, 1, (640, 1))] {
            let rgb = vec![200u8; w as usize * h as usize * 3];
            let (pad, size) = prepare_yunet_input_into(&rgb, w, h, &mut tensor);
            assert_eq!((tensor.len(), pad, size), (3 * 640 * 640, (640, 640), fits), "{w}x{h}");
            let inside = tensor[..640 * 640].iter().filter(|v| **v > 0.0).count();
            assert_eq!(inside, fits.0 * fits.1, "{w}x{h}: the rest stays black");
        }
    }

    #[test]
    fn small_face_in_4k_yuv444_frame_is_not_dropped() {
        // 3840x2160 box-averaged directly into YuNet's 640x640 tensor maps to active area (640, 360).
        let (orig_w, orig_h) = (3840u32, 2160u32);
        let (pad_w, pad_h) = (640usize, 640usize);
        let (rw, rh) = (640usize, 360usize);
        let cols = pad_w / 8;
        let rows = pad_h / 8;
        let cells = rows * cols;
        let mut cls8 = vec![0.0f32; cells];
        let mut obj8 = vec![0.0f32; cells];
        let mut bbox8 = vec![0.0f32; cells * 4];
        let mut kps8 = vec![0.0f32; cells * 10];

        // A 60x60 px face in 4K is 10x10 px in 640x360 YuNet space (< 24 px in 640p, >= 24 px in 4K).
        let idx = 20 * cols + 40;
        cls8[idx] = 0.95;
        obj8[idx] = 0.95;
        let ln_size = (10.0f32 / 8.0).ln();
        bbox8[idx * 4..idx * 4 + 4].copy_from_slice(&[0.5, 0.5, ln_size, ln_size]);
        for k in 0..5 {
            kps8[idx * 10 + k * 2] = 0.2 + k as f32 * 0.1;
            kps8[idx * 10 + k * 2 + 1] = 0.2 + k as f32 * 0.1;
        }
        let strides = [StrideTensors { stride: 8, cls: &cls8, obj: &obj8, bbox: &bbox8, kps: &kps8 }];
        let dets = decode_yunet(&strides, (pad_w, pad_h), (rw, rh), (orig_w, orig_h));
        assert_eq!(dets.len(), 1, "60x60 face in 4K must not be filtered out: {dets:?}");
        let face = &dets[0];
        assert!(((face.x2 - face.x1) - 60.0).abs() < 0.5 && ((face.y2 - face.y1) - 60.0).abs() < 0.5, "{face:?}");

        // Verify direct yuv444p box-averaging into 640x640 tensor produces exact white active region.
        let (tw, th) = (1280u32, 720u32);
        let n = tw as usize * th as usize;
        let mut yuv = vec![128u8; n * 3];
        yuv[..n].fill(235); // limited-range BT.709 white -> RGB (255, 255, 255)
        let mut tensor = Vec::new();
        let (pad, fit) = prepare_yunet_input_yuv444_into(&yuv, tw, th, &mut tensor);
        assert_eq!((pad, fit), ((640, 640), (640, 360)));
        assert!((tensor[0] - 255.0).abs() < 1.0 && tensor[360 * 640] == 0.0);
    }

    #[test]
    fn tilted_face_roi_covers_all_four_aligned_patch_corners() {
        // 45-degree rotated face centered at (500, 500) in a 1000x1000 frame.
        let theta = std::f64::consts::FRAC_PI_4;
        let (c, s) = (theta.cos() * 0.5, theta.sin() * 0.5);
        // inv_m maps patch (0..511, 0..511) around (500, 500).
        let inv_m = [
            [c, -s, 500.0 - 255.5 * (c - s)],
            [s, c, 500.0 - 255.5 * (s + c)],
        ];
        let (x0, y0, rw, rh) = roi_for_affine(&inv_m, 1000, 1000).unwrap();
        for (cu, cv) in [(0.0, 0.0), (511.0, 0.0), (0.0, 511.0), (511.0, 511.0)] {
            let (dx, dy) = apply_affine(&inv_m, cu, cv);
            assert!(dx >= f64::from(x0) && dx <= f64::from(x0 + rw), "x={dx} outside {x0}..{}", x0 + rw);
            assert!(dy >= f64::from(y0) && dy <= f64::from(y0 + rh), "y={dy} outside {y0}..{}", y0 + rh);
        }
    }

    #[test]
    fn umeyama_similarity_recovers_exact_scale_rotation_translation() {
        let scale = 1.75f64;
        let theta = 0.42f64; // ~24 degrees
        let (tx, ty) = (83.5f64, -41.25f64);
        let (c, s) = (scale * theta.cos(), scale * theta.sin());
        let src: [(f32, f32); 5] = [
            (100.0, 120.0),
            (180.0, 125.0),
            (142.0, 168.0),
            (112.0, 204.0),
            (175.0, 201.0),
        ];
        let mut dst = [(0.0f32, 0.0f32); 5];
        for (i, &(x, y)) in src.iter().enumerate() {
            let nx = c * f64::from(x) - s * f64::from(y) + tx;
            let ny = s * f64::from(x) + c * f64::from(y) + ty;
            dst[i] = (nx as f32, ny as f32);
        }
        let m = estimate_similarity(&src, &dst).expect("non-degenerate similarity");
        assert!((m[0][0] - c).abs() < 1e-4 && (m[0][1] + s).abs() < 1e-4 && (m[0][2] - tx).abs() < 1e-4, "{m:?}");
        assert!((m[1][0] - s).abs() < 1e-4 && (m[1][1] - c).abs() < 1e-4 && (m[1][2] - ty).abs() < 1e-4, "{m:?}");

        let inv = invert_affine(m).expect("invertible");
        for &(x, y) in &src {
            let (dx, dy) = apply_affine(&m, f64::from(x), f64::from(y));
            let (rx, ry) = apply_affine(&inv, dx, dy);
            assert!((rx - f64::from(x)).abs() < 1e-4 && (ry - f64::from(y)).abs() < 1e-4);
        }
    }

    #[test]
    fn feathered_paste_back_blends_smoothly_without_hard_edges() {
        let (w, h) = (600u32, 600u32);
        let mut dst = vec![40u8; w as usize * h as usize * 3];
        let restored = vec![220u8; PATCH * PATCH * 3];
        // Place the 512x512 patch centered at offset (44, 44) in the 600x600 image.
        let m = [[1.0, 0.0, -44.0], [0.0, 1.0, -44.0]];
        let inv_m = invert_affine(m).unwrap();
        paste_back_feathered(&mut dst, (w, h), &m, &inv_m, &restored, 1.0);

        let px = |x: usize, y: usize| dst[(y * w as usize + x) * 3];
        // Outside patch stays untouched (40).
        assert_eq!(px(10, 10), 40);
        // Very border of patch (x=44) has mask=0 -> untouched (40).
        assert_eq!(px(44, 300), 40);
        // Interior center (x=300, y=300) has mask=1 -> full restored value (220).
        assert_eq!(px(300, 300), 220);
        // Across the 48 px feather rim, adjacent pixels never jump abruptly.
        let mut max_step = 0i32;
        for x in 40..100 {
            let step = (i32::from(px(x + 1, 300)) - i32::from(px(x, 300))).abs();
            max_step = max_step.max(step);
        }
        assert!(max_step <= 8, "feathered rim should transition smoothly, max_step={max_step}");
    }

    #[test]
    fn roi_yuv444_round_trip_preserves_non_face_pixels() {
        let (w, h) = (128u32, 96u32);
        let n = w as usize * h as usize;
        let mut yuv = vec![0u8; n * 3];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = y * w as usize + x;
                yuv[i] = (16 + ((x * 3 + y * 5) % 210)) as u8;
                yuv[n + i] = (64 + ((x * 7) % 128)) as u8;
                yuv[2 * n + i] = (64 + ((y * 11) % 128)) as u8;
            }
        }
        let before = yuv.clone();
        let roi = (32, 24, 40, 32);
        let mut roi_rgb = Vec::new();
        extract_yuv_roi_into(&yuv, (w, h), roi, &mut roi_rgb);
        // Brighten the ROI slightly to simulate a face edit.
        for v in &mut roi_rgb {
            *v = v.saturating_add(15);
        }
        write_yuv_roi(&mut yuv, (w, h), roi, &roi_rgb);

        for y in 0..h as usize {
            for x in 0..w as usize {
                let inside = (32..72).contains(&x) && (24..56).contains(&y);
                let i = y * w as usize + x;
                if !inside {
                    assert_eq!((yuv[i], yuv[n + i], yuv[2 * n + i]), (before[i], before[n + i], before[2 * n + i]));
                }
            }
        }
        // Inside ROI should actually have changed.
        let center = 40 * w as usize + 50;
        assert_ne!(yuv[center], before[center]);
    }

    #[test]
    fn hdr_ictcp_face_roi_preserves_non_face_pixels_flat_chroma_and_peak_luminance() {
        use crate::hdr::{HdrTransfer, IctcpFrame, ictcp_from_p010, ictcp_to_p010, pq_inv_eotf};

        let (w, h) = (128u32, 128u32);
        let n = (w * h) as usize;
        // Uniform saturated BT.2020 HDR frame at ~1000 nits with distinct non-zero Ct/Cp chroma.
        let base_i = pq_inv_eotf(1000.0 / 10_000.0) as f32;
        let base_ct = 0.08f32;
        let base_cp = -0.06f32;
        let frame = IctcpFrame {
            width: w,
            height: h,
            transfer: HdrTransfer::Pq,
            i: vec![base_i; n],
            ct: vec![base_ct; n],
            cp: vec![base_cp; n],
        };
        let orig_p010 = ictcp_to_p010(&frame);

        // Place the 512x512 aligned face patch mapped into [32..96, 32..96] (scale 8x into 512).
        let m = [[8.0, 0.0, -256.0], [0.0, 8.0, -256.0]];
        let inv_m = invert_affine(m).unwrap();

        // 1. Flat restored patch with +40 brightness bias -> high-pass is 0 -> frame is bit-exact!
        let mut flat_p010 = orig_p010.clone();
        let flat_patch = vec![230u8; PATCH * PATCH * 3];
        assert!(restore_roi_ictcp_hdr(&mut flat_p010, (w, h), HdrTransfer::Pq, &m, &inv_m, &flat_patch, 0.85).unwrap());
        assert_eq!(flat_p010, orig_p010, "flat patch must leave HDR luma and chroma bit-exact");

        // 2. Restored patch with crisp high-frequency eye detail -> transfers detail inside face,
        //    never touches pixels outside the face ROI, never overshoots source peak, preserves chroma.
        let mut detail_p010 = orig_p010.clone();
        let mut detail_patch = vec![140u8; PATCH * PATCH * 3];
        for y in 200..312 {
            for x in 200..312 {
                let v = if ((x / 4) + (y / 4)) % 2 == 0 { 255u8 } else { 40u8 };
                let idx = (y * PATCH + x) * 3;
                detail_patch[idx..idx + 3].copy_from_slice(&[v, v, v]);
            }
        }
        assert!(restore_roi_ictcp_hdr(&mut detail_p010, (w, h), HdrTransfer::Pq, &m, &inv_m, &detail_patch, 0.8).unwrap());

        let orig_ictcp = ictcp_from_p010(&orig_p010, w, h, HdrTransfer::Pq).unwrap();
        let out_ictcp = ictcp_from_p010(&detail_p010, w, h, HdrTransfer::Pq).unwrap();

        // Non-face corner pixels must be byte-identical in p010.
        for y in 0..24usize {
            for x in 0..24usize {
                let off = (y * w as usize + x) * 2;
                assert_eq!(&detail_p010[off..off + 2], &orig_p010[off..off + 2], "non-face pixel ({x},{y}) changed");
            }
        }
        // Peak intensity must never exceed source peak (zero clipping / overshoot).
        assert!(out_ictcp.max_intensity() <= orig_ictcp.max_intensity() + 0.002);
        // Chroma Ct/Cp across the entire frame stays tightly locked to the original BT.2020 chroma.
        let max_ct_err = orig_ictcp.ct.iter().zip(&out_ictcp.ct).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        let max_cp_err = orig_ictcp.cp.iter().zip(&out_ictcp.cp).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_ct_err < 0.01 && max_cp_err < 0.01, "HDR chroma drifted: ct={max_ct_err}, cp={max_cp_err}");
        // Interior face pixels actually received high-frequency detail transfer.
        let center_changes = (52..76usize)
            .flat_map(|y| (52..76usize).map(move |x| y * w as usize + x))
            .filter(|&i| (out_ictcp.i[i] - orig_ictcp.i[i]).abs() > 0.002)
            .count();
        assert!(center_changes > 0, "expected face interior to receive ICtCp high-pass detail");
    }

    #[cfg(windows)]
    #[test]
    fn install_files_verifies_checksum_and_cleans_up_on_mismatch() {
        let dir = std::env::temp_dir().join(format!("upscaler-face-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        let dst = dir.join("models");
        std::fs::create_dir_all(&src).unwrap();
        let f1 = src.join("det.onnx");
        let f2 = src.join("rest.onnx");
        std::fs::write(&f1, b"fake yunet bytes").unwrap();
        std::fs::write(&f2, b"fake gfpgan bytes").unwrap();
        let url1: &'static str = format!("file:///{}", f1.display().to_string().replace('\\', "/")).leak();
        let url2: &'static str = format!("file:///{}", f2.display().to_string().replace('\\', "/")).leak();
        let sha1: &'static str = crate::ffmpeg::checksum(&f1, &Cancel::default()).unwrap().leak();
        let sha2: &'static str = crate::ffmpeg::checksum(&f2, &Cancel::default()).unwrap().leak();

        let bad = [
            ModelFile { file: "det.onnx", url: url1, bytes: 16, sha256: sha1 },
            ModelFile { file: "rest.onnx", url: url2, bytes: 17, sha256: "0000000000000000000000000000000000000000000000000000000000000000" },
        ];
        let err = install_files("test files", &bad, &dst, &Cancel::default(), &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("isn't the file it should be"), "{err:#}");
        assert!(!dst.join("det.onnx").exists(), "atomic failure leaves destination clean");
        assert!(!dst.join("rest.onnx").exists());
        assert!(!dst.join(WORK).exists(), "partial work folder removed on failure");

        let good = [
            ModelFile { file: "det.onnx", url: url1, bytes: 16, sha256: sha1 },
            ModelFile { file: "rest.onnx", url: url2, bytes: 17, sha256: sha2 },
        ];
        install_files("test files", &good, &dst, &Cancel::default(), &mut |_| {}).unwrap();
        assert_eq!(std::fs::read(dst.join("det.onnx")).unwrap(), b"fake yunet bytes");
        assert_eq!(std::fs::read(dst.join("rest.onnx")).unwrap(), b"fake gfpgan bytes");
        assert!(!dst.join(WORK).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
