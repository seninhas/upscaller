//! AI Image-to-Video (I2V) using stock ComfyUI Wan 2.2 nodes (zero custom nodes required).
//!
//! Automatically detects open-weights and community uncensored Wan 2.2 models in ComfyUI's
//! `models/` folder (including Wan 2.2 14B High+Low noise pairs, single-file Rapid/AIO merges,
//! and Wan 2.2 TI2V-5B) plus optional 4-step LightX2V/Lightning LoRAs and user LoRAs.
//! Prompts go to the model as they are; what may be asked for is decided before, in
//! [`crate::studio::content`].

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::comfy::{Comfy, Lora, LoraFile, Server, list_safetensors, safetensors_header, with_server};
use crate::job::{Cancel, Progress};
use crate::tools::Tools;

/// Default negative prompt tuned for Wan 2.2 motion stability (user-editable, never forced).
pub const DEFAULT_NEGATIVE: &str = "blurry, static, frozen, distorted anatomy, deformed hands, low quality, jpeg artifacts, watermark, text";

/// Generation speed vs. fidelity preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize)]
pub enum Quality {
    /// Uses 4-step Lightning/LightX2V LoRAs if installed (or fewer steps): fast iteration.
    #[default]
    Fast,
    /// Full diffusion steps without distillation shortcuts for maximum motion fidelity.
    Best,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::Fast => "Fast",
            Quality::Best => "Best",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Quality::Fast => "4 steps with Lightning/Rapid models, or 12–16 steps standard.",
            Quality::Best => "20–28 full steps for the steadiest motion. Takes several minutes.",
        }
    }
}

/// Target clip length in seconds (snapped to Wan's `4n + 1` frame requirement).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize)]
pub enum Length {
    #[clap(name = "2")]
    S2,
    #[default]
    #[clap(name = "3")]
    S3,
    #[clap(name = "5")]
    S5,
}

impl Length {
    pub const ALL: [Length; 3] = [Length::S2, Length::S3, Length::S5];

    pub fn seconds(self) -> u32 {
        match self {
            Length::S2 => 2,
            Length::S3 => 3,
            Length::S5 => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Length::S2 => "2S",
            Length::S3 => "3S",
            Length::S5 => "5S",
        }
    }
}

/// Target short-side resolution for generation (upscale to 4K afterwards via Upscaler's queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize)]
pub enum Resolution {
    #[default]
    #[clap(name = "480")]
    P480,
    #[clap(name = "720")]
    P720,
}

impl Resolution {
    pub const ALL: [Resolution; 2] = [Resolution::P480, Resolution::P720];

    pub fn short_side(self) -> u32 {
        match self {
            Resolution::P480 => 480,
            Resolution::P720 => 720,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Resolution::P480 => "480P",
            Resolution::P720 => "720P",
        }
    }
}

/// User choices for one Image-to-Video generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    pub prompt: String,
    pub negative_prompt: String,
    pub length: Length,
    pub resolution: Resolution,
    pub quality: Quality,
    pub seed: u64,
    /// Optional end-frame picture (`WanFirstLastFrameToVideo`, supported by 14B backends).
    pub end_frame: Option<PathBuf>,
    /// Optional community / uncensored / motion LoRA from `models/loras/`.
    pub lora: Option<Lora>,
    /// Selected detected backend id (when multiple Wan 2.2 variants are installed).
    pub backend_id: Option<String>,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            negative_prompt: DEFAULT_NEGATIVE.into(),
            length: Length::S3,
            resolution: Resolution::P480,
            quality: Quality::Fast,
            seed: 42,
            end_frame: None,
            lora: None,
            backend_id: None,
        }
    }
}

/// A detected, runnable Wan 2.2 / Wan 2.1 backend in ComfyUI's `models/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WanBackend {
    /// Wan 2.2 14B dual-stage High+Low noise I2V (official FP8 or uncensored community fine-tunes).
    Dual14B {
        id: String,
        label: String,
        high_model: String,
        low_model: String,
        vae: String,
        text_encoder: String,
        high_lightning: Option<String>,
        low_lightning: Option<String>,
    },
    /// Wan 2.2 TI2V-5B single-model 24 fps I2V (native 16 GB VRAM sweet spot).
    Ti2v5B {
        id: String,
        label: String,
        model: String,
        vae: String,
        text_encoder: String,
    },
    /// Single-file Wan 2.2 Rapid/AIO uncensored merge or Wan 2.1 14B I2V.
    Single14B {
        id: String,
        label: String,
        model: String,
        vae: String,
        text_encoder: String,
        rapid: bool,
    },
}

impl WanBackend {
    pub fn id(&self) -> &str {
        match self {
            WanBackend::Dual14B { id, .. } | WanBackend::Ti2v5B { id, .. } | WanBackend::Single14B { id, .. } => id,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            WanBackend::Dual14B { label, .. } | WanBackend::Ti2v5B { label, .. } | WanBackend::Single14B { label, .. } => label,
        }
    }

    pub fn primary_diffusion_model(&self) -> &str {
        match self {
            WanBackend::Dual14B { high_model, .. } => high_model,
            WanBackend::Ti2v5B { model, .. } | WanBackend::Single14B { model, .. } => model,
        }
    }

    pub fn fps(&self) -> f32 {
        match self {
            WanBackend::Ti2v5B { .. } => 24.0,
            WanBackend::Dual14B { .. } | WanBackend::Single14B { .. } => 16.0,
        }
    }

    pub fn spatial_step(&self) -> u32 {
        match self {
            WanBackend::Ti2v5B { .. } => 32,
            WanBackend::Dual14B { .. } | WanBackend::Single14B { .. } => 16,
        }
    }

    pub fn supports_end_frame(&self) -> bool {
        !matches!(self, WanBackend::Ti2v5B { .. })
    }

    pub fn has_fast_accel(&self) -> bool {
        match self {
            WanBackend::Dual14B { high_lightning, low_lightning, .. } => high_lightning.is_some() && low_lightning.is_some(),
            WanBackend::Single14B { rapid, .. } => *rapid,
            WanBackend::Ti2v5B { .. } => false,
        }
    }
}

/// Summary of Wan 2.2 I2V availability in a [`Comfy`] installation.
#[derive(Debug, Clone, Default)]
pub struct WanInventory {
    pub backends: Vec<WanBackend>,
    /// Human-readable missing file hints when `backends` is empty.
    pub missing: Vec<String>,
}

impl WanInventory {
    pub fn is_ready(&self) -> bool {
        !self.backends.is_empty()
    }

    pub fn pick(&self, id: Option<&str>) -> Option<&WanBackend> {
        if let Some(wanted) = id
            && let Some(b) = self.backends.iter().find(|b| b.id() == wanted)
        {
            return Some(b);
        }
        self.backends.first()
    }
}

/// Computes Wan-compatible output `(width, height)` preserving source aspect ratio, snapped to
/// `step` (`16` for 14B, `32` for 5B), and capped at `1280` on the long side for 16 GB safety.
pub fn target_size(src_w: u32, src_h: u32, short_side: u32, step: u32) -> (u32, u32) {
    let step = step.max(16);
    let (sw, sh) = (src_w.max(1) as f64, src_h.max(1) as f64);
    let scale = f64::from(short_side) / sw.min(sh);
    let mut w = sw * scale;
    let mut h = sh * scale;
    let max_long = 1280.0;
    if w.max(h) > max_long {
        let down = max_long / w.max(h);
        w *= down;
        h *= down;
    }
    let snap = |v: f64| ((v / f64::from(step)).round().max(2.0) as u32) * step;
    (snap(w), snap(h))
}

/// Computes the nearest valid Wan frame count (`4n + 1`, minimum 9) for `seconds` at `fps`.
pub fn frame_count(seconds: u32, fps: f32) -> u32 {
    let raw = (seconds as f32 * fps).round().max(9.0) as u32;
    let n = ((raw.saturating_sub(1)) as f32 / 4.0).round().max(2.0) as u32;
    n * 4 + 1
}

// ---------------------------------------------------------------------------------------
// Flexible Wan 2.2 / Community Uncensored Model Discovery

fn is_wan_diffusion(name_lower: &str) -> bool {
    if name_lower.contains("vace") || name_lower.contains("fun_control") || name_lower.contains("fun_inpaint") || name_lower.contains("t2v") {
        return false;
    }
    name_lower.contains("wan2.2")
        || name_lower.contains("wan22")
        || name_lower.contains("wan_2.2")
        || name_lower.contains("wan2.1")
        || name_lower.contains("wan21")
        || name_lower.contains("wan_2.1")
        || (name_lower.contains("smoothmix") && name_lower.contains("wan"))
        || (name_lower.contains("wan") && (name_lower.contains("i2v") || name_lower.contains("ti2v") || name_lower.contains("rapid")))
}

fn is_ti2v_5b_name(name_lower: &str) -> bool {
    name_lower.contains("5b") || name_lower.contains("ti2v")
}

fn is_high_noise(name_lower: &str) -> bool {
    name_lower.contains("high_noise") || name_lower.contains("high-noise") || name_lower.contains("_high") || name_lower.contains("-high") || name_lower.contains(" high")
}

fn is_low_noise(name_lower: &str) -> bool {
    name_lower.contains("low_noise") || name_lower.contains("low-noise") || name_lower.contains("_low") || name_lower.contains("-low") || name_lower.contains(" low")
}

fn is_rapid_name(name_lower: &str) -> bool {
    name_lower.contains("rapid") || name_lower.contains("turbo") || name_lower.contains("aio") || name_lower.contains("lightning")
}

fn is_lightning_lora(name_lower: &str) -> bool {
    (name_lower.contains("wan") || name_lower.contains("i2v"))
        && (name_lower.contains("lightx2v") || name_lower.contains("lightning") || name_lower.contains("4steps") || name_lower.contains("4-step"))
}

fn is_5b_header(path: &Path) -> bool {
    let Ok(header) = safetensors_header(path) else { return false };
    // Wan 2.2 5B has hidden dim 3072 (`patch_embedding.weight` shape [3072, 48, ...]); 14B has 5120.
    for key in ["patch_embedding.weight", "model.diffusion_model.patch_embedding.weight", "diffusion_model.patch_embedding.weight"] {
        if let Some(dim0) = header.get(key).and_then(|v| v.get("shape")).and_then(|s| s.as_array()).and_then(|a| a.first()).and_then(Value::as_u64) {
            return dim0 == 3072;
        }
    }
    false
}

fn short_stem(rel: &str) -> String {
    Path::new(rel).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| rel.to_string())
}

/// Pure discovery helper operating on relative file listings (unit-testable without disk files).
pub fn discover_from_lists(diffusion: &[String], text_encoders: &[String], vaes: &[String], loras: &[String], is_5b_check: impl Fn(&str) -> bool) -> WanInventory {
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

    let high_lightning = loras.iter().find(|f| {
        let l = f.to_lowercase();
        is_lightning_lora(&l) && is_high_noise(&l)
    }).cloned();
    let low_lightning = loras.iter().find(|f| {
        let l = f.to_lowercase();
        is_lightning_lora(&l) && is_low_noise(&l)
    }).cloned();

    let wan_files: Vec<&String> = diffusion.iter().filter(|f| is_wan_diffusion(&f.to_lowercase())).collect();
    let mut backends = Vec::new();
    let mut used = std::collections::HashSet::new();

    if let Some(te) = &text_encoder {
        // 1) Detect High + Low noise 14B pairs (official Wan 2.2 14B FP8 or community uncensored pairs).
        if let Some(vae) = &vae_21 {
            let highs: Vec<&String> = wan_files.iter().copied().filter(|f| is_high_noise(&f.to_lowercase())).collect();
            let lows: Vec<&String> = wan_files.iter().copied().filter(|f| is_low_noise(&f.to_lowercase())).collect();
            for h in &highs {
                let h_key = h.to_lowercase().replace("high_noise", "").replace("high-noise", "").replace("high", "");
                let matched_low = lows
                    .iter()
                    .find(|l| l.to_lowercase().replace("low_noise", "").replace("low-noise", "").replace("low", "") == h_key)
                    .or_else(|| if highs.len() == 1 && lows.len() == 1 { lows.first() } else { None });
                if let Some(l) = matched_low {
                    used.insert((*h).clone());
                    used.insert((*l).clone());
                    let stem = short_stem(h);
                    let clean = stem.replace("_high_noise", "").replace("-high-noise", "").replace("_high", "").replace("-high", "");
                    let suffix = if high_lightning.is_some() && low_lightning.is_some() { " (4-step)" } else { "" };
                    backends.push(WanBackend::Dual14B {
                        id: format!("dual14b:{h}"),
                        label: format!("{clean}{suffix}"),
                        high_model: (*h).clone(),
                        low_model: (*l).clone(),
                        vae: vae.clone(),
                        text_encoder: te.clone(),
                        high_lightning: high_lightning.clone(),
                        low_lightning: low_lightning.clone(),
                    });
                }
            }
        }

        // 2) Detect single-file Wan 2.2 TI2V-5B and Single-Stage 14B (e.g. Rapid/AIO uncensored merges).
        for f in &wan_files {
            if used.contains(*f) {
                continue;
            }
            let lower = f.to_lowercase();
            let is_5b = is_ti2v_5b_name(&lower) || is_5b_check(f);
            if is_5b {
                if let Some(vae) = &vae_22 {
                    backends.push(WanBackend::Ti2v5B {
                        id: format!("5b:{f}"),
                        label: format!("{} (5B · 24fps)", short_stem(f)),
                        model: (*f).clone(),
                        vae: vae.clone(),
                        text_encoder: te.clone(),
                    });
                }
            } else if let Some(vae) = &vae_21 {
                let rapid = is_rapid_name(&lower);
                let tag = if rapid { " (Rapid)" } else { " (14B)" };
                backends.push(WanBackend::Single14B {
                    id: format!("single14b:{f}"),
                    label: format!("{}{tag}", short_stem(f)),
                    model: (*f).clone(),
                    vae: vae.clone(),
                    text_encoder: te.clone(),
                    rapid,
                });
            }
        }
    }

    let mut missing = Vec::new();
    if backends.is_empty() {
        if wan_files.is_empty() {
            missing.push("diffusion_models/ — Wan 2.2 I2V model (e.g. Wan 2.2 14B High+Low FP8, uncensored Wan 2.2 Rapid/SmoothMix merge, or wan2.2_ti2v_5B_fp16.safetensors)".into());
        } else {
            let has_5b = wan_files.iter().any(|f| is_ti2v_5b_name(&f.to_lowercase()) || is_5b_check(f));
            if has_5b && vae_22.is_none() {
                missing.push("vae/wan2.2_vae.safetensors (required for Wan 2.2 TI2V-5B)".into());
            }
            if !has_5b && vae_21.is_none() {
                missing.push("vae/wan_2.1_vae.safetensors (required for Wan 2.2 14B I2V)".into());
            }
        }
        if text_encoder.is_none() {
            missing.push("text_encoders/umt5_xxl_fp8_e4m3fn_scaled.safetensors".into());
        }
    }

    WanInventory { backends, missing }
}

impl Comfy {
    /// Scans `models/` for installed Wan 2.2 / Wan 2.1 I2V backends (official or community uncensored).
    pub fn wan_inventory(&self) -> WanInventory {
        let diff_dir = self.models.join("diffusion_models");
        let diffusion = list_safetensors(&diff_dir);
        let text_encoders = list_safetensors(&self.models.join("text_encoders"));
        let vaes = list_safetensors(&self.models.join("vae"));
        let loras = list_safetensors(&self.models.join("loras"));
        discover_from_lists(&diffusion, &text_encoders, &vaes, &loras, |rel| is_5b_header(&diff_dir.join(rel)))
    }

    /// Lists LoRAs in `models/loras` matched against a detected Wan backend.
    pub fn wan_loras(&self, backend: &WanBackend) -> Vec<LoraFile> {
        self.loras_for(backend.primary_diffusion_model())
            .into_iter()
            // Hide internal 4-step Lightning LoRAs from the user-style LoRA dropdown when auto-applied.
            .filter(|l| !is_lightning_lora(&l.name.to_lowercase()))
            .collect()
    }

    /// Short status line for `upscaler check`.
    pub fn describe_wan(&self) -> String {
        let inv = self.wan_inventory();
        if let Some(first) = inv.backends.first() {
            let more = if inv.backends.len() > 1 { format!(" (+{} more)", inv.backends.len() - 1) } else { String::new() };
            format!("ready: {}{more} in {}", first.label(), self.models.display())
        } else {
            format!("missing in {}: {}", self.models.display(), inv.missing.join("; "))
        }
    }
}

// ---------------------------------------------------------------------------------------
// Stock ComfyUI Workflow Builders (Zero Custom Nodes)

/// Builds a stock ComfyUI API workflow JSON for Wan 2.2 Image-to-Video.
///
/// `start_image` (and optional `end_image`) are filenames inside ComfyUI's input folder.
pub fn workflow(backend: &WanBackend, start_image: &str, end_image: Option<&str>, src_size: (u32, u32), c: &Choices, prefix: &str) -> Value {
    let (width, height) = target_size(src_size.0, src_size.1, c.resolution.short_side(), backend.spatial_step());
    let length = frame_count(c.length.seconds(), backend.fps());
    let neg = c.negative_prompt.as_str();

    match backend {
        WanBackend::Ti2v5B { model, vae, text_encoder, .. } => {
            let steps = match c.quality {
                Quality::Fast => 16,
                Quality::Best => 28,
            };
            let mut w = json!({
                "1": {"class_type": "UNETLoader", "inputs": {"unet_name": model, "weight_dtype": "default"}},
                "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": text_encoder, "type": "wan"}},
                "3": {"class_type": "VAELoader", "inputs": {"vae_name": vae}},
                "4": {"class_type": "LoadImage", "inputs": {"image": start_image}},
                "5": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.prompt}},
                "6": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": neg}},
                "7": {"class_type": "ModelSamplingSD3", "inputs": {"model": ["1", 0], "shift": 8.0}},
                "8": {"class_type": "Wan22ImageToVideoLatent", "inputs": {
                    "vae": ["3", 0], "width": width, "height": height, "length": length,
                    "batch_size": 1, "start_image": ["4", 0]}},
                "9": {"class_type": "KSampler", "inputs": {
                    "model": ["7", 0], "seed": c.seed, "steps": steps, "cfg": 5.0,
                    "sampler_name": "uni_pc", "scheduler": "simple",
                    "positive": ["5", 0], "negative": ["6", 0], "latent_image": ["8", 0], "denoise": 1.0}},
                "10": {"class_type": "VAEDecode", "inputs": {"samples": ["9", 0], "vae": ["3", 0]}},
                "11": {"class_type": "CreateVideo", "inputs": {"images": ["10", 0], "fps": 24.0}},
                "12": {"class_type": "SaveVideo", "inputs": {"video": ["11", 0], "filename_prefix": prefix, "format": "mp4"}},
            });
            if let Some(lora) = &c.lora {
                w["20"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": lora.name, "strength_model": lora.strength}});
                w["7"]["inputs"]["model"] = json!(["20", 0]);
            }
            w
        }

        WanBackend::Dual14B { high_model, low_model, vae, text_encoder, high_lightning, low_lightning, .. } => {
            let use_lightning = c.quality == Quality::Fast && high_lightning.is_some() && low_lightning.is_some();
            let (steps, split, cfg) = if use_lightning {
                (4u32, 2u32, 1.0_f32)
            } else {
                match c.quality {
                    Quality::Fast => (12, 6, 3.5),
                    Quality::Best => (20, 10, 3.5),
                }
            };

            let mut w = json!({
                "1": {"class_type": "UNETLoader", "inputs": {"unet_name": high_model, "weight_dtype": "default"}},
                "2": {"class_type": "UNETLoader", "inputs": {"unet_name": low_model, "weight_dtype": "default"}},
                "3": {"class_type": "CLIPLoader", "inputs": {"clip_name": text_encoder, "type": "wan"}},
                "4": {"class_type": "VAELoader", "inputs": {"vae_name": vae}},
                "5": {"class_type": "LoadImage", "inputs": {"image": start_image}},
                "6": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["3", 0], "text": c.prompt}},
                "7": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["3", 0], "text": neg}},
                "10": {"class_type": "ModelSamplingSD3", "inputs": {"model": ["1", 0], "shift": 5.0}},
                "11": {"class_type": "ModelSamplingSD3", "inputs": {"model": ["2", 0], "shift": 5.0}},
                "12": {"class_type": "KSamplerAdvanced", "inputs": {
                    "model": ["10", 0], "add_noise": "enable", "noise_seed": c.seed,
                    "steps": steps, "cfg": cfg, "sampler_name": "euler", "scheduler": "simple",
                    "positive": ["8", 0], "negative": ["8", 1], "latent_image": ["8", 2],
                    "start_at_step": 0, "end_at_step": split, "return_with_leftover_noise": "enable"}},
                "13": {"class_type": "KSamplerAdvanced", "inputs": {
                    "model": ["11", 0], "add_noise": "disable", "noise_seed": 0,
                    "steps": steps, "cfg": cfg, "sampler_name": "euler", "scheduler": "simple",
                    "positive": ["8", 0], "negative": ["8", 1], "latent_image": ["12", 0],
                    "start_at_step": split, "end_at_step": 10000, "return_with_leftover_noise": "disable"}},
                "14": {"class_type": "VAEDecode", "inputs": {"samples": ["13", 0], "vae": ["4", 0]}},
                "15": {"class_type": "CreateVideo", "inputs": {"images": ["14", 0], "fps": 16.0}},
                "16": {"class_type": "SaveVideo", "inputs": {"video": ["15", 0], "filename_prefix": prefix, "format": "mp4"}},
            });

            // Wire conditioning node: WanFirstLastFrameToVideo if end_image set, else WanImageToVideo.
            if let Some(end) = end_image {
                w["9"] = json!({"class_type": "LoadImage", "inputs": {"image": end}});
                w["8"] = json!({
                    "class_type": "WanFirstLastFrameToVideo",
                    "inputs": {
                        "positive": ["6", 0], "negative": ["7", 0], "vae": ["4", 0],
                        "width": width, "height": height, "length": length, "batch_size": 1,
                        "start_image": ["5", 0], "end_image": ["9", 0]
                    }
                });
            } else {
                w["8"] = json!({
                    "class_type": "WanImageToVideo",
                    "inputs": {
                        "positive": ["6", 0], "negative": ["7", 0], "vae": ["4", 0],
                        "width": width, "height": height, "length": length, "batch_size": 1,
                        "start_image": ["5", 0]
                    }
                });
            }

            // Chain optional 4-step Lightning LoRAs + optional user LoRA cleanly onto High & Low models.
            let mut high_ref = json!(["1", 0]);
            let mut low_ref = json!(["2", 0]);
            if use_lightning
                && let (Some(hl), Some(ll)) = (high_lightning, low_lightning)
            {
                w["20"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": high_ref, "lora_name": hl, "strength_model": 1.0}});
                w["21"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": low_ref, "lora_name": ll, "strength_model": 1.0}});
                high_ref = json!(["20", 0]);
                low_ref = json!(["21", 0]);
            }
            if let Some(lora) = &c.lora {
                w["22"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": high_ref, "lora_name": lora.name, "strength_model": lora.strength}});
                w["23"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": low_ref, "lora_name": lora.name, "strength_model": lora.strength}});
                high_ref = json!(["22", 0]);
                low_ref = json!(["23", 0]);
            }
            w["10"]["inputs"]["model"] = high_ref;
            w["11"]["inputs"]["model"] = low_ref;
            w
        }

        WanBackend::Single14B { model, vae, text_encoder, rapid, .. } => {
            let (steps, cfg) = match (*rapid, c.quality) {
                (true, Quality::Fast) => (4u32, 1.0_f32),
                (true, Quality::Best) => (8, 1.0),
                (false, Quality::Fast) => (12, 3.5),
                (false, Quality::Best) => (24, 3.5),
            };
            let mut w = json!({
                "1": {"class_type": "UNETLoader", "inputs": {"unet_name": model, "weight_dtype": "default"}},
                "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": text_encoder, "type": "wan"}},
                "3": {"class_type": "VAELoader", "inputs": {"vae_name": vae}},
                "4": {"class_type": "LoadImage", "inputs": {"image": start_image}},
                "5": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.prompt}},
                "6": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": neg}},
                "7": {"class_type": "ModelSamplingSD3", "inputs": {"model": ["1", 0], "shift": 5.0}},
                "10": {"class_type": "KSampler", "inputs": {
                    "model": ["7", 0], "seed": c.seed, "steps": steps, "cfg": cfg,
                    "sampler_name": "euler", "scheduler": "simple",
                    "positive": ["8", 0], "negative": ["8", 1], "latent_image": ["8", 2], "denoise": 1.0}},
                "11": {"class_type": "VAEDecode", "inputs": {"samples": ["10", 0], "vae": ["3", 0]}},
                "12": {"class_type": "CreateVideo", "inputs": {"images": ["11", 0], "fps": 16.0}},
                "13": {"class_type": "SaveVideo", "inputs": {"video": ["12", 0], "filename_prefix": prefix, "format": "mp4"}},
            });
            if let Some(end) = end_image {
                w["9"] = json!({"class_type": "LoadImage", "inputs": {"image": end}});
                w["8"] = json!({
                    "class_type": "WanFirstLastFrameToVideo",
                    "inputs": {
                        "positive": ["5", 0], "negative": ["6", 0], "vae": ["3", 0],
                        "width": width, "height": height, "length": length, "batch_size": 1,
                        "start_image": ["4", 0], "end_image": ["9", 0]
                    }
                });
            } else {
                w["8"] = json!({
                    "class_type": "WanImageToVideo",
                    "inputs": {
                        "positive": ["5", 0], "negative": ["6", 0], "vae": ["3", 0],
                        "width": width, "height": height, "length": length, "batch_size": 1,
                        "start_image": ["4", 0]
                    }
                });
            }
            if let Some(lora) = &c.lora {
                w["20"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": lora.name, "strength_model": lora.strength}});
                w["7"]["inputs"]["model"] = json!(["20", 0]);
            }
            w
        }
    }
}

/// `photo.jpg` → `photo (animated).mp4`, `photo (animated 2).mp4`, etc.
pub fn default_output(original: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let stem = original.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "video".into());
    let dir = original.parent().unwrap_or(Path::new(""));
    (1..)
        .map(|n| dir.join(if n == 1 { format!("{stem} (animated).mp4") } else { format!("{stem} (animated {n}).mp4") }))
        .find(|p| !taken(p))
        .unwrap_or_default()
}

/// A finished Image-to-Video clip in ComfyUI's output folder.
#[derive(Debug, Clone)]
pub struct Animated {
    pub path: PathBuf,
    pub backend_label: String,
    pub warning: Option<String>,
}

fn prepare_png(tools: &Tools, src: &Path, dst: &Path) -> Result<()> {
    let out = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(src)
        .args(["-frames:v", "1", "-update", "1", "-pix_fmt", "rgb24"])
        .arg(dst)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not read {}: {}", src.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn run_on_server(
    server: &mut Server,
    tools: &Tools,
    backend: &WanBackend,
    (picture, src_size): (&Path, (u32, u32)),
    choices: &Choices,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<Animated> {
    if choices.prompt.trim().is_empty() {
        bail!("Enter a motion prompt first.");
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let start_name = format!("i2v-start-{stamp}.png");
    let start_in = server.input_dir().join(&start_name);
    prepare_png(tools, picture, &start_in)?;

    let mut end_cleanup: Option<PathBuf> = None;
    let end_name = if let Some(end_path) = &choices.end_frame
        && backend.supports_end_frame()
    {
        let n = format!("i2v-end-{stamp}.png");
        let p = server.input_dir().join(&n);
        prepare_png(tools, end_path, &p)?;
        end_cleanup = Some(p);
        Some(n)
    } else {
        None
    };

    let prefix = format!("animated-{stamp}");
    let wf = workflow(backend, &start_name, end_name.as_deref(), src_size, choices, &prefix);
    let res = server.submit_and_wait("wan-i2v", wf, "Loading Wan 2.2 model", "Animating", cancel, report);
    let _ = std::fs::remove_file(&start_in);
    if let Some(p) = end_cleanup {
        let _ = std::fs::remove_file(p);
    }
    let res = res?;
    let warning = choices.lora.as_ref().filter(|_| res.lora_misses > 0).map(|l| {
        format!("ComfyUI skipped {} layers of LoRA {}: verify it was trained for this Wan 2.2 architecture.", res.lora_misses, l.name)
    });
    Ok(Animated { path: res.path, backend_label: backend.label().to_string(), warning })
}

/// Runs Wan 2.2 Image-to-Video on `picture` via the shared kept ComfyUI server.
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Animated> {
    let _gpu = crate::vram::claim_edit();
    let inv = comfy.wan_inventory();
    let backend = inv
        .pick(choices.backend_id.as_deref())
        .with_context(|| format!("Wan 2.2 I2V models missing in {}: {}", comfy.models.display(), inv.missing.join("; ")))?
        .clone();
    if let Some(lora) = &choices.lora
        && !comfy.models.join("loras").join(&lora.name).is_file()
    {
        bail!("LoRA {} not found in {}.", lora.name, comfy.models.join("loras").display());
    }
    if let Some(end) = &choices.end_frame
        && !end.is_file()
    {
        bail!("End-frame picture {} does not exist.", end.display());
    }
    let media = crate::media::Media::probe(tools, picture)?;
    let src_size = (media.video.width, media.video.height);
    with_server(comfy, scratch, cancel, report, |server, report| {
        run_on_server(server, tools, &backend, (picture, src_size), choices, cancel, report)
    })
}

/// Atomically moves a generated `.mp4` into its final destination.
pub fn save(made: &Path, output: &Path) -> Result<()> {
    crate::comfy::save_file(made, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_size_preserves_orientation_and_snaps_to_step() {
        // Landscape 16:9 -> 480p @ step 16
        assert_eq!(target_size(1920, 1080, 480, 16), (848, 480));
        // Portrait 9:16 -> 480p @ step 16
        assert_eq!(target_size(1080, 1920, 480, 16), (480, 848));
        // Landscape 16:9 -> 720p @ step 32 (Wan 2.2 5B)
        assert_eq!(target_size(1920, 1080, 720, 32), (1280, 736));
        // Ultra-wide clamps long side to 1280
        let (w, h) = target_size(3440, 1000, 720, 16);
        assert!(w <= 1280 && w.is_multiple_of(16) && h.is_multiple_of(16));
    }

    #[test]
    fn frame_count_is_always_4n_plus_1() {
        for len in Length::ALL {
            for fps in [16.0_f32, 24.0_f32] {
                let n = frame_count(len.seconds(), fps);
                assert!(n >= 9 && (n - 1).is_multiple_of(4), "len={} fps={fps} -> {n}", len.seconds());
            }
        }
        assert_eq!(frame_count(3, 16.0), 49);
        assert_eq!(frame_count(5, 16.0), 81);
        assert_eq!(frame_count(2, 24.0), 49);
        assert_eq!(frame_count(5, 24.0), 121);
    }

    #[test]
    fn discovers_official_and_community_uncensored_wan22_models() {
        let diff = vec![
            "smoothmix_wan2.2_i2v_high_noise_fp8.safetensors".into(),
            "smoothmix_wan2.2_i2v_low_noise_fp8.safetensors".into(),
            "wan2.2_ti2v_5B_fp16.safetensors".into(),
            "wan2.2_rapid_mega_aio_v5.safetensors".into(),
            "qwen_image_2.1_int8_convrot.safetensors".into(),
        ];
        let te = vec!["umt5_xxl_fp8_e4m3fn_scaled.safetensors".into()];
        let vaes = vec!["wan_2.1_vae.safetensors".into(), "wan2.2_vae.safetensors".into()];
        let loras = vec![
            "wan2.2_i2v_lightx2v_4steps_lora_v1_high_noise.safetensors".into(),
            "wan2.2_i2v_lightx2v_4steps_lora_v1_low_noise.safetensors".into(),
        ];
        let inv = discover_from_lists(&diff, &te, &vaes, &loras, |_| false);
        assert_eq!(inv.backends.len(), 3);
        assert!(matches!(&inv.backends[0], WanBackend::Dual14B { high_lightning: Some(_), low_lightning: Some(_), .. }));
        assert!(matches!(&inv.backends[1], WanBackend::Ti2v5B { .. }));
        assert!(matches!(&inv.backends[2], WanBackend::Single14B { rapid: true, .. }));
        assert!(inv.missing.is_empty());
    }

    #[test]
    fn dual_14b_workflow_wires_lightning_user_lora_and_end_frame() {
        let backend = WanBackend::Dual14B {
            id: "dual".into(),
            label: "SmoothMix Wan 2.2".into(),
            high_model: "wan22_high.safetensors".into(),
            low_model: "wan22_low.safetensors".into(),
            vae: "wan_2.1_vae.safetensors".into(),
            text_encoder: "umt5_xxl_fp8_e4m3fn_scaled.safetensors".into(),
            high_lightning: Some("light_high.safetensors".into()),
            low_lightning: Some("light_low.safetensors".into()),
        };
        let c = Choices {
            prompt: "slow camera orbit".into(),
            quality: Quality::Fast,
            length: Length::S3,
            resolution: Resolution::P480,
            seed: 99,
            lora: Some(Lora { name: "custom_uncensored.safetensors".into(), strength: 0.8 }),
            ..Choices::default()
        };
        let w = workflow(&backend, "start.png", Some("end.png"), (1920, 1080), &c, "anim-1");
        assert_eq!(w["8"]["class_type"], "WanFirstLastFrameToVideo");
        assert_eq!(w["8"]["inputs"]["length"], 49);
        assert_eq!(w["8"]["inputs"]["start_image"], json!(["5", 0]));
        assert_eq!(w["8"]["inputs"]["end_image"], json!(["9", 0]));
        assert_eq!(w["12"]["inputs"]["steps"], 4);
        assert_eq!(w["12"]["inputs"]["end_at_step"], 2);
        assert_eq!(w["13"]["inputs"]["start_at_step"], 2);
        assert_eq!(w["20"]["inputs"]["lora_name"], "light_high.safetensors");
        assert_eq!(w["22"]["inputs"]["lora_name"], "custom_uncensored.safetensors");
        assert_eq!(w["10"]["inputs"]["model"], json!(["22", 0]));
        assert_eq!(w["11"]["inputs"]["model"], json!(["23", 0]));
        assert_eq!(w["15"]["inputs"]["fps"], 16.0);
        assert_eq!(w["16"]["class_type"], "SaveVideo");
        assert!(w["16"]["inputs"].get("codec").is_none(), "omitting codec avoids DynamicCombo dict mismatch");
    }

    #[test]
    fn ti2v_5b_workflow_uses_wan22_latent_and_24fps() {
        let backend = WanBackend::Ti2v5B {
            id: "5b".into(),
            label: "Wan 2.2 5B".into(),
            model: "wan2.2_ti2v_5B_fp16.safetensors".into(),
            vae: "wan2.2_vae.safetensors".into(),
            text_encoder: "umt5_xxl_fp8_e4m3fn_scaled.safetensors".into(),
        };
        let c = Choices { prompt: "wind blowing".into(), length: Length::S2, resolution: Resolution::P720, ..Choices::default() };
        let w = workflow(&backend, "start.png", None, (1920, 1080), &c, "anim-5b");
        assert_eq!(w["8"]["class_type"], "Wan22ImageToVideoLatent");
        assert_eq!(w["8"]["inputs"]["width"], 1280);
        assert_eq!(w["8"]["inputs"]["height"], 736);
        assert_eq!(w["8"]["inputs"]["length"], 49);
        assert_eq!(w["11"]["inputs"]["fps"], 24.0);
        assert_eq!(w["12"]["class_type"], "SaveVideo");
    }

    #[test]
    fn animated_outputs_name_cleanly_without_collisions() {
        let o = Path::new("D:/pics/shot.png");
        assert_eq!(default_output(o, |_| false), Path::new("D:/pics/shot (animated).mp4"));
        assert_eq!(
            default_output(o, |p| p.ends_with("shot (animated).mp4")),
            Path::new("D:/pics/shot (animated 2).mp4")
        );
    }
}
