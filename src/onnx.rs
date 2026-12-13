//! The AI method's engine: SPAN 4x in ONNX Runtime, on NVIDIA's TensorRT-RTX or on DirectML.
//!
//! The model (`assets/onnx/`, built by `scripts/build_onnx_models.py`) is a whole pipeline:
//! it takes one frame as FFmpeg's rgb24 and returns it upscaled, resized to the output size
//! and converted to BT.709 limited-range yuv444p. So all per-pixel work runs on the graphics
//! card, and the app only moves bytes between the FFmpeg that decodes and the one that encodes.
//!
//! Model: "4xNomosUni_span_multijpg" by Philip Hofmann, CC BY 4.0
//! (<https://github.com/Phhofm/models>).
//!
//! Measured on an RTX 5070 Ti, 720p60 to 4K: 24 ms a frame on TensorRT-RTX (40 fps end to end
//! with the encoder), 48 ms on DirectML.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use ort::environment::Environment;
#[cfg(windows)]
use ort::ep;
use ort::session::Session;
use ort::value::Tensor;

use crate::options::Provider;
use crate::tools::TENSORRT_RTX_PLUGIN;

/// The output size in the model files, `[1, 3, height, width]`, replaced before loading.
pub const OUT_SIZE_SENTINEL: [i64; 4] = [1, 3, 7_777_001, 7_777_002];

/// TensorRT-RTX has no antialiased resize, so its version resizes with a cubic filter.
const TENSORRT_MODEL: &[u8] = include_bytes!("../assets/onnx/span4x-tensorrt.onnx");
/// DirectML runs a cubic resize on the CPU (13 s a frame at 4K), so its version is bilinear
/// with antialiasing, which suits the 0.75x shrink from 4x to 3x.
const DIRECTML_MODEL: &[u8] = include_bytes!("../assets/onnx/span4x-directml.onnx");

/// The Sharp style: Real-ESRGAN x4plus (BSD-3), much sharper on soft video and about ten
/// times slower than SPAN. Its output stays at 4x (no resize inside), so this one file serves
/// both runtimes, and the encoder's FFmpeg resizes the frames.
const X4PLUS_MODEL: &[u8] = include_bytes!("../assets/onnx/realesrgan-x4plus.onnx");

/// The model for `provider` with the output size filled in.
pub fn model_bytes(provider: Provider, out_w: u32, out_h: u32) -> Result<Vec<u8>> {
    let template = match provider {
        Provider::TensorRtRtx => TENSORRT_MODEL,
        Provider::DirectMl => DIRECTML_MODEL,
    };
    patch_size(template, out_w, out_h)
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

/// Where TensorRT-RTX keeps the engines it builds for this card, so later jobs start in
/// about a second instead of rebuilding.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("Video Upscaler").join("tensorrt-cache")
}

/// One ONNX Runtime environment for the process. The TensorRT-RTX plugin can be registered
/// only once in it, so that is remembered too.
fn environment() -> Result<Environment> {
    static ENV: OnceLock<Environment> = OnceLock::new();
    if let Some(env) = ENV.get() {
        return Ok(env.clone());
    }
    let env = ort::init().with_name("video-upscaler").build().map_err(|e| anyhow::anyhow!("starting ONNX Runtime: {e}"))?;
    Ok(ENV.get_or_init(|| env).clone())
}

fn register_tensorrt(env: &Environment, dir: &Path) -> Result<()> {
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

/// A loaded model for one input and output size.
pub struct Upscaler {
    session: Session,
    pub provider: Provider,
    in_len: usize,
    in_shape: [usize; 3],
    out_len: usize,
}

impl Upscaler {
    /// Loads the model for frames of `in_w` × `in_h`, giving `out_w` × `out_h`. With
    /// TensorRT-RTX, the first load for a size builds an engine (a few seconds) and caches it.
    /// `sharp` picks Real-ESRGAN x4plus, whose output is always 4x the input.
    pub fn open(provider: Provider, sharp: bool, tensorrt_rtx: Option<&Path>, (in_w, in_h): (u32, u32), (out_w, out_h): (u32, u32)) -> Result<Self> {
        let env = environment()?;
        if sharp && (out_w, out_h) != (in_w * 4, in_h * 4) {
            bail!("the Sharp model gives 4x frames, not {out_w} × {out_h}");
        }
        let model = if sharp { X4PLUS_MODEL.to_vec() } else { model_bytes(provider, out_w, out_h)? };
        let err = |e: ort::Error<_>| anyhow::anyhow!("{e}");
        let mut builder = Session::builder(&env).map_err(|e| anyhow::anyhow!("{e}"))?;
        builder = match provider {
            Provider::TensorRtRtx => {
                let dir = tensorrt_rtx.context("TensorRT-RTX's files were not found")?;
                register_tensorrt(&env, dir)?;
                let devices: Vec<_> = env.devices().filter(|d| d.ep().is_ok_and(|e| e == "NvTensorRtRtx")).collect();
                if devices.is_empty() {
                    bail!("TensorRT-RTX found no usable graphics card");
                }
                let cache = cache_dir();
                let _ = std::fs::create_dir_all(&cache);
                let options = vec![("nv_runtime_cache_path".to_string(), cache.display().to_string())];
                builder.with_devices(devices, Some(&options)).map_err(err)?
            }
            #[cfg(windows)]
            Provider::DirectMl => builder.with_execution_providers([ep::DirectML::default().build().error_on_failure()]).map_err(err)?,
            #[cfg(not(windows))]
            Provider::DirectMl => bail!("DirectML is only on Windows"),
        };
        let session = builder.commit_from_memory(&model).map_err(|e| anyhow::anyhow!("loading the AI model on {}: {e}", provider.label()))?;
        let (iw, ih) = (in_w as usize, in_h as usize);
        Ok(Self { session, provider, in_len: iw * ih * 3, in_shape: [ih, iw, 3], out_len: out_w as usize * out_h as usize * 3 })
    }

    /// Bytes in one input frame (rgb24).
    pub fn in_len(&self) -> usize {
        self.in_len
    }

    /// One rgb24 frame in, the upscaled frame out as yuv444p.
    pub fn run(&mut self, rgb: Vec<u8>) -> Result<Vec<u8>> {
        if rgb.len() != self.in_len {
            bail!("a frame of {} bytes, expected {}", rgb.len(), self.in_len);
        }
        let input = Tensor::from_array((self.in_shape, rgb)).map_err(|e| anyhow::anyhow!("{e}"))?;
        let outputs = self.session.run(ort::inputs![input]).map_err(|e| anyhow::anyhow!("running the AI model: {e}"))?;
        let (_, data) = outputs["yuv"].try_extract_tensor::<u8>().map_err(|e| anyhow::anyhow!("{e}"))?;
        if data.len() != self.out_len {
            bail!("the AI model gave {} bytes, expected {}", data.len(), self.out_len);
        }
        Ok(data.to_vec())
    }
}

/// yuv444p (BT.709, limited range) to RGBA, for showing a frame in the window.
pub fn yuv444_to_rgba(yuv: &[u8], width: u32, height: u32) -> Vec<u8> {
    let n = width as usize * height as usize;
    let (y, rest) = yuv.split_at(n.min(yuv.len()));
    let (u, v) = rest.split_at(n.min(rest.len()));
    let mut out = Vec::with_capacity(n * 4);
    for i in 0..n.min(u.len()).min(v.len()) {
        let yy = (f32::from(y[i]) - 16.0) * (255.0 / 219.0);
        let cb = (f32::from(u[i]) - 128.0) * (255.0 / 224.0);
        let cr = (f32::from(v[i]) - 128.0) * (255.0 / 224.0);
        let r = yy + 1.5748 * cr;
        let g = yy - 0.187_324 * cb - 0.468_124 * cr;
        let b = yy + 1.8556 * cb;
        out.extend([r, g, b].map(|c| c.round().clamp(0.0, 255.0) as u8));
        out.push(255);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_size_is_patched_into_both_models() {
        for p in [Provider::TensorRtRtx, Provider::DirectMl] {
            let m = model_bytes(p, 3840, 2160).unwrap();
            let want: Vec<u8> = [1i64, 3, 2160, 3840].iter().flat_map(|v| v.to_le_bytes()).collect();
            assert_eq!(m.windows(want.len()).filter(|w| *w == want.as_slice()).count(), 1);
            assert_eq!(m.len(), match p {
                Provider::TensorRtRtx => TENSORRT_MODEL.len(),
                Provider::DirectMl => DIRECTML_MODEL.len(),
            });
        }
        assert!(patch_size(b"no placeholder", 1, 1).is_err());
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
        let mut u = Upscaler::open(Provider::DirectMl, false, None, (64, 36), (192, 108)).unwrap();
        let out = u.run(vec![128; 64 * 36 * 3]).unwrap();
        assert_eq!(out.len(), 192 * 108 * 3);
        // Mid grey stays about mid grey in the middle of the frame (edges can shade a little):
        // Y near 126, no colour.
        let mid = 54 * 192 + 96;
        let (y, cb) = (out[mid] as i32, out[192 * 108 + mid] as i32);
        assert!((y - 126).abs() < 6 && (cb - 128).abs() < 4, "Y {y}, Cb {cb}");
    }
}
