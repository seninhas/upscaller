//! The AI method's engine: neural upscaling in ONNX Runtime, on NVIDIA's TensorRT-RTX or
//! on DirectML.
//!
//! Each video pipeline (`assets/onnx/`, built by `scripts/build_onnx_models.py`) takes one
//! frame as FFmpeg's `rgb24` and returns it upscaled, resized to the output size (for models
//! with an internal resize node), and converted to BT.709 limited-range `yuv444p` (or `nv12` /
//! `p010le` when the model exposes those heads). All per-pixel work runs on the graphics card.
//!
//! On TensorRT-RTX, sessions use multi-profile dynamic shapes, CUDA graphs, an AOT `EPContext`
//! cache (`%LOCALAPPDATA%\Officina\ep-context-<gpu_tag>\`, auto-invalidated on TensorRT-RTX
//! DLL changes), and a safe double-buffered `CUDA_PINNED` `IoBinding` path (falling back
//! transparently to `TensorRef` slices if pinned allocation is unavailable).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};
use ort::compiler::ModelCompiler;
use ort::environment::Environment;
#[cfg(windows)]
use ort::ep;
use ort::memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType};
use ort::session::{HasSelectedOutputs, IoBinding, OutputSelector, RunOptions, Session};
use ort::value::{Tensor, TensorElementType, TensorRef, ValueType};
use sha2::{Digest, Sha256};

use crate::options::{AiStyle, Provider};
use crate::tools::TENSORRT_RTX_PLUGIN;

/// The output size in the model files, `[1, 3, height, width]`, replaced before loading.
pub const OUT_SIZE_SENTINEL: [i64; 4] = [1, 3, 7_777_001, 7_777_002];

/// TensorRT-RTX has no antialiased resize, so its version resizes with a cubic filter.
pub const SPAN4X_TENSORRT_FILE: &str = "span4x-tensorrt.onnx";
/// DirectML runs a cubic resize on the CPU (13 s a frame at 4K), so its version is bilinear
/// with antialiasing, which suits the 0.75x shrink from 4x to 3x.
pub const SPAN4X_DIRECTML_FILE: &str = "span4x-directml.onnx";

/// The Legacy 4× style: Real-ESRGAN x4plus (BSD-3), much sharper on soft video and about ten
/// times slower than SPAN. Its output stays at 4x (no resize inside), so this one file serves
/// both runtimes, and the encoder's FFmpeg resizes the frames.
/// It has both outputs: yuv444p for video and rgb24 for images.
///
/// Stored beside the app in [`crate::tools::MODELS_FOLDER`] rather than embedded in every binary.
pub const X4PLUS_FILE: &str = "realesrgan-x4plus.onnx";
/// Optional native 2× SPAN model for TensorRT-RTX, placed beside `x4plus` in `models/`.
pub const SPAN2X_TENSORRT_FILE: &str = "span2x-tensorrt.onnx";
/// Optional native 2× SPAN model for DirectML, placed beside `x4plus` in `models/`.
pub const SPAN2X_DIRECTML_FILE: &str = "span2x-directml.onnx";
/// SPAN for images: 4x with no resize and rgb24 out, one file for both runtimes. A separate
/// file because an unused output still costs SPAN about 15% on video.
pub const SPAN4X_RGB_FILE: &str = "span4x-rgb.onnx";

/// v1.0 model matrix filenames in [`crate::tools::MODELS_FOLDER`] / `%LOCALAPPDATA%\Officina\models\`.
pub const SRVGG_BALANCED_FILE: &str = "realesr-general-x4v3.onnx";
pub const PLKSR_TINY_FILE: &str = "plksr-tiny-4x.onnx";
pub const REALPLKSR_PHOTO_FILE: &str = "realplksr-4x-photo.onnx";
pub const TEMPORAL_SPAN_FILE: &str = "temporal-span-4x.onnx";
pub const PRECLEAN_SD_FILE: &str = "preclean-sd-1x.onnx";
pub const RIFE_V425_FILE: &str = "rife-v4.25.onnx";

/// File name of the 4× SPAN video model for `provider` in [`crate::tools::MODELS_FOLDER`].
pub fn span4x_file(provider: Provider) -> &'static str {
    match provider {
        Provider::TensorRtRtx => SPAN4X_TENSORRT_FILE,
        Provider::DirectMl => SPAN4X_DIRECTML_FILE,
    }
}

/// File name of the optional 2× SPAN model for `provider` in [`crate::tools::MODELS_FOLDER`].
pub fn span2x_file(provider: Provider) -> &'static str {
    match provider {
        Provider::TensorRtRtx => SPAN2X_TENSORRT_FILE,
        Provider::DirectMl => SPAN2X_DIRECTML_FILE,
    }
}

/// Which SPAN model scale to run for video: native 2× when available and target ≤ 2× source,
/// otherwise the 4× model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SpanScale {
    X2,
    #[default]
    X4,
}

/// Loads an external SPAN model from `path` and patches [`OUT_SIZE_SENTINEL`] with `out_w` × `out_h`.
pub fn load_span_bytes(path: &Path, out_w: u32, out_h: u32) -> Result<Vec<u8>> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    patch_size(&raw, out_w, out_h)
}

/// The 4× SPAN video model for `provider` with the output size filled in, loaded from
/// [`crate::tools::MODELS_FOLDER`] (or `assets/onnx` in dev/test builds).
pub fn model_bytes(provider: Provider, out_w: u32, out_h: u32) -> Result<Vec<u8>> {
    let file = span4x_file(provider);
    let path = crate::tools::find_model(Path::new(""), file)
        .with_context(|| format!("The 4× SPAN model ({file}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?;
    load_span_bytes(&path, out_w, out_h)
}

fn patch_size(template: &[u8], out_w: u32, out_h: u32) -> Result<Vec<u8>> {
    let find: Vec<u8> = OUT_SIZE_SENTINEL.iter().flat_map(|v| v.to_le_bytes()).collect();
    let put: Vec<u8> = [1, 3, i64::from(out_h), i64::from(out_w)].iter().flat_map(|v| v.to_le_bytes()).collect();
    let at: Vec<usize> = template.windows(find.len()).enumerate().filter(|(_, w)| *w == find.as_slice()).map(|(i, _)| i).collect();
    let [at] = at.as_slice() else { bail!("the AI model file is damaged (output size placeholder found {} times)", at.len()) };
    let mut out = template.to_vec();
    out[*at..*at + put.len()].copy_from_slice(&put);
    Ok(out)
}

/// Patches [`OUT_SIZE_SENTINEL`] if present in `template`; otherwise returns the bytes unchanged
/// with `false` (indicating a fixed-scale model without an internal resize node).
fn patch_size_if_present(template: &[u8], out_w: u32, out_h: u32) -> Result<(Vec<u8>, bool)> {
    let find: Vec<u8> = OUT_SIZE_SENTINEL.iter().flat_map(|v| v.to_le_bytes()).collect();
    let count = template.windows(find.len()).filter(|w| *w == find.as_slice()).count();
    if count == 0 {
        return Ok((template.to_vec(), false));
    }
    Ok((patch_size(template, out_w, out_h)?, true))
}

/// Where TensorRT-RTX keeps the engines it builds for this card, so later jobs start in
/// about a second instead of rebuilding.
pub fn cache_dir() -> PathBuf {
    crate::local_cache_dir("tensorrt-cache")
}

/// Sanitizes a GPU tag into a safe single path segment for `ep-context-<gpu_tag>`.
fn sanitize_tag(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut prev_dash = false;
    for ch in tag.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "default".into() } else { trimmed.to_string() }
}

/// Per-GPU AOT `EPContext` cache directory: `%LOCALAPPDATA%\Officina\ep-context-<gpu_tag>\`.
pub fn ep_context_dir(gpu_tag: &str) -> PathBuf {
    crate::local_cache_dir(&format!("ep-context-{}", sanitize_tag(gpu_tag)))
}

fn dll_fingerprint(dll_path: &Path) -> String {
    let Ok(meta) = std::fs::metadata(dll_path) else {
        return "missing".into();
    };
    let len = meta.len();
    let (secs, nanos) = match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => (-(e.duration().as_secs() as i64), e.duration().subsec_nanos()),
        },
        Err(_) => (0, 0),
    };
    format!("{len}:{secs}:{nanos}")
}

const EP_VERSION_FILE: &str = "ep-version.txt";

/// Ensures `dir` exists and purges stale `*.ctx.onnx` files whenever `dll_fp` changes
/// (for example after a TensorRT-RTX plugin update). Returns `Ok(true)` if invalidated.
fn prepare_ep_context_dir(dir: &Path, dll_fp: &str) -> std::io::Result<bool> {
    std::fs::create_dir_all(dir)?;
    let stamp_path = dir.join(EP_VERSION_FILE);
    let current = std::fs::read_to_string(&stamp_path).unwrap_or_default();
    if current.trim() == dll_fp {
        return Ok(false);
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".ctx.onnx")) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    crate::prefs::atomic_write(&stamp_path, format!("{dll_fp}\n"))?;
    Ok(true)
}

fn ep_context_cache_key(model_bytes: &[u8], dll_fp: &str, options: &[(String, String)], (in_w, in_h): (u32, u32), fixed_shape: bool) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"officina-epctx-v1\0");
    hasher.update(dll_fp.as_bytes());
    hasher.update(b"\0");
    hasher.update(in_w.to_le_bytes());
    hasher.update(in_h.to_le_bytes());
    hasher.update([u8::from(fixed_shape)]);
    for (k, v) in options {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(model_bytes);
    let digest = hasher.finalize();
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// Builds TensorRT-RTX (`NvTensorRtRtx`) provider options with CUDA graphs, multi-profile
/// dynamic shape ranges, and runtime cache path.
pub(crate) fn nvrtx_options(cache: &Path, input_name: &str, (in_w, in_h): (u32, u32), fixed_shape: bool) -> Vec<(String, String)> {
    let (min_h, min_w, max_h, max_w) = if fixed_shape {
        (in_h, in_w, in_h, in_w)
    } else {
        (in_h.min(240), in_w.min(320), in_h.max(1080), in_w.max(1920))
    };
    vec![
        ("enable_cuda_graph".to_string(), "1".to_string()),
        ("nv_multi_profile_enable".to_string(), "1".to_string()),
        ("nv_profile_min_shapes".to_string(), format!("{input_name}:{min_h}x{min_w}x3")),
        ("nv_profile_opt_shapes".to_string(), format!("{input_name}:{in_h}x{in_w}x3")),
        ("nv_profile_max_shapes".to_string(), format!("{input_name}:{max_h}x{max_w}x3")),
        ("nv_runtime_cache_path".to_string(), cache.display().to_string()),
    ]
}

fn current_gpu_tag() -> String {
    if let Some(cap) = crate::gpu::quick_compute_cap() {
        return format!("sm{}{}", cap.0, cap.1);
    }
    "default".into()
}

/// One ONNX Runtime environment for the process. The TensorRT-RTX plugin can be registered
/// only once in it, so that is remembered too.
pub(crate) fn environment() -> Result<Environment> {
    static ENV: OnceLock<Environment> = OnceLock::new();
    if let Some(env) = ENV.get() {
        return Ok(env.clone());
    }
    let env = ort::init().with_name("upscaler").build().map_err(|e| anyhow::anyhow!("starting ONNX Runtime: {e}"))?;
    Ok(ENV.get_or_init(|| env).clone())
}

pub(crate) fn register_tensorrt(env: &Environment, dir: &Path) -> Result<()> {
    static DONE: Mutex<Option<PathBuf>> = Mutex::new(None);
    let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
    if done.as_deref() == Some(dir) {
        return Ok(());
    }
    if done.is_some() {
        bail!("TensorRT-RTX is already loaded from another folder; restart the app");
    }
    env.register_ep_library("NvTensorRtRtx", dir.join(TENSORRT_RTX_PLUGIN))
        .map_err(|e| anyhow::anyhow!("loading TensorRT-RTX from {}: {e}", dir.display()))?;
    *done = Some(dir.to_path_buf());
    Ok(())
}

/// What a model run gives back. Video models expose `"yuv"` and optionally `"nv12"` / `"p010"`;
/// picture models expose `"rgb24"`. Requesting [`Output::Nv12`] or [`Output::P010`] on a legacy
/// single-output model falls back seamlessly to [`Output::Yuv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Output {
    /// Planar BT.709 limited-range `yuv444p`, for the video encoder.
    Yuv,
    /// Semi-planar 8-bit 4:2:0 `nv12` (Y plane + interleaved UV plane), halving pipe bandwidth.
    Nv12,
    /// Semi-planar 10-bit 4:2:0 `p010le` (MSB-aligned `u16` Y + interleaved UV), for 10-bit NVENC.
    P010,
    /// `rgb24`, for images: 8-bit limited-range YUV keeps only about 220 of the 256 grey levels.
    Rgb,
}

impl Output {
    pub fn name(self) -> &'static str {
        match self {
            Output::Yuv => "yuv",
            Output::Nv12 => "nv12",
            Output::P010 => "p010",
            Output::Rgb => "rgb24",
        }
    }

    /// FFmpeg `-pix_fmt` name corresponding to this output head.
    pub fn pix_fmt(self) -> &'static str {
        match self {
            Output::Yuv => "yuv444p",
            Output::Nv12 => "nv12",
            Output::P010 => "p010le",
            Output::Rgb => "rgb24",
        }
    }

    /// Byte count of one frame at `out_w` × `out_h`.
    pub fn byte_len(self, out_w: u32, out_h: u32) -> usize {
        let (w, h) = (out_w as usize, out_h as usize);
        match self {
            Output::Yuv | Output::Rgb => w * h * 3,
            Output::Nv12 => w * h * 3 / 2,
            Output::P010 => w * h * 3,
        }
    }

    /// Tensor shape for pre-allocating a bound output tensor.
    fn tensor_shape(self, out_w: u32, out_h: u32, u16_elements: bool) -> Vec<usize> {
        let (w, h) = (out_w as usize, out_h as usize);
        match self {
            Output::Yuv => vec![3, h, w],
            Output::Rgb => vec![h, w, 3],
            Output::Nv12 => vec![h * 3 / 2, w],
            Output::P010 if u16_elements => vec![h * 3 / 2, w],
            Output::P010 => vec![h * 3 / 2, w * 2],
        }
    }
}

/// Resolves the requested [`Output`] against the actual output names exposed by the ONNX session,
/// falling back from `Nv12`/`P010` to `Yuv` on legacy single-output models.
fn resolve_session_output(requested: Output, session: &Session) -> (Output, bool) {
    let find = |name: &str| session.outputs().iter().find(|o| o.name() == name);
    if let Some(outlet) = find(requested.name()) {
        let is_u16 = matches!(outlet.dtype(), ValueType::Tensor { ty: TensorElementType::Uint16, .. });
        return (requested, is_u16);
    }
    if matches!(requested, Output::Nv12 | Output::P010)
        && let Some(outlet) = find(Output::Yuv.name())
    {
        tracing::debug!(requested = requested.name(), "model lacks {} head; falling back to yuv", requested.name());
        let is_u16 = matches!(outlet.dtype(), ValueType::Tensor { ty: TensorElementType::Uint16, .. });
        return (Output::Yuv, is_u16);
    }
    (requested, false)
}

/// The model files outside the program: TensorRT-RTX's folder, SPAN models, x4plus, optional
/// v1.0 models (`SRVGGNetCompact`, `PLKSR-tiny`, `RealPLKSR`, `TemporalSPAN`, `1x` pre-cleaner,
/// `RIFE v4.25`), and optional face restoration models.
#[derive(Debug, Clone, Copy, Default)]
pub struct Files<'a> {
    pub tensorrt_rtx: Option<&'a Path>,
    pub x4plus: Option<&'a Path>,
    pub span4x: Option<&'a Path>,
    pub span4x_rgb: Option<&'a Path>,
    pub span2x: Option<&'a Path>,
    pub srvgg_balanced: Option<&'a Path>,
    pub plksr_tiny: Option<&'a Path>,
    pub realplksr_photo: Option<&'a Path>,
    pub temporal_span: Option<&'a Path>,
    pub preclean_sd: Option<&'a Path>,
    pub rife_onnx: Option<&'a Path>,
    pub face: Option<&'a crate::face::FaceModels>,
}

impl<'a> Files<'a> {
    pub fn of(tools: &'a crate::tools::Tools) -> Self {
        Self {
            tensorrt_rtx: tools.tensorrt_rtx.as_deref(),
            x4plus: tools.x4plus.as_deref(),
            span4x: tools.span4x.as_deref(),
            span4x_rgb: tools.span4x_rgb.as_deref(),
            span2x: tools.span2x.as_deref(),
            srvgg_balanced: tools.srvgg_balanced.as_deref(),
            plksr_tiny: tools.plksr_tiny.as_deref(),
            realplksr_photo: tools.realplksr_photo.as_deref(),
            temporal_span: tools.temporal_span.as_deref(),
            preclean_sd: tools.preclean_sd.as_deref(),
            rife_onnx: tools.rife_onnx.as_deref(),
            face: tools.face.as_ref(),
        }
    }
}

/// What to say when the Sharp/Legacy 4× model file isn't there.
pub fn x4plus_missing() -> String {
    format!("The Sharp style needs {X4PLUS_FILE} in a \"{}\" folder next to this app.", crate::tools::MODELS_FOLDER)
}

/// Safe double-buffered `CUDA_PINNED` `IoBinding` state for zero-paging host/device DMA transfers
/// on TensorRT-RTX (100% safe Rust, zero `unsafe`).
struct PinnedIo {
    binding: IoBinding,
    input_name: String,
    output_name: String,
    inputs: [Tensor<u8>; 2],
    slot: usize,
    output_is_u16: bool,
}

impl PinnedIo {
    fn try_new(session: &Session, input_name: &str, in_shape: [usize; 3], output_name: &str, out_shape: &[usize], output_is_u16: bool) -> Option<Self> {
        let in_mem = MemoryInfo::new(AllocationDevice::CUDA_PINNED, 0, AllocatorType::Device, MemoryType::CPUInput).ok()?;
        let in_alloc = Allocator::new(session, in_mem).ok()?;
        let mut t0 = Tensor::<u8>::new(&in_alloc, in_shape).ok()?;
        let mut t1 = Tensor::<u8>::new(&in_alloc, in_shape).ok()?;
        // Verify host-accessibility up front so we never fail mid-stream on older ORT builds.
        t0.try_extract_tensor_mut::<u8>().ok()?;
        t1.try_extract_tensor_mut::<u8>().ok()?;

        let out_mem = MemoryInfo::new(AllocationDevice::CUDA_PINNED, 0, AllocatorType::Device, MemoryType::CPUOutput).ok()?;
        let out_alloc = Allocator::new(session, out_mem).ok()?;
        let mut binding = session.create_binding().ok()?;
        if output_is_u16 {
            let out_tensor = Tensor::<u16>::new(&out_alloc, out_shape).ok()?;
            binding.bind_output(output_name, out_tensor).ok()?;
        } else {
            let out_tensor = Tensor::<u8>::new(&out_alloc, out_shape).ok()?;
            binding.bind_output(output_name, out_tensor).ok()?;
        }

        Some(Self {
            binding,
            input_name: input_name.to_string(),
            output_name: output_name.to_string(),
            inputs: [t0, t1],
            slot: 0,
            output_is_u16,
        })
    }
}

/// A loaded model for one input and output size.
pub struct Upscaler {
    session: Session,
    run_options: RunOptions<HasSelectedOutputs>,
    pinned: Option<PinnedIo>,
    output: Output,
    output_is_u16: bool,
    pub provider: Provider,
    in_len: usize,
    in_shape: [usize; 3],
    out_len: usize,
}

fn load_model_for_style(
    provider: Provider,
    style: AiStyle,
    scale: SpanScale,
    output: Output,
    files: Files,
    (in_w, in_h): (u32, u32),
    (out_w, out_h): (u32, u32),
) -> Result<Vec<u8>> {
    match style {
        AiStyle::LegacyX4 => {
            if (out_w, out_h) != (in_w * 4, in_h * 4) {
                bail!("this AI model gives 4x pictures, not {out_w} × {out_h}");
            }
            let path = files.x4plus.with_context(x4plus_missing)?;
            std::fs::read(path).with_context(|| format!("reading {}", path.display()))
        }
        AiStyle::Natural => {
            if output == Output::Rgb {
                if (out_w, out_h) != (in_w * 4, in_h * 4) {
                    bail!("this AI model gives 4x pictures, not {out_w} × {out_h}");
                }
                let path = files
                    .span4x_rgb
                    .map(Path::to_path_buf)
                    .or_else(|| crate::tools::find_model(Path::new(""), SPAN4X_RGB_FILE))
                    .with_context(|| format!("The SPAN picture model ({SPAN4X_RGB_FILE}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?;
                return std::fs::read(&path).with_context(|| format!("reading {}", path.display()));
            }
            match scale {
                SpanScale::X2 => {
                    let path = files.span2x.with_context(|| format!("2× SPAN model ({}) was not found", span2x_file(provider)))?;
                    load_span_bytes(path, out_w, out_h)
                }
                SpanScale::X4 => match files.span4x {
                    Some(path) => load_span_bytes(path, out_w, out_h),
                    None => model_bytes(provider, out_w, out_h),
                },
            }
        }
        AiStyle::Balanced => {
            let path = files
                .srvgg_balanced
                .map(Path::to_path_buf)
                .or_else(|| crate::tools::find_model(Path::new(""), SRVGG_BALANCED_FILE))
                .with_context(|| format!("The Balanced AI model ({SRVGG_BALANCED_FILE}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?;
            let raw = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let (patched, has_resize) = patch_size_if_present(&raw, out_w, out_h)?;
            if !has_resize && (out_w, out_h) != (in_w * 4, in_h * 4) {
                bail!("this AI model gives 4x pictures, not {out_w} × {out_h}");
            }
            Ok(patched)
        }
        AiStyle::Sharp => {
            let path = if output == Output::Rgb {
                files
                    .realplksr_photo
                    .or(files.plksr_tiny)
                    .or(files.x4plus)
                    .map(Path::to_path_buf)
                    .or_else(|| crate::tools::find_model(Path::new(""), REALPLKSR_PHOTO_FILE))
                    .or_else(|| crate::tools::find_model(Path::new(""), PLKSR_TINY_FILE))
                    .with_context(|| format!("The Sharp photo model ({REALPLKSR_PHOTO_FILE}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?
            } else {
                files
                    .plksr_tiny
                    .or(files.x4plus)
                    .map(Path::to_path_buf)
                    .or_else(|| crate::tools::find_model(Path::new(""), PLKSR_TINY_FILE))
                    .with_context(|| format!("The Sharp video model ({PLKSR_TINY_FILE}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?
            };
            let raw = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let (patched, has_resize) = patch_size_if_present(&raw, out_w, out_h)?;
            if !has_resize && (out_w, out_h) != (in_w * 4, in_h * 4) {
                bail!("this AI model gives 4x pictures, not {out_w} × {out_h}");
            }
            Ok(patched)
        }
        AiStyle::Temporal => {
            if output == Output::Rgb {
                bail!("TemporalSPAN is only for video, not still pictures");
            }
            let path = files
                .temporal_span
                .map(Path::to_path_buf)
                .or_else(|| crate::tools::find_model(Path::new(""), TEMPORAL_SPAN_FILE))
                .with_context(|| format!("The TemporalSPAN model ({TEMPORAL_SPAN_FILE}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?;
            let raw = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let (patched, has_resize) = patch_size_if_present(&raw, out_w, out_h)?;
            if !has_resize && (out_w, out_h) != (in_w * 4, in_h * 4) {
                bail!("this AI model gives 4x pictures, not {out_w} × {out_h}");
            }
            Ok(patched)
        }
    }
}

impl Upscaler {
    /// Loads the model for frames of `in_w` × `in_h`, giving `out_w` × `out_h`. With
    /// TensorRT-RTX, the first load for a size builds an engine (a few seconds) and caches it.
    /// `sharp` picks Real-ESRGAN x4plus, whose output is always 4x the input, as is every
    /// model's with [`Output::Rgb`]. `scale` selects native 2× vs 4× SPAN for video.
    pub fn open(provider: Provider, sharp: bool, scale: SpanScale, output: Output, files: Files, (in_w, in_h): (u32, u32), (out_w, out_h): (u32, u32)) -> Result<Self> {
        Self::open_style(provider, AiStyle::from_legacy_sharp(sharp), scale, output, files, (in_w, in_h), (out_w, out_h))
    }

    /// Loads the model for `style` (`Natural`, `Balanced`, `Sharp`, `Temporal`, `LegacyX4`),
    /// auto-detecting `nv12`/`p010` output heads and enabling multi-profile `NVRTX`, AOT
    /// `EPContext` caching, and double-buffered `CUDA_PINNED` `IoBinding` on TensorRT-RTX.
    pub fn open_style(
        provider: Provider,
        style: AiStyle,
        scale: SpanScale,
        output: Output,
        files: Files,
        (in_w, in_h): (u32, u32),
        (out_w, out_h): (u32, u32),
    ) -> Result<Self> {
        let env = environment()?;
        let model = load_model_for_style(provider, style, scale, output, files, (in_w, in_h), (out_w, out_h))?;
        let fixed_shape = output == Output::Rgb;
        let err = |e: ort::Error<_>| anyhow::anyhow!("{e}");
        let mut builder = Session::builder(&env).map_err(|e| anyhow::anyhow!("{e}"))?;
        if fixed_shape {
            // Pictures run in tiles of one size: a fixed shape lets TensorRT-RTX build an engine
            // for exactly that size.
            builder = builder.with_dimension_override("h", i64::from(in_h)).map_err(err)?.with_dimension_override("w", i64::from(in_w)).map_err(err)?;
        }

        let mut trt_ctx_target: Option<PathBuf> = None;
        builder = match provider {
            Provider::TensorRtRtx => {
                let dir = files.tensorrt_rtx.context("TensorRT-RTX's files were not found")?;
                register_tensorrt(&env, dir)?;
                let devices: Vec<_> = env.devices().filter(|d| d.ep().is_ok_and(|e| e == "NvTensorRtRtx")).collect();
                if devices.is_empty() {
                    bail!("TensorRT-RTX found no usable graphics card");
                }
                let cache = cache_dir();
                let _ = std::fs::create_dir_all(&cache);
                let options = nvrtx_options(&cache, "rgb", (in_w, in_h), fixed_shape);
                let dll_fp = dll_fingerprint(&dir.join(TENSORRT_RTX_PLUGIN));
                let ctx_dir = ep_context_dir(&current_gpu_tag());
                if prepare_ep_context_dir(&ctx_dir, &dll_fp).is_ok() {
                    let key = ep_context_cache_key(&model, &dll_fp, &options, (in_w, in_h), fixed_shape);
                    trt_ctx_target = Some(ctx_dir.join(format!("{key}.ctx.onnx")));
                }
                builder.with_devices(devices, Some(&options)).map_err(err)?
            }
            #[cfg(windows)]
            Provider::DirectMl => builder.with_execution_providers([ep::DirectML::default().build().error_on_failure()]).map_err(err)?,
            #[cfg(not(windows))]
            Provider::DirectMl => bail!("DirectML is only on Windows"),
        };

        let session = commit_with_ep_context(builder, &model, trt_ctx_target.as_deref(), provider)?;
        let (active_output, output_is_u16) = resolve_session_output(output, &session);
        let run_options = RunOptions::new().map_err(|e| anyhow::anyhow!("{e}"))?.with_outputs(OutputSelector::no_default().with(active_output.name()));
        let (iw, ih) = (in_w as usize, in_h as usize);
        let in_shape = [ih, iw, 3];
        let out_len = active_output.byte_len(out_w, out_h);

        let pinned = if provider == Provider::TensorRtRtx {
            let input_name = session.inputs().first().map_or("rgb", |o| o.name());
            let out_shape = active_output.tensor_shape(out_w, out_h, output_is_u16);
            let p = PinnedIo::try_new(&session, input_name, in_shape, active_output.name(), &out_shape, output_is_u16);
            if p.is_none() {
                tracing::debug!("CUDA_PINNED IoBinding unavailable; using TensorRef fallback");
            }
            p
        } else {
            None
        };

        Ok(Self { session, run_options, pinned, output: active_output, output_is_u16, provider, in_len: iw * ih * 3, in_shape, out_len })
    }

    /// The output head actually bound on the loaded session (`Nv12`/`P010` falls back to `Yuv`
    /// on legacy single-output models).
    pub fn active_output(&self) -> Output {
        self.output
    }

    /// Whether the safe double-buffered `CUDA_PINNED` `IoBinding` path is active.
    pub fn uses_pinned_io(&self) -> bool {
        self.pinned.is_some()
    }

    /// Bytes in one input frame (`rgb24`).
    pub fn in_len(&self) -> usize {
        self.in_len
    }

    /// Bytes in one output frame (`yuv444p`, `nv12`, `p010le`, or `rgb24`, as resolved).
    pub fn out_len(&self) -> usize {
        self.out_len
    }

    /// One borrowed `rgb24` frame in (zero extra copy on `TensorRef`, or DMA-pinned on
    /// TensorRT-RTX), writing the upscaled frame into `out` (reusing its allocation).
    pub fn run_ref_into(&mut self, rgb: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if rgb.len() != self.in_len {
            bail!("a frame of {} bytes, expected {}", rgb.len(), self.in_len);
        }
        if let Some(pinned) = &mut self.pinned {
            let slot = pinned.slot;
            pinned.slot ^= 1;
            {
                let (_, dst) = pinned.inputs[slot].try_extract_tensor_mut::<u8>().map_err(|e| anyhow::anyhow!("{e}"))?;
                dst.copy_from_slice(rgb);
            }
            pinned.binding.bind_input(&pinned.input_name, &pinned.inputs[slot]).map_err(|e| anyhow::anyhow!("binding pinned input: {e}"))?;
            let outputs = self.session.run_binding(&pinned.binding).map_err(|e| anyhow::anyhow!("running the AI model: {e}"))?;
            return extract_output_bytes(&outputs[pinned.output_name.as_str()], pinned.output_is_u16, self.out_len, out);
        }
        let input = TensorRef::from_array_view((self.in_shape, rgb)).map_err(|e| anyhow::anyhow!("{e}"))?;
        let outputs = self.session.run_with_options(ort::inputs![input], &self.run_options).map_err(|e| anyhow::anyhow!("running the AI model: {e}"))?;
        extract_output_bytes(&outputs[self.output.name()], self.output_is_u16, self.out_len, out)
    }

    /// One borrowed `rgb24` frame in, the upscaled frame out in the active format.
    pub fn run_ref(&mut self, rgb: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.out_len);
        self.run_ref_into(rgb, &mut out)?;
        Ok(out)
    }

    /// One `rgb24` frame in, the upscaled frame out in the active format.
    pub fn run(&mut self, rgb: Vec<u8>) -> Result<Vec<u8>> {
        self.run_ref(&rgb)
    }
}

fn commit_with_ep_context(mut builder: ort::session::builder::SessionBuilder, model: &[u8], ctx_path: Option<&Path>, provider: Provider) -> Result<Session> {
    if let Some(ctx_path) = ctx_path {
        if ctx_path.is_file() {
            match builder.clone().commit_from_file(ctx_path) {
                Ok(session) => {
                    tracing::debug!(path = %ctx_path.display(), "loaded AOT EPContext cache");
                    return Ok(session);
                }
                Err(e) => {
                    tracing::warn!(path = %ctx_path.display(), "cached EPContext failed to load ({e}); rebuilding");
                    let _ = std::fs::remove_file(ctx_path);
                }
            }
        }
        let tmp = ctx_path.with_extension(format!("tmp.{}.onnx", std::process::id()));
        let compiled = ModelCompiler::new(builder.clone())
            .and_then(|c| c.with_embed_ep_context())
            .and_then(|c| c.with_model_from_memory(model))
            .and_then(|c| c.compile_to_file(&tmp));
        match compiled {
            Ok(()) => {
                if std::fs::rename(&tmp, ctx_path).is_ok()
                    && let Ok(session) = builder.clone().commit_from_file(ctx_path)
                {
                    tracing::info!(path = %ctx_path.display(), "compiled and cached AOT EPContext");
                    return Ok(session);
                }
                let _ = std::fs::remove_file(&tmp);
            }
            Err(e) => {
                tracing::debug!("AOT EPContext compile skipped ({e}); loading model directly");
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
    builder.commit_from_memory(model).map_err(|e| anyhow::anyhow!("loading the AI model on {}: {e}", provider.label()))
}

fn extract_output_bytes(val: &ort::value::DynValue, is_u16: bool, expected_len: usize, out: &mut Vec<u8>) -> Result<()> {
    if is_u16 {
        let (_, data) = val.try_extract_tensor::<u16>().map_err(|e| anyhow::anyhow!("{e}"))?;
        let byte_len = data.len() * 2;
        if byte_len != expected_len {
            bail!("the AI model gave {byte_len} bytes, expected {expected_len}");
        }
        out.clear();
        out.reserve(byte_len);
        for &sample in data {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        return Ok(());
    }
    let (_, data) = val.try_extract_tensor::<u8>().map_err(|e| anyhow::anyhow!("{e}"))?;
    if data.len() != expected_len {
        bail!("the AI model gave {} bytes, expected {expected_len}", data.len());
    }
    out.clear();
    out.extend_from_slice(data);
    Ok(())
}

/// The tile size for pictures, in source pixels, with the shape fixed per session. Small tiles
/// for Sharp: with 768 it took 8.7 GB on DirectML (3.3 GB on TensorRT-RTX), and seven times as
/// long whenever other programs left less than that. 256 takes 1 GB, is as fast from start to
/// finish, and the result can't be told apart (53 dB). Natural takes under 1 GB with 768.
pub fn tile_size(sharp: bool) -> u32 {
    if sharp { 256 } else { 768 }
}

/// An [`Upscaler`] opened for square tiles with [`Output::Rgb`], for [`crate::image::upscale`].
pub struct Tiles {
    model: Upscaler,
    tile: u32,
}

impl Tiles {
    /// Loads the model for `tile` × `tile` pieces of a picture (normally [`tile_size`]).
    pub fn open(provider: Provider, sharp: bool, files: Files, tile: u32) -> Result<Self> {
        Ok(Self { model: Upscaler::open(provider, sharp, SpanScale::X4, Output::Rgb, files, (tile, tile), (tile * 4, tile * 4))?, tile })
    }
}

impl crate::image::TileModel for Tiles {
    fn tile(&self) -> u32 {
        self.tile
    }
    fn scale(&self) -> u32 {
        4
    }
    fn run(&mut self, rgb: Vec<u8>) -> Result<Vec<u8>> {
        self.model.run(rgb)
    }
    fn run_into(&mut self, rgb: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.model.run_ref_into(rgb, out)
    }
}

/// The tile models of the last picture, kept for the next: loading costs about a second, and
/// pictures usually come in batches with the same settings. Two when it was a mix of styles.
static KEPT: Mutex<Vec<((Provider, bool), Tiles)>> = Mutex::new(Vec::new());

/// Runs `f` with the tile model for `provider` and style, loading it unless the last picture
/// used the same one. `with_other` says that the other style is wanted too, before or after.
pub fn with_tiles<T>(provider: Provider, sharp: bool, with_other: bool, files: Files, f: impl FnOnce(&mut Tiles) -> Result<T>) -> Result<T> {
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let key = (provider, sharp);
    kept.retain(|(k, _)| *k == key || (with_other && k.0 == provider)); // free the old one before loading
    if !kept.iter().any(|(k, _)| *k == key) {
        kept.push((key, Tiles::open(provider, sharp, files, tile_size(sharp))?));
    }
    let (_, tiles) = kept.iter_mut().find(|(k, _)| *k == key).expect("just loaded");
    f(tiles)
}

/// What a kept preview model was opened for: runtime, style, SPAN scale, input and output size.
type PreviewKey = (Provider, bool, SpanScale, (u32, u32), (u32, u32));

/// The model of the last video preview, kept for the next. Opening one costs a second or more
/// (Sharp reads and loads 33 MB), and moving along the video asks for frame after frame with
/// the same settings.
static PREVIEW: Mutex<Option<(PreviewKey, Upscaler)>> = Mutex::new(None);

/// Runs `f` with the video model for these settings (yuv444p out), loading it unless the
/// last preview used the same one.
pub fn with_preview_model<T>(provider: Provider, sharp: bool, scale: SpanScale, files: Files, size: (u32, u32), out: (u32, u32), f: impl FnOnce(&mut Upscaler) -> Result<T>) -> Result<T> {
    let mut kept = PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
    let key = (provider, sharp, scale, size, out);
    if kept.as_ref().is_none_or(|(k, _)| *k != key) {
        *kept = None; // free the old one before loading
        *kept = Some((key, Upscaler::open(provider, sharp, scale, Output::Yuv, files, size, out)?));
    }
    let (_, model) = kept.as_mut().expect("just loaded");
    f(model)
}

/// Whether a model is kept or working.
pub fn keeps_any() -> bool {
    KEPT.try_lock().map_or(true, |k| !k.is_empty())
        || PREVIEW.try_lock().map_or(true, |k| k.is_some())
        || crate::face::keeps_any()
}

/// Frees the kept models, for pictures and for video previews (before a job, which needs the
/// graphics memory, and when the app closes).
pub fn release_kept() {
    crate::job::forget_seen();
    crate::face::release_kept();
    KEPT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    *PREVIEW.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// yuv444p (BT.709, limited range) to RGBA, for showing a frame in the window.
/// Uses Q16 integer fixed-point BT.709 conversion for fast per-pixel throughput.
pub fn yuv444_to_rgba(yuv: &[u8], width: u32, height: u32) -> Vec<u8> {
    let n = width as usize * height as usize;
    let (y, rest) = yuv.split_at(n.min(yuv.len()));
    let (u, v) = rest.split_at(n.min(rest.len()));
    let count = n.min(u.len()).min(v.len());
    let mut out = vec![0u8; count * 4];
    const C_Y: i32 = 76_309;   // round(255 / 219 * 65536)
    const C_RV: i32 = 117_489; // round(1.5748 * 255 / 224 * 65536)
    const C_GU: i32 = 13_976;  // round(0.187324 * 255 / 224 * 65536)
    const C_GV: i32 = 34_925;  // round(0.468124 * 255 / 224 * 65536)
    const C_BU: i32 = 138_440; // round(1.8556 * 255 / 224 * 65536)
    for (px, ((&yv, &uv), &vv)) in out.as_chunks_mut::<4>().0.iter_mut().zip(y[..count].iter().zip(&u[..count]).zip(&v[..count])) {
        let yy = C_Y * (i32::from(yv) - 16) + 32_768;
        let cb = i32::from(uv) - 128;
        let cr = i32::from(vv) - 128;
        px[0] = ((yy + C_RV * cr) >> 16).clamp(0, 255) as u8;
        px[1] = ((yy - C_GU * cb - C_GV * cr) >> 16).clamp(0, 255) as u8;
        px[2] = ((yy + C_BU * cb) >> 16).clamp(0, 255) as u8;
        px[3] = 255;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_size_is_patched_into_both_models() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/onnx");
        for p in [Provider::TensorRtRtx, Provider::DirectMl] {
            let expected_len = std::fs::metadata(dir.join(span4x_file(p))).unwrap().len() as usize;
            let m = model_bytes(p, 3840, 2160).unwrap();
            let want: Vec<u8> = [1i64, 3, 2160, 3840].iter().flat_map(|v| v.to_le_bytes()).collect();
            assert_eq!(m.windows(want.len()).filter(|w| *w == want.as_slice()).count(), 1);
            assert_eq!(m.len(), expected_len);
        }
        assert!(patch_size(b"no placeholder", 1, 1).is_err());
    }

    #[test]
    fn span2x_file_matches_provider_and_patches_sentinel() {
        assert_eq!(span2x_file(Provider::TensorRtRtx), "span2x-tensorrt.onnx");
        assert_eq!(span2x_file(Provider::DirectMl), "span2x-directml.onnx");
        let sentinel: Vec<u8> = OUT_SIZE_SENTINEL.iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut fake_model = b"header".to_vec();
        fake_model.extend_from_slice(&sentinel);
        fake_model.extend_from_slice(b"footer");
        let path = std::env::temp_dir().join(format!("upscaler-test-span2x-{}.onnx", std::process::id()));
        std::fs::write(&path, &fake_model).unwrap();
        let patched = load_span_bytes(&path, 3840, 2160).unwrap();
        let _ = std::fs::remove_file(&path);
        let want: Vec<u8> = [1i64, 3, 2160, 3840].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(patched.len(), fake_model.len());
        assert_eq!(patched.windows(want.len()).filter(|w| *w == want.as_slice()).count(), 1);
        assert_eq!(patched.windows(sentinel.len()).filter(|w| *w == sentinel.as_slice()).count(), 0);
    }

    #[test]
    fn output_heads_have_expected_names_formats_and_sizes() {
        assert_eq!((Output::Yuv.name(), Output::Yuv.pix_fmt(), Output::Yuv.byte_len(1920, 1080)), ("yuv", "yuv444p", 1920 * 1080 * 3));
        assert_eq!((Output::Nv12.name(), Output::Nv12.pix_fmt(), Output::Nv12.byte_len(1920, 1080)), ("nv12", "nv12", 1920 * 1080 * 3 / 2));
        assert_eq!((Output::P010.name(), Output::P010.pix_fmt(), Output::P010.byte_len(1920, 1080)), ("p010", "p010le", 1920 * 1080 * 3));
        assert_eq!((Output::Rgb.name(), Output::Rgb.pix_fmt(), Output::Rgb.byte_len(1920, 1080)), ("rgb24", "rgb24", 1920 * 1080 * 3));
        assert_eq!(Output::Nv12.tensor_shape(1920, 1080, false), vec![1620, 1920]);
        assert_eq!(Output::P010.tensor_shape(1920, 1080, true), vec![1620, 1920]);
        assert_eq!(Output::P010.tensor_shape(1920, 1080, false), vec![1620, 3840]);
    }

    #[test]
    fn nvrtx_options_include_cuda_graph_multi_profile_and_cache() {
        let opts = nvrtx_options(Path::new("C:/cache/trt"), "rgb", (1280, 720), false);
        let get = |k: &str| opts.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("enable_cuda_graph"), Some("1"));
        assert_eq!(get("nv_multi_profile_enable"), Some("1"));
        assert_eq!(get("nv_profile_min_shapes"), Some("rgb:240x320x3"));
        assert_eq!(get("nv_profile_opt_shapes"), Some("rgb:720x1280x3"));
        assert_eq!(get("nv_profile_max_shapes"), Some("rgb:1080x1920x3"));
        assert_eq!(get("nv_runtime_cache_path"), Some("C:/cache/trt"));

        let fixed = nvrtx_options(Path::new("C:/cache/trt"), "rgb", (256, 256), true);
        let get_f = |k: &str| fixed.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
        assert_eq!(get_f("nv_profile_min_shapes"), Some("rgb:256x256x3"));
        assert_eq!(get_f("nv_profile_max_shapes"), Some("rgb:256x256x3"));
    }

    #[test]
    fn ep_context_cache_invalidates_when_dll_fingerprint_changes() {
        let dir = std::env::temp_dir().join(format!("officina-epctx-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(prepare_ep_context_dir(&dir, "1000:100:0").unwrap(), "initial stamp created");
        let ctx_a = dir.join("abc123.ctx.onnx");
        std::fs::write(&ctx_a, b"compiled-context").unwrap();

        // Same DLL fingerprint preserves cached .ctx.onnx.
        assert!(!prepare_ep_context_dir(&dir, "1000:100:0").unwrap());
        assert!(ctx_a.is_file());

        // Updated DLL size/mtime purges stale .ctx.onnx files.
        assert!(prepare_ep_context_dir(&dir, "2048:200:0").unwrap());
        assert!(!ctx_a.exists());

        // Deterministic cache keys differ when DLL fingerprint or model changes.
        let opts = nvrtx_options(&dir, "rgb", (1280, 720), false);
        let k1 = ep_context_cache_key(b"model-a", "1000:100:0", &opts, (1280, 720), false);
        let k2 = ep_context_cache_key(b"model-a", "2048:200:0", &opts, (1280, 720), false);
        let k3 = ep_context_cache_key(b"model-b", "1000:100:0", &opts, (1280, 720), false);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_eq!(sanitize_tag("RTX 5070 Ti / SM 12.0"), "rtx-5070-ti-sm-12-0");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn yuv_converts_back_to_rgb() {
        // Limited-range white, black and BT.709 red.
        let px = yuv444_to_rgba(&[235, 16, 63, 128, 128, 102, 128, 128, 240], 3, 1);
        assert_eq!(&px[0..4], &[255, 255, 255, 255]);
        assert_eq!(&px[4..8], &[0, 0, 0, 255]);
        assert!(px[8] > 250 && px[9] < 5 && px[10] < 5, "{:?}", &px[8..12]);
    }

    #[test]
    #[ignore = "needs a graphics card; run with --ignored"]
    fn directml_upscales_a_frame() {
        let mut u = Upscaler::open(Provider::DirectMl, false, SpanScale::X4, Output::Yuv, Files::default(), (64, 36), (192, 108)).unwrap();
        let out = u.run(vec![128; 64 * 36 * 3]).unwrap();
        assert_eq!(out.len(), 192 * 108 * 3);
        // Mid grey stays about mid grey in the middle of the frame (edges can shade a little):
        // Y near 126, no colour.
        let mid = 54 * 192 + 96;
        let (y, cb) = (out[mid] as i32, out[192 * 108 + mid] as i32);
        assert!((y - 126).abs() < 6 && (cb - 128).abs() < 4, "Y {y}, Cb {cb}");
    }

    /// Tiles a real picture on the card and checks it for seams. Set UPSCALER_TEST_IMAGE to a
    /// picture FFmpeg can read (and UPSCALER_TENSORRT_RTX to TensorRT-RTX's folder to try that
    /// too); prints the speed of each model and tile size.
    #[test]
    #[ignore = "needs a graphics card and a test picture; run with --ignored"]
    fn tiles_a_picture_without_seams() {
        use crate::image::{self, Rgb, TileModel};
        let path = std::env::var("UPSCALER_TEST_IMAGE").expect("set UPSCALER_TEST_IMAGE");
        let (w, h) = (1000u32, 700u32);
        let raw = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i", &path, "-vf", &format!("scale={w}:{h}:flags=area"), "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap()
            .stdout;
        let img = Rgb::new(w, h, raw).unwrap();
        let trt = std::env::var_os("UPSCALER_TENSORRT_RTX").map(PathBuf::from);
        let mut providers = vec![Provider::DirectMl];
        if trt.is_some() {
            providers.insert(0, Provider::TensorRtRtx);
        }
        for provider in providers {
            for sharp in [false, true] {
                for tile in [256, 512, 768] {
                    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/onnx");
                    let x4plus = dir.join(X4PLUS_FILE);
                    let span4x_rgb = dir.join(SPAN4X_RGB_FILE);
                    let files = Files { tensorrt_rtx: trt.as_deref(), x4plus: Some(&x4plus), span4x_rgb: Some(&span4x_rgb), ..Files::default() };
                    let mut m = Tiles::open(provider, sharp, files, tile).unwrap();
                    m.run(vec![0; (tile * tile * 3) as usize]).unwrap(); // warm up
                    let t = std::time::Instant::now();
                    let out = image::upscale(&mut m, &img, &Default::default(), &mut |_| {}).unwrap();
                    let s = t.elapsed().as_secs_f64();
                    println!("{} {} tile {tile}: {s:.2} s, {:.2} s per source megapixel", provider.label(), if sharp { "Sharp" } else { "Natural" }, s / (f64::from(w * h) / 1e6));
                    assert_eq!((out.width, out.height), (w * 4, h * 4));
                    // Shrunk back, it must look like the original (a wrong cast once turned
                    // white into black).
                    let mut small = vec![0u64; (w * h * 3) as usize];
                    for y in 0..h as usize * 4 {
                        for x in 0..w as usize * 4 {
                            for c in 0..3 {
                                small[((y / 4) * w as usize + x / 4) * 3 + c] += u64::from(out.data[(y * w as usize * 4 + x) * 3 + c]);
                            }
                        }
                    }
                    let diff = small.iter().zip(&img.data).map(|(s, &o)| (*s as f64 / 16.0 - f64::from(o)).abs()).sum::<f64>() / small.len() as f64;
                    assert!(diff < 6.0, "the result differs from the original by {diff:.1} levels on average");
                    // A seam is a column or row where neighbouring pixels differ much more
                    // than they do elsewhere. Compare tile joins with the picture as a whole.
                    let col_diff = |x: usize| -> f64 {
                        let ow = out.width as usize;
                        (0..out.height as usize).map(|y| (i32::from(out.data[(y * ow + x) * 3]) - i32::from(out.data[(y * ow + x + 1) * 3])).abs() as f64).sum::<f64>() / f64::from(out.height)
                    };
                    let all: f64 = (0..out.width as usize - 1).step_by(7).map(col_diff).sum::<f64>() / ((out.width as usize - 1).div_ceil(7)) as f64;
                    for &x0 in &image::starts(w, tile, image::OVERLAP)[1..] {
                        for x in [x0 * 4, (x0 + image::OVERLAP) * 4] {
                            let d = col_diff(x as usize);
                            assert!(d < all * 2.5 + 2.0, "a seam at x = {x}: {d:.1} against {all:.1} overall");
                        }
                    }
                    let _ = m.tile();
                }
            }
        }
    }
}
