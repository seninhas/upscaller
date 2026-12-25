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
use ort::session::{HasSelectedOutputs, OutputSelector, RunOptions, Session};
use ort::value::TensorRef;

use crate::options::Provider;
use crate::tools::TENSORRT_RTX_PLUGIN;

/// The output size in the model files, `[1, 3, height, width]`, replaced before loading.
pub const OUT_SIZE_SENTINEL: [i64; 4] = [1, 3, 7_777_001, 7_777_002];

/// TensorRT-RTX has no antialiased resize, so its version resizes with a cubic filter.
pub const SPAN4X_TENSORRT_FILE: &str = "span4x-tensorrt.onnx";
/// DirectML runs a cubic resize on the CPU (13 s a frame at 4K), so its version is bilinear
/// with antialiasing, which suits the 0.75x shrink from 4x to 3x.
pub const SPAN4X_DIRECTML_FILE: &str = "span4x-directml.onnx";

/// The Sharp style: Real-ESRGAN x4plus (BSD-3), much sharper on soft video and about ten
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

/// Loads an external 2× SPAN model from `path` and patches [`OUT_SIZE_SENTINEL`] with `out_w` × `out_h`.
pub fn load_span2x_bytes(path: &Path, out_w: u32, out_h: u32) -> Result<Vec<u8>> {
    load_span_bytes(path, out_w, out_h)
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

/// Where TensorRT-RTX keeps the engines it builds for this card, so later jobs start in
/// about a second instead of rebuilding.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join(crate::APP_NAME).join("tensorrt-cache")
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

/// What a model run gives back. Every model has both outputs; a run asks for one, so the
/// other is never copied off the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// Planar BT.709 limited-range yuv444p, for the video encoder.
    Yuv,
    /// rgb24, for images: 8-bit limited-range YUV keeps only about 220 of the 256 grey levels.
    Rgb,
}

impl Output {
    fn name(self) -> &'static str {
        match self {
            Output::Yuv => "yuv",
            Output::Rgb => "rgb24",
        }
    }
}

/// The model files outside the program: TensorRT-RTX's folder, the Sharp model, SPAN 4× models,
/// optional 2× SPAN, and optional face restoration models.
#[derive(Debug, Clone, Copy, Default)]
pub struct Files<'a> {
    pub tensorrt_rtx: Option<&'a Path>,
    pub x4plus: Option<&'a Path>,
    pub span4x: Option<&'a Path>,
    pub span4x_rgb: Option<&'a Path>,
    pub span2x: Option<&'a Path>,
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
            face: tools.face.as_ref(),
        }
    }
}

/// What to say when the Sharp model file isn't there.
pub fn x4plus_missing() -> String {
    format!("The Sharp style needs {X4PLUS_FILE} in a \"{}\" folder next to this app.", crate::tools::MODELS_FOLDER)
}

/// A loaded model for one input and output size.
pub struct Upscaler {
    session: Session,
    run_options: RunOptions<HasSelectedOutputs>,
    output: Output,
    pub provider: Provider,
    in_len: usize,
    in_shape: [usize; 3],
    out_len: usize,
}

impl Upscaler {
    /// Loads the model for frames of `in_w` × `in_h`, giving `out_w` × `out_h`. With
    /// TensorRT-RTX, the first load for a size builds an engine (a few seconds) and caches it.
    /// `sharp` picks Real-ESRGAN x4plus, whose output is always 4x the input, as is every
    /// model's with [`Output::Rgb`]. `scale` selects native 2× vs 4× SPAN for video.
    pub fn open(provider: Provider, sharp: bool, scale: SpanScale, output: Output, files: Files, (in_w, in_h): (u32, u32), (out_w, out_h): (u32, u32)) -> Result<Self> {
        let env = environment()?;
        let fixed_4x = sharp || output == Output::Rgb;
        if fixed_4x && (out_w, out_h) != (in_w * 4, in_h * 4) {
            bail!("this AI model gives 4x pictures, not {out_w} × {out_h}");
        }
        // Only SPAN for video is patched (its output size); the others load as they are.
        let model: Vec<u8> = match (sharp, scale, output) {
            (true, _, _) => {
                let path = files.x4plus.with_context(x4plus_missing)?;
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?
            }
            (false, _, Output::Rgb) => {
                let path = files
                    .span4x_rgb
                    .map(Path::to_path_buf)
                    .or_else(|| crate::tools::find_model(Path::new(""), SPAN4X_RGB_FILE))
                    .with_context(|| format!("The SPAN picture model ({SPAN4X_RGB_FILE}) was not found in \"{}\".", crate::tools::MODELS_FOLDER))?;
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?
            }
            (false, SpanScale::X2, Output::Yuv) => {
                let path = files.span2x.with_context(|| format!("2× SPAN model ({}) was not found", span2x_file(provider)))?;
                load_span2x_bytes(path, out_w, out_h)?
            }
            (false, SpanScale::X4, Output::Yuv) => match files.span4x {
                Some(path) => load_span_bytes(path, out_w, out_h)?,
                None => model_bytes(provider, out_w, out_h)?,
            },
        };
        let err = |e: ort::Error<_>| anyhow::anyhow!("{e}");
        let mut builder = Session::builder(&env).map_err(|e| anyhow::anyhow!("{e}"))?;
        if output == Output::Rgb {
            // Pictures run in tiles of one size: a fixed shape lets TensorRT-RTX build an engine
            // for exactly that size.
            builder = builder.with_dimension_override("h", i64::from(in_h)).map_err(err)?.with_dimension_override("w", i64::from(in_w)).map_err(err)?;
        }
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
                let options = vec![("nv_runtime_cache_path".to_string(), cache.display().to_string())];
                builder.with_devices(devices, Some(&options)).map_err(err)?
            }
            #[cfg(windows)]
            Provider::DirectMl => builder.with_execution_providers([ep::DirectML::default().build().error_on_failure()]).map_err(err)?,
            #[cfg(not(windows))]
            Provider::DirectMl => bail!("DirectML is only on Windows"),
        };
        let session = builder.commit_from_memory(&model).map_err(|e| anyhow::anyhow!("loading the AI model on {}: {e}", provider.label()))?;
        let run_options = RunOptions::new().map_err(|e| anyhow::anyhow!("{e}"))?.with_outputs(OutputSelector::no_default().with(output.name()));
        let (iw, ih) = (in_w as usize, in_h as usize);
        Ok(Self { session, run_options, output, provider, in_len: iw * ih * 3, in_shape: [ih, iw, 3], out_len: out_w as usize * out_h as usize * 3 })
    }

    /// Bytes in one input frame (rgb24).
    pub fn in_len(&self) -> usize {
        self.in_len
    }

    /// Bytes in one output frame (yuv444p or rgb24, as opened).
    pub fn out_len(&self) -> usize {
        self.out_len
    }

    /// One borrowed rgb24 frame in (zero extra copy), writing the upscaled frame into `out`
    /// (reusing its allocation) as yuv444p or rgb24 (as opened).
    pub fn run_ref_into(&mut self, rgb: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if rgb.len() != self.in_len {
            bail!("a frame of {} bytes, expected {}", rgb.len(), self.in_len);
        }
        let input = TensorRef::from_array_view((self.in_shape, rgb)).map_err(|e| anyhow::anyhow!("{e}"))?;
        let outputs = self.session.run_with_options(ort::inputs![input], &self.run_options).map_err(|e| anyhow::anyhow!("running the AI model: {e}"))?;
        let (_, data) = outputs[self.output.name()].try_extract_tensor::<u8>().map_err(|e| anyhow::anyhow!("{e}"))?;
        if data.len() != self.out_len {
            bail!("the AI model gave {} bytes, expected {}", data.len(), self.out_len);
        }
        out.clear();
        out.extend_from_slice(data);
        Ok(())
    }

    /// One borrowed rgb24 frame in (zero extra copy), the upscaled frame out as yuv444p or
    /// rgb24 (as opened).
    pub fn run_ref(&mut self, rgb: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.out_len);
        self.run_ref_into(rgb, &mut out)?;
        Ok(out)
    }

    /// One rgb24 frame in, the upscaled frame out as yuv444p or rgb24 (as opened).
    pub fn run(&mut self, rgb: Vec<u8>) -> Result<Vec<u8>> {
        self.run_ref(&rgb)
    }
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
    KEPT.try_lock().map_or(true, |k| !k.is_empty()) || PREVIEW.try_lock().map_or(true, |k| k.is_some())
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
        let patched = load_span2x_bytes(&path, 3840, 2160).unwrap();
        let _ = std::fs::remove_file(&path);
        let want: Vec<u8> = [1i64, 3, 2160, 3840].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(patched.len(), fake_model.len());
        assert_eq!(patched.windows(want.len()).filter(|w| *w == want.as_slice()).count(), 1);
        assert_eq!(patched.windows(sentinel.len()).filter(|w| *w == sentinel.as_slice()).count(), 0);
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
                    let files = Files { tensorrt_rtx: trt.as_deref(), x4plus: Some(&x4plus), span4x: None, span4x_rgb: Some(&span4x_rgb), span2x: None, face: None };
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
