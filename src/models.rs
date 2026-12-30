//! Contextual model capability registry, pre-flight RAM gating, safe resumable downloader/updater,
//! and local ComfyUI model scanner.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::comfy::{self, Comfy, Fit, list_safetensors, safetensors_header};
use crate::face::RestorerKind;
use crate::job::{Cancel, Cancelled};
use crate::studio::store::Store;
use crate::tools::Tools;
use crate::vram::HIGH_RAM_MODEL_MIN_MB;

/// Functional slot in Cubiculum / Upscaler that hosts one or more interchangeable models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    ImageCreate,
    ImageEdit,
    VideoAnimate,
    VideoCreate,
    VideoEdit,
    PromptRewriter,
    Tracker,
    Finishing,
}

impl Slot {
    pub const ALL: [Slot; 8] = [
        Slot::ImageCreate,
        Slot::ImageEdit,
        Slot::VideoAnimate,
        Slot::VideoCreate,
        Slot::VideoEdit,
        Slot::PromptRewriter,
        Slot::Tracker,
        Slot::Finishing,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Slot::ImageCreate => "Image Create",
            Slot::ImageEdit => "Image Edit",
            Slot::VideoAnimate => "Video Animate",
            Slot::VideoCreate => "Video Create",
            Slot::VideoEdit => "Video Edit",
            Slot::PromptRewriter => "Prompt Rewriter",
            Slot::Tracker => "Object Tracker",
            Slot::Finishing => "Finishing & Upscaling",
        }
    }
}

/// Companion weight file required alongside a primary curated model (e.g. text encoder or VAE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CompanionFile {
    pub subfolder: &'static str,
    pub filename: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub size_mb: u64,
}

/// Curated, license-vetted model catalog entry (permissive/open weights only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ModelEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub slot: Slot,
    pub subfolder: &'static str,
    pub filename: &'static str,
    pub repo_id: &'static str,
    pub revision: &'static str,
    pub url: &'static str,
    pub sha256: Option<&'static str>,
    pub size_mb: u64,
    pub license: &'static str,
    pub min_free_ram_mb: Option<u64>,
    pub is_default: bool,
    pub blurb: &'static str,
}

/// Availability and pre-flight RAM eligibility status for a model on this PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ModelStatus {
    Installed,
    Available,
    RamInsufficient { need_mb: u64, have_mb: u64 },
}

/// Curated manifest of supported models across all contextual slots.
///
/// Only open/permissive models compatible with stock ComfyUI v0.40+ nodes or local ONNX Runtime
/// are listed here.
pub const CURATED: &[ModelEntry] = &[
    // --- Image Create ---
    ModelEntry {
        id: "qwen-2.1-turbo",
        label: "Qwen-Image-2.1 Turbo",
        slot: Slot::ImageCreate,
        subfolder: "diffusion_models",
        filename: crate::create::TURBO,
        repo_id: "Comfy-Org/Qwen-Image-2.1",
        revision: "aacf31a6d48e707f352ecba714cee0680da3479b",
        url: "https://huggingface.co/Comfy-Org/Qwen-Image-2.1/resolve/aacf31a6d48e707f352ecba714cee0680da3479b/diffusion_models/qwen_image_2.1_turbo_int8_convrot.safetensors",
        sha256: Some("8144a0182964aa8403ad6dbc011db837304167d235161b9aabaa8532e967314c"),
        size_mb: 7_257,
        license: "Qwen Research (Non-Commercial)",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Default fast image creator (8 steps, crisp typography and multi-reference support).",
    },
    ModelEntry {
        id: "qwen-2.1",
        label: "Qwen-Image-2.1",
        slot: Slot::ImageCreate,
        subfolder: "diffusion_models",
        filename: crate::edit::DIFFUSION_MODEL,
        repo_id: "Comfy-Org/Qwen-Image-2.1",
        revision: "aacf31a6d48e707f352ecba714cee0680da3479b",
        url: "https://huggingface.co/Comfy-Org/Qwen-Image-2.1/resolve/aacf31a6d48e707f352ecba714cee0680da3479b/diffusion_models/qwen_image_2.1_int8_convrot.safetensors",
        sha256: Some("cb74113cb03faecd79611b01fd7fd642f0aa60d6f0b95086abee214d75eaa57d"),
        size_mb: 7_257,
        license: "Qwen Research (Non-Commercial)",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Full-step Qwen-Image-2.1 for Best quality and custom LoRA compatibility.",
    },
    ModelEntry {
        id: "flux2-klein-4b",
        label: "FLUX.2 [klein] 4B",
        slot: Slot::ImageCreate,
        subfolder: "diffusion_models",
        filename: crate::edit::FLUX2_KLEIN_4B,
        repo_id: "black-forest-labs/FLUX.2-klein-base-4B",
        revision: "a3b4f4849157f664bdbc776fd7453c2783562f4d",
        url: "https://huggingface.co/black-forest-labs/FLUX.2-klein-base-4B/resolve/a3b4f4849157f664bdbc776fd7453c2783562f4d/flux-2-klein-base-4b.safetensors",
        sha256: Some("9c5fed22b76baea749d88fc2abe3ad53245e7b21a0d353a762665eea00043b92"),
        size_mb: 7_751,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Compact Apache-2.0 alternative with fast multi-reference generation via Qwen3-4B.",
    },
    ModelEntry {
        id: "flux2-klein-9b",
        label: "FLUX.2 [klein] 9B",
        slot: Slot::ImageCreate,
        subfolder: "diffusion_models",
        filename: crate::edit::FLUX2_KLEIN_9B,
        repo_id: "black-forest-labs/FLUX.2-klein-base-9B",
        revision: "8e4154e4c94c6eb08644d0761d404e1c28d325c2",
        url: "https://huggingface.co/black-forest-labs/FLUX.2-klein-base-9B/resolve/8e4154e4c94c6eb08644d0761d404e1c28d325c2/flux-2-klein-base-9b.safetensors",
        sha256: Some("4a54fad7f5f741b99eee217198daac20b8d8e515e2a1f5b064fd51cf074f95bd"),
        size_mb: 18_157,
        license: "FLUX.2 Non-Commercial",
        min_free_ram_mb: Some(HIGH_RAM_MODEL_MIN_MB),
        is_default: false,
        blurb: "Higher-capacity non-commercial FLUX.2 [klein] (requires >= 18 GB free system RAM).",
    },
    // --- Image Edit ---
    ModelEntry {
        id: "qwen-2.1",
        label: "Qwen-Image-2.1",
        slot: Slot::ImageEdit,
        subfolder: "diffusion_models",
        filename: crate::edit::DIFFUSION_MODEL,
        repo_id: "Comfy-Org/Qwen-Image-2.1",
        revision: "aacf31a6d48e707f352ecba714cee0680da3479b",
        url: "https://huggingface.co/Comfy-Org/Qwen-Image-2.1/resolve/aacf31a6d48e707f352ecba714cee0680da3479b/diffusion_models/qwen_image_2.1_int8_convrot.safetensors",
        sha256: Some("cb74113cb03faecd79611b01fd7fd642f0aa60d6f0b95086abee214d75eaa57d"),
        size_mb: 7_257,
        license: "Qwen Research (Non-Commercial)",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Default editor: 1–9 references with GPU prefix caching and localized mask crops.",
    },
    ModelEntry {
        id: "flux2-klein-4b",
        label: "FLUX.2 [klein] 4B",
        slot: Slot::ImageEdit,
        subfolder: "diffusion_models",
        filename: crate::edit::FLUX2_KLEIN_4B,
        repo_id: "black-forest-labs/FLUX.2-klein-base-4B",
        revision: "a3b4f4849157f664bdbc776fd7453c2783562f4d",
        url: "https://huggingface.co/black-forest-labs/FLUX.2-klein-base-4B/resolve/a3b4f4849157f664bdbc776fd7453c2783562f4d/flux-2-klein-base-4b.safetensors",
        sha256: Some("9c5fed22b76baea749d88fc2abe3ad53245e7b21a0d353a762665eea00043b92"),
        size_mb: 7_751,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Optional Apache-2.0 unmasked multi-reference edit swap with FluxKVCache.",
    },
    ModelEntry {
        id: "flux2-klein-9b",
        label: "FLUX.2 [klein] 9B",
        slot: Slot::ImageEdit,
        subfolder: "diffusion_models",
        filename: crate::edit::FLUX2_KLEIN_9B,
        repo_id: "black-forest-labs/FLUX.2-klein-base-9B",
        revision: "8e4154e4c94c6eb08644d0761d404e1c28d325c2",
        url: "https://huggingface.co/black-forest-labs/FLUX.2-klein-base-9B/resolve/8e4154e4c94c6eb08644d0761d404e1c28d325c2/flux-2-klein-base-9b.safetensors",
        sha256: Some("4a54fad7f5f741b99eee217198daac20b8d8e515e2a1f5b064fd51cf074f95bd"),
        size_mb: 18_157,
        license: "FLUX.2 Non-Commercial",
        min_free_ram_mb: Some(HIGH_RAM_MODEL_MIN_MB),
        is_default: false,
        blurb: "Higher-capacity non-commercial unmasked edit swap (requires >= 18 GB free system RAM).",
    },
    // --- Video Animate (optional curated alongside auto-discovered Wan 2.2 backends) ---
    ModelEntry {
        id: "ltx-2.3",
        label: "LTX-2 (19B)",
        slot: Slot::VideoAnimate,
        subfolder: "checkpoints",
        filename: "ltx-2-19b-dev.safetensors",
        repo_id: "Lightricks/LTX-2",
        revision: "64f65d09e0b76c96202b5bc09997673184cf9b5d",
        url: "https://huggingface.co/Lightricks/LTX-2/resolve/64f65d09e0b76c96202b5bc09997673184cf9b5d/ltx-2-19b-dev.safetensors",
        sha256: Some("4a51e70aad660e55648d6f0b8af15c8acaaffc06e2a4ae7c7cb01ede701981a8"),
        size_mb: 43_285,
        license: "LTX Open License",
        min_free_ram_mb: Some(HIGH_RAM_MODEL_MIN_MB),
        is_default: false,
        blurb: "Optional 24 fps stock ComfyUI LTX-Video I2V model (requires >= 18 GB free system RAM).",
    },
    // --- Video Create (optional curated alongside auto-discovered Wan VACE / TI2V-5B backends) ---
    ModelEntry {
        id: "ltx-2.3",
        label: "LTX-2 (19B)",
        slot: Slot::VideoCreate,
        subfolder: "checkpoints",
        filename: "ltx-2-19b-dev.safetensors",
        repo_id: "Lightricks/LTX-2",
        revision: "64f65d09e0b76c96202b5bc09997673184cf9b5d",
        url: "https://huggingface.co/Lightricks/LTX-2/resolve/64f65d09e0b76c96202b5bc09997673184cf9b5d/ltx-2-19b-dev.safetensors",
        sha256: Some("4a51e70aad660e55648d6f0b8af15c8acaaffc06e2a4ae7c7cb01ede701981a8"),
        size_mb: 43_285,
        license: "LTX Open License",
        min_free_ram_mb: Some(HIGH_RAM_MODEL_MIN_MB),
        is_default: false,
        blurb: "Optional 24 fps stock ComfyUI LTX-Video text-to-video model (requires >= 18 GB free system RAM).",
    },
    // --- Prompt Rewriter ---
    ModelEntry {
        id: "qwen3-4b-fast",
        label: "Qwen3 4B (Fast Rewriter)",
        slot: Slot::PromptRewriter,
        subfolder: "text_encoders",
        filename: crate::rewrite::FAST_MODEL,
        repo_id: "Comfy-Org/flux2-klein",
        revision: "5b3abca5c0dc1ecd4eaf3340868d09063fc1c965",
        url: "https://huggingface.co/Comfy-Org/flux2-klein/resolve/5b3abca5c0dc1ecd4eaf3340868d09063fc1c965/split_files/text_encoders/qwen_3_4b.safetensors",
        sha256: Some("6c671498573ac2f7a5501502ccce8d2b08ea6ca2f661c458e708f36b36edfc5a"),
        size_mb: 8_045,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Tier-1 Fast (< 2.5 s) text prompt expansion with thinking disabled; shared with FLUX.2 [klein].",
    },
    ModelEntry {
        id: "qwen3.5-9b-vl",
        label: "Qwen3.5 9B VL (Deep Rewriter)",
        slot: Slot::PromptRewriter,
        subfolder: "text_encoders",
        filename: crate::rewrite::MODEL,
        repo_id: "Comfy-Org/Qwen-Image-2.1",
        revision: "aacf31a6d48e707f352ecba714cee0680da3479b",
        url: "https://huggingface.co/Comfy-Org/Qwen-Image-2.1/resolve/aacf31a6d48e707f352ecba714cee0680da3479b/text_encoders/qwen3.5_9b_qwen_image_2.1_pe_i2i.int8_convrot.safetensors",
        sha256: Some("32707d01b427e488af252b95c551989aad59f9fec611a694f5db6bde7f0f1f6c"),
        size_mb: 9_471,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Tier-2 Deep vision-and-thinking rewriter that inspects the source and reference pictures.",
    },
    // --- Tracker ---
    ModelEntry {
        id: "sam3.1-multiplex",
        label: "SAM 3.1 Multiplex",
        slot: Slot::Tracker,
        subfolder: "checkpoints",
        filename: crate::track::MODEL,
        repo_id: "Comfy-Org/sam3.1",
        revision: "7bb8374780a725b4353ed31f3a9395c9742b5621",
        url: "https://huggingface.co/Comfy-Org/sam3.1/resolve/7bb8374780a725b4353ed31f3a9395c9742b5621/checkpoints/sam3.1_multiplex_fp16.safetensors",
        sha256: Some("9ba99c92703c2e8b4f47de2d34a539bb8e18923049e238b780d70dbe6368eb03"),
        size_mb: 1_746,
        license: "SAM License",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Tracks painted video masks frame-by-frame across moving subjects.",
    },
    // --- Finishing ---
    ModelEntry {
        id: "rife-v4.26",
        label: "RIFE v4.26 (Frame Smoothing)",
        slot: Slot::Finishing,
        subfolder: "frame_interpolation",
        filename: "rife_v4.26.safetensors",
        repo_id: "Comfy-Org/frame_interpolation",
        revision: "aa7009be4d1471ea0bac91d6fe4d7e4b637cbbfc",
        url: "https://huggingface.co/Comfy-Org/frame_interpolation/resolve/aa7009be4d1471ea0bac91d6fe4d7e4b637cbbfc/frame_interpolation/rife_v4.26.safetensors",
        sha256: Some("151874592c877740e5db11522f4514df569eeafb0a0fcb2696f16e9e8d317c94"),
        size_mb: 23,
        license: "MIT",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Doubles clip frame rate smoothly with scene-cut protection.",
    },
    ModelEntry {
        id: "span2x",
        label: "SPAN 2x (Fast Video Upscaler)",
        slot: Slot::Finishing,
        subfolder: "onnx",
        filename: "span2x-tensorrt.onnx",
        repo_id: "local/onnx",
        revision: "bundled",
        url: "",
        sha256: None,
        size_mb: 2,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Native 2x TensorRT-RTX / DirectML video upscaler.",
    },
    ModelEntry {
        id: "span4x",
        label: "SPAN 4x (Natural Upscaler)",
        slot: Slot::Finishing,
        subfolder: "onnx",
        filename: "span4x-tensorrt.onnx",
        repo_id: "local/onnx",
        revision: "bundled",
        url: "",
        sha256: None,
        size_mb: 2,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Default 4x Natural upscaler for video and pictures.",
    },
    ModelEntry {
        id: "x4plus",
        label: "Real-ESRGAN x4plus (Sharp)",
        slot: Slot::Finishing,
        subfolder: "onnx",
        filename: "realesrgan-x4plus.onnx",
        repo_id: "local/onnx",
        revision: "bundled",
        url: "",
        sha256: None,
        size_mb: 64,
        license: "BSD-3-Clause",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Sharp 4x restoration model for heavily compressed sources.",
    },
    ModelEntry {
        id: "yunet+gfpgan-1.4",
        label: "YuNet + GFPGAN 1.4 (Face Restore)",
        slot: Slot::Finishing,
        subfolder: "onnx",
        filename: crate::face::GFPGAN_FILE,
        repo_id: "facefusion/models-3.0.0",
        revision: "main",
        url: crate::face::GFPGAN_MODEL.url,
        sha256: Some(crate::face::GFPGAN_MODEL.sha256),
        size_mb: 325,
        license: "Apache-2.0",
        min_free_ram_mb: None,
        is_default: true,
        blurb: "Verified ONNX face detector and GFPGAN 1.4 restorer.",
    },
    ModelEntry {
        id: "codeformer",
        label: "CodeFormer (Face Restore)",
        slot: Slot::Finishing,
        subfolder: "onnx",
        filename: crate::face::CODEFORMER_FILE,
        repo_id: "local/onnx",
        revision: "manual",
        url: "",
        sha256: None,
        size_mb: 360,
        license: "S-Lab Non-Commercial",
        min_free_ram_mb: None,
        is_default: false,
        blurb: "Optional CodeFormer ONNX restorer when placed in models/.",
    },
];

/// Companion files required alongside FLUX.2 [klein] diffusion weights.
pub const FLUX2_COMPANIONS: &[CompanionFile] = &[
    CompanionFile {
        subfolder: "text_encoders",
        filename: crate::edit::FLUX2_TEXT_ENCODER,
        url: "https://huggingface.co/Comfy-Org/flux2-klein/resolve/5b3abca5c0dc1ecd4eaf3340868d09063fc1c965/split_files/text_encoders/qwen_3_4b.safetensors",
        sha256: "6c671498573ac2f7a5501502ccce8d2b08ea6ca2f661c458e708f36b36edfc5a",
        size_mb: 8_045,
    },
    CompanionFile {
        subfolder: "vae",
        filename: crate::edit::FLUX2_VAE,
        url: "https://huggingface.co/Comfy-Org/flux2-klein/resolve/5b3abca5c0dc1ecd4eaf3340868d09063fc1c965/split_files/vae/flux2-vae.safetensors",
        sha256: "868fe7b343cc8f3a19dbcfcafbc3d5f888802be3f89bd81b65b3621a066ce8f3",
        size_mb: 336,
    },
];

/// Companion files required alongside the Qwen-Image-2.1 diffusion weights.
pub const QWEN_COMPANIONS: &[CompanionFile] = &[
    CompanionFile {
        subfolder: "text_encoders",
        filename: crate::edit::TEXT_ENCODER,
        url: "https://huggingface.co/Comfy-Org/Qwen-Image-2.1/resolve/aacf31a6d48e707f352ecba714cee0680da3479b/text_encoders/qwen3vl_8b_int8_convrot.safetensors",
        sha256: "8bfd0f6e12abf2d2d697ecc888e5e90b0d6741d6708f05799f53afa560452e8f",
        size_mb: 9_351,
    },
    CompanionFile {
        subfolder: "vae",
        filename: crate::edit::VAE,
        url: "https://huggingface.co/Comfy-Org/Qwen-Image-2.1/resolve/aacf31a6d48e707f352ecba714cee0680da3479b/vae/qwen_image_2.1_vae_bf16.safetensors",
        sha256: "bb21f7473051e1ac368515dd3f2e15cd44d7a11748ee8823e1ddca3e4876b7c9",
        size_mb: 676,
    },
];

/// Returns the companion files needed alongside `entry_id`: its text encoder and VAE.
pub fn companion_files(entry_id: &str) -> &'static [CompanionFile] {
    match entry_id {
        "qwen-2.1" | "qwen-2.1-turbo" => QWEN_COMPANIONS,
        "flux2-klein-4b" | "flux2-klein-9b" => FLUX2_COMPANIONS,
        _ => &[],
    }
}

/// Finds a curated [`ModelEntry`] by `(slot, id)`.
pub fn find_curated(slot: Slot, id: &str) -> Option<&'static ModelEntry> {
    CURATED.iter().find(|e| e.slot == slot && e.id == id)
}

/// A model available in a contextual [`Slot`] (either curated or locally discovered).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotModel {
    pub id: String,
    pub label: String,
    pub slot: Slot,
    pub subfolder: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mb: Option<u64>,
    pub license: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_ram_mb: Option<u64>,
    pub is_default: bool,
    pub is_active: bool,
    pub discovered: bool,
    pub status: ModelStatus,
    pub blurb: String,
}

/// Complete contextual model inventory across all [`Slot`]s for this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub available_ram_mb: u64,
    pub total_ram_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comfyui_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comfyui_warning: Option<String>,
    pub models: Vec<SlotModel>,
}

impl Registry {
    /// Returns all models belonging to `slot`.
    pub fn for_slot(&self, slot: Slot) -> Vec<&SlotModel> {
        self.models.iter().filter(|m| m.slot == slot).collect()
    }

    /// Returns the active (pinned or default installed) model for `slot`, if any.
    pub fn active_for(&self, slot: Slot) -> Option<&SlotModel> {
        self.models.iter().find(|m| m.slot == slot && m.is_active)
    }

    /// Finds a specific model by `(slot, id)`.
    pub fn find(&self, slot: Slot, id: &str) -> Option<&SlotModel> {
        self.models.iter().find(|m| m.slot == slot && m.id == id)
    }
}

/// User-added custom model metadata saved in `%APPDATA%\Cubiculum\models.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomModel {
    pub id: String,
    pub label: String,
    pub slot: Slot,
    pub subfolder: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Persistent user model pins and custom entries in `%APPDATA%\Cubiculum\models.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelPrefs {
    pub pinned: BTreeMap<Slot, String>,
    pub custom_models: Vec<CustomModel>,
}

impl ModelPrefs {
    pub fn store() -> Option<Store> {
        crate::studio::data_dir().map(|d| Store::at(d.join("models.json")))
    }

    pub fn load() -> Result<Self> {
        Self::store().map_or_else(|| Ok(Self::default()), |s| s.read())
    }

    pub fn load_from(store: &Store) -> Result<Self> {
        store.read()
    }

    pub fn change(f: impl FnOnce(&mut Self)) -> Result<()> {
        Self::store().map_or(Ok(()), |s| s.change(f))
    }

    pub fn pin(slot: Slot, model_id: impl Into<String>) -> Result<()> {
        let id = model_id.into();
        Self::change(|p| {
            p.pinned.insert(slot, id);
        })
    }

    pub fn unpin(slot: Slot) -> Result<()> {
        Self::change(|p| {
            p.pinned.remove(&slot);
        })
    }
}

fn eval_status(installed: bool, min_free_ram_mb: Option<u64>, available_ram_mb: u64) -> ModelStatus {
    if let Some(need_mb) = min_free_ram_mb
        && available_ram_mb < need_mb
    {
        return ModelStatus::RamInsufficient { need_mb, have_mb: available_ram_mb };
    }
    if installed { ModelStatus::Installed } else { ModelStatus::Available }
}

fn curated_installed(entry: &ModelEntry, comfy: Option<&Comfy>, tools: Option<&Tools>) -> bool {
    match entry.id {
        "qwen-2.1-turbo" => comfy.is_some_and(Comfy::has_turbo),
        "qwen-2.1" => comfy.is_some_and(|c| c.missing().is_empty()),
        "flux2-klein-4b" | "flux2-klein-9b" => comfy.is_some_and(|c| c.find_flux2(entry.id).is_some()),
        "ltx-2.3" => comfy.is_some_and(|c| c.find_ltx().is_some()),
        "qwen3-4b-fast" => comfy.is_some_and(|c| crate::rewrite::available_tier(c, crate::rewrite::Tier::Fast)),
        "qwen3.5-9b-vl" => comfy.is_some_and(|c| crate::rewrite::available_tier(c, crate::rewrite::Tier::Deep)),
        "sam3.1-multiplex" => comfy.is_some_and(crate::track::available),
        "rife-v4.26" => comfy.is_some_and(|c| {
            [&c.models, &c.root.join("models")]
                .into_iter()
                .any(|m| list_safetensors(&m.join("frame_interpolation")).iter().any(|f| f.to_ascii_lowercase().starts_with("rife")))
        }),
        "span2x" => tools.is_some_and(|t| t.span2x.is_some()),
        "span4x" => tools.is_some_and(|t| t.span4x.is_some() || t.span4x_rgb.is_some()),
        "x4plus" => tools.is_some_and(|t| t.x4plus.is_some()),
        "yunet+gfpgan-1.4" => tools.is_some_and(|t| t.face.as_ref().is_some_and(|f| f.kind == RestorerKind::Gfpgan14)),
        "codeformer" => tools.is_some_and(|t| t.face.as_ref().is_some_and(|f| f.kind == RestorerKind::CodeFormer)),
        _ => comfy.is_some_and(|c| c.models.join(entry.subfolder).join(entry.filename).is_file()),
    }
}

/// Builds the full contextual model [`Registry`] for this PC, combining curated models,
/// auto-discovered local Wan 2.2 / VACE / Lucy Edit checkpoints, RAM eligibility, and user pins.
pub fn inventory(comfy: Option<&Comfy>, tools: Option<&Tools>) -> Registry {
    let available_ram_mb = crate::vram::available_ram_mb();
    let total_ram_mb = crate::vram::total_ram_mb();
    let prefs = ModelPrefs::load().unwrap_or_default();
    inventory_with_ram(comfy, tools, available_ram_mb, total_ram_mb, &prefs)
}

/// Pure, testable variant of [`inventory`] with explicit RAM readings and preferences.
pub fn inventory_with_ram(
    comfy: Option<&Comfy>,
    tools: Option<&Tools>,
    available_ram_mb: u64,
    total_ram_mb: u64,
    prefs: &ModelPrefs,
) -> Registry {
    let mut models = Vec::new();

    // 1. Dynamically discovered Wan 2.2 / community single-file video models first so zero
    //    existing user-installed checkpoints ever disappear.
    if let Some(c) = comfy {
        let wan_inv = c.wan_inventory();
        for (idx, backend) in wan_inv.backends.iter().enumerate() {
            models.push(SlotModel {
                id: backend.id().to_string(),
                label: backend.label().to_string(),
                slot: Slot::VideoAnimate,
                subfolder: "diffusion_models".into(),
                filename: backend.primary_diffusion_model().to_string(),
                repo_id: None,
                revision: None,
                url: None,
                sha256: None,
                size_mb: None,
                license: "Local / Community".into(),
                min_free_ram_mb: None,
                is_default: idx == 0,
                is_active: false,
                discovered: true,
                status: ModelStatus::Installed,
                blurb: "Auto-discovered Wan 2.2 I2V backend installed in ComfyUI.".into(),
            });
        }

        let clip_models = c.clip_models();
        for (idx, cm) in clip_models.iter().enumerate() {
            models.push(SlotModel {
                id: cm.id().to_string(),
                label: cm.label().to_string(),
                slot: Slot::VideoCreate,
                subfolder: "diffusion_models".into(),
                filename: cm.diffusion_model().to_string(),
                repo_id: None,
                revision: None,
                url: None,
                sha256: None,
                size_mb: None,
                license: "Local / Community".into(),
                min_free_ram_mb: None,
                is_default: idx == 0,
                is_active: false,
                discovered: true,
                status: ModelStatus::Installed,
                blurb: "Auto-discovered text-to-video backend installed in ComfyUI.".into(),
            });
        }

        let v2v_inv = c.v2v_inventory();
        for (idx, backend) in v2v_inv.backends.iter().enumerate() {
            models.push(SlotModel {
                id: backend.id().to_string(),
                label: backend.label().to_string(),
                slot: Slot::VideoEdit,
                subfolder: "diffusion_models".into(),
                filename: backend.primary_diffusion_model().to_string(),
                repo_id: None,
                revision: None,
                url: None,
                sha256: None,
                size_mb: None,
                license: "Local / Community".into(),
                min_free_ram_mb: None,
                is_default: idx == 0,
                is_active: false,
                discovered: true,
                status: ModelStatus::Installed,
                blurb: "Auto-discovered video editing backend (Wan 2.2 Fun VACE / Lucy Edit).".into(),
            });
        }
    }

    // 2. Curated catalog entries across all contextual slots.
    for entry in CURATED {
        let installed = curated_installed(entry, comfy, tools);
        let status = eval_status(installed, entry.min_free_ram_mb, available_ram_mb);
        models.push(SlotModel {
            id: entry.id.to_string(),
            label: entry.label.to_string(),
            slot: entry.slot,
            subfolder: entry.subfolder.to_string(),
            filename: entry.filename.to_string(),
            repo_id: (!entry.repo_id.is_empty()).then(|| entry.repo_id.to_string()),
            revision: (!entry.revision.is_empty()).then(|| entry.revision.to_string()),
            url: (!entry.url.is_empty()).then(|| entry.url.to_string()),
            sha256: entry.sha256.map(str::to_string),
            size_mb: Some(entry.size_mb),
            license: entry.license.to_string(),
            min_free_ram_mb: entry.min_free_ram_mb,
            is_default: entry.is_default,
            is_active: false,
            discovered: false,
            status,
            blurb: entry.blurb.to_string(),
        });
    }

    // 3. Fallback VideoEdit curated hint when no local VACE / Lucy Edit backend is installed.
    if !models.iter().any(|m| m.slot == Slot::VideoEdit) {
        models.push(SlotModel {
            id: "wan2.2-fun-vace-14b".into(),
            label: "Wan 2.2 Fun VACE 14B".into(),
            slot: Slot::VideoEdit,
            subfolder: "diffusion_models".into(),
            filename: "wan2.2_fun_vace_high_noise_14B_fp8_scaled.safetensors".into(),
            repo_id: Some("Comfy-Org/Wan_2.2_ComfyUI_Repackaged".into()),
            revision: Some("main".into()),
            url: None,
            sha256: None,
            size_mb: Some(14_300),
            license: "Apache-2.0".into(),
            min_free_ram_mb: None,
            is_default: true,
            is_active: false,
            discovered: false,
            status: ModelStatus::Available,
            blurb: "Stock ComfyUI video-to-video editing with reference anchoring and tracked masks.".into(),
        });
    }

    // 4. User-registered custom models from `%APPDATA%\Cubiculum\models.json`.
    for custom in &prefs.custom_models {
        if models.iter().any(|m| m.slot == custom.slot && m.id == custom.id) {
            continue;
        }
        let installed = comfy.is_some_and(|c| c.models.join(&custom.subfolder).join(&custom.filename).is_file());
        models.push(SlotModel {
            id: custom.id.clone(),
            label: custom.label.clone(),
            slot: custom.slot,
            subfolder: custom.subfolder.clone(),
            filename: custom.filename.clone(),
            repo_id: None,
            revision: None,
            url: custom.url.clone(),
            sha256: custom.sha256.clone(),
            size_mb: None,
            license: "User-Installed".into(),
            min_free_ram_mb: None,
            is_default: false,
            is_active: false,
            discovered: true,
            status: if installed { ModelStatus::Installed } else { ModelStatus::Available },
            blurb: "Custom model registered in models.json.".into(),
        });
    }

    // 5. Mark the active model per slot (user pin > installed default > first installed > curated default).
    for slot in Slot::ALL {
        let pin = prefs.pinned.get(&slot).map(String::as_str);
        let active_idx = pin
            .and_then(|id| models.iter().position(|m| m.slot == slot && m.id == id && m.status == ModelStatus::Installed))
            .or_else(|| models.iter().position(|m| m.slot == slot && m.is_default && m.status == ModelStatus::Installed))
            .or_else(|| models.iter().position(|m| m.slot == slot && m.status == ModelStatus::Installed))
            .or_else(|| models.iter().position(|m| m.slot == slot && m.is_default));
        if let Some(idx) = active_idx {
            models[idx].is_active = true;
        }
    }

    Registry {
        available_ram_mb,
        total_ram_mb,
        comfyui_version: comfy::detected_version(),
        comfyui_warning: comfy::version_warning(),
        models,
    }
}

// ---------------------------------------------------------------------------------------
// Local ComfyUI Model Scanner

/// One `.safetensors` file discovered in ComfyUI's `models/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedFile {
    pub relative_path: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recognized_id: Option<String>,
}

/// One LoRA file discovered in `models/loras/`, optionally matched against the active diffusion model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedLora {
    pub name: String,
    pub size_bytes: u64,
    pub fits: usize,
    pub layers: usize,
    pub usable: bool,
}

/// Snapshot of all local `.safetensors` files in ComfyUI's primary model folders.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalScan {
    pub diffusion_models: Vec<ScannedFile>,
    pub checkpoints: Vec<ScannedFile>,
    pub text_encoders: Vec<ScannedFile>,
    pub loras: Vec<ScannedLora>,
}

fn recognize_curated(subfolder: &str, rel: &str) -> Option<String> {
    let fname = Path::new(rel).file_name().and_then(|s| s.to_str()).unwrap_or(rel);
    CURATED
        .iter()
        .find(|e| e.subfolder == subfolder && e.filename.eq_ignore_ascii_case(fname))
        .map(|e| e.id.to_string())
}

fn scan_folder(base: &Path, subfolder: &str) -> Vec<ScannedFile> {
    let dir = base.join(subfolder);
    list_safetensors(&dir)
        .into_iter()
        .map(|relative_path| {
            let size_bytes = std::fs::metadata(dir.join(&relative_path)).map_or(0, |m| m.len());
            let recognized_id = recognize_curated(subfolder, &relative_path);
            ScannedFile { relative_path, size_bytes, recognized_id }
        })
        .collect()
}

/// Scans `diffusion_models/`, `checkpoints/`, `text_encoders/`, and `loras/` inside `comfy.models`,
/// computing [`comfy::lora_fit`] for every LoRA against `active_diffusion_file` (when provided).
pub fn scan_local(comfy: &Comfy, active_diffusion_file: Option<&str>) -> LocalScan {
    let diffusion_models = scan_folder(&comfy.models, "diffusion_models");
    let checkpoints = scan_folder(&comfy.models, "checkpoints");
    let text_encoders = scan_folder(&comfy.models, "text_encoders");

    let model_header = active_diffusion_file.and_then(|rel| {
        let diff_path = comfy.models.join("diffusion_models").join(rel);
        let ckpt_path = comfy.models.join("checkpoints").join(rel);
        let target = if diff_path.is_file() { diff_path } else { ckpt_path };
        safetensors_header(&target).ok()
    });

    let lora_dir = comfy.models.join("loras");
    let loras = list_safetensors(&lora_dir)
        .into_iter()
        .map(|name| {
            let path = lora_dir.join(&name);
            let size_bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
            let fit: Fit = match &model_header {
                Some(model) => safetensors_header(&path).map(|h| comfy::lora_fit(model, &h)).unwrap_or_default(),
                None => Fit::default(),
            };
            ScannedLora { name, size_bytes, fits: fit.fits, layers: fit.layers, usable: fit.usable() }
        })
        .collect();

    LocalScan { diffusion_models, checkpoints, text_encoders, loras }
}

// ---------------------------------------------------------------------------------------
// Safe Resumable Downloader / Updater

/// Live progress reported by [`download`] / [`download_to`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadProgress {
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub stage: String,
}

fn partial_path(dest: &Path) -> Result<PathBuf> {
    let name = dest.file_name().context("destination has no filename")?.to_string_lossy();
    Ok(dest.with_file_name(format!("{name}.partial")))
}

fn backup_path(dest: &Path) -> Result<PathBuf> {
    let name = dest.file_name().context("destination has no filename")?.to_string_lossy();
    Ok(dest.with_file_name(format!("{name}.bak")))
}

fn curl_command(work_dir: &Path) -> std::process::Command {
    #[cfg(windows)]
    {
        crate::ffmpeg::windows_tool("curl.exe", work_dir)
    }
    #[cfg(not(windows))]
    {
        let mut cmd = crate::tools::command(Path::new("curl"));
        cmd.current_dir(work_dir).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
        cmd
    }
}

/// The page of the model at `url`, when `curl` was told that it takes an account to get it.
fn refused<'a>(url: &'a str, said: &str) -> Option<&'a str> {
    let page = url.split_once("/resolve/")?.0;
    (said.contains("error: 401") || said.contains("error: 403")).then_some(page)
}

/// Safely downloads or updates `url` into `dest` using HTTP Range resume (`curl -C -`),
/// streaming SHA-256 (or `.safetensors` header) verification, active-inference guarding,
/// and optional `.bak` backup before atomic rename into place.
pub fn download_to(
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
    keep_backup: bool,
    cancel: &Cancel,
    report: &mut dyn FnMut(DownloadProgress),
) -> Result<PathBuf> {
    if url.trim().is_empty() {
        bail!("No download URL is configured for {}.", dest.display());
    }
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).context("destination has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let partial = partial_path(dest)?;
    let partial_name = partial.file_name().context("partial has no filename")?.to_string_lossy().into_owned();
    let display_name = dest.file_name().map_or_else(|| dest.display().to_string(), |n| n.to_string_lossy().into_owned());

    // Skip network transfer if `.partial` already matches a pinned SHA-256 (e.g. previous run died after download).
    let already_complete = expected_sha256
        .filter(|_| partial.is_file())
        .is_some_and(|want| crate::ffmpeg::checksum(&partial, cancel).is_ok_and(|got| got.eq_ignore_ascii_case(want)));

    if !already_complete {
        let mut curl = curl_command(parent);
        curl.args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto-redir",
            "=https",
            "--continue-at",
            "-",
            "--retry",
            "3",
            "--connect-timeout",
            "20",
            "--speed-limit",
            "1000",
            "--speed-time",
            "60",
        ]);
        #[cfg(windows)]
        curl.arg("--ssl-revoke-best-effort");
        curl.args(["--output", &partial_name, url]);

        report(DownloadProgress {
            bytes_done: std::fs::metadata(&partial).map_or(0, |m| m.len()),
            bytes_total: None,
            stage: format!("Downloading {display_name}"),
        });
        crate::ffmpeg::run(curl, cancel, &mut || {
            let bytes_done = std::fs::metadata(&partial).map_or(0, |m| m.len());
            report(DownloadProgress { bytes_done, bytes_total: None, stage: format!("Downloading {display_name}") });
        })
        .map_err(|e| match refused(url, &format!("{e:#}")) {
            Some(page) => e.context(format!(
                "{display_name} can only be downloaded after signing in. Accept its licence at {page}, download it there and put it in {}",
                parent.display()
            )),
            None => e.context(format!("downloading {display_name}")),
        })?;
    }

    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let final_size = std::fs::metadata(&partial).with_context(|| format!("reading {}", partial.display()))?.len();
    if final_size == 0 {
        let _ = std::fs::remove_file(&partial);
        bail!("Downloaded file {display_name} is empty.");
    }

    // Verify integrity before touching the live model file.
    report(DownloadProgress { bytes_done: final_size, bytes_total: Some(final_size), stage: format!("Verifying {display_name}") });
    if let Some(want) = expected_sha256 {
        let got = crate::ffmpeg::checksum(&partial, cancel)?;
        if !got.eq_ignore_ascii_case(want) {
            let _ = std::fs::remove_file(&partial);
            bail!("Checksum mismatch for {display_name}: expected {want}, got {got}. Removed corrupt partial download.");
        }
    } else if dest.extension().is_some_and(|e| e.eq_ignore_ascii_case("safetensors")) {
        let header = safetensors_header(&partial).inspect_err(|_| {
            let _ = std::fs::remove_file(&partial);
        })?;
        if header.is_empty() {
            let _ = std::fs::remove_file(&partial);
            bail!("Downloaded safetensors file {display_name} contains no tensors.");
        }
    }

    // Never swap a model weight file while ComfyUI or Upscaler inference is actively running.
    if crate::vram::is_busy() || comfy::working() {
        bail!("Cannot replace {display_name} while GPU inference is running. Wait for the active job to finish and retry (the verified partial download was kept).");
    }

    report(DownloadProgress { bytes_done: final_size, bytes_total: Some(final_size), stage: format!("Installing {display_name}") });
    let mut backed_up: Option<PathBuf> = None;
    if dest.exists() {
        if keep_backup {
            let bak = backup_path(dest)?;
            if bak.exists() {
                let _ = std::fs::remove_file(&bak);
            }
            crate::ffmpeg::move_into_place(dest, &bak)?;
            backed_up = Some(bak);
        } else {
            let _ = std::fs::remove_file(dest);
        }
    }

    if let Err(e) = crate::ffmpeg::move_into_place(&partial, dest) {
        if let Some(bak) = backed_up {
            let _ = crate::ffmpeg::move_into_place(&bak, dest);
        }
        return Err(e);
    }

    Ok(dest.to_path_buf())
}

/// Downloads or updates a curated [`ModelEntry`] into `comfy.models/<subfolder>/<filename>`.
pub fn download(
    comfy: &Comfy,
    entry: &ModelEntry,
    keep_backup: bool,
    cancel: &Cancel,
    report: &mut dyn FnMut(DownloadProgress),
) -> Result<PathBuf> {
    if let Some(need_mb) = entry.min_free_ram_mb {
        crate::vram::check_ram_for(entry.label, need_mb)?;
    }
    let dest = comfy.models.join(entry.subfolder).join(entry.filename);
    download_to(entry.url, &dest, entry.sha256, keep_backup, cancel, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("upscaler-models-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_safetensors(path: &Path, header: serde_json::Value, payload: &[u8]) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let header_str = header.to_string();
        let mut bytes = (header_str.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(header_str.as_bytes());
        bytes.extend_from_slice(payload);
        std::fs::write(path, bytes).unwrap();
    }

    fn fake_comfy(root: &Path) -> Comfy {
        let models = root.join("models");
        std::fs::create_dir_all(&models).unwrap();
        Comfy { root: root.to_path_buf(), python: root.join("python.exe"), models }
    }

    #[test]
    fn curated_manifest_excludes_prohibited_models_and_gates_high_ram() {
        for entry in CURATED {
            let text = format!("{} {} {} {}", entry.id, entry.label, entry.filename, entry.repo_id).to_ascii_lowercase();
            assert!(!text.contains("minimax") && !text.contains("hunyuan"), "prohibited model in CURATED: {}", entry.id);
        }
        assert_eq!(find_curated(Slot::ImageCreate, "flux2-klein-9b").unwrap().min_free_ram_mb, Some(HIGH_RAM_MODEL_MIN_MB));
        assert_eq!(find_curated(Slot::ImageEdit, "flux2-klein-9b").unwrap().min_free_ram_mb, Some(HIGH_RAM_MODEL_MIN_MB));
        assert_eq!(find_curated(Slot::VideoAnimate, "ltx-2.3").unwrap().min_free_ram_mb, Some(HIGH_RAM_MODEL_MIN_MB));
        assert_eq!(find_curated(Slot::VideoCreate, "ltx-2.3").unwrap().min_free_ram_mb, Some(HIGH_RAM_MODEL_MIN_MB));
        assert_eq!(companion_files("flux2-klein-4b").len(), 2);
    }

    #[test]
    fn downloads_are_pinned_and_come_with_what_they_need() {
        let pinned = |url: &str, sha256: &str, filename: &str, subfolder: &str| {
            let hex = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
            let (_, at) = url.split_once("/resolve/").unwrap();
            assert!(url.starts_with("https://huggingface.co/") && hex(at.split('/').next().unwrap(), 40), "{url}");
            assert!(url.ends_with(&format!("/{filename}")), "{url} isn't {filename}");
            assert!(hex(sha256, 64), "{url}");
            assert!(["diffusion_models", "text_encoders", "vae", "checkpoints", "frame_interpolation"].contains(&subfolder), "{url}");
        };
        for e in CURATED.iter().filter(|e| !e.url.is_empty()) {
            assert!(e.size_mb > 0 && e.sha256.is_some(), "{}", e.id);
            if e.url != crate::face::GFPGAN_MODEL.url {
                pinned(e.url, e.sha256.unwrap(), e.filename, e.subfolder);
                assert!(e.url.contains(&format!("/{}/resolve/{}/", e.repo_id, e.revision)), "{}", e.url);
            }
            for c in companion_files(e.id) {
                pinned(c.url, c.sha256, c.filename, c.subfolder);
            }
        }
        for id in ["qwen-2.1", "qwen-2.1-turbo"] {
            assert_eq!(companion_files(id).iter().map(|c| c.filename).collect::<Vec<_>>(), [crate::edit::TEXT_ENCODER, crate::edit::VAE]);
        }
    }

    #[test]
    fn a_model_that_takes_an_account_says_where_to_get_it() {
        let entry = find_curated(Slot::ImageCreate, "flux2-klein-9b").unwrap();
        let page = "https://huggingface.co/black-forest-labs/FLUX.2-klein-base-9B";
        assert_eq!(refused(entry.url, "curl: (22) The requested URL returned error: 401"), Some(page));
        assert_eq!(refused(entry.url, "curl: (22) The requested URL returned error: 404"), None);
    }

    #[test]
    fn inventory_preserves_discovered_wan_models_and_gates_ram_eligibility() {
        let dir = temp_dir("inventory");
        let comfy = fake_comfy(&dir);
        // Install a community Wan 2.2 single-file checkpoint + core files + Qwen Fast rewriter.
        make_safetensors(&comfy.models.join("diffusion_models/smoothmix_wan2.2_rapid_aio.safetensors"), json!({"w": {"shape": [1]}}), b"x");
        make_safetensors(&comfy.models.join("text_encoders/umt5_xxl_fp8_e4m3fn_scaled.safetensors"), json!({"w": {"shape": [1]}}), b"x");
        make_safetensors(&comfy.models.join("vae/wan_2.1_vae.safetensors"), json!({"w": {"shape": [1]}}), b"x");
        make_safetensors(&comfy.models.join("text_encoders/qwen_3_4b.safetensors"), json!({"w": {"shape": [1]}}), b"x");

        // Low RAM (12 GB free): high-RAM models show RamInsufficient.
        let low = inventory_with_ram(Some(&comfy), None, 12 * 1024, 32 * 1024, &ModelPrefs::default());
        let animate = low.for_slot(Slot::VideoAnimate);
        assert!(animate.iter().any(|m| m.discovered && m.filename.contains("smoothmix_wan2.2_rapid_aio") && m.status == ModelStatus::Installed));
        assert_eq!(
            low.find(Slot::VideoAnimate, "ltx-2.3").unwrap().status,
            ModelStatus::RamInsufficient { need_mb: HIGH_RAM_MODEL_MIN_MB, have_mb: 12 * 1024 }
        );
        assert_eq!(
            low.find(Slot::ImageCreate, "flux2-klein-9b").unwrap().status,
            ModelStatus::RamInsufficient { need_mb: HIGH_RAM_MODEL_MIN_MB, have_mb: 12 * 1024 }
        );
        assert_eq!(low.find(Slot::PromptRewriter, "qwen3-4b-fast").unwrap().status, ModelStatus::Installed);
        assert_eq!(low.active_for(Slot::PromptRewriter).unwrap().id, "qwen3-4b-fast");

        // High RAM (24 GB free): high-RAM models become Available.
        let high = inventory_with_ram(Some(&comfy), None, 24 * 1024, 32 * 1024, &ModelPrefs::default());
        assert_eq!(high.find(Slot::ImageCreate, "flux2-klein-9b").unwrap().status, ModelStatus::Available);
        assert_eq!(high.find(Slot::VideoAnimate, "ltx-2.3").unwrap().status, ModelStatus::Available);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_local_discovers_folders_and_computes_lora_fit() {
        let dir = temp_dir("scan");
        let comfy = fake_comfy(&dir);
        make_safetensors(
            &comfy.models.join("diffusion_models").join(crate::edit::DIFFUSION_MODEL),
            json!({"transformer_blocks.0.attn.to_k.weight": {"dtype": "I8", "shape": [4096, 4096]}}),
            b"data",
        );
        make_safetensors(
            &comfy.models.join("loras/matching.safetensors"),
            json!({
                "diffusion_model.transformer_blocks.0.attn.to_k.lora_A.weight": {"shape": [16, 4096]},
                "diffusion_model.transformer_blocks.0.attn.to_k.lora_B.weight": {"shape": [4096, 16]}
            }),
            b"data",
        );
        make_safetensors(
            &comfy.models.join("loras/wrong.safetensors"),
            json!({
                "diffusion_model.other.lora_A.weight": {"shape": [16, 512]},
                "diffusion_model.other.lora_B.weight": {"shape": [512, 16]}
            }),
            b"data",
        );

        let scan = scan_local(&comfy, Some(crate::edit::DIFFUSION_MODEL));
        assert_eq!(scan.diffusion_models.len(), 1);
        assert_eq!(scan.diffusion_models[0].recognized_id.as_deref(), Some("qwen-2.1"));
        assert_eq!(scan.loras.len(), 2);
        let matching = scan.loras.iter().find(|l| l.name == "matching.safetensors").unwrap();
        let wrong = scan.loras.iter().find(|l| l.name == "wrong.safetensors").unwrap();
        assert!(matching.usable && matching.fits == 1 && matching.layers == 1);
        assert!(!wrong.usable && wrong.fits == 0 && wrong.layers == 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn model_prefs_round_trips_via_store() {
        let dir = temp_dir("prefs");
        let store = Store::at(dir.join("models.json"));
        store
            .change(|p: &mut ModelPrefs| {
                p.pinned.insert(Slot::ImageCreate, "flux2-klein-4b".into());
                p.custom_models.push(CustomModel {
                    id: "my-custom".into(),
                    label: "My Custom".into(),
                    slot: Slot::VideoAnimate,
                    subfolder: "diffusion_models".into(),
                    filename: "custom.safetensors".into(),
                    url: None,
                    sha256: None,
                });
            })
            .unwrap();
        let loaded = ModelPrefs::load_from(&store).unwrap();
        assert_eq!(loaded.pinned.get(&Slot::ImageCreate).map(String::as_str), Some("flux2-klein-4b"));
        assert_eq!(loaded.custom_models.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn download_to_supports_resume_sha256_safetensors_check_and_backup() {
        let _vram_guard = crate::vram::TEST_VRAM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("download");
        let src_v1 = dir.join("src_v1.safetensors");
        let src_v2 = dir.join("src_v2.safetensors");
        let payload_v1: Vec<u8> = (0..128u8).collect();
        let payload_v2: Vec<u8> = (128..255u8).collect();
        make_safetensors(&src_v1, json!({"layer.weight": {"dtype": "F16", "shape": [2, 2], "data_offsets": [0, 8]}}), &payload_v1);
        make_safetensors(&src_v2, json!({"layer.weight": {"dtype": "F16", "shape": [2, 2], "data_offsets": [0, 8]}}), &payload_v2);

        let url_v1 = format!("file:///{}", src_v1.display().to_string().replace('\\', "/"));
        let url_v2 = format!("file:///{}", src_v2.display().to_string().replace('\\', "/"));
        let sha_v1 = crate::ffmpeg::checksum(&src_v1, &Cancel::default()).unwrap();
        let sha_v2 = crate::ffmpeg::checksum(&src_v2, &Cancel::default()).unwrap();

        let target_dir = dir.join("dest");
        let dest = target_dir.join("model.safetensors");
        std::fs::create_dir_all(&target_dir).unwrap();

        // 1. Seed a half-written `.partial` file and verify `curl -C -` resumes and completes it.
        let v1_bytes = std::fs::read(&src_v1).unwrap();
        let partial = partial_path(&dest).unwrap();
        std::fs::write(&partial, &v1_bytes[..v1_bytes.len() / 2]).unwrap();

        let mut stages = Vec::new();
        download_to(&url_v1, &dest, Some(&sha_v1), false, &Cancel::default(), &mut |p| stages.push(p.stage)).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), v1_bytes);
        assert!(!partial.exists());
        assert!(stages.iter().any(|s| s.starts_with("Verifying")));

        // 2. Update with `keep_backup = true` (unpinned safetensors header validation).
        let v2_bytes = std::fs::read(&src_v2).unwrap();
        download_to(&url_v2, &dest, None, true, &Cancel::default(), &mut |_| {}).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), v2_bytes);
        let bak = backup_path(&dest).unwrap();
        assert_eq!(std::fs::read(&bak).unwrap(), v1_bytes);

        // 3. Reject wrong SHA-256 without overwriting live target.
        let err = download_to(&url_v1, &dest, Some(&sha_v2), true, &Cancel::default(), &mut |_| {}).unwrap_err().to_string();
        assert!(err.contains("Checksum mismatch"), "{err}");
        assert_eq!(std::fs::read(&dest).unwrap(), v2_bytes);
        assert!(!partial.exists());

        // 4. Reject corrupt `.safetensors` when unpinned.
        let bad = dir.join("corrupt.safetensors");
        std::fs::write(&bad, b"not-a-valid-safetensors-file").unwrap();
        let bad_url = format!("file:///{}", bad.display().to_string().replace('\\', "/"));
        assert!(download_to(&bad_url, &dest, None, true, &Cancel::default(), &mut |_| {}).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), v2_bytes);

        // 5. Refuse atomic swap while an inference lease is active.
        {
            let _lease = crate::vram::claim_edit();
            let busy_err = download_to(&url_v1, &dest, Some(&sha_v1), true, &Cancel::default(), &mut |_| {}).unwrap_err().to_string();
            assert!(busy_err.contains("while GPU inference is running"), "{busy_err}");
            assert!(partial.exists(), "verified partial is kept for retry after inference ends");
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
