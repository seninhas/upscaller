//! Shared headless ComfyUI runtime used by AI image editing (`crate::edit`) and AI
//! image-to-video (`crate::animate`).
//!
//! Finds the user's local Comfy Desktop install (or configured `comfyui` path), spawns one
//! headless ComfyUI server on a free localhost port, handles HTTP `/prompt` / `/history` /
//! `/interrupt` / `/free`, parses console step bars and LoRA load warnings, and automatically
//! unloads VRAM when switching between model families (e.g. Qwen-Image-2.1 ↔ Wan 2.2).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::job::{Cancel, Cancelled, Progress};
use crate::tools::{self, Tools};

/// Minimum recommended ComfyUI version (`0.40.0` fixes ComfyUI #16463 Windows WDDM pinned-memory leak on `/free`).
pub const MIN_VERSION: (u32, u32, u32) = (0, 40, 0);

/// Parses a ComfyUI semantic version string such as `"0.43.0"`, `"v0.40.0"`, or `"0.39.2-beta"`.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let trimmed = s.trim();
    let trimmed = trimmed.strip_prefix('v').or_else(|| trimmed.strip_prefix('V')).unwrap_or(trimmed);
    let mut parts = trimmed.split('.');
    let parse_num = |p: &str| -> Option<u32> {
        let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
    };
    let major = parse_num(parts.next()?)?;
    let minor = parse_num(parts.next()?)?;
    let patch = match parts.next() {
        Some(p) => parse_num(p)?,
        None => 0,
    };
    Some((major, minor, patch))
}

/// Returns a warning if `version` is older than [`MIN_VERSION`].
pub fn version_warning_for(version: &str) -> Option<String> {
    let parsed = parse_version(version)?;
    (parsed < MIN_VERSION).then(|| {
        format!(
            "ComfyUI {version} is older than {}.{}.{}. Older builds are affected by ComfyUI #16463 (a Windows WDDM pinned-memory leak on /free that grows system RAM until crash). Update ComfyUI to 0.40.0 or newer.",
            MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2
        )
    })
}

/// Reads `system.comfyui_version` from a `/system_stats` JSON response.
fn extract_version(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("system")?.get("comfyui_version")?.as_str().map(str::to_string)
}

static LAST_VERSION: Mutex<Option<String>> = Mutex::new(None);

fn record_version(version: Option<&str>) {
    if let Some(v) = version
        && let Ok(mut slot) = LAST_VERSION.lock()
    {
        *slot = Some(v.to_string());
    }
}

/// Probes `GET /system_stats` on `port` and returns `system.comfyui_version` if reachable.
pub fn probe_version(port: u16) -> Option<String> {
    let (status, body) = http_timeout(port, "GET", "/system_stats", None, PROBE_TIMEOUT).ok()?;
    if status != 200 {
        return None;
    }
    let ver = extract_version(&body);
    record_version(ver.as_deref());
    ver
}

/// Last observed ComfyUI version from the kept server or [`probe_version`].
pub fn detected_version() -> Option<String> {
    if let Ok(kept) = SERVER.try_lock()
        && let Some(ver) = kept.as_ref().and_then(|s| s.comfyui_version.clone())
    {
        return Some(ver);
    }
    LAST_VERSION.lock().ok().and_then(|v| v.clone())
}

/// Warning text when the detected ComfyUI version is older than [`MIN_VERSION`].
pub fn version_warning() -> Option<String> {
    detected_version().and_then(|v| version_warning_for(&v))
}

/// How long ComfyUI may take to boot (importing PyTorch + built-in nodes).
const START_TIMEOUT: Duration = Duration::from_secs(240);
/// Default read/write timeout for ComfyUI workflow/history calls.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Short probe timeout so an unrelated service on port 8000/8188 cannot stall for 30 s.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// A LoRA and how strongly it applies (1 as trained; 0 turns it off).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lora {
    /// Its relative path inside ComfyUI's `loras` folder.
    pub name: String,
    pub strength: f32,
}

/// The strengths offered: 0 to 2.
pub const LORA_STRENGTH: std::ops::RangeInclusive<f32> = 0.0..=2.0;

/// A LoRA file found in the `loras` folder, and how many of its layers fit a target model.
#[derive(Debug, Clone, PartialEq)]
pub struct LoraFile {
    pub name: String,
    pub fit: Fit,
}

impl LoraFile {
    /// The filename without folder or extension, for showing in dropdowns.
    pub fn label(&self) -> String {
        Path::new(&self.name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| self.name.clone())
    }
}

/// How a LoRA's layers match a diffusion model's weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fit {
    pub fits: usize,
    pub layers: usize,
}

impl Fit {
    pub fn usable(self) -> bool {
        self.fits > 0
    }

    /// Why a LoRA can't be used or may not work fully against `model_name`.
    pub fn note_for(self, model_name: &str) -> Option<String> {
        if self.layers == 0 {
            Some("No LoRA layers were found in this file.".into())
        } else if self.fits == 0 {
            Some(format!("Made for another model: none of its layers fit {model_name}."))
        } else if self.fits < self.layers {
            Some(format!("Only {} of its {} layers fit {model_name}; ComfyUI reports after running if it skipped the rest.", self.fits, self.layers))
        } else {
            None
        }
    }

    /// Default note naming Qwen-Image-2.1 (backwards-compatible helper).
    pub fn note(self) -> Option<String> {
        self.note_for("Qwen-Image-2.1")
    }
}

/// Matches a LoRA's layers (`lora_A`/`lora_B` or `lora_down`/`lora_up`) to a model's weight
/// shapes from the two `.safetensors` headers.
pub fn lora_fit(model: &serde_json::Map<String, Value>, lora: &serde_json::Map<String, Value>) -> Fit {
    let shape = |m: &serde_json::Map<String, Value>, k: &str| -> Option<Vec<u64>> { m.get(k)?.get("shape")?.as_array()?.iter().map(Value::as_u64).collect() };
    let mut fit = Fit::default();
    for key in lora.keys() {
        let Some((layer, a, b)) = [(".lora_A.weight", ".lora_B.weight"), (".lora_down.weight", ".lora_up.weight")].into_iter().find_map(|(a, b)| key.strip_suffix(a).map(|l| (l, a, b))) else { continue };
        fit.layers += 1;
        let bare = ["diffusion_model.", "transformer.", "model.diffusion_model.", "model."].into_iter().find_map(|p| layer.strip_prefix(p)).unwrap_or(layer);
        // Qwen-Image-2.1 fuses MLP gate_layer + proj into one gate_up layer.
        let (target, half) = match ["gate_layer", "proj"].into_iter().find_map(|h| bare.strip_suffix(h).filter(|b| b.ends_with(".img_mlp."))) {
            Some(mlp) => (format!("{mlp}gate_up.weight"), true),
            None => (format!("{bare}.weight"), false),
        };
        let (Some(down), Some(up)) = (shape(lora, &format!("{layer}{a}")), shape(lora, &format!("{layer}{b}"))) else { continue };
        let Some(mut weight) = shape(model, &target)
            .or_else(|| shape(model, &format!("model.diffusion_model.{target}")))
            .or_else(|| shape(model, &format!("diffusion_model.{target}")))
        else {
            continue;
        };
        if half && let Some(out) = weight.first_mut() {
            *out /= 2;
        }
        if weight.len() >= 2 && down.len() >= 2 && up.len() >= 2 && weight[0] == up[0] && weight[1] == down[1] {
            fit.fits += 1;
        }
    }
    fit
}

fn read_safetensors_json(path: &Path) -> Result<serde_json::Map<String, Value>> {
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut len = [0u8; 8];
    f.read_exact(&mut len)?;
    let len = u64::from_le_bytes(len);
    if len > 100_000_000 {
        bail!("{} isn't a safetensors file", path.display());
    }
    let mut header = vec![0u8; len as usize];
    f.read_exact(&mut header)?;
    match serde_json::from_slice(&header)? {
        Value::Object(m) => Ok(m),
        _ => bail!("{} has no tensor list", path.display()),
    }
}

/// Reads the JSON tensor header of a `.safetensors` file (fast: reads only the header bytes).
pub fn safetensors_header(path: &Path) -> Result<serde_json::Map<String, Value>> {
    let mut m = read_safetensors_json(path)?;
    m.remove("__metadata__");
    Ok(m)
}

/// Reads the `__metadata__` object from a `.safetensors` header, if present.
pub fn safetensors_metadata(path: &Path) -> Result<Option<serde_json::Map<String, Value>>> {
    let mut m = read_safetensors_json(path)?;
    Ok(match m.remove("__metadata__") {
        Some(Value::Object(meta)) => Some(meta),
        _ => None,
    })
}

/// PNG magic signature (`\x89PNG\r\n\x1a\n`).
const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn is_png_file(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut sig = [0u8; 8];
    f.read_exact(&mut sig).is_ok() && sig == PNG_SIG
}

/// Converts (and optionally resizes) `src` into a PNG at `dst` for ComfyUI's `LoadImage`.
/// Fast-paths via hard-link/copy when no transform is needed and `src` is already a `.png`.
pub fn prepare_png(tools: &Tools, src: &Path, dst: &Path, resize: Option<(u32, u32)>, max_side: Option<u32>, keep_alpha: bool) -> Result<()> {
    if resize.is_none()
        && max_side.is_none()
        && keep_alpha
        && src.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"))
        && is_png_file(src)
    {
        let _ = std::fs::remove_file(dst);
        if std::fs::hard_link(src, dst).is_ok() {
            return Ok(());
        }
        std::fs::copy(src, dst).with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
        return Ok(());
    }
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"]).arg(src);
    if let Some((w, h)) = resize {
        cmd.args(["-vf", &format!("scale={w}:{h}:flags=bilinear")]);
    } else if let Some(max) = max_side {
        cmd.args(["-vf", &format!("scale='min({max},iw)':'min({max},ih)':force_original_aspect_ratio=decrease:flags=lanczos")]);
    }
    cmd.args(["-frames:v", "1", "-update", "1"]);
    if !keep_alpha {
        cmd.args(["-pix_fmt", "rgb24"]);
    }
    let out = cmd.arg(dst).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not read {}: {}", src.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Removes tracked temporary files in `server.input_dir()` when dropped, even on early `?` error.
pub(crate) struct TempFiles(Vec<PathBuf>);

impl TempFiles {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn push(&mut self, path: PathBuf) {
        self.0.push(path);
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Verifies that `lora`, if set, exists under `comfy.models/loras/`.
pub(crate) fn check_lora(comfy: &Comfy, lora: Option<&Lora>) -> Result<()> {
    if let Some(l) = lora
        && !comfy.models.join("loras").join(&l.name).is_file()
    {
        bail!("LoRA {} not found in {}.", l.name, comfy.models.join("loras").display());
    }
    Ok(())
}

/// Formats a user-facing warning when ComfyUI skipped layers of a requested LoRA.
pub(crate) fn lora_warning(lora: Option<&Lora>, misses: usize) -> Option<String> {
    lora.filter(|_| misses > 0).map(|l| {
        format!("ComfyUI couldn't use {misses} layers of the LoRA {}: it may be made for another model, so it may have had little or no effect.", l.name)
    })
}

/// Millisecond timestamp for unique ComfyUI temporary input/output filenames.
pub(crate) fn stamp() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

// ---------------------------------------------------------------------------------------
// Shared Wan 2.2 discovery & workflow helpers

pub(crate) fn is_high_noise(name_lower: &str) -> bool {
    name_lower.contains("high_noise") || name_lower.contains("high-noise") || name_lower.contains("_high") || name_lower.contains("-high") || name_lower.contains(" high")
}

pub(crate) fn is_low_noise(name_lower: &str) -> bool {
    name_lower.contains("low_noise") || name_lower.contains("low-noise") || name_lower.contains("_low") || name_lower.contains("-low") || name_lower.contains(" low")
}

pub(crate) fn is_lightning_lora(name_lower: &str) -> bool {
    (name_lower.contains("wan") || name_lower.contains("i2v") || name_lower.contains("vace"))
        && (name_lower.contains("lightx2v") || name_lower.contains("lightning") || name_lower.contains("4steps") || name_lower.contains("4-step"))
}

pub(crate) fn short_stem(rel: &str) -> String {
    Path::new(rel).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| rel.to_string())
}

pub(crate) struct WanCore {
    pub text_encoder: Option<String>,
    pub vae_21: Option<String>,
    pub vae_22: Option<String>,
}

pub(crate) fn find_wan_core(text_encoders: &[String], vaes: &[String]) -> WanCore {
    let text_encoder = text_encoders
        .iter()
        .find(|f| {
            let l = f.to_lowercase();
            l.contains("umt5") && l.contains("fp8")
        })
        .or_else(|| text_encoders.iter().find(|f| f.to_lowercase().contains("umt5")))
        .cloned();
    let vae_21 = vaes
        .iter()
        .find(|f| {
            let l = f.to_lowercase();
            l.contains("wan") && (l.contains("2.1") || l.contains("2_1") || l.contains("21"))
        })
        .cloned();
    let vae_22 = vaes
        .iter()
        .find(|f| {
            let l = f.to_lowercase();
            l.contains("wan") && (l.contains("2.2") || l.contains("2_2") || l.contains("22"))
        })
        .cloned();
    WanCore { text_encoder, vae_21, vae_22 }
}

pub(crate) fn find_lightning_pair(loras: &[String]) -> (Option<String>, Option<String>) {
    let high = loras.iter().find(|f| {
        let l = f.to_lowercase();
        is_lightning_lora(&l) && is_high_noise(&l)
    }).cloned();
    let low = loras.iter().find(|f| {
        let l = f.to_lowercase();
        is_lightning_lora(&l) && is_low_noise(&l)
    }).cloned();
    (high, low)
}

/// Pairs matching High+Low noise diffusion models, returning `(high, low, clean_stem)`.
pub(crate) fn pair_high_low<'a>(files: &[&'a String]) -> Vec<(&'a String, &'a String, String)> {
    let highs: Vec<&'a String> = files.iter().copied().filter(|f| is_high_noise(&f.to_lowercase())).collect();
    let lows: Vec<&'a String> = files.iter().copied().filter(|f| is_low_noise(&f.to_lowercase())).collect();
    let mut pairs = Vec::new();
    for h in &highs {
        let h_key = h.to_lowercase().replace("high_noise", "").replace("high-noise", "").replace("high", "");
        let matched_low = lows
            .iter()
            .find(|l| l.to_lowercase().replace("low_noise", "").replace("low-noise", "").replace("low", "") == h_key)
            .or_else(|| if highs.len() == 1 && lows.len() == 1 { lows.first() } else { None });
        if let Some(l) = matched_low {
            let clean = short_stem(h).replace("_high_noise", "").replace("-high-noise", "").replace("_high", "").replace("-high", "");
            pairs.push((*h, *l, clean));
        }
    }
    pairs
}

/// Computes the nearest valid Wan frame count (`4n + 1`, minimum 9) for `seconds` at `fps`.
pub(crate) fn frame_count_f64(seconds: f64, fps: f32) -> u32 {
    let raw = (seconds as f32 * fps).round().max(9.0) as u32;
    let n = ((raw.saturating_sub(1)) as f32 / 4.0).round().max(2.0) as u32;
    n * 4 + 1
}

pub(crate) struct WanDualParams<'a> {
    pub high_model: &'a str,
    pub low_model: &'a str,
    pub vae: &'a str,
    pub text_encoder: &'a str,
    pub high_lightning: Option<&'a str>,
    pub low_lightning: Option<&'a str>,
    pub lora: Option<&'a Lora>,
    pub fast: bool,
    pub seed: u64,
    pub cond_node: &'a str,
    pub trim_latent: bool,
    pub prefix: &'a str,
}

/// Populates the shared Wan 2.2 14B High+Low dual-sampler pipeline, LoRA chain, decode & SaveVideo nodes.
pub(crate) fn add_wan_dual_pipeline(w: &mut Value, p: &WanDualParams<'_>) {
    let use_lightning = p.fast && p.high_lightning.is_some() && p.low_lightning.is_some();
    let (steps, split, cfg) = if use_lightning {
        (4u32, 2u32, 1.0_f32)
    } else if p.fast {
        (12, 6, 3.5)
    } else {
        (20, 10, 3.5)
    };
    w["1"] = json!({"class_type": "UNETLoader", "inputs": {"unet_name": p.high_model, "weight_dtype": "default"}});
    w["2"] = json!({"class_type": "UNETLoader", "inputs": {"unet_name": p.low_model, "weight_dtype": "default"}});
    w["3"] = json!({"class_type": "CLIPLoader", "inputs": {"clip_name": p.text_encoder, "type": "wan"}});
    w["4"] = json!({"class_type": "VAELoader", "inputs": {"vae_name": p.vae}});

    let mut high_ref = json!(["1", 0]);
    let mut low_ref = json!(["2", 0]);
    if use_lightning
        && let (Some(hl), Some(ll)) = (p.high_lightning, p.low_lightning)
    {
        w["20"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": high_ref, "lora_name": hl, "strength_model": 1.0}});
        w["21"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": low_ref, "lora_name": ll, "strength_model": 1.0}});
        high_ref = json!(["20", 0]);
        low_ref = json!(["21", 0]);
    }
    if let Some(lora) = p.lora {
        w["22"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": high_ref, "lora_name": lora.name, "strength_model": lora.strength}});
        w["23"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": low_ref, "lora_name": lora.name, "strength_model": lora.strength}});
        high_ref = json!(["22", 0]);
        low_ref = json!(["23", 0]);
    }
    w["10"] = json!({"class_type": "ModelSamplingSD3", "inputs": {"model": high_ref, "shift": 5.0}});
    w["11"] = json!({"class_type": "ModelSamplingSD3", "inputs": {"model": low_ref, "shift": 5.0}});
    w["12"] = json!({"class_type": "KSamplerAdvanced", "inputs": {
        "model": ["10", 0], "add_noise": "enable", "noise_seed": p.seed,
        "steps": steps, "cfg": cfg, "sampler_name": "euler", "scheduler": "simple",
        "positive": [p.cond_node, 0], "negative": [p.cond_node, 1], "latent_image": [p.cond_node, 2],
        "start_at_step": 0, "end_at_step": split, "return_with_leftover_noise": "enable"}});
    w["13"] = json!({"class_type": "KSamplerAdvanced", "inputs": {
        "model": ["11", 0], "add_noise": "disable", "noise_seed": 0,
        "steps": steps, "cfg": cfg, "sampler_name": "euler", "scheduler": "simple",
        "positive": [p.cond_node, 0], "negative": [p.cond_node, 1], "latent_image": ["12", 0],
        "start_at_step": split, "end_at_step": 10000, "return_with_leftover_noise": "disable"}});
    if p.trim_latent {
        w["14"] = json!({"class_type": "TrimVideoLatent", "inputs": {"samples": ["13", 0], "trim_amount": [p.cond_node, 3]}});
        w["15"] = json!({"class_type": "VAEDecode", "inputs": {"samples": ["14", 0], "vae": ["4", 0]}});
        w["16"] = json!({"class_type": "CreateVideo", "inputs": {"images": ["15", 0], "fps": 16.0}});
        w["17"] = json!({"class_type": "SaveVideo", "inputs": {"video": ["16", 0], "filename_prefix": p.prefix, "format": "mp4"}});
    } else {
        w["14"] = json!({"class_type": "VAEDecode", "inputs": {"samples": ["13", 0], "vae": ["4", 0]}});
        w["15"] = json!({"class_type": "CreateVideo", "inputs": {"images": ["14", 0], "fps": 16.0}});
        w["16"] = json!({"class_type": "SaveVideo", "inputs": {"video": ["15", 0], "filename_prefix": p.prefix, "format": "mp4"}});
    }
}

pub(crate) struct WanSingleParams<'a> {
    pub model: &'a str,
    pub vae: &'a str,
    pub text_encoder: &'a str,
    pub clip_node: &'a str,
    pub vae_node: &'a str,
    pub sampling_node: &'a str,
    pub sampler_node: &'a str,
    pub positive: Value,
    pub negative: Value,
    pub latent: Value,
    pub shift: f32,
    pub steps: u32,
    pub cfg: f32,
    pub sampler_name: &'a str,
    pub seed: u64,
    pub fps: f32,
    pub trim_node_and_cond: Option<(&'a str, &'a str)>,
    pub decode_node: &'a str,
    pub video_node: &'a str,
    pub save_node: &'a str,
    pub lora: Option<&'a Lora>,
    pub prefix: &'a str,
}

/// Populates a single-UNET Wan/Lucy pipeline (loaders, optional LoRA, ModelSamplingSD3, KSampler, decode, SaveVideo).
pub(crate) fn add_wan_single_pipeline(w: &mut Value, p: WanSingleParams<'_>) {
    w["1"] = json!({"class_type": "UNETLoader", "inputs": {"unet_name": p.model, "weight_dtype": "default"}});
    w[p.clip_node] = json!({"class_type": "CLIPLoader", "inputs": {"clip_name": p.text_encoder, "type": "wan"}});
    w[p.vae_node] = json!({"class_type": "VAELoader", "inputs": {"vae_name": p.vae}});
    let model_ref = match p.lora {
        Some(lora) => {
            w["20"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": lora.name, "strength_model": lora.strength}});
            json!(["20", 0])
        }
        None => json!(["1", 0]),
    };
    w[p.sampling_node] = json!({"class_type": "ModelSamplingSD3", "inputs": {"model": model_ref, "shift": p.shift}});
    w[p.sampler_node] = json!({"class_type": "KSampler", "inputs": {
        "model": [p.sampling_node, 0], "seed": p.seed, "steps": p.steps, "cfg": p.cfg,
        "sampler_name": p.sampler_name, "scheduler": "simple",
        "positive": p.positive, "negative": p.negative, "latent_image": p.latent, "denoise": 1.0}});
    let decode_samples = match p.trim_node_and_cond {
        Some((trim_node, cond_node)) => {
            w[trim_node] = json!({"class_type": "TrimVideoLatent", "inputs": {"samples": [p.sampler_node, 0], "trim_amount": [cond_node, 3]}});
            json!([trim_node, 0])
        }
        None => json!([p.sampler_node, 0]),
    };
    w[p.decode_node] = json!({"class_type": "VAEDecode", "inputs": {"samples": decode_samples, "vae": [p.vae_node, 0]}});
    w[p.video_node] = json!({"class_type": "CreateVideo", "inputs": {"images": [p.decode_node, 0], "fps": p.fps}});
    w[p.save_node] = json!({"class_type": "SaveVideo", "inputs": {"video": [p.video_node, 0], "filename_prefix": p.prefix, "format": "mp4"}});
}

/// Recursively collects `.safetensors` relative paths inside `dir`, sorted case-insensitively.
pub fn list_safetensors(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("safetensors"))
                && let Ok(rel) = path.strip_prefix(dir)
            {
                files.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    files.sort_by_key(|s| s.to_lowercase());
    files
}

/// The step counter in ComfyUI's console output, e.g. ` 38%|███▊      | 3/8 [00:01<00:02]` → (3, 8).
pub fn parse_step(line: &str) -> Option<(u32, u32)> {
    let bar = line.rfind('|')?;
    let rest = line[bar + 1..].trim_start();
    let (done, rest) = rest.split_once('/')?;
    let total: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let (done, total) = (done.trim().parse().ok()?, total.parse().ok()?);
    (total > 0 && done <= total).then_some((done, total))
}

// ---------------------------------------------------------------------------------------
// Finding ComfyUI

/// A local ComfyUI install and its shared models directory.
#[derive(Debug, Clone)]
pub struct Comfy {
    /// The folder containing `main.py`.
    pub root: PathBuf,
    /// Its Python executable with PyTorch.
    pub python: PathBuf,
    /// The models directory containing `diffusion_models`, `text_encoders`, `vae`, `loras`.
    pub models: PathBuf,
}

fn comfy_desktop() -> Option<(PathBuf, Option<PathBuf>)> {
    let dir = PathBuf::from(std::env::var_os("APPDATA")?).join("Comfy Desktop");
    let installs: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("installations.json")).ok()?).ok()?;
    let install = installs.as_array()?.iter().find_map(|i| i.get("installPath")?.as_str()).map(PathBuf::from)?;
    let models = std::fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|s| s.get("modelsDirs")?.as_array()?.first()?.as_str().map(PathBuf::from));
    Some((install.join("ComfyUI"), models))
}

impl Comfy {
    /// `root` and `models` from `officina.toml` (or legacy `upscaler.toml`), or Comfy Desktop's install.
    pub fn find(root: &Path, models: &Path) -> Result<Comfy> {
        let desktop = comfy_desktop();
        let root = if root.as_os_str().is_empty() {
            desktop.as_ref().map(|d| d.0.clone()).context("ComfyUI was not found. Install Comfy Desktop, or set comfyui in officina.toml to the folder with ComfyUI's main.py.")?
        } else {
            root.to_path_buf()
        };
        if !root.join("main.py").is_file() {
            bail!("{} has no main.py, so it isn't a ComfyUI folder", root.display());
        }
        let python = [root.join(".venv").join("Scripts").join("python.exe"), root.join(".venv").join("bin").join("python"), root.join("..").join("python_embeded").join("python.exe")]
            .into_iter()
            .find(|p| p.is_file())
            .with_context(|| format!("ComfyUI's Python was not found in {}", root.display()))?;
        let models = if !models.as_os_str().is_empty() {
            models.to_path_buf()
        } else {
            desktop.and_then(|d| d.1).unwrap_or_else(|| root.join("models"))
        };
        Ok(Comfy { root, python, models })
    }

    /// Lists LoRAs in `models/loras` matched against a specific diffusion model file.
    pub fn loras_for(&self, diffusion_model_rel: &str) -> Vec<LoraFile> {
        let dir = self.models.join("loras");
        let model = safetensors_header(&self.models.join("diffusion_models").join(diffusion_model_rel)).unwrap_or_default();
        list_safetensors(&dir)
            .into_iter()
            .map(|name| {
                let fit = safetensors_header(&dir.join(&name)).map(|h| lora_fit(&model, &h)).unwrap_or_default();
                LoraFile { name, fit }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------------------
// HTTP & Server lifecycle

fn http(port: u16, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
    http_timeout(port, method, path, body, HTTP_TIMEOUT)
}

fn http_timeout(port: u16, method: &str, path: &str, body: Option<&Value>, read_timeout: Duration) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1))?;
    stream.set_read_timeout(Some(read_timeout))?;
    stream.set_write_timeout(Some(read_timeout))?;
    let body = body.map(Value::to_string).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").context("a reply from ComfyUI without headers")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let body_bytes = &raw[split + 4..];
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).context("a reply from ComfyUI without a status")?;
    let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        String::from_utf8_lossy(&dechunk_bytes(body_bytes)).into_owned()
    } else {
        String::from_utf8_lossy(body_bytes).into_owned()
    };
    Ok((status, body))
}

/// Decodes HTTP/1.1 `Transfer-Encoding: chunked` on raw bytes before UTF-8 conversion so
/// multi-byte UTF-8 characters split across chunk boundaries never corrupt or panic.
pub(crate) fn dechunk_bytes(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(crlf) = raw.windows(2).position(|w| w == b"\r\n") {
        let size_line = &raw[..crlf];
        let size_part = size_line.split(|&b| b == b';').next().unwrap_or(size_line);
        let Ok(size_str) = std::str::from_utf8(size_part) else { break };
        let Ok(n) = usize::from_str_radix(size_str.trim(), 16) else { break };
        let rest = &raw[crlf + 2..];
        if n == 0 || rest.len() < n {
            break;
        }
        out.extend_from_slice(&rest[..n]);
        raw = &rest[n..];
        if let Some(after) = raw.strip_prefix(b"\r\n") {
            raw = after;
        }
    }
    out
}

/// Probes `GET /system_stats` on `port` with [`PROBE_TIMEOUT`] to verify a live ComfyUI HTTP listener.
pub(crate) fn probe_healthy(port: u16) -> bool {
    http_timeout(port, "GET", "/system_stats", None, PROBE_TIMEOUT)
        .is_ok_and(|(s, body)| s == 200 && body.contains("comfyui_version"))
}

/// Concise daily-driver message shown when ComfyUI runs out of GPU/WDDM video memory.
pub const COMFY_OOM_MESSAGE: &str = "The graphics card ran out of memory while running ComfyUI. Close heavy GPU apps, switch from Best to Fast, or click Free GPU Memory and try again.";

/// Returns `true` when `raw` indicates a PyTorch, CUDA, or Windows WDDM out-of-memory failure.
pub fn is_comfy_oom(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    [
        "outofmemoryerror",
        "cuda out of memory",
        "cuda error: out of memory",
        "allocation on device",
        "cudamallocasync",
        "cublas_status_alloc_failed",
        "cudnn_status_alloc_failed",
        "defaultcpuallocator: not enough memory",
        "not enough gpu video memory",
        "hip out of memory",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn extract_between<'a>(s: &'a str, before: &str, after: &str) -> Option<&'a str> {
    let start = s.find(before)? + before.len();
    let rest = &s[start..];
    let end = rest.find(after)?;
    let found = rest[..end].trim();
    (!found.is_empty()).then_some(found)
}

fn first_quoted(s: &str) -> Option<&str> {
    for quote in ['\'', '"'] {
        if let Some((_, rest)) = s.split_once(quote)
            && let Some((val, _)) = rest.split_once(quote)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn explain_comfy_json(v: &Value) -> Option<String> {
    if let Some(node_errors) = v.get("node_errors").and_then(Value::as_object) {
        for node_val in node_errors.values() {
            let class_type = node_val.get("class_type").and_then(Value::as_str).unwrap_or("a loader node");
            let Some(errors) = node_val.get("errors").and_then(Value::as_array) else { continue };
            for err in errors {
                let err_type = err.get("type").and_then(Value::as_str).unwrap_or("");
                let details = err.get("details").and_then(Value::as_str).unwrap_or("");
                let received = err
                    .get("extra_info")
                    .and_then(|e| e.get("received_value"))
                    .and_then(Value::as_str)
                    .or_else(|| first_quoted(details));
                if (err_type == "value_not_in_list" || details.contains("not in ["))
                    && let Some(file) = received.filter(|f| !f.trim().is_empty())
                {
                    return Some(format!(
                        "ComfyUI could not find the model file \"{file}\" required by {class_type}. Check your ComfyUI models folder or download the missing weights."
                    ));
                }
            }
        }
    }
    if let Some(err) = v.get("error") {
        if let Some(s) = err.as_str() {
            return Some(explain_comfy_error(s));
        }
        let err_type = err.get("type").and_then(Value::as_str).unwrap_or("");
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
        let details = err.get("details").and_then(Value::as_str).unwrap_or("");
        let class_type = err
            .get("extra_info")
            .and_then(|e| e.get("class_type"))
            .and_then(Value::as_str)
            .or_else(|| extract_between(msg, "Cannot execute because node ", " does not exist"))
            .or_else(|| extract_between(details, "Cannot execute because node ", " does not exist"));
        if (err_type == "missing_node_type" || msg.contains("does not exist"))
            && let Some(node) = class_type
        {
            return Some(format!(
                "ComfyUI is missing the required node \"{node}\". Update ComfyUI to 0.40.0 or newer, or install the missing custom node pack."
            ));
        }
        if !msg.trim().is_empty() {
            let combined = if details.trim().is_empty() { msg.trim().to_string() } else { format!("{}: {}", msg.trim(), details.trim()) };
            return Some(explain_comfy_error(&combined));
        }
    }
    None
}

fn strip_python_traceback(raw: &str) -> String {
    let has_tb = raw.contains("Traceback (most recent call last):") || raw.lines().any(|l| l.trim_start().starts_with("File \"") && l.contains(", line "));
    if !has_tb {
        return raw.trim().to_string();
    }
    let mut kept = Vec::new();
    let mut skip_code_line = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t == "Traceback (most recent call last):" {
            skip_code_line = false;
            continue;
        }
        if t.starts_with("File \"") && t.contains(", line ") {
            skip_code_line = true;
            continue;
        }
        if t.chars().all(|c| matches!(c, '~' | '^' | ' ')) {
            continue;
        }
        if skip_code_line && (line.starts_with("    ") || line.starts_with('\t')) {
            skip_code_line = false;
            continue;
        }
        skip_code_line = false;
        kept.push(t);
    }
    kept.last().copied().unwrap_or_else(|| raw.trim()).chars().take(300).collect()
}

/// Translates raw ComfyUI / PyTorch stack traces and HTTP error payloads into concise,
/// actionable daily-driver error messages.
pub fn explain_comfy_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "ComfyUI failed without an error message.".into();
    }
    if is_comfy_oom(trimmed) {
        return COMFY_OOM_MESSAGE.into();
    }
    if let Some(json_start) = trimmed.find('{')
        && let Ok(v) = serde_json::from_str::<Value>(&trimmed[json_start..])
        && let Some(explained) = explain_comfy_json(&v)
    {
        return explained;
    }
    if let Some(node) = extract_between(trimmed, "Cannot execute because node ", " does not exist") {
        return format!(
            "ComfyUI is missing the required node \"{node}\". Update ComfyUI to 0.40.0 or newer, or install the missing custom node pack."
        );
    }
    for line in trimmed.lines().rev() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("ModuleNotFoundError: No module named ")
            && let Some(pkg) = first_quoted(rest).or_else(|| (!rest.trim().is_empty()).then_some(rest.trim()))
        {
            return format!(
                "ComfyUI is missing the Python package \"{pkg}\" required by a node. Update or repair your ComfyUI installation."
            );
        }
        if (t.contains("FileNotFoundError") || t.contains("No such file or directory") || t.contains("SafetensorError"))
            && let Some(file) = first_quoted(t)
        {
            return format!(
                "ComfyUI could not find the model or input file \"{file}\". Check your ComfyUI models folder and try again."
            );
        }
        if (t.contains("Value not in list") || t.contains("not in ["))
            && let Some(file) = first_quoted(t)
            && [".safetensors", ".ckpt", ".pth", ".onnx", ".gguf", ".bin"]
                .iter()
                .any(|ext| file.to_ascii_lowercase().ends_with(ext))
        {
            return format!(
                "ComfyUI could not find the model file \"{file}\". Check your ComfyUI models folder or download the missing weights."
            );
        }
    }
    strip_python_traceback(trimmed)
}

fn json_call(port: u16, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    json_call_timeout(port, method, path, body, HTTP_TIMEOUT)
}

fn json_call_timeout(port: u16, method: &str, path: &str, body: Option<&Value>, read_timeout: Duration) -> Result<Value> {
    let (status, text) = http_timeout(port, method, path, body, read_timeout)?;
    if !(200..300).contains(&status) {
        let snippet: String = text.chars().take(4000).collect();
        let explained = explain_comfy_error(&snippet);
        if explained == COMFY_OOM_MESSAGE || explained.starts_with("ComfyUI ") {
            bail!("{explained}");
        }
        bail!("ComfyUI answered {status}: {}", explained.chars().take(1500).collect::<String>());
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| format!("reading ComfyUI's reply: {}", text.chars().take(300).collect::<String>()))
}

#[derive(Default)]
pub(crate) struct Console {
    pub step: Option<(u32, u32)>,
    pub tail: Vec<String>,
    pub lora_misses: usize,
}

impl Console {
    pub fn take(&mut self, line: &str) {
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        if let Some(s) = parse_step(line) {
            self.step = Some(s);
            return;
        }
        if line.contains("lora key not loaded") {
            self.lora_misses += 1;
            return;
        }
        self.tail.push(line.to_string());
        if self.tail.len() > 30 {
            self.tail.remove(0);
        }
    }
}

fn follow(from: impl Read + Send + 'static, console: Arc<Mutex<Console>>) {
    let _ = std::thread::Builder::new().name("upscaler-comfy-log".into()).spawn(move || {
        drain_console(from, &console);
    });
}

fn drain_console(from: impl Read, console: &Mutex<Console>) {
    const MAX_LINE: usize = 65536;
    let mut reader = BufReader::new(from);
    let mut piece = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Ok([]) => {
                if !piece.is_empty()
                    && let Ok(mut c) = console.lock()
                {
                    c.take(&String::from_utf8_lossy(&piece));
                }
                return;
            }
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        if let Some(pos) = buf.iter().position(|&b| b == b'\r' || b == b'\n') {
            let take = pos.min(MAX_LINE.saturating_sub(piece.len()));
            piece.extend_from_slice(&buf[..take]);
            reader.consume(pos + 1);
            if !piece.is_empty()
                && let Ok(mut c) = console.lock()
            {
                c.take(&String::from_utf8_lossy(&piece));
            }
            piece.clear();
        } else {
            let n = buf.len();
            let take = n.min(MAX_LINE.saturating_sub(piece.len()));
            piece.extend_from_slice(&buf[..take]);
            reader.consume(n);
        }
    }
}

/// The running ComfyUI subprocess kept alive between edits / animations.
pub struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
    console: Arc<Mutex<Console>>,
    /// Primary model id/filename last loaded so switching models unloads VRAM cleanly via `/free`.
    loaded_family: Option<String>,
    /// Whether this server currently has models loaded in VRAM (cleared on `/free` / `free_vram`).
    models_loaded: bool,
    /// ComfyUI version reported by `/system_stats` when the server started.
    comfyui_version: Option<String>,
    /// When the last job on it ended.
    used: Instant,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Some(p) = announced(std::process::id())
            && std::fs::read_to_string(&p).ok().and_then(|t| parse_port_file(&t)).is_some_and(|(port, _)| port == self.port)
        {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Result of one executed ComfyUI prompt.
pub struct PromptResult {
    pub path: PathBuf,
    pub lora_misses: usize,
}

impl Server {
    pub fn start(comfy: &Comfy, scratch: &Path, cancel: &Cancel) -> Result<Server> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let dir = scratch.join(format!("upscaler-comfy-{}", std::process::id()));
        for sub in ["in", "out", "user", "nodes"] {
            std::fs::create_dir_all(dir.join(sub)).with_context(|| format!("creating {}", dir.display()))?;
        }
        let paths = dir.join("models.yaml");
        let models = comfy.models.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &paths,
            format!(
                "upscaler:\n  base_path: \"{models}\"\n  checkpoints: checkpoints\n  diffusion_models: diffusion_models\n  text_encoders: text_encoders\n  clip_vision: clip_vision\n  vae: vae\n  loras: loras\n  frame_interpolation: frame_interpolation\nupscaler_nodes:\n  base_path: \"{}\"\n  custom_nodes: nodes\n",
                dir.to_string_lossy().replace('\\', "/")
            ),
        )?;
        std::fs::write(dir.join("nodes").join("upscaler_smooth.py"), crate::smooth::NODE)?;
        let mut cmd = tools::command(&comfy.python);
        cmd.current_dir(&comfy.root)
            .args(["-s", "main.py", "--listen", "127.0.0.1", "--port", &port.to_string(), "--disable-auto-launch", "--disable-metadata", "--extra-model-paths-config"])
            .arg(&paths)
            .arg("--input-directory")
            .arg(dir.join("in"))
            .arg("--output-directory")
            .arg(dir.join("out"))
            .arg("--user-directory")
            .arg(dir.join("user"))
            .arg("--temp-directory")
            .arg(&dir)
            .env("PYTHONUTF8", "1")
            .env("UPSCALER_PID", std::process::id().to_string())
            .env("PYTHONIOENCODING", "utf-8")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().with_context(|| format!("starting {}", comfy.python.display()))?;
        let console = Arc::new(Mutex::new(Console::default()));
        if let Some(out) = child.stdout.take() {
            follow(out, console.clone());
        }
        if let Some(err) = child.stderr.take() {
            follow(err, console.clone());
        }
        let mut server = Server { child, port, dir, console, loaded_family: None, models_loaded: false, comfyui_version: None, used: Instant::now() };
        let started = Instant::now();
        loop {
            if let Ok((200, body)) = http(port, "GET", "/system_stats", None) {
                server.comfyui_version = extract_version(&body);
                record_version(server.comfyui_version.as_deref());
                if let Some(warn) = server.comfyui_version.as_deref().and_then(version_warning_for) {
                    tracing::warn!("{warn}");
                }
                return Ok(server);
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                bail!("ComfyUI stopped while starting ({status}):\n{}", server.tail());
            }
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            if started.elapsed() > START_TIMEOUT {
                bail!("ComfyUI didn't start within {} s:\n{}", START_TIMEOUT.as_secs(), server.tail());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn input_dir(&self) -> PathBuf {
        self.dir.join("in")
    }

    /// Where the app's own node looks for what to do.
    pub fn node_dir(&self) -> PathBuf {
        self.dir.join("nodes")
    }

    pub fn output_dir(&self) -> PathBuf {
        self.dir.join("out")
    }

    pub fn comfyui_version(&self) -> Option<&str> {
        self.comfyui_version.as_deref()
    }

    fn tail(&self) -> String {
        self.console.lock().map(|c| c.tail.join("\n")).unwrap_or_default()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Verifies both that the ComfyUI subprocess is still alive and its `/system_stats` endpoint responds.
    fn healthy(&mut self) -> bool {
        self.alive() && probe_healthy(self.port)
    }

    /// Automatically sends `POST /free` after a GPU/WDDM OOM so ComfyUI is not left wedged with
    /// half-allocated tensors; terminates the child if `/free` itself fails.
    fn recover_from_oom(&mut self) {
        let body = json!({ "unload_models": true, "free_memory": true });
        match http_timeout(self.port, "POST", "/free", Some(&body), HTTP_TIMEOUT) {
            Ok((200..300, _)) => {
                self.loaded_family = None;
                self.models_loaded = false;
                announce(self.port, false);
                tracing::warn!(port = self.port, "ComfyUI ran out of GPU memory; automatically unloaded models via /free");
            }
            Ok((status, _)) => {
                tracing::warn!(port = self.port, status, "ComfyUI /free after OOM failed; stopping server");
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
            Err(e) => {
                tracing::warn!(port = self.port, "ComfyUI /free after OOM failed ({e}); stopping server");
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    /// Unloads models from VRAM when switching between incompatible models.
    fn ensure_family(&mut self, family: &str) {
        if self.loaded_family.as_deref().is_some_and(|prev| prev != family) {
            let body = json!({ "unload_models": true, "free_memory": true });
            let _ = http(self.port, "POST", "/free", Some(&body));
        }
        self.loaded_family = Some(family.to_string());
        self.models_loaded = true;
        announce(self.port, true);
    }

    /// Submits a ComfyUI API workflow JSON, streams step progress until completion or cancel,
    /// and returns the first saved image or video file from `/history/{id}`.
    pub fn submit_and_wait(
        &mut self,
        family: &str,
        workflow: Value,
        prep_label: &str,
        step_prefix: &str,
        cancel: &Cancel,
        report: &mut dyn FnMut(Progress),
    ) -> Result<PromptResult> {
        let entry = self.finish(family, workflow, prep_label, step_prefix, cancel, report)?;
        let lora_misses = self.console.lock().map(|c| c.lora_misses).unwrap_or(0);
        let path = finished_media(&entry, &self.output_dir(), &self.tail())?;
        Ok(PromptResult { path, lora_misses })
    }

    /// The same for a workflow whose `node` shows a text.
    pub fn submit_for_text(&mut self, family: &str, workflow: Value, node: &str, prep_label: &str, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<String> {
        let entry = self.finish(family, workflow, prep_label, "", cancel, report)?;
        succeeded(&entry, &self.tail())?;
        Ok(entry["outputs"][node]["text"][0].as_str().context("ComfyUI gave no text")?.to_string())
    }

    /// Runs a workflow to its end and returns its `/history/{id}` entry.
    fn finish(&mut self, family: &str, workflow: Value, prep_label: &str, step_prefix: &str, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Value> {
        self.ensure_family(family);
        if let Ok(mut c) = self.console.lock() {
            c.step = None;
            c.lora_misses = 0;
        }
        let reply = match json_call(self.port, "POST", "/prompt", Some(&json!({ "prompt": workflow }))) {
            Ok(v) => v,
            Err(e) => {
                if is_comfy_oom(&e.to_string()) {
                    self.recover_from_oom();
                    bail!("{COMFY_OOM_MESSAGE}");
                }
                return Err(e);
            }
        };
        let id = reply.get("prompt_id").and_then(Value::as_str).context("ComfyUI didn't accept the prompt")?.to_string();
        let started = Instant::now();
        loop {
            if cancel.is_cancelled() {
                let _ = json_call(self.port, "POST", "/interrupt", Some(&json!({})));
                let _ = json_call(self.port, "POST", "/queue", Some(&json!({ "delete": [id] })));
                return Err(Cancelled.into());
            }
            if !self.alive() {
                let tail = self.tail();
                if is_comfy_oom(&tail) {
                    bail!("{COMFY_OOM_MESSAGE}");
                }
                bail!("ComfyUI stopped while running:\n{}", explain_comfy_error(&tail));
            }
            let mut history = match json_call(self.port, "GET", &format!("/history/{id}"), None) {
                Ok(h) => h,
                Err(e) => {
                    if !self.alive() {
                        let tail = self.tail();
                        if is_comfy_oom(&tail) {
                            bail!("{COMFY_OOM_MESSAGE}");
                        }
                        bail!("ComfyUI stopped while running:\n{}", explain_comfy_error(&tail));
                    }
                    return Err(e);
                }
            };
            if let Some(entry) = history.get_mut(&id) {
                let entry = entry.take();
                if let Some(raw) = raw_execution_error(&entry, &self.tail())
                    && (is_comfy_oom(&raw) || raw.to_ascii_lowercase().contains("out of memory"))
                {
                    self.recover_from_oom();
                }
                return Ok(entry);
            }
            let step = self.console.lock().ok().and_then(|c| c.step);
            let (stage, fraction) = match step {
                Some((done, total)) => (format!("{step_prefix}: step {done} of {total}"), Some(done as f32 / total as f32)),
                None => (prep_label.to_string(), None),
            };
            let eta = step.filter(|&(d, _)| d > 0).map(|(d, t)| started.elapsed().mul_f64(f64::from(t - d) / f64::from(d)));
            report(Progress { stage, fraction, eta, ..Progress::default() });
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn raw_execution_error(entry: &Value, tail: &str) -> Option<String> {
    let status = &entry["status"];
    if status["status_str"].as_str() == Some("success") {
        return None;
    }
    let from_msg = status["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m[0] == "execution_error")
        .map(|m| {
            let info = &m[1];
            let msg = info["exception_message"].as_str().unwrap_or("an error").trim();
            let node = info["node_type"].as_str().unwrap_or("a node");
            let exc_type = info["exception_type"].as_str().unwrap_or("").trim();
            let tb = info["traceback"]
                .as_array()
                .map(|lines| lines.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(""))
                .unwrap_or_default();
            if exc_type.is_empty() && tb.is_empty() {
                format!("{msg} in {node}")
            } else if tb.is_empty() {
                format!("{exc_type}: {msg} in {node}")
            } else {
                format!("{tb}\n{exc_type}: {msg} in {node}")
            }
        });
    Some(from_msg.unwrap_or_else(|| tail.to_string()))
}

/// Why a `/history/{id}` entry says the workflow failed, if it did.
fn succeeded(entry: &Value, tail: &str) -> Result<()> {
    if let Some(raw) = raw_execution_error(entry, tail) {
        let why = explain_comfy_error(&raw);
        if why == COMFY_OOM_MESSAGE || why.starts_with("ComfyUI ") {
            bail!("{why}");
        }
        bail!("ComfyUI failed: {why}");
    }
    Ok(())
}

/// Extracts the first saved output file (video, gif, or image) from a ComfyUI `/history/{id}` entry.
pub fn finished_media(entry: &Value, out_dir: &Path, tail: &str) -> Result<PathBuf> {
    succeeded(entry, tail)?;
    let item = entry["outputs"]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .flat_map(|node_out| {
            ["videos", "gifs", "images"]
                .into_iter()
                .filter_map(|key| node_out.get(key).and_then(Value::as_array))
                .flatten()
        })
        .next()
        .context("ComfyUI produced no output file")?;
    let file = item["filename"].as_str().context("ComfyUI output has no filename")?;
    let sub = item["subfolder"].as_str().unwrap_or("");
    Ok(out_dir.join(sub).join(file))
}

// ---------------------------------------------------------------------------------------
// Shared kept ComfyUI server singleton

static SERVER: Mutex<Option<Server>> = Mutex::new(None);

/// Runs `f` with the shared kept ComfyUI server, starting (or restarting) it if needed.
pub fn with_server<T>(
    comfy: &Comfy,
    scratch: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
    f: impl FnOnce(&mut Server, &mut dyn FnMut(Progress)) -> Result<T>,
) -> Result<T> {
    let _turn = crate::vram::turn(cancel, report)?;
    let _gpu = crate::vram::claim_edit();
    let mut kept = SERVER.lock().map_err(|_| anyhow::anyhow!("the ComfyUI server is in a bad state"))?;
    if let Some(s) = kept.as_mut()
        && !s.healthy()
    {
        tracing::warn!(port = s.port, "kept ComfyUI server crashed or stopped responding; cleaning up and respawning");
        *kept = None;
        remove_own_port_file();
    }
    if kept.is_none() {
        report(Progress { stage: "Starting ComfyUI".into(), ..Progress::default() });
        let server = Server::start(comfy, scratch, cancel)?;
        announce(server.port, false);
        *kept = Some(server);
    }
    let server = kept.as_mut().context("no ComfyUI server")?;
    let done = f(server, report);
    let still_up = if done.is_err() { server.healthy() } else { server.alive() };
    if still_up {
        server.used = Instant::now();
    } else {
        tracing::warn!(port = server.port, "ComfyUI exited or stopped responding during run; dropping dead server");
        *kept = None;
        remove_own_port_file();
    }
    done
}

/// Stops the server if nothing used it for `idle`.
pub fn stop_if_idle(idle: Duration) {
    let unused = SERVER.try_lock().is_ok_and(|s| s.as_ref().is_some_and(|s| s.used.elapsed() >= idle));
    if unused {
        tracing::info!("closing ComfyUI, as nothing used it for a while");
        stop_server();
    }
}

/// Where a program writes down the port of the ComfyUI it keeps, for the others.
fn announced(pid: u32) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join(format!("comfyui-{pid}.port")))
}

fn remove_own_port_file() {
    if let Some(p) = announced(std::process::id()) {
        let _ = std::fs::remove_file(p);
    }
}

pub(crate) fn format_port_file(port: u16, loaded: bool) -> String {
    format!("{port} {}", if loaded { "loaded" } else { "free" })
}

/// Parses a `.port` file into `(port, models_loaded)`. Legacy files with only a port number
/// default to `loaded = true`.
pub(crate) fn parse_port_file(text: &str) -> Option<(u16, bool)> {
    let mut parts = text.split_whitespace();
    let port = parts.next()?.parse::<u16>().ok()?;
    let loaded = parts.next() != Some("free");
    Some((port, loaded))
}

fn announce(port: u16, loaded: bool) {
    if let Some(p) = announced(std::process::id()) {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(&p, format_port_file(port, loaded));
    }
}

fn own_announced_loaded(port: u16) -> bool {
    let Some(p) = announced(std::process::id()) else { return true };
    match std::fs::read_to_string(&p).ok().and_then(|t| parse_port_file(&t)) {
        Some((file_port, loaded)) if file_port == port => loaded,
        _ => true,
    }
}

/// Asks the ComfyUIs that the app's other programs keep to let go of the graphics memory.
/// Called when this program gets its turn, so they are idle.
pub(crate) fn free_others() {
    let _ = free_others_status();
}

pub(crate) fn free_others_status() -> bool {
    let Some(own) = announced(std::process::id()) else { return false };
    let Some(dir) = own.parent() else { return false };
    free_others_in(dir, std::process::id()) > 0
}

/// Scans `dir` for sibling `comfyui-<pid>.port` files (excluding `own_pid`), sends `POST /free`
/// to live ComfyUI servers, removes dead/stale `.port` files, and returns how many loaded
/// servers were transitioned to `free`.
pub(crate) fn free_others_in(dir: &Path, own_pid: u32) -> usize {
    let mut freed = 0;
    for (file, info) in others_in(dir, own_pid) {
        match info {
            Some((p, was_loaded)) => {
                if http_timeout(p, "POST", "/free", Some(&json!({ "unload_models": true, "free_memory": true })), HTTP_TIMEOUT).is_ok_and(|(s, _)| (200..300).contains(&s)) {
                    let _ = std::fs::write(&file, format_port_file(p, false));
                    if was_loaded {
                        freed += 1;
                    }
                }
            }
            None => {
                let _ = std::fs::remove_file(&file);
            }
        }
    }
    freed
}

/// The files in which the app's other programs wrote down their ComfyUI's port and load state.
/// `None`: nothing is there any more, or something else took the port.
fn others() -> Vec<(PathBuf, Option<(u16, bool)>)> {
    let Some(own) = announced(std::process::id()) else { return Vec::new() };
    let Some(dir) = own.parent() else { return Vec::new() };
    others_in(dir, std::process::id())
}

pub(crate) fn others_in(dir: &Path, own_pid: u32) -> Vec<(PathBuf, Option<(u16, bool)>)> {
    let Ok(files) = std::fs::read_dir(dir) else { return Vec::new() };
    let own_name = format!("comfyui-{own_pid}.port");
    let ours = |f: &PathBuf| {
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        name != own_name && name.starts_with("comfyui-") && name.ends_with(".port")
    };
    let alive = |&(p, _): &(u16, bool)| probe_healthy(p);
    let info = |f: &PathBuf| std::fs::read_to_string(f).ok().and_then(|t| parse_port_file(&t)).filter(alive);
    files.flatten().map(|e| e.path()).filter(ours).map(|f| { let p = info(&f); (f, p) }).collect()
}

/// Whether a ComfyUI that the app's programs keep may have models on the card. Its own figures
/// don't tell: it reported 0.6 GB while it used about 10.
pub(crate) fn may_hold_memory() -> bool {
    let own = SERVER.try_lock().map_or(true, |s| s.as_ref().is_some_and(|s| s.models_loaded && own_announced_loaded(s.port)));
    own || others().iter().any(|(_, info)| info.is_some_and(|(_, loaded)| loaded))
}

/// Whether the ComfyUI kept by this program is starting or working.
pub fn working() -> bool {
    matches!(SERVER.try_lock(), Err(std::sync::TryLockError::WouldBlock))
}

/// Whether the ComfyUI the user runs by themselves (at its usual addresses) is working.
pub fn users_comfy_busy() -> bool {
    [8188, 8000].iter().any(|&p| {
        json_call_timeout(p, "GET", "/queue", None, PROBE_TIMEOUT)
            .is_ok_and(|q| ["queue_running", "queue_pending"].iter().any(|k| q[k].as_array().is_some_and(|a| !a.is_empty())))
    })
}

/// Stops the server, if running, freeing all VRAM and RAM.
pub fn stop_server() {
    if let Ok(mut kept) = SERVER.lock()
        && kept.take().is_some()
    {
        remove_own_port_file();
    }
}

pub(crate) fn free_vram_status() -> bool {
    let Ok(mut kept) = SERVER.try_lock() else { return false };
    let Some(server) = kept.as_mut() else { return false };
    let had_models = server.models_loaded || own_announced_loaded(server.port);
    if !server.alive() {
        *kept = None;
        remove_own_port_file();
        return had_models;
    }
    let body = json!({ "unload_models": true, "free_memory": true });
    match http(server.port, "POST", "/free", Some(&body)) {
        Ok((200..300, _)) => {
            server.loaded_family = None;
            server.models_loaded = false;
            announce(server.port, false);
            tracing::info!("unloaded ComfyUI models from VRAM");
            had_models
        }
        Ok((status, _)) => {
            tracing::warn!(status, "ComfyUI /free failed; stopping server to free VRAM");
            *kept = None;
            remove_own_port_file();
            true
        }
        Err(e) => {
            tracing::warn!("ComfyUI /free failed ({e}); stopping server to free VRAM");
            *kept = None;
            remove_own_port_file();
            true
        }
    }
}

/// Unloads models from VRAM without stopping ComfyUI (falls back to stopping if `/free` fails).
pub fn free_vram() {
    let _ = free_vram_status();
}

/// Releases all cached ONNX sessions and unloads ComfyUI models from VRAM, returning a human-readable report.
pub fn free_all_gpu_memory() -> crate::vram::FreedVram {
    crate::vram::free_all_gpu_memory()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_full_http_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::with_capacity(512);
        let mut chunk = [0u8; 512];
        let mut needed = None;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if needed.is_none()
                        && let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let head = String::from_utf8_lossy(&buf[..end]);
                        let body_len = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                            })
                            .unwrap_or(0);
                        needed = Some(end + 4 + body_len);
                    }
                    if needed.is_some_and(|total| buf.len() >= total) {
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn dechunk_bytes_handles_utf8_split_across_chunks() {
        // 3-byte UTF-8 ('█' = E2 96 88) and 4-byte UTF-8 ('🚀' = F0 9F 9A 80) split mid-character across chunks.
        let mut wire = Vec::new();
        wire.extend_from_slice(b"3;ext=1\r\n");
        wire.extend_from_slice(&[b'A', 0xE2, 0x96]);
        wire.extend_from_slice(b"\r\n3\r\n");
        wire.extend_from_slice(&[0x88, 0xF0, 0x9F]);
        wire.extend_from_slice(b"\r\n3\r\n");
        wire.extend_from_slice(&[0x9A, 0x80, b'!']);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        let joined = dechunk_bytes(&wire);
        assert_eq!(std::str::from_utf8(&joined).unwrap(), "A█🚀!");
    }

    #[test]
    fn safetensors_metadata_reads_metadata_while_header_strips_it() {
        let dir = std::env::temp_dir().join(format!("upscaler-st-meta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lora.safetensors");
        let header = json!({
            "__metadata__": { "ss_tag_frequency": "{\"10_set\": {\"tag_a\": 5}}" },
            "layer.weight": { "dtype": "F16", "shape": [4, 4], "data_offsets": [0, 32] }
        })
        .to_string();
        let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(header.as_bytes());
        std::fs::write(&file, bytes).unwrap();

        let tensors = safetensors_header(&file).unwrap();
        assert!(!tensors.contains_key("__metadata__"));
        assert!(tensors.contains_key("layer.weight"));

        let meta = safetensors_metadata(&file).unwrap().unwrap();
        assert_eq!(meta.get("ss_tag_frequency").and_then(Value::as_str), Some("{\"10_set\": {\"tag_a\": 5}}"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn port_file_tracks_loaded_state_with_legacy_compat() {
        assert_eq!(parse_port_file(&format_port_file(8188, false)), Some((8188, false)));
        assert_eq!(parse_port_file(&format_port_file(8188, true)), Some((8188, true)));
        assert_eq!(parse_port_file("8188"), Some((8188, true)));
        assert_eq!(parse_port_file("notaport"), None);
    }

    #[test]
    fn drain_console_parses_cr_and_lf_lines() {
        let console = Mutex::new(Console::default());
        let input = b"got prompt\n 25%|##| 2/8 [00:01<00:03]\r 50%|####| 4/8 [00:02<00:02]\rlora key not loaded: foo\nPrompt executed";
        drain_console(&input[..], &console);
        let c = console.lock().unwrap();
        assert_eq!(c.step, Some((4, 8)));
        assert_eq!(c.lora_misses, 1);
        assert_eq!(c.tail, vec!["got prompt", "Prompt executed"]);
    }

    #[test]
    fn temp_files_removes_tracked_files_on_drop() {
        let dir = std::env::temp_dir().join(format!("upscaler-tempfiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.mp4");
        std::fs::write(&a, b"1").unwrap();
        std::fs::write(&b, b"2").unwrap();
        {
            let mut t = TempFiles::new();
            t.push(a.clone());
            t.push(b.clone());
        }
        assert!(!a.exists() && !b.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_comfyui_versions_and_warns_below_min() {
        assert_eq!(parse_version("0.43.0"), Some((0, 43, 0)));
        assert_eq!(parse_version("v0.40.0"), Some((0, 40, 0)));
        assert_eq!(parse_version("0.39.2-beta+cu128"), Some((0, 39, 2)));
        assert_eq!(parse_version("0.40"), Some((0, 40, 0)));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("unknown"), None);

        assert!(version_warning_for("0.43.0").is_none());
        assert!(version_warning_for("0.40.0").is_none());
        let warn = version_warning_for("0.39.9").unwrap();
        assert!(warn.contains("#16463") && warn.contains("0.40.0"), "{warn}");
    }

    #[test]
    fn explain_comfy_error_translates_oom_missing_nodes_and_missing_models() {
        let cuda_oom_tb = "\
Traceback (most recent call last):
  File \"C:\\ComfyUI\\execution.py\", line 328, in execute
    output_data, output_ui, has_subgraph = get_output_data(obj, input_data_all)
  File \"C:\\ComfyUI\\comfy\\model_management.py\", line 412, in load_models_gpu
    cur_loaded_model = loaded_model.model_load(lowvram_model_memory)
torch.OutOfMemoryError: CUDA out of memory. Tried to allocate 1.75 GiB. GPU 0 has a total capacity of 15.92 GiB of which 0 bytes is free.";
        assert_eq!(explain_comfy_error(cuda_oom_tb), COMFY_OOM_MESSAGE);

        let wddm_async_oom = "torch.OutOfMemoryError: Allocation on device (cudaMallocAsync allocator)";
        assert_eq!(explain_comfy_error(wddm_async_oom), COMFY_OOM_MESSAGE);

        let missing_node_400 = r#"ComfyUI answered 400: {"error": {"type": "invalid_prompt", "message": "Cannot execute because node WanVideoSampler does not exist.", "details": "Node ID '#12'", "extra_info": {"class_type": "WanVideoSampler"}}, "node_errors": {}}"#;
        let msg = explain_comfy_error(missing_node_400);
        assert!(msg.contains("WanVideoSampler") && msg.contains("missing the required node"), "{msg}");

        let missing_model_400 = r#"{"error": {"type": "prompt_outputs_failed_validation", "message": "Prompt outputs failed validation"}, "node_errors": {"1": {"class_type": "UNETLoader", "errors": [{"type": "value_not_in_list", "message": "Value not in list", "details": "unet_name: 'wan2.2_i2v_high_noise.safetensors' not in []", "extra_info": {"input_name": "unet_name", "received_value": "wan2.2_i2v_high_noise.safetensors"}}]}}}"#;
        let msg = explain_comfy_error(missing_model_400);
        assert!(msg.contains("wan2.2_i2v_high_noise.safetensors") && msg.contains("UNETLoader"), "{msg}");

        let generic_tb = "\
Traceback (most recent call last):
  File \"C:\\ComfyUI\\execution.py\", line 328, in execute
    res = fn(**inputs)
          ^^^^^^^^^^^^
  File \"C:\\ComfyUI\\nodes.py\", line 900, in decode
    return (vae.decode(samples[\"samples\"]),)
RuntimeError: expected scalar type BFloat16 but found Float";
        let msg = explain_comfy_error(generic_tb);
        assert_eq!(msg, "RuntimeError: expected scalar type BFloat16 but found Float");
        assert!(!msg.contains("Traceback"));
    }

    #[test]
    fn stale_and_live_port_files_clean_up_and_transition_on_mock_tcp_server() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!("upscaler-comfy-ports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Write a stale `.port` file pointing to a closed ephemeral TCP port.
        let dead_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let stale_file = dir.join("comfyui-999991.port");
        std::fs::write(&stale_file, format_port_file(dead_port, true)).unwrap();
        assert!(!probe_healthy(dead_port));

        // 2. Spawn a live local TCP mock server that serves `/system_stats` and `/free`, then shuts down.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_port = listener.local_addr().unwrap().port();
        let live_file = dir.join("comfyui-999992.port");
        std::fs::write(&live_file, format_port_file(live_port, true)).unwrap();

        let free_calls = Arc::new(AtomicUsize::new(0));
        let free_calls_bg = free_calls.clone();
        let srv = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let req = read_full_http_request(&mut stream);
                let body = if req.starts_with("GET /system_stats ") {
                    r#"{"system":{"comfyui_version":"0.43.0"}}"#
                } else if req.starts_with("POST /free ") {
                    assert!(req.contains("\"unload_models\":true") && req.contains("\"free_memory\":true"), "{req}");
                    free_calls_bg.fetch_add(1, Ordering::AcqRel);
                    "{}"
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        assert!(probe_healthy(live_port));
        let freed = free_others_in(&dir, std::process::id());
        assert_eq!(freed, 1);
        assert_eq!(free_calls.load(Ordering::Acquire), 1);
        assert!(!stale_file.exists(), "stale .port file for dead server must be deleted");
        assert_eq!(parse_port_file(&std::fs::read_to_string(&live_file).unwrap()), Some((live_port, false)));

        srv.join().unwrap();
        // Now the mock server has closed its listener (simulating a crash): probe fails and `.port` cleans up.
        assert!(!probe_healthy(live_port));
        assert_eq!(free_others_in(&dir, std::process::id()), 0);
        assert!(!live_file.exists(), "crashed server's .port file must be cleaned up");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_server_recovers_from_crash_and_oom_triggers_automatic_free() {
        let _vram_guard = crate::vram::TEST_VRAM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let python = ["python", "python3"]
            .into_iter()
            .find(|bin| std::process::Command::new(bin).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()));
        let Some(python_bin) = python else { return };
        let python_path = std::process::Command::new(python_bin)
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| p.is_file());
        let Some(python_exe) = python_path else { return };

        let dir = std::env::temp_dir().join(format!("upscaler-comfy-recovery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("ComfyUI");
        let models = dir.join("models");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&models).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts").join("fake_comfyui.py");
        std::fs::copy(&script, root.join("main.py")).unwrap();
        let comfy = Comfy { root: root.clone(), python: python_exe, models };
        let cancel = Cancel::default();

        // Ensure a clean starting singleton state.
        stop_server();

        // 1. OOM workflow translates to human-readable message AND automatically posts `/free`.
        let oom_wf = json!({
            "1": { "class_type": "ShowText", "inputs": { "text": "__SIMULATE_OOM_ONCE__" } }
        });
        let (oom_err, port_after_oom) = with_server(&comfy, &scratch, &cancel, &mut |_| {}, |server, rep| {
            let err = server.submit_for_text("qwen", oom_wf, "1", "Testing OOM", &cancel, rep).unwrap_err().to_string();
            Ok((err, server.port))
        })
        .unwrap();
        assert_eq!(oom_err, COMFY_OOM_MESSAGE);
        let stats = json_call_timeout(port_after_oom, "GET", "/system_stats", None, PROBE_TIMEOUT).unwrap();
        assert_eq!(stats["system"]["comfyui_version"].as_str(), Some("0.43.0"));
        assert_eq!(stats["system"]["free_count"].as_u64(), Some(1), "OOM must automatically POST /free: {stats}");
        assert_eq!(stats["system"]["loaded_models"].as_array().map(Vec::len), Some(0));

        // 2. Hard crash mid-flight drops the dead server and `.port` file, and the next `with_server` call
        // transparently respawns a fresh server on a live port so the user's retry succeeds!
        let crash_wf = json!({
            "1": { "class_type": "ShowText", "inputs": { "text": "__SIMULATE_CRASH__" } }
        });
        let crash_res = with_server(&comfy, &scratch, &cancel, &mut |_| {}, |server, rep| {
            server.submit_for_text("qwen", crash_wf, "1", "Crashing", &cancel, rep)
        });
        assert!(crash_res.is_err());
        if let Some(own_port_file) = announced(std::process::id()) {
            assert!(!own_port_file.exists(), "dead server's .port file must be removed immediately");
        }

        // 3. Also simulate an external Task Manager kill while idle between calls: start fresh, kill child, then retry.
        let ok_wf = json!({
            "1": { "class_type": "ShowText", "inputs": { "text": "hello after crash" } }
        });
        let text = with_server(&comfy, &scratch, &cancel, &mut |_| {}, |server, rep| {
            server.submit_for_text("qwen", ok_wf.clone(), "1", "Recovered", &cancel, rep)
        })
        .unwrap();
        assert_eq!(text, "hello after crash");

        let killed_port = {
            let mut kept = SERVER.lock().unwrap();
            let s = kept.as_mut().unwrap();
            let p = s.port;
            let _ = s.child.kill();
            let _ = s.child.wait();
            p
        };
        let (text2, respawned_port) = with_server(&comfy, &scratch, &cancel, &mut |_| {}, |server, rep| {
            let t = server.submit_for_text("qwen", ok_wf, "1", "Respawned", &cancel, rep)?;
            Ok((t, server.port))
        })
        .unwrap();
        assert_eq!(text2, "hello after crash");
        assert!(probe_healthy(respawned_port));
        let _ = killed_port;

        // 4. Manual 1-click GPU memory release clears ComfyUI models and updates `.port` to `free`.
        let report = free_all_gpu_memory();
        assert!(report.comfy_released, "{report}");
        assert!(report.to_string().contains("ComfyUI"), "{report}");

        stop_server();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
