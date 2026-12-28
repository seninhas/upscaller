//! AI Video Editing (V2V) for short clips (1–5 s) via ComfyUI.
//!
//! Primary backend uses 100% stock ComfyUI v0.43+ nodes (`LoadVideo` → `GetVideoComponents` →
//! `WanVaceToVideo` → `TrimVideoLatent` → `CreateVideo` → `SaveVideo`) with **Wan 2.2 Fun VACE
//! 14B FP8** (reusing UMT5-XXL, Wan 2.1 VAE, and 4-step LightX2V LoRAs) — supporting prompt
//! restyling, reference-image subject/outfit anchoring, and masked region inpainting with zero
//! custom nodes. Also auto-detects **Lucy Edit 1.1** (5B instruction
//! V2V) when its model and `LucyConditionConcatNode` custom node are installed.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::animate::{self, DEFAULT_NEGATIVE, Quality, Resolution};
use crate::comfy::{
    self, Comfy, Lora, LoraFile, Server, TempFiles, WanDualParams, WanSingleParams, add_wan_dual_pipeline, add_wan_single_pipeline, find_lightning_pair, find_wan_core, is_lightning_lora,
    list_safetensors, pair_high_low, short_stem, with_server,
};
use crate::job::{Cancel, Progress};
use crate::tools::Tools;

/// Scoped short-clip limits for reliable 16 GB VRAM editing without temporal drift.
pub const MIN_CLIP_SECONDS: f64 = 1.0;
pub const MAX_CLIP_SECONDS: f64 = 5.0;
pub const DEFAULT_CLIP_SECONDS: f64 = 3.0;
pub const STRENGTH_RANGE: std::ops::RangeInclusive<f32> = 0.2..=1.0;

/// User choices for one AI video edit pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    pub prompt: String,
    pub negative_prompt: String,
    /// Start timestamp in the source video (seconds).
    pub start: f64,
    /// Clip length to edit (clamped to `1.0..=5.0` s).
    pub duration: f64,
    pub resolution: Resolution,
    pub quality: Quality,
    /// VACE control strength (`0.2..=1.0`): higher adheres more strictly to source motion/structure.
    pub strength: f32,
    /// Optional reference picture for VACE subject/outfit/style anchoring.
    pub ref_image: Option<PathBuf>,
    /// Where it may change: a picture that is white there and black elsewhere, or a video of such
    /// pictures as long as the piece ([`crate::track`]).
    pub mask: Option<PathBuf>,
    /// The mask is painted on the first frame of the piece, and follows what is under it.
    pub follow: bool,
    /// Optional compatible Wan 2.2 LoRA from `models/loras/`.
    pub lora: Option<Lora>,
    pub seed: u64,
    pub backend_id: Option<String>,
    /// Optional model override from the contextual registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            negative_prompt: DEFAULT_NEGATIVE.into(),
            start: 0.0,
            duration: DEFAULT_CLIP_SECONDS,
            resolution: Resolution::P480,
            quality: Quality::Fast,
            strength: 1.0,
            ref_image: None,
            mask: None,
            follow: false,
            lora: None,
            seed: 42,
            backend_id: None,
            model_override: None,
        }
    }
}

/// Detected V2V backend in ComfyUI's `models/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V2vBackend {
    /// Wan 2.2 Fun VACE 14B High+Low noise pair (100% stock ComfyUI nodes).
    WanVace14B {
        id: String,
        label: String,
        high_model: String,
        low_model: String,
        vae: String,
        text_encoder: String,
        high_lightning: Option<String>,
        low_lightning: Option<String>,
    },
    /// Single-file Wan VACE model (e.g. 1.3B or merged Rapid VACE).
    WanVaceSingle {
        id: String,
        label: String,
        model: String,
        vae: String,
        text_encoder: String,
        rapid: bool,
    },
    /// Lucy Edit 1.1 Dev (5B instruction-guided V2V @ 24 fps, requires `LucyConditionConcatNode`).
    LucyEdit5B {
        id: String,
        label: String,
        model: String,
        vae: String,
        text_encoder: String,
    },
}

impl V2vBackend {
    pub fn id(&self) -> &str {
        match self {
            V2vBackend::WanVace14B { id, .. } | V2vBackend::WanVaceSingle { id, .. } | V2vBackend::LucyEdit5B { id, .. } => id,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            V2vBackend::WanVace14B { label, .. } | V2vBackend::WanVaceSingle { label, .. } | V2vBackend::LucyEdit5B { label, .. } => label,
        }
    }

    pub fn primary_diffusion_model(&self) -> &str {
        match self {
            V2vBackend::WanVace14B { high_model, .. } => high_model,
            V2vBackend::WanVaceSingle { model, .. } | V2vBackend::LucyEdit5B { model, .. } => model,
        }
    }

    pub fn fps(&self) -> f32 {
        match self {
            V2vBackend::LucyEdit5B { .. } => 24.0,
            V2vBackend::WanVace14B { .. } | V2vBackend::WanVaceSingle { .. } => 16.0,
        }
    }

    pub fn spatial_step(&self) -> u32 {
        match self {
            V2vBackend::LucyEdit5B { .. } => 32,
            V2vBackend::WanVace14B { .. } | V2vBackend::WanVaceSingle { .. } => 16,
        }
    }

    pub fn supports_vace_controls(&self) -> bool {
        !matches!(self, V2vBackend::LucyEdit5B { .. })
    }

    pub fn has_fast_accel(&self) -> bool {
        match self {
            V2vBackend::WanVace14B { high_lightning, low_lightning, .. } => high_lightning.is_some() && low_lightning.is_some(),
            V2vBackend::WanVaceSingle { rapid, .. } => *rapid,
            V2vBackend::LucyEdit5B { .. } => false,
        }
    }
}

/// Summary of V2V availability in a [`Comfy`] installation.
#[derive(Debug, Clone, Default)]
pub struct V2vInventory {
    pub backends: Vec<V2vBackend>,
    pub missing: Vec<String>,
}

impl V2vInventory {
    pub fn is_ready(&self) -> bool {
        !self.backends.is_empty()
    }

    pub fn pick(&self, id: Option<&str>) -> Option<&V2vBackend> {
        if let Some(wanted) = id
            && let Some(b) = self.backends.iter().find(|b| b.id() == wanted)
        {
            return Some(b);
        }
        self.backends.first()
    }
}

/// Clamps `[start, start + duration]` against the source video's total duration and the 1–5 s
/// V2V clip guardrail.
pub fn clip_window(start: f64, duration: f64, total_duration: Option<f64>) -> (f64, f64) {
    let mut s = start.max(0.0);
    let mut d = duration.clamp(MIN_CLIP_SECONDS, MAX_CLIP_SECONDS);
    if let Some(total) = total_duration.filter(|&t| t > 0.1) {
        if total <= MIN_CLIP_SECONDS {
            return (0.0, total);
        }
        if s >= total - 0.5 {
            s = (total - d).max(0.0);
        }
        if s + d > total {
            d = (total - s).clamp(0.5, MAX_CLIP_SECONDS);
        }
    }
    (s, d)
}

/// Computes `4n + 1` frame count for a floating-point duration in seconds.
pub fn frame_count_f64(seconds: f64, fps: f32) -> u32 {
    comfy::frame_count_f64(seconds, fps)
}

// ---------------------------------------------------------------------------------------
// Discovery

/// Pure discovery helper operating on relative model listings (unit-testable without disk files).
pub fn discover_from_lists(diffusion: &[String], text_encoders: &[String], vaes: &[String], loras: &[String], has_lucy_node: bool) -> V2vInventory {
    let core = find_wan_core(text_encoders, vaes);
    let (high_lightning, low_lightning) = find_lightning_pair(loras);

    let vace_files: Vec<&String> = diffusion.iter().filter(|f| f.to_lowercase().contains("vace")).collect();
    let lucy_files: Vec<&String> = diffusion
        .iter()
        .filter(|f| {
            let l = f.to_lowercase();
            l.contains("lucy") && l.contains("edit")
        })
        .collect();

    let mut backends = Vec::new();
    let mut used = std::collections::HashSet::new();

    if let Some(te) = &core.text_encoder {
        // 1) Wan 2.2 Fun VACE 14B High+Low noise pairs
        if let Some(vae) = &core.vae_21 {
            for (h, l, stem) in pair_high_low(&vace_files) {
                used.insert(h.clone());
                used.insert(l.clone());
                let suffix = if high_lightning.is_some() && low_lightning.is_some() { " (4-step)" } else { "" };
                backends.push(V2vBackend::WanVace14B {
                    id: format!("vace14b:{h}"),
                    label: format!("{stem}{suffix}"),
                    high_model: h.clone(),
                    low_model: l.clone(),
                    vae: vae.clone(),
                    text_encoder: te.clone(),
                    high_lightning: high_lightning.clone(),
                    low_lightning: low_lightning.clone(),
                });
            }
            for f in &vace_files {
                if used.contains(*f) {
                    continue;
                }
                let lower = f.to_lowercase();
                let rapid = lower.contains("rapid") || lower.contains("turbo") || lower.contains("lightning");
                backends.push(V2vBackend::WanVaceSingle {
                    id: format!("vace:{f}"),
                    label: format!("{} (VACE)", short_stem(f)),
                    model: (*f).clone(),
                    vae: vae.clone(),
                    text_encoder: te.clone(),
                    rapid,
                });
            }
        }

        // 2) Lucy Edit 1.1 (5B instruction-guided V2V) if model + VAE + custom node present
        if has_lucy_node
            && let Some(vae) = &core.vae_22
        {
            for f in &lucy_files {
                backends.push(V2vBackend::LucyEdit5B {
                    id: format!("lucy:{f}"),
                    label: format!("{} (5B · 24fps)", short_stem(f)),
                    model: (*f).clone(),
                    vae: vae.clone(),
                    text_encoder: te.clone(),
                });
            }
        }
    }

    let mut missing = Vec::new();
    if backends.is_empty() {
        if vace_files.is_empty() && lucy_files.is_empty() {
            missing.push("diffusion_models/wan2.2_fun_vace_high_noise_14B_fp8_scaled.safetensors + low_noise (stock ComfyUI VACE)".into());
        } else if !lucy_files.is_empty() && vace_files.is_empty() {
            if !has_lucy_node {
                missing.push("custom_nodes/Lucy-Edit-ComfyUI (provides LucyConditionConcatNode)".into());
            }
            if core.vae_22.is_none() {
                missing.push("vae/wan2.2_vae.safetensors".into());
            }
        } else if core.vae_21.is_none() {
            missing.push("vae/wan_2.1_vae.safetensors".into());
        }
        if core.text_encoder.is_none() {
            missing.push("text_encoders/umt5_xxl_fp8_e4m3fn_scaled.safetensors".into());
        }
    }

    V2vInventory { backends, missing }
}

fn has_lucy_custom_node(comfy_root: &Path) -> bool {
    let dir = comfy_root.join("custom_nodes");
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().to_lowercase().contains("lucy"))
}

impl Comfy {
    /// Scans `models/` for installed Wan 2.2 VACE / Lucy Edit V2V backends.
    pub fn v2v_inventory(&self) -> V2vInventory {
        let diffusion = list_safetensors(&self.models.join("diffusion_models"));
        let text_encoders = list_safetensors(&self.models.join("text_encoders"));
        let vaes = list_safetensors(&self.models.join("vae"));
        let loras = list_safetensors(&self.models.join("loras"));
        discover_from_lists(&diffusion, &text_encoders, &vaes, &loras, has_lucy_custom_node(&self.root))
    }

    /// Lists LoRAs in `models/loras` matched against a detected V2V backend.
    pub fn v2v_loras(&self, backend: &V2vBackend) -> Vec<LoraFile> {
        self.loras_for(backend.primary_diffusion_model())
            .into_iter()
            .filter(|l| !is_lightning_lora(&l.name.to_lowercase()))
            .collect()
    }

    /// Short status line for `upscaler check`.
    pub fn describe_v2v(&self) -> String {
        let inv = self.v2v_inventory();
        if let Some(first) = inv.backends.first() {
            let more = if inv.backends.len() > 1 { format!(" (+{} more)", inv.backends.len() - 1) } else { String::new() };
            format!("ready: {}{more} in {}", first.label(), self.models.display())
        } else {
            format!("missing in {}: {}", self.models.display(), inv.missing.join("; "))
        }
    }
}

// ---------------------------------------------------------------------------------------
// Workflow JSON Builders

/// How much of [`Choices::strength`] applies under a mask. At full strength the model carries on
/// with what is around the mask and takes no notice of the request.
const MASKED_STRENGTH: f32 = 0.4;

/// Makes a VACE workflow change only what is white in `mask`.
fn only_under_mask(w: &mut Value, mask: &str, has_ref: bool, (width, height): (u32, u32), length: u32, strength: f32) {
    let moving = crate::track::moves(Path::new(mask));
    if moving {
        w["31"] = json!({"class_type": "LoadVideo", "inputs": {"file": mask}});
        w["33"] = json!({"class_type": "GetVideoComponents", "inputs": {"video": ["31", 0]}});
    } else {
        // One mask picture counts for the first frame only; the rest would be free to change.
        w["31"] = json!({"class_type": "LoadImage", "inputs": {"image": mask}});
        w["33"] = json!({"class_type": "RepeatImageBatch", "inputs": {"image": ["31", 0], "amount": length}});
    }
    w["32"] = json!({"class_type": "ImageToMask", "inputs": {"image": ["33", 0], "channel": "red"}});
    // Grey under the mask asks for something new there; otherwise the model keeps what it sees.
    w["34"] = json!({"class_type": "EmptyImage", "inputs": {"width": width, "height": height, "batch_size": 1, "color": 0x80_80_80}});
    w["35"] = json!({"class_type": "ImageCompositeMasked", "inputs": {"destination": ["6", 0], "source": ["34", 0], "x": 0, "y": 0, "resize_source": false, "mask": ["32", 0]}});
    w["9"]["inputs"]["control_video"] = json!(["35", 0]);
    w["9"]["inputs"]["control_masks"] = json!(["32", 0]);
    w["9"]["inputs"]["strength"] = json!(strength * MASKED_STRENGTH);
    // It starts from the clip itself, so that what it makes fits in with the rest.
    w["36"] = json!({"class_type": "VAEEncode", "inputs": {"pixels": ["6", 0], "vae": ["4", 0]}});
    let mut start = json!(["36", 0]);
    if has_ref {
        // The reference picture takes the place of a first frame, which is cut off at the end.
        w["37"] = json!({"class_type": "ImageScale", "inputs": {"image": ["30", 0], "upscale_method": "bilinear", "width": width, "height": height, "crop": "center"}});
        w["38"] = json!({"class_type": "VAEEncode", "inputs": {"pixels": ["37", 0], "vae": ["4", 0]}});
        w["39"] = json!({"class_type": "LatentConcat", "inputs": {"samples1": ["38", 0], "samples2": ["36", 0], "dim": "t"}});
        start = json!(["39", 0]);
    }
    if moving {
        w["40"] = json!({"class_type": "ImageToMask", "inputs": {"image": ["33", 0], "channel": "red"}});
        if has_ref {
            // Four frames make one of the model's, and the reference picture is one more at the start.
            w["44"] = json!({"class_type": "ImageFromBatch", "inputs": {"image": ["33", 0], "batch_index": 0, "length": 1}});
            w["45"] = json!({"class_type": "RepeatImageBatch", "inputs": {"image": ["44", 0], "amount": 4}});
            w["46"] = json!({"class_type": "ImageBatch", "inputs": {"image1": ["45", 0], "image2": ["33", 0]}});
            w["40"]["inputs"]["image"] = json!(["46", 0]);
        }
    } else {
        w["40"] = json!({"class_type": "ImageToMask", "inputs": {"image": ["31", 0], "channel": "red"}});
    }
    w["41"] = json!({"class_type": "SetLatentNoiseMask", "inputs": {"samples": start, "mask": ["40", 0]}});
    w["12"]["inputs"]["latent_image"] = json!(["41", 0]);
    if w.get("13").is_some() {
        // The second model gets a half-made clip, not the original: it must not be held to it.
        w["42"] = json!({"class_type": "SolidMask", "inputs": {"value": 1.0, "width": width, "height": height}});
        w["43"] = json!({"class_type": "SetLatentNoiseMask", "inputs": {"samples": ["12", 0], "mask": ["42", 0]}});
        w["13"]["inputs"]["latent_image"] = json!(["43", 0]);
    }
}

/// Adds `WanVaceToVideo` conditioning (`"7"`, `"8"`, `"9"`), optional control video (`"5"`, `"6"`),
/// optional reference image (`"30"`), and optional mask (`"31"`..`"46"`).
#[allow(clippy::too_many_arguments)]
fn add_vace_conditioning(
    w: &mut Value,
    (control_video, ref_image, mask_image): (Option<&str>, Option<&str>, Option<&str>),
    (width, height): (u32, u32),
    length: u32,
    prompt: &str,
    neg: &str,
    strength: f32,
) {
    w["7"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["3", 0], "text": prompt}});
    w["8"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["3", 0], "text": neg}});
    let mut vace_inputs = json!({
        "positive": ["7", 0], "negative": ["8", 0], "vae": ["4", 0],
        "width": width, "height": height, "length": length, "batch_size": 1,
        "strength": strength
    });
    if let Some(clip_file) = control_video {
        w["5"] = json!({"class_type": "LoadVideo", "inputs": {"file": clip_file}});
        w["6"] = json!({"class_type": "GetVideoComponents", "inputs": {"video": ["5", 0]}});
        vace_inputs["control_video"] = json!(["6", 0]);
    }
    w["9"] = json!({"class_type": "WanVaceToVideo", "inputs": vace_inputs});
    if let Some(ref_img) = ref_image {
        w["30"] = json!({"class_type": "LoadImage", "inputs": {"image": ref_img}});
        w["9"]["inputs"]["reference_image"] = json!(["30", 0]);
    }
    if control_video.is_some()
        && let Some(mask_img) = mask_image
    {
        only_under_mask(w, mask_img, ref_image.is_some(), (width, height), length, strength);
    }
}

/// Builds a ComfyUI API workflow JSON for AI Video Editing (or Text-to-Video when `control_video`
/// is `None` for VACE backends).
///
/// `inputs = (control_video, ref_image, mask_image)` are filenames inside ComfyUI's input folder,
/// with `control_video` already trimmed/scaled to `(width, height)` at `backend.fps()`.
pub fn workflow(
    backend: &V2vBackend,
    (control_video, ref_image, mask_image): (Option<&str>, Option<&str>, Option<&str>),
    (width, height): (u32, u32),
    length: u32,
    c: &Choices,
    prefix: &str,
) -> Value {
    let neg = c.negative_prompt.as_str();
    let strength = c.strength.clamp(*STRENGTH_RANGE.start(), *STRENGTH_RANGE.end());
    let mut w = json!({});

    match backend {
        V2vBackend::WanVace14B { high_model, low_model, vae, text_encoder, high_lightning, low_lightning, .. } => {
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
                    cond_node: "9",
                    trim_latent: true,
                    prefix,
                },
            );
            add_vace_conditioning(&mut w, (control_video, ref_image, mask_image), (width, height), length, &c.prompt, neg, strength);
            w
        }

        V2vBackend::WanVaceSingle { model, vae, text_encoder, rapid, .. } => {
            let (steps, cfg) = match (*rapid, c.quality) {
                (true, Quality::Fast) => (4u32, 1.0_f32),
                (true, Quality::Best) => (8, 1.0),
                (false, Quality::Fast) => (12, 3.5),
                (false, Quality::Best) => (24, 3.5),
            };
            add_wan_single_pipeline(
                &mut w,
                WanSingleParams {
                    model,
                    vae,
                    text_encoder,
                    clip_node: "3",
                    vae_node: "4",
                    sampling_node: "10",
                    sampler_node: "12",
                    positive: json!(["9", 0]),
                    negative: json!(["9", 1]),
                    latent: json!(["9", 2]),
                    shift: 5.0,
                    steps,
                    cfg,
                    sampler_name: "euler",
                    seed: c.seed,
                    fps: 16.0,
                    trim_node_and_cond: Some(("14", "9")),
                    decode_node: "15",
                    video_node: "16",
                    save_node: "17",
                    lora: c.lora.as_ref(),
                    prefix,
                },
            );
            add_vace_conditioning(&mut w, (control_video, ref_image, mask_image), (width, height), length, &c.prompt, neg, strength);
            w
        }

        V2vBackend::LucyEdit5B { model, vae, text_encoder, .. } => {
            let steps = match c.quality {
                Quality::Fast => 25,
                Quality::Best => 50,
            };
            if let Some(clip_file) = control_video {
                w["4"] = json!({"class_type": "LoadVideo", "inputs": {"file": clip_file}});
                w["5"] = json!({"class_type": "GetVideoComponents", "inputs": {"video": ["4", 0]}});
            }
            w["6"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": c.prompt}});
            w["7"] = json!({"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": neg}});
            w["8"] = json!({"class_type": "VAEEncode", "inputs": {"pixels": ["5", 0], "vae": ["3", 0]}});
            w["9"] = json!({"class_type": "LucyConditionConcatNode", "inputs": {"positive": ["6", 0], "negative": ["7", 0], "latent": ["8", 0]}});
            add_wan_single_pipeline(
                &mut w,
                WanSingleParams {
                    model,
                    vae,
                    text_encoder,
                    clip_node: "2",
                    vae_node: "3",
                    sampling_node: "10",
                    sampler_node: "11",
                    positive: json!(["9", 0]),
                    negative: json!(["9", 1]),
                    latent: json!(["9", 2]),
                    shift: 5.0,
                    steps,
                    cfg: 5.0,
                    sampler_name: "euler",
                    seed: c.seed,
                    fps: 24.0,
                    trim_node_and_cond: None,
                    decode_node: "12",
                    video_node: "13",
                    save_node: "14",
                    lora: c.lora.as_ref(),
                    prefix,
                },
            );
            w
        }
    }
}

// ---------------------------------------------------------------------------------------
// FFmpeg Pre-Trim, Audio Mux & Full-Video Splice

/// FFmpeg arguments to trim `[start, start+duration]` and scale to exact Wan `(w, h)` @ `fps`.
pub fn prepare_clip_args(src: &Path, start: f64, duration: f64, (w, h): (u32, u32), fps: f32, frames: u32, dst: &Path) -> Vec<String> {
    // The model works on a set number of frames; the last one is held if the clip is short.
    let vf = format!("scale={w}:{h}:flags=lanczos:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,fps={fps},tpad=stop_mode=clone:stop_duration=1,format=yuv420p");
    vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-ss".into(),
        format!("{start:.3}"),
        "-t".into(),
        format!("{duration:.3}"),
        "-i".into(),
        src.display().to_string(),
        "-vf".into(),
        vf,
        "-frames:v".into(),
        frames.to_string(),
        "-an".into(),
        "-c:v".into(),
        "libx264".into(),
        "-crf".into(),
        "14".into(),
        "-preset".into(),
        "fast".into(),
        dst.display().to_string(),
    ]
}

/// FFmpeg's input for a mask: a picture lasts as long as it is needed, a video has its own length.
fn mask_input(mask: &Path, fps: &str, duration: f64) -> Vec<String> {
    let mut v = Vec::new();
    if !crate::track::moves(mask) {
        v.extend(["-loop".into(), "1".into(), "-framerate".into(), fps.into(), "-t".into(), format!("{:.3}", duration + 1.0)]);
    }
    v.extend(["-i".into(), mask.display().to_string()]);
    v
}

/// The edited clip over the one it was made from, as far as the mask is white. All three have
/// the same size.
fn keep_outside_args(clip: &Path, edited: &Path, mask: &Path, fps: f32, duration: f64, out: &Path) -> Vec<String> {
    let mut v: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).into();
    v.push(clip.display().to_string());
    v.extend(["-i".into(), edited.display().to_string()]);
    v.extend(mask_input(mask, &format!("{fps}"), duration));
    let filter = "[2:v]format=gray,gblur=sigma=3[m];[1:v]format=yuva420p[e];[e][m]alphamerge[fg];[0:v][fg]overlay=shortest=1:format=yuv420,format=yuv420p[out]";
    v.extend(["-filter_complex", filter, "-map", "[out]", "-c:v", "libx264", "-crf", "14", "-preset", "medium", "-movflags", "+faststart"].map(String::from));
    v.push(out.display().to_string());
    v
}

/// FFmpeg arguments to mux the trimmed source audio onto ComfyUI's silent edited `.mp4`.
pub fn mux_audio_args(edited_video: &Path, original: &Path, start: f64, duration: f64, out: &Path) -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        edited_video.display().to_string(),
        "-ss".into(),
        format!("{start:.3}"),
        "-t".into(),
        format!("{duration:.3}"),
        "-i".into(),
        original.display().to_string(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0?".into(),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "192k".into(),
        "-shortest".into(),
        out.display().to_string(),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpliceEncoder {
    Nvenc,
    X264,
}

/// FFmpeg arguments that splice `edited_clip` back into `original` at `[start, start+duration]`,
/// scaling the edited segment to match `original`'s `(orig_w, orig_h)` & `orig_fps` while keeping
/// the full original audio intact. Every part gets the original's `pixel_aspect` (square if
/// `None`): scaling a snapped size such as 848×480 to 16:9 leaves its pixels slightly off
/// square, and concat refuses parts that differ.
pub fn splice_args(
    original: &Path,
    edited_clip: &Path,
    (start, duration): (f64, f64),
    ((orig_w, orig_h), orig_fps, total_duration): ((u32, u32), f64, f64),
    pixel_aspect: Option<&str>,
    mask: Option<&Path>,
    out: &Path,
) -> Vec<String> {
    splice_args_with_encoder(original, edited_clip, (start, duration), ((orig_w, orig_h), orig_fps, total_duration), pixel_aspect, mask, SpliceEncoder::X264, false, out)
}

#[allow(clippy::too_many_arguments)]
fn splice_args_with_encoder(
    original: &Path,
    edited_clip: &Path,
    (start, duration): (f64, f64),
    ((orig_w, orig_h), orig_fps, total_duration): ((u32, u32), f64, f64),
    pixel_aspect: Option<&str>,
    mask: Option<&Path>,
    encoder: SpliceEncoder,
    progress: bool,
    out: &Path,
) -> Vec<String> {
    let (even_w, even_h) = (orig_w.max(2) & !1, orig_h.max(2) & !1);
    let orig_scale = if (even_w, even_h) != (orig_w, orig_h) { format!("scale={even_w}:{even_h}:flags=lanczos,") } else { String::new() };
    let orig_fps = if orig_fps.is_finite() && (1.0..=120.0).contains(&orig_fps) { orig_fps } else { 30.0 };
    let end = (start + duration).min(total_duration);
    let has_before = start > 0.05;
    let has_after = end < total_duration - 0.05;
    let sar = pixel_aspect.unwrap_or("1");
    let mut filter = String::new();
    let mut concat_inputs = String::new();
    let mut n_segs = 0usize;

    if has_before {
        filter.push_str(&format!("[0:v]trim=0:{start:.3},setpts=PTS-STARTPTS,{orig_scale}fps={orig_fps:.4},setsar={sar},format=yuv420p[vpre];"));
        concat_inputs.push_str("[vpre]");
        n_segs += 1;
    }
    // Exactly as long as what it replaces, or the sound after it would be out of step.
    let edited = format!("[1:v]scale={even_w}:{even_h}:flags=lanczos,fps={orig_fps:.4},setpts=PTS-STARTPTS,setsar={sar},tpad=stop_mode=clone:stop_duration=1,trim=duration={:.3}", end - start);
    filter.push_str(&if mask.is_some() {
        // Only the masked part comes from the edited clip, which is smaller than the original.
        // A mask that moves has as few frames as the clip.
        let moving = if mask.is_some_and(crate::track::moves) { format!("fps={orig_fps:.4},setpts=PTS-STARTPTS,tpad=stop_mode=clone:stop_duration=1,") } else { String::new() };
        format!(
            "{edited},format=yuva420p[e];[2:v]scale={even_w}:{even_h},{moving}setsar={sar},format=gray,gblur=sigma={:.1}[m];[e][m]alphamerge[fg];[0:v]trim=start={start:.3}:end={end:.3},setpts=PTS-STARTPTS,{orig_scale}fps={orig_fps:.4},setsar={sar},format=yuv420p[bg];[bg][fg]overlay=shortest=1:format=yuv420,format=yuv420p[ved];",
            (f64::from(even_h) / 160.0).max(2.0)
        )
    } else {
        format!("{edited},format=yuv420p[ved];")
    });
    concat_inputs.push_str("[ved]");
    n_segs += 1;
    if has_after {
        filter.push_str(&format!("[0:v]trim=start={end:.3},setpts=PTS-STARTPTS,{orig_scale}fps={orig_fps:.4},setsar={sar},format=yuv420p[vpost];"));
        concat_inputs.push_str("[vpost]");
        n_segs += 1;
    }
    filter.push_str(&format!("{concat_inputs}concat=n={n_segs}:v=1:a=0[vout]"));

    let mut v: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"].map(String::from).into();
    if progress {
        v.extend(["-progress".into(), "pipe:1".into()]);
    }
    v.extend(["-i".into(), original.display().to_string(), "-i".into(), edited_clip.display().to_string()]);
    if let Some(mask) = mask {
        v.extend(mask_input(mask, &format!("{orig_fps:.4}"), duration));
    }
    v.extend(["-filter_complex".into(), filter]);
    v.extend(["-map", "[vout]", "-map", "0:a?"].map(String::from));
    match encoder {
        SpliceEncoder::Nvenc => v.extend(["-c:v", "h264_nvenc", "-preset", "p5", "-cq", "19", "-rc", "vbr", "-b:v", "0"].map(String::from)),
        SpliceEncoder::X264 => v.extend(["-c:v", "libx264", "-crf", "17", "-preset", "medium"].map(String::from)),
    }
    v.extend(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"].map(String::from));
    v.push(out.display().to_string());
    v
}

/// Extracts a single full-resolution PNG frame from `video` at `at_secs`, useful as a
/// Qwen-Image-2.1 edit target or Wan VACE reference image.
pub fn extract_frame(tools: &Tools, video: &Path, at_secs: f64, output: &Path) -> Result<()> {
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let partial = crate::job::partial_path(output);
    let out = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-ss", &format!("{:.3}", at_secs.max(0.0)), "-i"])
        .arg(video)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(&partial)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting FFmpeg")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&partial);
        bail!("FFmpeg could not extract frame: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    std::fs::rename(&partial, output).with_context(|| format!("renaming {} into place", partial.display()))
}

/// FFmpeg arguments that leave the last frame of `video`'s picture at `dst`, reading only from
/// `from` seconds on.
fn extract_last_frame_args(video: &Path, from: f64, dst: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"].map(String::from).into();
    if from > 0.0 {
        args.extend(["-ss".into(), format!("{from:.3}")]);
    }
    args.extend(["-i".into(), video.display().to_string()]);
    // Every frame is written over the one before, so the last one stays.
    args.extend(["-map", "0:v:0", "-fps_mode", "passthrough", "-update", "1"].map(String::from));
    args.push(dst.display().to_string());
    args
}

/// Extracts the exact final decoded frame of `video` as a full-resolution PNG at `output`.
///
/// Used by seamless clip extension and multi-shot storyboards. The sound may go on after the
/// picture ends, so it looks further back until there is a frame.
pub fn extract_last_frame(tools: &Tools, video: &Path, output: &Path) -> Result<()> {
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let duration = crate::media::Media::probe(tools, video).ok().and_then(|m| m.duration).unwrap_or(0.0);
    let partial = crate::job::partial_path(output);
    let mut said = String::new();
    for back in [0.12, 1.0, 5.0, f64::INFINITY] {
        let _ = std::fs::remove_file(&partial);
        let out = tools
            .ffmpeg()
            .args(extract_last_frame_args(video, (duration - back).max(0.0), &partial))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("starting FFmpeg")?;
        if out.status.success() && partial.is_file() {
            return std::fs::rename(&partial, output).with_context(|| format!("renaming {} into place", partial.display()));
        }
        said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if back >= duration {
            break;
        }
    }
    let _ = std::fs::remove_file(&partial);
    // Never another frame instead: the next shot would start in the wrong place.
    bail!("Couldn't read the last frame of {}: {said}", video.display());
}

/// Finished AI video edit clip.
#[derive(Debug, Clone)]
pub struct EditedVideo {
    pub path: PathBuf,
    pub backend_label: String,
    pub start: f64,
    pub duration: f64,
    pub warning: Option<String>,
}

fn run_on_server(
    server: &mut Server,
    tools: &Tools,
    backend: &V2vBackend,
    (video, src_size, total_dur): (&Path, (u32, u32), Option<f64>),
    choices: &Choices,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<EditedVideo> {
    if choices.prompt.trim().is_empty() {
        bail!("Enter an edit prompt first.");
    }
    let (start, duration) = clip_window(choices.start, choices.duration, total_dur);
    let size = animate::target_size(src_size.0, src_size.1, choices.resolution.short_side(), backend.spatial_step());
    let length = frame_count_f64(duration, backend.fps());

    let stamp = comfy::stamp();
    let mut temp = TempFiles::new();
    let clip_name = format!("v2v-in-{stamp}.mp4");
    let clip_path = server.input_dir().join(&clip_name);
    temp.push(clip_path.clone());
    report(Progress { stage: "Preparing video clip".into(), ..Progress::default() });
    let out = tools
        .ffmpeg()
        .args(prepare_clip_args(video, start, duration, size, backend.fps(), length, &clip_path))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not prepare clip: {}", String::from_utf8_lossy(&out.stderr).trim());
    }

    let ref_name = if let Some(ref_path) = &choices.ref_image
        && backend.supports_vace_controls()
    {
        let n = format!("v2v-ref-{stamp}.png");
        let p = server.input_dir().join(&n);
        temp.push(p.clone());
        comfy::prepare_png(tools, ref_path, &p, None, None, false)?;
        Some(n)
    } else {
        None
    };
    let mask_name = if let Some(mask_path) = &choices.mask
        && backend.supports_vace_controls()
    {
        let moving = crate::track::moves(mask_path);
        let n = format!("v2v-mask-{stamp}.{}", if moving { "mp4" } else { "png" });
        let p = server.input_dir().join(&n);
        temp.push(p.clone());
        if moving {
            let out = tools.ffmpeg().args(prepare_clip_args(mask_path, 0.0, duration + 1.0, size, backend.fps(), length, &p)).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
            if !out.status.success() {
                bail!("FFmpeg could not prepare the mask: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
        } else {
            comfy::prepare_png(tools, mask_path, &p, Some(size), None, false)?;
        }
        Some(n)
    } else {
        None
    };

    let prefix = format!("v2v-out-{stamp}");
    let wf = workflow(backend, (Some(&clip_name), ref_name.as_deref(), mask_name.as_deref()), size, length, choices, &prefix);
    let mut res = server.submit_and_wait(backend.id(), wf, "Loading Wan 2.2 VACE model", "Editing video", cancel, report)?;
    // Outside the mask the clip stays as it was.
    if let Some(mask) = &mask_name {
        let kept = res.path.with_extension("kept.mp4");
        let args = keep_outside_args(&clip_path, &res.path, &server.input_dir().join(mask), backend.fps(), duration, &kept);
        let out = tools.ffmpeg().args(args).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
        let _ = std::fs::remove_file(&res.path);
        if !out.status.success() {
            bail!("FFmpeg could not put the edit in place: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        res.path = kept;
    }
    let warning = comfy::lora_warning(choices.lora.as_ref(), res.lora_misses);
    Ok(EditedVideo { path: res.path, backend_label: backend.label().to_string(), start, duration, warning })
}

/// Runs AI Video Editing on `video` via the shared ComfyUI server and preserves trimmed audio.
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, video: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<EditedVideo> {
    let inv = comfy.v2v_inventory();
    let backend = inv
        .pick(choices.model_override.as_deref().or(choices.backend_id.as_deref()))
        .with_context(|| format!("AI video editing models missing in {}: {}", comfy.models.display(), inv.missing.join("; ")))?
        .clone();
    comfy::check_lora(comfy, choices.lora.as_ref())?;
    if let Some(r) = &choices.ref_image
        && !r.is_file()
    {
        bail!("Reference image {} does not exist.", r.display());
    }
    if let Some(m) = &choices.mask
        && !m.is_file()
    {
        bail!("Mask image {} does not exist.", m.display());
    }
    let media = crate::media::Media::probe(tools, video)?;
    let src_size = (media.video.width, media.video.height);
    let has_audio = !media.audio.is_empty();
    let mut edited = with_server(comfy, scratch, cancel, report, |server, report| {
        run_on_server(server, tools, &backend, (video, src_size, media.duration), choices, cancel, report)
    })?;

    if has_audio {
        report(Progress { stage: "Preserving audio".into(), fraction: Some(1.0), ..Progress::default() });
        let muxed = edited.path.with_extension("audio.mp4");
        let out = tools
            .ffmpeg()
            .args(mux_audio_args(&edited.path, video, edited.start, edited.duration, &muxed))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("starting FFmpeg")?;
        if out.status.success() && muxed.is_file() {
            let _ = std::fs::remove_file(&edited.path);
            edited.path = muxed;
        } else {
            let _ = std::fs::remove_file(&muxed);
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = if detail.is_empty() {
                "Could not preserve the original audio on the edited clip; saved without sound.".to_string()
            } else {
                format!("Could not preserve the original audio on the edited clip ({detail}); saved without sound.")
            };
            tracing::warn!("{msg}");
            edited.warning = Some(match edited.warning.take() {
                Some(prev) => format!("{prev} {msg}"),
                None => msg,
            });
        }
    }
    Ok(edited)
}

pub(crate) fn has_h264_nvenc(tools: &Tools) -> bool {
    static NVENC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NVENC.get_or_init(|| {
        tools
            .ffmpeg()
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=256x256:r=16:d=0.2", "-frames:v", "2", "-pix_fmt", "yuv420p", "-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Splices an edited short clip back into `original` at `[start, start+duration]`, writing
/// atomically to `output` with cancellation, live progress, and `h264_nvenc` acceleration when
/// available (falling back to `libx264`).
#[allow(clippy::too_many_arguments)]
pub fn splice_with_progress(
    tools: &Tools,
    original: &Path,
    edited_clip: &Path,
    (start, duration): (f64, f64),
    mask: Option<&Path>,
    output: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<()> {
    let media = crate::media::Media::probe(tools, original)?;
    let total = media.duration.context("cannot splice into a video without known duration")?;
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let fps = if media.video.fps.is_finite() && (1.0..=120.0).contains(&media.video.fps) { media.video.fps } else { 30.0 };
    let total_frames = Some((total * fps).round().max(1.0) as u64);
    let partial = crate::job::partial_path(output);
    let video_info = ((media.video.width.max(2) & !1, media.video.height.max(2) & !1), fps, total);
    let sar = media.video.pixel_aspect.as_deref();

    let run_encode = |encoder: SpliceEncoder, report: &mut dyn FnMut(Progress)| -> Result<()> {
        let args = splice_args_with_encoder(original, edited_clip, (start, duration), video_info, sar, mask, encoder, true, &partial);
        crate::job::ffmpeg(tools.ffmpeg().args(args), "Putting the clip back", total_frames, cancel, report)
    };

    let res = if has_h264_nvenc(tools) {
        match run_encode(SpliceEncoder::Nvenc, report) {
            Ok(()) => Ok(()),
            Err(e) if e.is::<crate::job::Cancelled>() => Err(e),
            Err(e) => {
                tracing::warn!("h264_nvenc splice failed ({e:#}); falling back to libx264");
                let _ = std::fs::remove_file(&partial);
                run_encode(SpliceEncoder::X264, report)
            }
        }
    } else {
        run_encode(SpliceEncoder::X264, report)
    };
    if let Err(e) = res {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, output).with_context(|| format!("renaming {} into place", partial.display()))
}

/// Splices an edited short clip back into `original` at `[start, start+duration]`, writing
/// atomically to `output`.
pub fn splice(tools: &Tools, original: &Path, edited_clip: &Path, (start, duration): (f64, f64), mask: Option<&Path>, output: &Path) -> Result<()> {
    splice_with_progress(tools, original, edited_clip, (start, duration), mask, output, &Cancel::default(), &mut |_| {})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_window_clamps_to_guardrail_and_video_bounds() {
        assert_eq!(clip_window(-2.0, 10.0, Some(30.0)), (0.0, 5.0));
        assert_eq!(clip_window(28.0, 4.0, Some(30.0)), (28.0, 2.0));
        assert_eq!(clip_window(29.8, 3.0, Some(30.0)), (27.0, 3.0));
        assert_eq!(clip_window(5.0, 0.2, Some(30.0)), (5.0, 1.0));
    }

    #[test]
    fn discovers_vace_14b_and_lucy_edit_backends() {
        let diff = vec![
            "wan2.2_fun_vace_high_noise_14B_fp8_scaled.safetensors".into(),
            "wan2.2_fun_vace_low_noise_14B_fp8_scaled.safetensors".into(),
            "lucy-edit-1.1-dev-cui-fp16.safetensors".into(),
            "wan2.2_i2v_high_noise_14B_fp8_scaled.safetensors".into(),
        ];
        let te = vec!["umt5_xxl_fp8_e4m3fn_scaled.safetensors".into()];
        let vaes = vec!["wan_2.1_vae.safetensors".into(), "wan2.2_vae.safetensors".into()];
        let loras = vec![
            "Wan2.2_LightX2V_high_n54vv.safetensors".into(),
            "Wan2.2_LightX2V_low_n54vv.safetensors".into(),
        ];
        let inv = discover_from_lists(&diff, &te, &vaes, &loras, true);
        assert_eq!(inv.backends.len(), 2);
        assert!(matches!(&inv.backends[0], V2vBackend::WanVace14B { high_lightning: Some(_), low_lightning: Some(_), .. }));
        assert!(matches!(&inv.backends[1], V2vBackend::LucyEdit5B { .. }));

        // Without Lucy custom node, only VACE 14B is offered.
        let inv_stock = discover_from_lists(&diff, &te, &vaes, &loras, false);
        assert_eq!(inv_stock.backends.len(), 1);
    }

    #[test]
    fn vace_14b_workflow_wires_control_video_ref_mask_lightning_and_trim_latent() {
        let backend = V2vBackend::WanVace14B {
            id: "vace".into(),
            label: "Wan 2.2 VACE".into(),
            high_model: "vace_high.safetensors".into(),
            low_model: "vace_low.safetensors".into(),
            vae: "wan_2.1_vae.safetensors".into(),
            text_encoder: "umt5.safetensors".into(),
            high_lightning: Some("light_high.safetensors".into()),
            low_lightning: Some("light_low.safetensors".into()),
        };
        let c = Choices {
            prompt: "make it rainy cyberpunk night".into(),
            quality: Quality::Fast,
            strength: 0.85,
            lora: Some(Lora { name: "style.safetensors".into(), strength: 0.7 }),
            ..Choices::default()
        };
        let w = workflow(&backend, (Some("in.mp4"), Some("ref.png"), Some("mask.png")), (848, 480), 49, &c, "v2v-1");
        assert_eq!(w["5"]["class_type"], "LoadVideo");
        assert_eq!(w["6"]["class_type"], "GetVideoComponents");
        assert_eq!(w["9"]["class_type"], "WanVaceToVideo");
        assert_eq!(w["9"]["inputs"]["control_video"], json!(["35", 0]));
        assert_eq!(w["9"]["inputs"]["reference_image"], json!(["30", 0]));
        assert_eq!(w["9"]["inputs"]["control_masks"], json!(["32", 0]));
        assert_eq!((&w["32"]["inputs"]["image"], &w["33"]["inputs"]["amount"]), (&json!(["33", 0]), &json!(49)));
        // Both samplers start from the clip; the reference picture stands in for a first frame.
        assert_eq!((&w["12"]["inputs"]["latent_image"], &w["13"]["inputs"]["latent_image"]), (&json!(["41", 0]), &json!(["43", 0])));
        assert_eq!((&w["41"]["inputs"]["samples"], &w["43"]["inputs"]["samples"]), (&json!(["39", 0]), &json!(["12", 0])));
        assert_eq!(w["32"]["class_type"], "ImageToMask");
        assert_eq!(w["12"]["inputs"]["steps"], 4);
        assert_eq!(w["14"]["class_type"], "TrimVideoLatent");
        assert_eq!(w["14"]["inputs"]["trim_amount"], json!(["9", 3]));
        assert_eq!(w["17"]["class_type"], "SaveVideo");
        assert!(w["17"]["inputs"].get("codec").is_none());
    }

    #[test]
    fn a_mask_that_moves_is_used_frame_by_frame() {
        let s = String::from;
        let b = V2vBackend::WanVace14B {
            id: s("v"), label: s("V"), high_model: s("h"), low_model: s("l"), vae: s("vae"), text_encoder: s("t"), high_lightning: Some(s("hl")), low_lightning: Some(s("ll")),
        };
        let c = Choices { prompt: "a red coat".into(), ..Default::default() };
        let w = workflow(&b, (Some("in.mp4"), None, Some("m.mp4")), (848, 480), 49, &c, "p");
        assert_eq!((&w["31"]["class_type"], &w["33"]["class_type"], &w["40"]["inputs"]["image"]), (&json!("LoadVideo"), &json!("GetVideoComponents"), &json!(["33", 0])));
        // A reference picture is one more frame at the start, which the mask needs too.
        let w = workflow(&b, (Some("in.mp4"), Some("r.png"), Some("m.mp4")), (848, 480), 49, &c, "p");
        assert_eq!((&w["40"]["inputs"]["image"], &w["45"]["inputs"]["amount"]), (&json!(["46", 0]), &json!(4)));
        let still = workflow(&b, (Some("in.mp4"), None, Some("m.png")), (848, 480), 49, &c, "p");
        assert_eq!((&still["31"]["class_type"], &still["33"]["inputs"]["amount"]), (&json!("LoadImage"), &json!(49)));

        let of = |mask: &str| splice_args(Path::new("a.mkv"), Path::new("ed.mp4"), (10.0, 3.0), ((1920, 1080), 30.0, 25.0), None, Some(Path::new(mask)), Path::new("o.mp4")).join(" ");
        assert!(!of("m.mp4").contains("-loop") && of("m.mp4").contains("fps=30.0000,setpts=PTS-STARTPTS,tpad"));
        assert!(of("m.png").contains("-loop 1"));
        assert!(!keep_outside_args(Path::new("a"), Path::new("b"), Path::new("m.mp4"), 16.0, 3.0, Path::new("o")).contains(&"-loop".to_string()));
    }

    #[test]
    fn ffmpeg_pre_trim_audio_mux_and_splice_builders_are_valid() {
        let prep = prepare_clip_args(Path::new("a.mkv"), 10.0, 3.0, (848, 480), 16.0, 49, Path::new("in.mp4")).join(" ");
        assert!(prep.contains("-ss 10.000 -t 3.000"));
        assert!(prep.contains("fps=16"));

        let mux = mux_audio_args(Path::new("ed.mp4"), Path::new("a.mkv"), 10.0, 3.0, Path::new("out.mp4")).join(" ");
        assert!(mux.contains("-map 0:v:0 -map 1:a:0?"));

        let sp = splice_args(Path::new("a.mkv"), Path::new("ed.mp4"), (10.0, 3.0), ((1920, 1080), 30.0, 25.0), None, None, Path::new("sp.mp4")).join(" ");
        assert!(sp.contains("concat=n=3:v=1:a=0[vout]"), "{sp}");
        assert!(sp.contains("-map 0:a?"));
        assert_eq!(sp.matches("setsar=1,").count(), 3, "{sp}");
        let dvd = splice_args(Path::new("a.mkv"), Path::new("ed.mp4"), (10.0, 3.0), ((720, 480), 30.0, 25.0), Some("8/9"), None, Path::new("sp.mp4")).join(" ");
        assert_eq!(dvd.matches("setsar=8/9,").count(), 3, "{dvd}");

        // With a mask, only what is under it comes from the edited clip.
        let part = splice_args(Path::new("a.mkv"), Path::new("ed.mp4"), (10.0, 3.0), ((1920, 1080), 30.0, 25.0), None, Some(Path::new("m.png")), Path::new("sp.mp4")).join(" ");
        assert!(part.contains("-i m.png") && part.contains("[bg][fg]overlay=shortest=1") && part.contains("trim=start=10.000:end=13.000") && part.contains("trim=duration=3.000"), "{part}");
        let sp_start = splice_args(Path::new("a.mkv"), Path::new("ed.mp4"), (0.0, 3.0), ((1920, 1080), 30.0, 10.0), None, None, Path::new("sp.mp4")).join(" ");
        assert!(sp_start.contains("concat=n=2:v=1:a=0[vout]"), "{sp_start}");

        let nvenc = splice_args_with_encoder(Path::new("a.mkv"), Path::new("ed.mp4"), (10.0, 3.0), ((1920, 1080), 30.0, 25.0), None, None, SpliceEncoder::Nvenc, true, Path::new("sp.mp4")).join(" ");
        assert!(nvenc.contains("-progress pipe:1") && nvenc.contains("-c:v h264_nvenc"), "{nvenc}");

        // Odd source dimensions round down to even and unbounded VFR fps falls back to 30.0.
        let odd_vfr = splice_args(Path::new("a.mkv"), Path::new("ed.mp4"), (10.0, 3.0), ((853, 481), 1000.0, 25.0), None, None, Path::new("sp.mp4")).join(" ");
        assert!(odd_vfr.contains("scale=852:480:flags=lanczos") && odd_vfr.contains("fps=30.0000"), "{odd_vfr}");
    }

    #[test]
    fn the_last_frame_is_the_one_that_stays() {
        let args = extract_last_frame_args(Path::new("clip.mp4"), 2.88, Path::new("last.png")).join(" ");
        assert!(args.ends_with("-ss 2.880 -i clip.mp4 -map 0:v:0 -fps_mode passthrough -update 1 last.png"), "{args}");
        assert!(!extract_last_frame_args(Path::new("clip.mp4"), 0.0, Path::new("last.png")).contains(&"-ss".to_string()));
    }

    /// For real, as options come and go with FFmpeg's versions: takes the last frame of clips and
    /// joins shots. `UPSCALER_RELEASE=<folder with ffmpeg.exe> cargo test --lib
    /// takes_last_frames_and_joins_shots -- --ignored`
    #[test]
    #[ignore]
    fn takes_last_frames_and_joins_shots() {
        let release = std::env::var_os("UPSCALER_RELEASE").map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release"), PathBuf::from);
        let config = crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() };
        let tools = Tools::find(&config).unwrap();
        let dir = std::env::temp_dir().join(format!("upscaler-last-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Grey that gets brighter by 4 with every frame, so a frame says which one it is.
        let make = |name: &str, frames: u32, sound: Option<&str>| {
            let file = dir.join(name);
            let mut cmd = tools.ffmpeg();
            cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=black:s=832x480:r=16,format=yuv420p,geq=lum=20+4*N:cb=128:cr=128"]);
            if let Some(secs) = sound {
                cmd.args(["-f", "lavfi", "-t", secs, "-i", "sine", "-c:a", "aac"]);
            }
            assert!(cmd.args(["-frames:v", &frames.to_string(), "-c:v", "libx264", "-crf", "5"]).arg(&file).status().unwrap().success());
            file
        };
        let grey = |file: &Path, frame: u32| -> i32 {
            let vf = format!("select=eq(n\\,{frame}),scale=1:1:in_range=limited:out_range=limited,format=gray");
            let out = tools.ffmpeg().args(["-hide_banner", "-loglevel", "error", "-i"]).arg(file).args(["-vf", &vf, "-frames:v", "1", "-f", "rawvideo", "-"]).output().unwrap();
            i32::from(*out.stdout.first().unwrap_or_else(|| panic!("{}: no frame {frame}: {}", file.display(), String::from_utf8_lossy(&out.stderr))))
        };
        let clips = [make("silent.mp4", 48, None), make("sound.mp4", 48, Some("3")), make("longer sound.mp4", 48, Some("3.6")), make("much longer sound.mp4", 48, Some("9")), make("short.mp4", 2, None)];
        for clip in &clips {
            let last = dir.join("last.png");
            extract_last_frame(&tools, clip, &last).unwrap();
            let (n, first) = (if clip.ends_with("short.mp4") { 1 } else { 47 }, grey(clip, 0));
            let (want, got) = (grey(clip, n), grey(&last, 0));
            assert!((want - got).abs() <= 3 && (n == 1 || got > first + 100), "{}: {got}, not {want} (the first is {first})", clip.display());
        }
        assert!(extract_last_frame(&tools, &dir.join("missing.mp4"), &dir.join("none.png")).is_err());

        // Three shots, the first with sound: the frame that starts the next one isn't shown twice.
        let out = dir.join("joined.mp4");
        let shots = [(clips[1].as_path(), false), (clips[0].as_path(), true), (clips[0].as_path(), true)];
        for nvenc in [false, has_h264_nvenc(&tools)] {
            let args = crate::studio::storyboard::join_shots_args(&shots, (832, 480), 16.0, true, 48.0 / 16.0 + 2.0 * 47.0 / 16.0, nvenc, &out);
            assert!(tools.ffmpeg().args(args).stdout(Stdio::null()).status().unwrap().success());
            let made = crate::media::Media::probe(&tools, &out).unwrap();
            assert!((made.duration.unwrap() - 142.0 / 16.0).abs() < 0.1 && made.audio.len() == 1, "{:?}", made.duration);
            // The second shot goes on with its second frame, right after the first shot's last.
            assert!((grey(&out, 47) - grey(&clips[1], 47)).abs() <= 4 && (grey(&out, 48) - grey(&clips[0], 1)).abs() <= 4);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Splices generated clips for real: `UPSCALER_RELEASE=<folder with ffmpeg.exe> cargo test
    /// --lib splices_at_every_size -- --ignored`
    #[test]
    #[ignore]
    fn splices_at_every_size() {
        let release = std::env::var_os("UPSCALER_RELEASE").map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release"), PathBuf::from);
        let config = crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() };
        let tools = Tools::find(&config).unwrap();
        let dir = std::env::temp_dir().join(format!("upscaler-splice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |vf: &str, secs: u32, out: &Path| {
            let args = ["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", vf, "-t", &secs.to_string(), "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"];
            assert!(tools.ffmpeg().args(args).arg(out).status().unwrap().success());
        };
        let clip = dir.join("clip.mp4");
        make("testsrc2=s=848x480:r=16", 3, &clip);
        for (size, sar) in [("1920x1080", "1"), ("1280x720", "1"), ("848x480", "1"), ("720x480", "8/9")] {
            let (original, out) = (dir.join("original.mkv"), dir.join("out.mp4"));
            make(&format!("testsrc2=s={size}:r=30,setsar={sar}"), 10, &original);
            splice(&tools, &original, &clip, (2.0, 3.0), None, &out).unwrap_or_else(|e| panic!("{size}: {e:#}"));
            let (a, b) = (crate::media::Media::probe(&tools, &original).unwrap(), crate::media::Media::probe(&tools, &out).unwrap());
            assert_eq!((a.video.width, a.video.height, a.video.pixel_aspect), (b.video.width, b.video.height, b.video.pixel_aspect), "{size}");
            assert!((b.duration.unwrap() - 10.0).abs() < 0.1, "{size}: {:?}", b.duration);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

}
