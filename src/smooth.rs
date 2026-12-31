//! Smoother motion: twice the frame rate, by making a frame between every two.
//!
//! When `rife-v4.25.onnx` is installed in `models/`, frame interpolation runs natively in-process
//! via ONNX Runtime (`NativeRife`) with a pure-Rust 512-bin 3D RGB scene-cut detector (`is_cut`)
//! — zero Python/ComfyUI dependency and zero intermediate `smoothed.mkv` disk writes when fused
//! with AI upscaling or direct streaming encode.
//!
//! When `rife-v4.25.onnx` is absent, [`find_preferred`] falls back transparently to a RIFE model
//! in the user's ComfyUI (`assets/comfy/upscaler_smooth.py`), which streams frames through FFmpeg
//! in resumable 30-second pieces. Where the picture cuts to another scene, or doesn't move, a frame
//! is shown twice rather than blended.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
#[cfg(windows)]
use ort::ep;
use ort::session::{Session, SessionInputValue};
use ort::value::{TensorElementType, TensorRef};
use serde_json::json;

use crate::comfy::{self, Comfy};
use crate::estimate;
use crate::job::{self, Cancel, Cancelled, Progress, RemoveOnDrop, Settings};
use crate::media::Media;
use crate::options::{AiEngine, Codec, Container, Method, Plan, Provider};
use crate::tools::Tools;
use crate::units;

/// The node, put next to the app's own ComfyUI server.
pub const NODE: &str = include_str!("../assets/comfy/upscaler_smooth.py");
const MODEL: &str = "rife_v4.26.safetensors";
const FOLDER: &str = "frame_interpolation";

/// Availability string reported when native ONNX RIFE v4.25 is installed.
pub const NATIVE_READY_LABEL: &str = "RIFE native ONNX ready";
/// Availability string reported when falling back to ComfyUI RIFE.
pub const COMFY_READY_LABEL: &str = "RIFE ready (ComfyUI)";

/// What makes the interpolated frames: either native in-process ONNX `RIFE v4.25` (preferred,
/// zero Python/ComfyUI and zero `smoothed.mkv` disk writes) or ComfyUI fallback.
#[derive(Debug, Clone)]
pub enum Smoother {
    Native {
        model: PathBuf,
        provider: Provider,
        tensorrt_rtx: Option<PathBuf>,
    },
    Comfy {
        comfy: Comfy,
        model: String,
    },
}

impl Smoother {
    /// Whether this smoother runs natively in ONNX Runtime without ComfyUI or Python.
    pub fn is_native(&self) -> bool {
        matches!(self, Smoother::Native { .. })
    }

    /// Plain-English readiness status for diagnostics and Cubiculum finishing UI.
    pub fn availability_label(&self) -> &'static str {
        match self {
            Smoother::Native { .. } => NATIVE_READY_LABEL,
            Smoother::Comfy { .. } => COMFY_READY_LABEL,
        }
    }

    /// Stable identifier hashed into resumable segment cache keys (`job_key` / `smooth::key`).
    pub fn model_fingerprint(&self) -> String {
        match self {
            Smoother::Native { model, provider, .. } => {
                let name = model.file_name().map_or_else(|| "rife-v4.25.onnx".to_string(), |n| n.to_string_lossy().into_owned());
                let size = std::fs::metadata(model).map_or(0, |m| m.len());
                format!("native:{name}:{size}:{}", provider.label())
            }
            Smoother::Comfy { model, .. } => format!("comfy:{model}"),
        }
    }
}

/// Checks for the native ONNX `rife-v4.25.onnx` smoother in `tools` (no ComfyUI needed).
pub fn find_native(tools: &Tools) -> Option<Smoother> {
    let model = tools.rife_onnx.as_ref()?;
    let provider = match tools.ai {
        Some(AiEngine::Span(p)) => p,
        None if tools.tensorrt_rtx.is_some() => Provider::TensorRtRtx,
        None => Provider::DirectMl,
    };
    Some(Smoother::Native {
        model: model.clone(),
        provider,
        tensorrt_rtx: tools.tensorrt_rtx.clone(),
    })
}

/// Prefers native ONNX `rife-v4.25.onnx` from `tools` first; falls back to ComfyUI RIFE only
/// when the ONNX model is not installed.
pub fn find_preferred(tools: &Tools, comfy_root: &Path, comfy_models: &Path) -> Result<Smoother, String> {
    if let Some(native) = find_native(tools) {
        return Ok(native);
    }
    find(comfy_root, comfy_models)
}

/// Finds a ComfyUI RIFE smoother, or says in plain words what is missing.
pub fn find(root: &Path, models: &Path) -> Result<Smoother, String> {
    let comfy = Comfy::find(root, models).map_err(|e| format!("{e:#}"))?;
    if !comfy.root.join("comfy_extras").join("nodes_frame_interpolation.py").is_file() {
        return Err("Your ComfyUI is too old for this. Update it to 0.43 or later.".into());
    }
    let mut found: Vec<String> = [&comfy.models, &comfy.root.join("models")]
        .iter()
        .flat_map(|m| comfy::list_safetensors(&m.join(FOLDER)))
        .filter(|n| n.starts_with("rife"))
        .collect();
    found.sort();
    let model = found.iter().find(|n| *n == MODEL).or(found.last()).cloned();
    match model {
        Some(model) => Ok(Smoother::Comfy { comfy, model }),
        None => Err(format!(
            "Needs {} in models/ or {MODEL} (22.7 MB) in {}.",
            crate::onnx::RIFE_V425_FILE,
            comfy.models.join(FOLDER).display()
        )),
    }
}

/// Pure-Rust scene-cut and static-frame detector matching `assets/comfy/upscaler_smooth.py`.
///
/// Performs a `4×4` box downsample into an `8×8×8` (512-bin) 3D RGB color histogram and computes:
/// - `colours`: half the L1 distance between normalized 512-bin histograms (`0.0..=1.0`)
/// - `moves`: max-over-RGB mean absolute spatial difference scaled to `0.0..=100.0`
///
/// Returns `true` (bypass RIFE and duplicate the frame instead of ghost-blending) when:
/// `moves == 0.0 || colours > 0.4 || (colours > 0.2 && moves.min((moves - old_prev_moves).abs()) > 15.0)`
/// and updates `*prev_moves = moves`.
pub fn is_cut(prev_rgb: &[u8], curr_rgb: &[u8], width: usize, height: usize, prev_moves: &mut f32) -> bool {
    let expected = width.saturating_mul(height).saturating_mul(3);
    if width == 0 || height == 0 || prev_rgb.len() < expected || curr_rgb.len() < expected {
        return true;
    }
    let bw = width.min(4);
    let bh = height.min(4);
    let sw = width / bw;
    let sh = height / bh;
    let cells = sw * sh;
    if cells == 0 {
        return true;
    }

    let mut hist_prev = [0u32; 512];
    let mut hist_curr = [0u32; 512];
    let block_scale = 1.0f32 / ((bw * bh) as f32 * 255.0);
    let mut diff_r = 0.0f64;
    let mut diff_g = 0.0f64;
    let mut diff_b = 0.0f64;
    let row_stride = width * 3;

    for by in 0..sh {
        let y0 = by * bh;
        for bx in 0..sw {
            let x0 = bx * bw;
            let (mut pr, mut pg, mut pb) = (0u32, 0u32, 0u32);
            let (mut cr, mut cg, mut cb) = (0u32, 0u32, 0u32);
            for dy in 0..bh {
                let row = (y0 + dy) * row_stride + x0 * 3;
                let p_slice = &prev_rgb[row..row + bw * 3];
                let c_slice = &curr_rgb[row..row + bw * 3];
                for dx in 0..bw {
                    let o = dx * 3;
                    pr += u32::from(p_slice[o]);
                    pg += u32::from(p_slice[o + 1]);
                    pb += u32::from(p_slice[o + 2]);
                    cr += u32::from(c_slice[o]);
                    cg += u32::from(c_slice[o + 1]);
                    cb += u32::from(c_slice[o + 2]);
                }
            }
            let pr_f = (pr as f32 * block_scale).clamp(0.0, 1.0);
            let pg_f = (pg as f32 * block_scale).clamp(0.0, 1.0);
            let pb_f = (pb as f32 * block_scale).clamp(0.0, 1.0);
            let cr_f = (cr as f32 * block_scale).clamp(0.0, 1.0);
            let cg_f = (cg as f32 * block_scale).clamp(0.0, 1.0);
            let cb_f = (cb as f32 * block_scale).clamp(0.0, 1.0);

            diff_r += f64::from((pr_f - cr_f).abs());
            diff_g += f64::from((pg_f - cg_f).abs());
            diff_b += f64::from((pb_f - cb_f).abs());

            let p_bin = ((pr_f * 7.999) as usize) * 64 + ((pg_f * 7.999) as usize) * 8 + ((pb_f * 7.999) as usize);
            let c_bin = ((cr_f * 7.999) as usize) * 64 + ((cg_f * 7.999) as usize) * 8 + ((cb_f * 7.999) as usize);
            hist_prev[p_bin] += 1;
            hist_curr[c_bin] += 1;
        }
    }

    let cells_f64 = cells as f64;
    let moves = (diff_r.max(diff_g).max(diff_b) / cells_f64 * 100.0) as f32;
    let hist_l1: u64 = hist_prev
        .iter()
        .zip(&hist_curr)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    let colours = (hist_l1 as f64 / (2.0 * cells_f64)) as f32;

    let old_prev = *prev_moves;
    *prev_moves = moves;
    moves == 0.0 || colours > 0.4 || (colours > 0.2 && moves.min((moves - old_prev).abs()) > 15.0)
}

#[derive(Debug, Clone)]
struct TimestepInput {
    name: String,
    shape: Vec<usize>,
    is_f64: bool,
}

#[derive(Debug, Clone)]
enum RifeInputs {
    /// Officina `scripts/build_onnx_models.py rife` contract: `uint8 [h, w, 3]` + `float32 [1]`.
    Uint8Hwc { img0: String, img1: String, timestep: Option<TimestepInput> },
    /// Two `float32 [h, w, 3]` RGB frames in `0..=1`.
    Float32Hwc { img0: String, img1: String, timestep: Option<TimestepInput> },
    /// Two `float32 [1, 3, h, w]` NCHW frames in `0..=1`.
    Float32Nchw { img0: String, img1: String, timestep: Option<TimestepInput> },
    /// One concatenated `float32 [1, 6, h, w]` NCHW frame pair in `0..=1`.
    Float32ConcatNchw { input: String, timestep: Option<TimestepInput> },
}

/// Native in-process ONNX `RIFE v4.25` frame interpolator (`TensorRT-RTX` or `DirectML`).
pub struct NativeRife {
    session: Session,
    provider: Provider,
    inputs: RifeInputs,
    output_name: String,
    output_is_u8: bool,
    output_is_nchw: bool,
    scratch0: Vec<f32>,
    scratch1: Vec<f32>,
}

impl NativeRife {
    /// Loads `rife-v4.25.onnx` on `provider` (`TensorRtRtx` or `DirectMl`) using the shared
    /// ONNX Runtime environment ([`crate::onnx::environment`]).
    pub fn open(model_path: &Path, provider: Provider, tensorrt_rtx: Option<&Path>, (w, h): (u32, u32)) -> Result<Self> {
        let env = crate::onnx::environment()?;
        let err = |e: ort::Error<_>| anyhow::anyhow!("{e}");
        let mut builder = Session::builder(&env).map_err(|e| anyhow::anyhow!("{e}"))?;
        let _ = (w, h);
        builder = match provider {
            Provider::TensorRtRtx => {
                let dir = tensorrt_rtx.context("TensorRT-RTX's files were not found")?;
                crate::onnx::register_tensorrt(&env, dir)?;
                let devices: Vec<_> = env.devices().filter(|d| d.ep().is_ok_and(|e| e == "NvTensorRtRtx")).collect();
                if devices.is_empty() {
                    bail!("TensorRT-RTX found no usable graphics card");
                }
                let cache = crate::onnx::cache_dir();
                let _ = std::fs::create_dir_all(&cache);
                let opts = vec![
                    ("enable_cuda_graph".to_string(), "1".to_string()),
                    ("nv_runtime_cache_path".to_string(), cache.display().to_string()),
                ];
                builder.with_devices(devices, Some(&opts)).map_err(err)?
            }
            #[cfg(windows)]
            Provider::DirectMl => builder.with_execution_providers([ep::DirectML::default().build().error_on_failure()]).map_err(err)?,
            #[cfg(not(windows))]
            Provider::DirectMl => bail!("DirectML is only on Windows"),
        };

        let session = builder
            .commit_from_file(model_path)
            .map_err(|e| anyhow::anyhow!("loading native RIFE model {} on {}: {e}", model_path.display(), provider.label()))?;

        let (inputs, output_name, output_is_u8, output_is_nchw) = inspect_rife_io(&session, model_path)?;
        tracing::info!(provider = provider.label(), model = %model_path.display(), "native RIFE v4.25 loaded");
        Ok(Self {
            session,
            provider,
            inputs,
            output_name,
            output_is_u8,
            output_is_nchw,
            scratch0: Vec::new(),
            scratch1: Vec::new(),
        })
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// Interpolates the midpoint (`t = 0.5`) RGB24 frame between `frame0_rgb24` and `frame1_rgb24`.
    pub fn interpolate(&mut self, frame0_rgb24: &[u8], frame1_rgb24: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(w as usize * h as usize * 3);
        self.interpolate_into(frame0_rgb24, frame1_rgb24, w, h, &mut out)?;
        Ok(out)
    }

    /// Interpolates the midpoint (`t = 0.5`) RGB24 frame directly into `out`, reusing its allocation.
    pub fn interpolate_into(&mut self, frame0_rgb24: &[u8], frame1_rgb24: &[u8], w: u32, h: u32, out: &mut Vec<u8>) -> Result<()> {
        let (wu, hu) = (w as usize, h as usize);
        let expected = wu * hu * 3;
        if frame0_rgb24.len() != expected || frame1_rgb24.len() != expected {
            bail!(
                "RIFE input frame length mismatch: got {} and {} bytes, expected {expected} ({w}×{h} rgb24)",
                frame0_rgb24.len(),
                frame1_rgb24.len()
            );
        }

        let ts_f32 = [0.5f32];
        let ts_f64 = [0.5f64];

        let outputs = match &self.inputs {
            RifeInputs::Uint8Hwc { img0, img1, timestep } => {
                let t0 = TensorRef::from_array_view(([hu, wu, 3usize], frame0_rgb24)).map_err(|e| anyhow::anyhow!("{e}"))?;
                let t1 = TensorRef::from_array_view(([hu, wu, 3usize], frame1_rgb24)).map_err(|e| anyhow::anyhow!("{e}"))?;
                let mut feed: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = Vec::with_capacity(3);
                feed.push((Cow::Borrowed(img0.as_str()), t0.into()));
                feed.push((Cow::Borrowed(img1.as_str()), t1.into()));
                if let Some(ts) = timestep {
                    feed.push(make_timestep_input(ts, &ts_f32, &ts_f64)?);
                }
                self.session.run(feed).map_err(|e| anyhow::anyhow!("running native RIFE: {e}"))?
            }
            RifeInputs::Float32Hwc { img0, img1, timestep } => {
                fill_f32_hwc(frame0_rgb24, &mut self.scratch0);
                fill_f32_hwc(frame1_rgb24, &mut self.scratch1);
                let t0 = TensorRef::from_array_view(([hu, wu, 3usize], self.scratch0.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let t1 = TensorRef::from_array_view(([hu, wu, 3usize], self.scratch1.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let mut feed: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = Vec::with_capacity(3);
                feed.push((Cow::Borrowed(img0.as_str()), t0.into()));
                feed.push((Cow::Borrowed(img1.as_str()), t1.into()));
                if let Some(ts) = timestep {
                    feed.push(make_timestep_input(ts, &ts_f32, &ts_f64)?);
                }
                self.session.run(feed).map_err(|e| anyhow::anyhow!("running native RIFE: {e}"))?
            }
            RifeInputs::Float32Nchw { img0, img1, timestep } => {
                fill_f32_nchw(frame0_rgb24, wu, hu, &mut self.scratch0);
                fill_f32_nchw(frame1_rgb24, wu, hu, &mut self.scratch1);
                let t0 = TensorRef::from_array_view(([1usize, 3, hu, wu], self.scratch0.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let t1 = TensorRef::from_array_view(([1usize, 3, hu, wu], self.scratch1.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let mut feed: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = Vec::with_capacity(3);
                feed.push((Cow::Borrowed(img0.as_str()), t0.into()));
                feed.push((Cow::Borrowed(img1.as_str()), t1.into()));
                if let Some(ts) = timestep {
                    feed.push(make_timestep_input(ts, &ts_f32, &ts_f64)?);
                }
                self.session.run(feed).map_err(|e| anyhow::anyhow!("running native RIFE: {e}"))?
            }
            RifeInputs::Float32ConcatNchw { input, timestep } => {
                fill_f32_concat_nchw(frame0_rgb24, frame1_rgb24, wu, hu, &mut self.scratch0);
                let t = TensorRef::from_array_view(([1usize, 6, hu, wu], self.scratch0.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?;
                let mut feed: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = Vec::with_capacity(2);
                feed.push((Cow::Borrowed(input.as_str()), t.into()));
                if let Some(ts) = timestep {
                    feed.push(make_timestep_input(ts, &ts_f32, &ts_f64)?);
                }
                self.session.run(feed).map_err(|e| anyhow::anyhow!("running native RIFE: {e}"))?
            }
        };

        let val = outputs.get(self.output_name.as_str()).with_context(|| format!("RIFE output `{}` missing", self.output_name))?;
        if self.output_is_u8 {
            let (_, data) = val.try_extract_tensor::<u8>().map_err(|e| anyhow::anyhow!("extracting RIFE output: {e}"))?;
            if data.len() != expected {
                bail!("native RIFE gave {} bytes, expected {expected}", data.len());
            }
            out.clear();
            out.extend_from_slice(data);
        } else {
            let (_, data) = val.try_extract_tensor::<f32>().map_err(|e| anyhow::anyhow!("extracting RIFE output: {e}"))?;
            if data.len() != expected {
                bail!("native RIFE gave {} float values, expected {expected}", data.len());
            }
            out.resize(expected, 0);
            if self.output_is_nchw {
                let plane = wu * hu;
                for idx in 0..plane {
                    out[idx * 3] = (data[idx].clamp(0.0, 1.0) * 255.0).round() as u8;
                    out[idx * 3 + 1] = (data[plane + idx].clamp(0.0, 1.0) * 255.0).round() as u8;
                    out[idx * 3 + 2] = (data[2 * plane + idx].clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            } else {
                for (dst, &src) in out.iter_mut().zip(data.iter()) {
                    *dst = (src.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
        }
        Ok(())
    }
}

fn make_timestep_input<'a>(ts: &'a TimestepInput, ts_f32: &'a [f32; 1], ts_f64: &'a [f64; 1]) -> Result<(Cow<'a, str>, SessionInputValue<'a>)> {
    let val: SessionInputValue<'a> = if ts.is_f64 {
        TensorRef::from_array_view((ts.shape.as_slice(), ts_f64.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?.into()
    } else {
        TensorRef::from_array_view((ts.shape.as_slice(), ts_f32.as_slice())).map_err(|e| anyhow::anyhow!("{e}"))?.into()
    };
    Ok((Cow::Borrowed(ts.name.as_str()), val))
}

fn inspect_rife_io(session: &Session, model_path: &Path) -> Result<(RifeInputs, String, bool, bool)> {
    let mut image_inputs = Vec::new();
    let mut timestep: Option<TimestepInput> = None;
    for inp in session.inputs() {
        let name = inp.name().to_string();
        let ty = inp.dtype().tensor_type();
        let rank = inp.dtype().tensor_shape().map_or(0, |s| s.len());
        let is_ts = name.to_ascii_lowercase().contains("time") || name.eq_ignore_ascii_case("t") || rank <= 1;
        if is_ts && matches!(ty, Some(TensorElementType::Float32 | TensorElementType::Float64)) {
            timestep = Some(TimestepInput {
                name,
                shape: vec![1usize; rank],
                is_f64: ty == Some(TensorElementType::Float64),
            });
        } else {
            image_inputs.push((name, ty, rank));
        }
    }

    let inputs = match image_inputs.as_slice() {
        [(n0, Some(TensorElementType::Uint8), 3), (n1, Some(TensorElementType::Uint8), 3)] => {
            RifeInputs::Uint8Hwc { img0: n0.clone(), img1: n1.clone(), timestep }
        }
        [(n0, Some(TensorElementType::Float32), 3), (n1, Some(TensorElementType::Float32), 3)] => {
            RifeInputs::Float32Hwc { img0: n0.clone(), img1: n1.clone(), timestep }
        }
        [(n0, Some(TensorElementType::Float32), 4), (n1, Some(TensorElementType::Float32), 4)] => {
            RifeInputs::Float32Nchw { img0: n0.clone(), img1: n1.clone(), timestep }
        }
        [(n0, Some(TensorElementType::Float32), 4)] => RifeInputs::Float32ConcatNchw { input: n0.clone(), timestep },
        _ => bail!(
            "unsupported RIFE ONNX input signature in {}; rebuild it with `python scripts/build_onnx_models.py rife <flownet.pkl>`",
            model_path.display()
        ),
    };

    let out = session.outputs().first().context("RIFE ONNX model has no outputs")?;
    let output_name = out.name().to_string();
    let out_ty = out.dtype().tensor_type();
    let out_rank = out.dtype().tensor_shape().map_or(3, |s| s.len());
    let output_is_u8 = match out_ty {
        Some(TensorElementType::Uint8) => true,
        Some(TensorElementType::Float32) => false,
        _ => bail!(
            "unsupported RIFE ONNX output type {out_ty:?} in {}; rebuild it with `python scripts/build_onnx_models.py rife <flownet.pkl>`",
            model_path.display()
        ),
    };
    let output_is_nchw = !output_is_u8 && out_rank == 4;
    Ok((inputs, output_name, output_is_u8, output_is_nchw))
}

fn fill_f32_hwc(rgb: &[u8], dst: &mut Vec<f32>) {
    const INV255: f32 = 1.0 / 255.0;
    dst.resize(rgb.len(), 0.0);
    for (o, &v) in dst.iter_mut().zip(rgb.iter()) {
        *o = f32::from(v) * INV255;
    }
}

fn fill_f32_nchw(rgb: &[u8], w: usize, h: usize, dst: &mut Vec<f32>) {
    const INV255: f32 = 1.0 / 255.0;
    let plane = w * h;
    dst.resize(plane * 3, 0.0);
    for idx in 0..plane {
        let base = idx * 3;
        dst[idx] = f32::from(rgb[base]) * INV255;
        dst[plane + idx] = f32::from(rgb[base + 1]) * INV255;
        dst[2 * plane + idx] = f32::from(rgb[base + 2]) * INV255;
    }
}

fn fill_f32_concat_nchw(rgb0: &[u8], rgb1: &[u8], w: usize, h: usize, dst: &mut Vec<f32>) {
    const INV255: f32 = 1.0 / 255.0;
    let plane = w * h;
    dst.resize(plane * 6, 0.0);
    for idx in 0..plane {
        let base = idx * 3;
        dst[idx] = f32::from(rgb0[base]) * INV255;
        dst[plane + idx] = f32::from(rgb0[base + 1]) * INV255;
        dst[2 * plane + idx] = f32::from(rgb0[base + 2]) * INV255;
        dst[3 * plane + idx] = f32::from(rgb1[base]) * INV255;
        dst[4 * plane + idx] = f32::from(rgb1[base + 1]) * INV255;
        dst[5 * plane + idx] = f32::from(rgb1[base + 2]) * INV255;
    }
}

/// Doubles an FFmpeg frame rate string (`"24000/1001"` -> `"48000/1001"`, `"30"` -> `"60"`).
pub(crate) fn doubled_rate(rate: &str) -> String {
    if let Some((n, d)) = rate.split_once('/').and_then(|(n, d)| Some((n.trim().parse::<u64>().ok()?, d.trim()))) {
        return format!("{}/{d}", n * 2);
    }
    if let Ok(n) = rate.trim().parse::<u64>() {
        return (n * 2).to_string();
    }
    format!("{:.6}", crate::units::rate(rate) * 2.0)
}

/// Frames per piece: half a minute of video.
fn piece_frames(rate: f64) -> u64 {
    ((rate * 30.0).round() as u64).clamp(300, 1800)
}

/// Rough time to make the frames. Measured on the RTX 5070 Ti: 480 frames in 12.5 s at 1080p
/// and 6.4 s at 720p, and about 10 s to start ComfyUI (~1 s for native ONNX RIFE).
pub fn time(plan: &Plan) -> Duration {
    let px = f64::from(plan.media.video.width) * f64::from(plan.media.video.height);
    let startup = if plan.smoother.as_ref().is_some_and(Smoother::is_native) { 1.0 } else { 10.0 };
    Duration::from_secs_f64(startup + plan.ai_frame_slots() as f64 * (0.0032 + 11e-9 * px))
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
    let model_key = smoother.model_fingerprint();
    let job_hash = key(plan, &model_key);
    let name = format!("{}{:016x}", job::SEGMENTS_PREFIX, job_hash);
    let work = base.join(&name);
    let smoothed = work.join("smoothed.mkv");
    if !smoothed.is_file() {
        // The pieces and the file they are joined into, then the finished video.
        let need = bytes(plan) * 2 + if job::same_drive(&base, &plan.output) { estimate::estimate(plan).map_or(0, |e| e.bytes) } else { 0 };
        if let Some(free) = job::free_space(&base).filter(|&f| !job::scratch_fits(need, f)) {
            bail!(
                "Smoother motion needs about {} of temporary space for this video, but only {} is free in {}. Free some space, or set work_dir in officina.toml to a bigger drive.",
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
        match smoother {
            Smoother::Native { model, provider, tensorrt_rtx } => {
                make_native_pieces(settings, plan, model, *provider, tensorrt_rtx.as_deref(), &work, cancel, report)?;
            }
            Smoother::Comfy { comfy, model } => {
                let _free_vram = FreeVramOnDrop;
                make_comfy_pieces(settings, plan, comfy, model, job_hash, &work, cancel, report)?;
            }
        }
        let mut join = plan.clone();
        // The source's sound and subtitles as they are; what the output needs is up to the
        // upscaling after this.
        (join.choices.method, join.choices.container, join.choices.codec) = (Method::Ai, Container::Mkv, Codec::Hevc);
        join.choices.sound = Default::default();
        let made = work.join("smoothed.partial.mkv");
        job::join_segments(settings, &join, &work, plan.ai_frame_slots().div_ceil(piece_frames(plan.ai_rate())), &made, cancel, &mut |_| {
            report(Progress { stage: "Smoothing motion".into(), fraction: Some(1.0), ..Progress::default() })
        })?;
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

#[allow(clippy::too_many_arguments)]
fn make_native_pieces(
    settings: &Settings,
    plan: &Plan,
    model_path: &Path,
    provider: Provider,
    tensorrt_rtx: Option<&Path>,
    work: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let total = plan.ai_frame_slots();
    let piece = piece_frames(plan.ai_rate());
    let file = |k: u64, end: &str| work.join(format!("seg-{k:05}.{end}"));
    let todo: Vec<u64> = (0..total.div_ceil(piece)).filter(|&k| !file(k, "mkv").exists() && !file(k, "empty").exists()).collect();
    if todo.is_empty() {
        return Ok(());
    }
    let resumed = (total.div_ceil(piece) - todo.len() as u64) * piece;
    let (w, h) = (plan.media.video.width, plan.media.video.height);
    report(Progress { stage: "Loading RIFE model".into(), ..Progress::default() });
    let mut rife = NativeRife::open(model_path, provider, tensorrt_rtx, (w, h))?;
    let started = Instant::now();
    let mut done = 0u64;
    for &k in &todo {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let part = file(k, "partial.mkv");
        let frames = native_smooth_piece(settings.tools, plan, &mut rife, k * piece, piece, &part, cancel, &mut |n| {
            let made = done + n;
            let fraction = ((resumed + made) as f64 / total.max(1) as f64).min(1.0);
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let rate = made as f64 / elapsed;
            let left = (total as f64 - resumed as f64 - made as f64).max(0.0);
            report(Progress {
                stage: "Smoothing motion".into(),
                fraction: Some(fraction as f32),
                frames_done: resumed + made,
                fps: (made > 0).then_some(rate as f32),
                eta: (made > 0 && rate > 0.0).then(|| Duration::from_secs_f64(left / rate)),
                ..Progress::default()
            });
        })?;
        if frames == 0 {
            let _ = std::fs::remove_file(&part);
            std::fs::write(file(k, "empty"), b"")?;
        } else {
            std::fs::rename(&part, file(k, "mkv")).with_context(|| format!("renaming {}", part.display()))?;
        }
        done += frames;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn native_smooth_piece(
    tools: &Tools,
    plan: &Plan,
    rife: &mut NativeRife,
    first: u64,
    count: u64,
    part: &Path,
    cancel: &Cancel,
    tick: &mut dyn FnMut(u64),
) -> Result<u64> {
    let (w, h) = (plan.media.video.width, plan.media.video.height);
    let frame_len = w as usize * h as usize * 3;
    let mut dec = tools
        .ffmpeg()
        .args(plan.pipe_read_args(first, count + 1))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg decoder for RIFE")?;
    let mut write_args = plan.smooth_write_args(part);
    // NativeRife always produces 8-bit rgb24.
    if let Some(pos) = write_args.iter().position(|a| a == "rgb48le") {
        write_args[pos] = "rgb24".into();
    }
    let mut enc = match tools.ffmpeg().args(write_args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = dec.kill();
            let _ = dec.wait();
            return Err(e).context("starting FFmpeg encoder for RIFE");
        }
    };
    let (dec_out, dec_err, enc_in, enc_err) = (dec.stdout.take(), dec.stderr.take(), enc.stdin.take(), enc.stderr.take());
    let result = std::thread::scope(|scope| -> Result<u64> {
        let dec_err = scope.spawn(move || dec_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let enc_err = scope.spawn(move || enc_err.map(|e| std::io::read_to_string(e).unwrap_or_default()).unwrap_or_default());
        let Some(mut r) = dec_out else { bail!("decoder stdout missing") };
        let Some(mut w_pipe) = enc_in else { bail!("encoder stdin missing") };

        let mut curr = vec![0u8; frame_len];
        let mut next = vec![0u8; frame_len];
        let mut mid = Vec::with_capacity(frame_len);
        let mut prev_moves = 0.0f32;
        let mut n = 0u64;
        let mut failed: Option<anyhow::Error> = None;

        if read_exact_or_eof(&mut r, &mut curr)? {
            while n < count {
                if cancel.is_cancelled() {
                    failed = Some(Cancelled.into());
                    break;
                }
                if let Err(e) = w_pipe.write_all(&curr) {
                    failed = Some(e.into());
                    break;
                }
                let has_next = match read_exact_or_eof(&mut r, &mut next) {
                    Ok(v) => v,
                    Err(e) => {
                        failed = Some(e.into());
                        break;
                    }
                };
                if has_next {
                    if is_cut(&curr, &next, w as usize, h as usize, &mut prev_moves) {
                        if let Err(e) = w_pipe.write_all(&curr) {
                            failed = Some(e.into());
                            break;
                        }
                    } else {
                        if let Err(e) = rife.interpolate_into(&curr, &next, w, h, &mut mid) {
                            failed = Some(e);
                            break;
                        }
                        if let Err(e) = w_pipe.write_all(&mid) {
                            failed = Some(e.into());
                            break;
                        }
                    }
                    std::mem::swap(&mut curr, &mut next);
                    n += 1;
                    if n.is_multiple_of(15) {
                        tick(n);
                    }
                } else {
                    if let Err(e) = w_pipe.write_all(&curr) {
                        failed = Some(e.into());
                        break;
                    }
                    n += 1;
                    break;
                }
            }
        }
        drop(w_pipe);
        drop(r);
        if failed.is_some() {
            let _ = dec.kill();
            let _ = enc.kill();
        }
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
        if n > 0 && !enc_status.as_ref().is_ok_and(|s| s.success()) {
            bail!("FFmpeg could not save the smoothed frames: {}", enc_err.trim());
        }
        Ok(n)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated video frame from FFmpeg")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn make_comfy_pieces(
    settings: &Settings,
    plan: &Plan,
    comfy: &Comfy,
    model: &str,
    job_hash: u64,
    work: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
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
    comfy::with_server(comfy, &job::scratch_dir(settings.work_dir), cancel, report, |server, report| {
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
                "1": {"class_type": "FrameInterpolationModelLoader", "inputs": {"model_name": model}},
                // A number that differs each time, or ComfyUI would skip a piece it remembers.
                "2": {"class_type": "UpscalerSmooth", "inputs": {"interp_model": ["1", 0], "job": id, "run": started.elapsed().as_nanos() as u64 as f64}},
            });
            let result = server.submit_and_wait(model, workflow, "Smoothing motion", "Smoothing motion", cancel, &mut |p| {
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
        Smoother::Comfy {
            comfy: Comfy { root: PathBuf::new(), python: PathBuf::new(), models: PathBuf::new() },
            model: MODEL.into(),
        }
    }

    fn native_smoother() -> Smoother {
        Smoother::Native {
            model: PathBuf::from("models/rife-v4.25.onnx"),
            provider: Provider::TensorRtRtx,
            tensorrt_rtx: None,
        }
    }

    fn solid_rgb(w: usize, h: usize, rgb: [u8; 3]) -> Vec<u8> {
        rgb.into_iter().cycle().take(w * h * 3).collect()
    }

    fn gradient_rgb(w: usize, h: usize, shift_x: usize) -> Vec<u8> {
        let mut out = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let sx = (x + shift_x) % w;
                let idx = (y * w + x) * 3;
                out[idx] = ((sx * 255) / w.max(1)) as u8;
                out[idx + 1] = ((y * 255) / h.max(1)) as u8;
                out[idx + 2] = 120;
            }
        }
        out
    }

    #[test]
    fn is_cut_bypasses_identical_frames_interpolates_pan_and_catches_scene_cuts() {
        let (w, h) = (64, 64);

        // 1. Identical frames -> static bypass (`true`), prev_moves becomes 0.0.
        let frame_a = gradient_rgb(w, h, 0);
        let mut prev_moves = 5.0;
        assert!(is_cut(&frame_a, &frame_a, w, h, &mut prev_moves));
        assert_eq!(prev_moves, 0.0);

        // 2. Smooth pan / slight horizontal shift -> interpolate (`false`), prev_moves > 0.
        let frame_pan = gradient_rgb(w, h, 4);
        assert!(!is_cut(&frame_a, &frame_pan, w, h, &mut prev_moves));
        assert!(prev_moves > 0.0, "expected non-zero motion for pan, got {prev_moves}");

        // 3. Sudden color / scene cut (solid red -> solid blue) -> bypass (`true`).
        let red = solid_rgb(w, h, [240, 20, 20]);
        let blue = solid_rgb(w, h, [20, 40, 235]);
        let mut cut_moves = 2.0;
        assert!(is_cut(&red, &blue, w, h, &mut cut_moves));
        assert!(cut_moves > 70.0, "expected large L1 motion on red->blue cut, got {cut_moves}");

        // 4. Within-scene cut: moderate colour shift (> 0.2, <= 0.4) with sudden motion jump (> 15.0).
        //    Build two frames where 30% of blocks flip from dark green to bright yellow.
        let mut before = solid_rgb(w, h, [20, 80, 20]);
        let mut after = before.clone();
        for y in 0..h {
            for x in 0..(w * 3 / 10) {
                let idx = (y * w + x) * 3;
                after[idx] = 245;
                after[idx + 1] = 240;
                after[idx + 2] = 30;
            }
        }
        // Keep `before` quiet first so old_prev_moves is low.
        let mut steady_moves = 0.5;
        assert!(is_cut(&before, &after, w, h, &mut steady_moves));
        // Even with identical frames of empty/short buffers, never panics and returns `true`.
        before.clear();
        assert!(is_cut(&before, &after, w, h, &mut steady_moves));
    }

    #[test]
    fn smoother_native_detection_and_find_preferred_prioritizes_onnx() {
        let native = native_smoother();
        let comfy = smoother();
        assert!(native.is_native());
        assert!(!comfy.is_native());
        assert_eq!(native.availability_label(), NATIVE_READY_LABEL);
        assert_eq!(comfy.availability_label(), COMFY_READY_LABEL);

        let mut tools = Tools::none();
        tools.rife_onnx = Some(PathBuf::from("models/rife-v4.25.onnx"));
        tools.ai = Some(AiEngine::Span(Provider::TensorRtRtx));
        let found = find_preferred(&tools, Path::new("missing-comfy"), Path::new("missing-models")).unwrap();
        assert!(found.is_native());
        assert_eq!(found.availability_label(), "RIFE native ONNX ready");
        assert!(found.model_fingerprint().starts_with("native:rife-v4.25.onnx:"));
        assert_eq!(doubled_rate("24000/1001"), "48000/1001");
        assert_eq!(doubled_rate("30"), "60");
    }

    #[test]
    fn a_preset_gives_each_video_what_fits_it() {
        use crate::look::Grade;
        use crate::options::{AiEngine, Codec, Container, Method, Preferred, Provider, Saved};
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        let full = |w, h| Offer::new(&media(w, h), &rtx(), span).unwrap().with_smoother(Ok(smoother())).with_face_models(true);
        let from = full(854, 480);
        let set = Choices {
            resolution: 1080,
            method: Method::Ai,
            sharp: true,
            codec: Codec::Hevc,
            quality: Quality::Maximum,
            container: Container::Mp4,
            smooth: true,
            faces: Some(0.4),
            trim_end: Some(3.0),
            colours: Grade { contrast: 15, ..Default::default() },
            ..from.recommended
        };
        let saved = from.to_save(&set);
        // The same again on such a video, but for what is about one video alone.
        assert_eq!(from.choices_saved(&saved), Choices { trim_end: None, ..set });
        assert_eq!(from.choices_saved(&saved).keeping(&set), set);
        assert!(saved.missed(&set).is_empty());
        assert_eq!(saved.describe(), "1080p, AI detail (Sharp), HEVC (H.265), Maximum, MP4, smoother motion, faces 40%, contrast +15");
        // On others whatever is possible, never something that can't be done.
        let hdr = {
            let mut m = media(1280, 720);
            m.video.color.transfer = Some("smpte2084".into());
            Offer::new(&m, &rtx(), span).unwrap()
        };
        for (o, want) in [
            (full(1280, 720), vec![]),
            (full(1920, 1080), vec!["the size", "the Sharp style"]),
            (Offer::new(&media(640, 360), &rtx(), None).unwrap(), vec!["AI detail", "smoother motion", "restored faces"]),
            (hdr, vec!["smoother motion", "restored faces", "the colours"]),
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
