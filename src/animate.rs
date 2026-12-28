//! AI Image-to-Video (I2V) using stock ComfyUI Wan 2.2 nodes (zero custom nodes required).
//!
//! Automatically detects open-weights and community uncensored Wan 2.2 models in ComfyUI's
//! `models/` folder (including Wan 2.2 14B High+Low noise pairs, single-file Rapid/AIO merges,
//! and Wan 2.2 TI2V-5B) plus optional 4-step LightX2V/Lightning LoRAs and user LoRAs.
//! Prompts go to the model as they are; what may be asked for is decided before, in
//! [`crate::studio::content`].

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::comfy::{
    self, Comfy, Lora, LoraFile, Server, TempFiles, WanDualParams, WanSingleParams, add_wan_dual_pipeline, add_wan_single_pipeline, find_lightning_pair, find_wan_core, is_lightning_lora,
    list_safetensors, pair_high_low, safetensors_header, short_stem, with_server,
};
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
    /// Starting from a clip instead of a picture: where in it, in seconds. None is its last frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<f64>,
    /// Optional model override from the contextual registry (e.g. `"ltx-2.3"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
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
            from: None,
            model_override: None,
        }
    }
}

/// Resolved stock ComfyUI `LTX-2.3 / LTX-Video` model files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LtxFiles {
    pub id: String,
    pub label: String,
    pub model: String,
    pub is_checkpoint: bool,
    pub text_encoder: String,
    pub vae: Option<String>,
}

/// Whether `model_id` requests the optional LTX-2.3 / LTX-Video backend.
pub fn is_ltx_override(model_id: &str) -> bool {
    model_id.to_ascii_lowercase().contains("ltx")
}

/// Computes the nearest valid LTX frame count (`8n + 1`, minimum 9) for `seconds` at `fps`.
pub fn ltx_frame_count(seconds: u32, fps: f32) -> u32 {
    let raw = (seconds as f32 * fps).round().max(9.0) as u32;
    let n = ((raw.saturating_sub(1)) as f32 / 8.0).round().max(1.0) as u32;
    n * 8 + 1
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
    comfy::frame_count_f64(f64::from(seconds), fps)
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

fn is_rapid_name(name_lower: &str) -> bool {
    name_lower.contains("rapid") || name_lower.contains("turbo") || name_lower.contains("aio") || name_lower.contains("lightning")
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

/// Pure discovery helper operating on relative file listings (unit-testable without disk files).
pub fn discover_from_lists(diffusion: &[String], text_encoders: &[String], vaes: &[String], loras: &[String], is_5b_check: impl Fn(&str) -> bool) -> WanInventory {
    let core = find_wan_core(text_encoders, vaes);
    let (high_lightning, low_lightning) = find_lightning_pair(loras);

    let wan_files: Vec<&String> = diffusion.iter().filter(|f| is_wan_diffusion(&f.to_lowercase())).collect();
    let mut backends = Vec::new();
    let mut used = std::collections::HashSet::new();

    if let Some(te) = &core.text_encoder {
        // 1) Detect High + Low noise 14B pairs (official Wan 2.2 14B FP8 or community uncensored pairs).
        if let Some(vae) = &core.vae_21 {
            for (h, l, clean) in pair_high_low(&wan_files) {
                used.insert(h.clone());
                used.insert(l.clone());
                let suffix = if high_lightning.is_some() && low_lightning.is_some() { " (4-step)" } else { "" };
                backends.push(WanBackend::Dual14B {
                    id: format!("dual14b:{h}"),
                    label: format!("{clean}{suffix}"),
                    high_model: h.clone(),
                    low_model: l.clone(),
                    vae: vae.clone(),
                    text_encoder: te.clone(),
                    high_lightning: high_lightning.clone(),
                    low_lightning: low_lightning.clone(),
                });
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
                if let Some(vae) = &core.vae_22 {
                    backends.push(WanBackend::Ti2v5B {
                        id: format!("5b:{f}"),
                        label: format!("{} (5B · 24fps)", short_stem(f)),
                        model: (*f).clone(),
                        vae: vae.clone(),
                        text_encoder: te.clone(),
                    });
                }
            } else if let Some(vae) = &core.vae_21 {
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
            if has_5b && core.vae_22.is_none() {
                missing.push("vae/wan2.2_vae.safetensors (required for Wan 2.2 TI2V-5B)".into());
            }
            if !has_5b && core.vae_21.is_none() {
                missing.push("vae/wan_2.1_vae.safetensors (required for Wan 2.2 14B I2V)".into());
            }
        }
        if core.text_encoder.is_none() {
            missing.push("text_encoders/umt5_xxl_fp8_e4m3fn_scaled.safetensors".into());
        }
    }

    WanInventory { backends, missing }
}

impl Comfy {
    /// Scans `models/` for an installed LTX-2.3 / LTX-Video checkpoint or diffusion model.
    pub fn find_ltx(&self) -> Option<LtxFiles> {
        let checkpoints = list_safetensors(&self.models.join("checkpoints"));
        let diffusion = list_safetensors(&self.models.join("diffusion_models"));
        let text_encoders = list_safetensors(&self.models.join("text_encoders"));
        let vaes = list_safetensors(&self.models.join("vae"));
        find_ltx_from_lists(&checkpoints, &diffusion, &text_encoders, &vaes)
    }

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

/// Adds the `WanImageToVideo` or `WanFirstLastFrameToVideo` conditioning node (`"8"`) plus
/// optional `LoadImage` nodes for `start_image` and `end_image`.
#[allow(clippy::too_many_arguments)]
fn add_i2v_conditioning(w: &mut Value, pos_node: &str, neg_node: &str, vae_node: &str, start_node: &str, start_image: Option<&str>, end_image: Option<&str>, (width, height): (u32, u32), length: u32) {
    let mut inputs = json!({
        "positive": [pos_node, 0], "negative": [neg_node, 0], "vae": [vae_node, 0],
        "width": width, "height": height, "length": length, "batch_size": 1
    });
    if let Some(start) = start_image {
        w[start_node] = json!({"class_type": "LoadImage", "inputs": {"image": start}});
        inputs["start_image"] = json!([start_node, 0]);
    }
    let class_type = if let Some(end) = end_image {
        w["9"] = json!({"class_type": "LoadImage", "inputs": {"image": end}});
        inputs["end_image"] = json!(["9", 0]);
        "WanFirstLastFrameToVideo"
    } else {
        "WanImageToVideo"
    };
    w["8"] = json!({"class_type": class_type, "inputs": inputs});
}

/// Builds a stock ComfyUI API workflow JSON for Wan 2.2 Image-to-Video (or Text-to-Video when
/// `start_image` is `None`).
///
/// `start_image` and `end_image` are filenames inside ComfyUI's input folder.
pub fn workflow(backend: &WanBackend, start_image: Option<&str>, end_image: Option<&str>, src_size: (u32, u32), c: &Choices, prefix: &str) -> Value {
    let (width, height) = target_size(src_size.0, src_size.1, c.resolution.short_side(), backend.spatial_step());
    let length = frame_count(c.length.seconds(), backend.fps());
    let neg = c.negative_prompt.as_str();
    let mut w = json!({});

    match backend {
        WanBackend::Ti2v5B { model, vae, text_encoder, .. } => {
            let steps = match c.quality {
                Quality::Fast => 16,
                Quality::Best => 28,
            };
            w["5"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.prompt}});
            w["6"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": neg}});
            let mut latent_inputs = json!({"vae": ["3", 0], "width": width, "height": height, "length": length, "batch_size": 1});
            if let Some(start) = start_image {
                w["4"] = json!({"class_type": "LoadImage", "inputs": {"image": start}});
                latent_inputs["start_image"] = json!(["4", 0]);
            }
            w["8"] = json!({"class_type": "Wan22ImageToVideoLatent", "inputs": latent_inputs});
            add_wan_single_pipeline(
                &mut w,
                WanSingleParams {
                    model,
                    vae,
                    text_encoder,
                    clip_node: "2",
                    vae_node: "3",
                    sampling_node: "7",
                    sampler_node: "9",
                    positive: json!(["5", 0]),
                    negative: json!(["6", 0]),
                    latent: json!(["8", 0]),
                    shift: 8.0,
                    steps,
                    cfg: 5.0,
                    sampler_name: "uni_pc",
                    seed: c.seed,
                    fps: 24.0,
                    trim_node_and_cond: None,
                    decode_node: "10",
                    video_node: "11",
                    save_node: "12",
                    lora: c.lora.as_ref(),
                    prefix,
                },
            );
            w
        }

        WanBackend::Dual14B { high_model, low_model, vae, text_encoder, high_lightning, low_lightning, .. } => {
            w["6"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["3", 0], "text": c.prompt}});
            w["7"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["3", 0], "text": neg}});
            add_i2v_conditioning(&mut w, "6", "7", "4", "5", start_image, end_image, (width, height), length);
            add_wan_dual_pipeline(
                &mut w,
                &WanDualParams {
                    high_model,
                    low_model,
                    vae,
                    text_encoder,
                    high_lightning: high_lightning.as_deref(),
                    low_lightning: low_lightning.as_deref(),
                    lora: c.lora.as_ref(),
                    fast: c.quality == Quality::Fast,
                    seed: c.seed,
                    cond_node: "8",
                    trim_latent: false,
                    prefix,
                },
            );
            w
        }

        WanBackend::Single14B { model, vae, text_encoder, rapid, .. } => {
            let (steps, cfg) = match (*rapid, c.quality) {
                (true, Quality::Fast) => (4u32, 1.0_f32),
                (true, Quality::Best) => (8, 1.0),
                (false, Quality::Fast) => (12, 3.5),
                (false, Quality::Best) => (24, 3.5),
            };
            w["5"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.prompt}});
            w["6"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": neg}});
            add_i2v_conditioning(&mut w, "5", "6", "3", "4", start_image, end_image, (width, height), length);
            add_wan_single_pipeline(
                &mut w,
                WanSingleParams {
                    model,
                    vae,
                    text_encoder,
                    clip_node: "2",
                    vae_node: "3",
                    sampling_node: "7",
                    sampler_node: "10",
                    positive: json!(["8", 0]),
                    negative: json!(["8", 1]),
                    latent: json!(["8", 2]),
                    shift: 5.0,
                    steps,
                    cfg,
                    sampler_name: "euler",
                    seed: c.seed,
                    fps: 16.0,
                    trim_node_and_cond: None,
                    decode_node: "11",
                    video_node: "12",
                    save_node: "13",
                    lora: c.lora.as_ref(),
                    prefix,
                },
            );
            w
        }
    }
}

/// A finished Image-to-Video clip in ComfyUI's output folder.
#[derive(Debug, Clone)]
pub struct Animated {
    pub path: PathBuf,
    pub backend_label: String,
    pub warning: Option<String>,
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
    let stamp = comfy::stamp();
    let mut temp = TempFiles::new();
    let start_name = format!("i2v-start-{stamp}.png");
    let start_in = server.input_dir().join(&start_name);
    temp.push(start_in.clone());
    comfy::prepare_png(tools, picture, &start_in, None, None, false)?;

    let end_name = if let Some(end_path) = &choices.end_frame
        && backend.supports_end_frame()
    {
        let n = format!("i2v-end-{stamp}.png");
        let p = server.input_dir().join(&n);
        temp.push(p.clone());
        comfy::prepare_png(tools, end_path, &p, None, None, false)?;
        Some(n)
    } else {
        None
    };

    let prefix = format!("animated-{stamp}");
    let wf = workflow(backend, Some(&start_name), end_name.as_deref(), src_size, choices, &prefix);
    let res = server.submit_and_wait(backend.id(), wf, "Loading Wan 2.2 model", "Animating", cancel, report)?;
    let warning = comfy::lora_warning(choices.lora.as_ref(), res.lora_misses);
    Ok(Animated { path: res.path, backend_label: backend.label().to_string(), warning })
}

/// Pure LTX-2.3 / LTX-Video file discovery from relative listings.
pub fn find_ltx_from_lists(checkpoints: &[String], diffusion: &[String], text_encoders: &[String], vaes: &[String]) -> Option<LtxFiles> {
    let is_ltx = |f: &&String| {
        let l = f.to_ascii_lowercase();
        l.contains("ltx-2") || l.contains("ltx_2") || l.contains("ltx2") || l.contains("ltxv")
    };
    let text_encoder = text_encoders
        .iter()
        .find(|f| {
            let l = f.to_ascii_lowercase();
            l.contains("gemma") || l.contains("t5xxl") || l.contains("ltx")
        })?
        .clone();

    if let Some(ckpt) = checkpoints.iter().find(|f| f.to_ascii_lowercase().contains("ltx-2.3")).or_else(|| checkpoints.iter().find(is_ltx)) {
        return Some(LtxFiles {
            id: "ltx-2.3".into(),
            label: format!("LTX ({})", short_stem(ckpt)),
            model: ckpt.clone(),
            is_checkpoint: true,
            text_encoder,
            vae: None,
        });
    }
    if let Some(diff) = diffusion.iter().find(|f| f.to_ascii_lowercase().contains("ltx-2.3")).or_else(|| diffusion.iter().find(is_ltx))
        && let Some(vae) = vaes.iter().find(|f| f.to_ascii_lowercase().contains("ltx"))
    {
        return Some(LtxFiles {
            id: "ltx-2.3".into(),
            label: format!("LTX ({})", short_stem(diff)),
            model: diff.clone(),
            is_checkpoint: false,
            text_encoder,
            vae: Some(vae.clone()),
        });
    }
    None
}

/// Builds a stock ComfyUI `LTX-2.3 / LTX-Video` API workflow JSON for I2V (`start_image = Some`)
/// or T2V (`start_image = None`).
pub fn ltx_workflow(files: &LtxFiles, start_image: Option<&str>, src_size: (u32, u32), c: &Choices, prefix: &str) -> Value {
    let (width, height) = target_size(src_size.0, src_size.1, c.resolution.short_side(), 32);
    let fps = 24.0_f32;
    let length = ltx_frame_count(c.length.seconds(), fps);
    let (steps, cfg) = match c.quality {
        Quality::Fast => (16u32, 3.0_f32),
        Quality::Best => (30, 3.5),
    };
    let mut w = json!({});
    let (mut model_ref, vae_ref) = if files.is_checkpoint {
        w["1"] = json!({"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": files.model}});
        (json!(["1", 0]), json!(["1", 2]))
    } else {
        w["1"] = json!({"class_type": "UNETLoader", "inputs": {"unet_name": files.model, "weight_dtype": "default"}});
        w["3"] = json!({"class_type": "VAELoader", "inputs": {"vae_name": files.vae.as_deref().unwrap_or("")}});
        (json!(["1", 0]), json!(["3", 0]))
    };
    w["2"] = json!({"class_type": "CLIPLoader", "inputs": {"clip_name": files.text_encoder, "type": "ltxv"}});
    w["5"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.prompt}});
    w["6"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.negative_prompt}});
    w["7"] = json!({"class_type": "LTXVConditioning", "inputs": {"positive": ["5", 0], "negative": ["6", 0], "frame_rate": fps}});

    let (pos_ref, neg_ref, latent_ref) = if let Some(img) = start_image {
        w["4"] = json!({"class_type": "LoadImage", "inputs": {"image": img}});
        w["8"] = json!({"class_type": "LTXVImgToVideo", "inputs": {
            "positive": ["7", 0], "negative": ["7", 1], "vae": vae_ref, "image": ["4", 0],
            "width": width, "height": height, "length": length, "batch_size": 1, "strength": 1.0}});
        (json!(["8", 0]), json!(["8", 1]), json!(["8", 2]))
    } else {
        w["8"] = json!({"class_type": "EmptyLTXVLatentVideo", "inputs": {"width": width, "height": height, "length": length, "batch_size": 1}});
        (json!(["7", 0]), json!(["7", 1]), json!(["8", 0]))
    };

    if let Some(lora) = &c.lora {
        w["20"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": model_ref, "lora_name": lora.name, "strength_model": lora.strength}});
        model_ref = json!(["20", 0]);
    }
    w["10"] = json!({"class_type": "ModelSamplingLTXV", "inputs": {"model": model_ref, "max_shift": 2.05, "base_shift": 0.95}});
    w["11"] = json!({"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler"}});
    w["12"] = json!({"class_type": "LTXVScheduler", "inputs": {"steps": steps, "max_shift": 2.05, "base_shift": 0.95, "stretch": true, "terminal": 0.1, "latent": latent_ref}});
    w["13"] = json!({"class_type": "SamplerCustom", "inputs": {
        "model": ["10", 0], "add_noise": true, "noise_seed": c.seed, "cfg": cfg,
        "positive": pos_ref, "negative": neg_ref, "sampler": ["11", 0], "sigmas": ["12", 0], "latent_image": latent_ref}});
    w["14"] = json!({"class_type": "VAEDecode", "inputs": {"samples": ["13", 0], "vae": vae_ref}});
    w["15"] = json!({"class_type": "CreateVideo", "inputs": {"images": ["14", 0], "fps": fps}});
    w["16"] = json!({"class_type": "SaveVideo", "inputs": {"video": ["15", 0], "filename_prefix": prefix, "format": "mp4"}});
    w
}

/// Runs Wan 2.2 (or optional LTX-2.3) Image-to-Video on `picture` via the shared kept ComfyUI server.
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Animated> {
    let wanted = choices.model_override.as_deref().or(choices.backend_id.as_deref());
    if wanted.is_some_and(is_ltx_override) {
        return run_ltx(tools, comfy, scratch, picture, choices, cancel, report);
    }
    let inv = comfy.wan_inventory();
    let backend = inv
        .pick(wanted)
        .with_context(|| format!("Wan 2.2 I2V models missing in {}: {}", comfy.models.display(), inv.missing.join("; ")))?
        .clone();
    comfy::check_lora(comfy, choices.lora.as_ref())?;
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

fn run_ltx(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Animated> {
    if choices.prompt.trim().is_empty() {
        bail!("Enter a motion prompt first.");
    }
    crate::vram::check_ram_for("LTX-2.3", crate::vram::HIGH_RAM_MODEL_MIN_MB)?;
    let files = comfy
        .find_ltx()
        .with_context(|| format!("LTX-2.3 model files missing in {} (checkpoints/ or diffusion_models/ + text_encoders/).", comfy.models.display()))?;
    comfy::check_lora(comfy, choices.lora.as_ref())?;
    let media = crate::media::Media::probe(tools, picture)?;
    let src_size = (media.video.width, media.video.height);
    let stamp = comfy::stamp();
    with_server(comfy, scratch, cancel, report, |server, report| {
        let mut temp = TempFiles::new();
        let start_name = format!("ltx-start-{stamp}.png");
        let start_in = server.input_dir().join(&start_name);
        temp.push(start_in.clone());
        comfy::prepare_png(tools, picture, &start_in, None, None, false)?;
        let wf = ltx_workflow(&files, Some(&start_name), src_size, choices, &format!("animated-{stamp}"));
        let res = server.submit_and_wait(&files.id, wf, "Loading LTX-2.3 model", "Animating", cancel, report)?;
        Ok(Animated { path: res.path, backend_label: files.label.clone(), warning: comfy::lora_warning(choices.lora.as_ref(), res.lora_misses) })
    })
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
        let w = workflow(&backend, Some("start.png"), Some("end.png"), (1920, 1080), &c, "anim-1");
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
        let w = workflow(&backend, Some("start.png"), None, (1920, 1080), &c, "anim-5b");
        assert_eq!(w["8"]["class_type"], "Wan22ImageToVideoLatent");
        assert_eq!(w["8"]["inputs"]["width"], 1280);
        assert_eq!(w["8"]["inputs"]["height"], 736);
        assert_eq!(w["8"]["inputs"]["length"], 49);
        assert_eq!(w["11"]["inputs"]["fps"], 24.0);
        assert_eq!(w["12"]["class_type"], "SaveVideo");
    }

    #[test]
    fn ltx_workflow_wires_stock_nodes_for_i2v_and_t2v() {
        let files = LtxFiles {
            id: "ltx-2.3".into(),
            label: "LTX (ltx-2-19b-dev)".into(),
            model: "ltx-2-19b-dev.safetensors".into(),
            is_checkpoint: true,
            text_encoder: "t5xxl_fp8_e4m3fn.safetensors".into(),
            vae: None,
        };
        let c = Choices { prompt: "ocean mist".into(), length: Length::S3, resolution: Resolution::P480, ..Choices::default() };
        let i2v = ltx_workflow(&files, Some("start.png"), (1920, 1080), &c, "ltx-i2v");
        assert_eq!(i2v["2"]["inputs"]["type"], "ltxv");
        assert_eq!(i2v["7"]["class_type"], "LTXVConditioning");
        assert_eq!(i2v["8"]["class_type"], "LTXVImgToVideo");
        assert_eq!(i2v["10"]["class_type"], "ModelSamplingLTXV");
        assert_eq!(i2v["12"]["class_type"], "LTXVScheduler");
        assert_eq!(i2v["13"]["class_type"], "SamplerCustom");
        assert_eq!(i2v["14"]["class_type"], "VAEDecode");
        assert_eq!(i2v["8"]["inputs"]["length"], 73); // 8*9 + 1

        let t2v = ltx_workflow(&files, None, (1920, 1080), &c, "ltx-t2v");
        assert_eq!(t2v["8"]["class_type"], "EmptyLTXVLatentVideo");
        assert!(t2v.get("4").is_none());
    }
}
