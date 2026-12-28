//! AI editing of pictures by text prompt: Qwen-Image-2.1 in the user's own ComfyUI.
//!
//! Shares the headless ComfyUI runtime in [`crate::comfy`] with [`crate::animate`].

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub use crate::comfy::{Comfy, Fit, LORA_STRENGTH, Lora, LoraFile, free_vram, lora_fit, parse_step, stop_server, with_server};
use crate::comfy::{self, Server, TempFiles};
use crate::job::{Cancel, Progress};
use crate::options::Area;
use crate::tools::Tools;

/// The files Qwen-Image-2.1 needs, by ComfyUI's model folder.
pub const DIFFUSION_MODEL: &str = "qwen_image_2.1_int8_convrot.safetensors";
pub const TEXT_ENCODER: &str = "qwen3vl_8b_int8_convrot.safetensors";
/// Prefix for optional lower-VRAM W4A8 Qwen3-VL-8B text encoder in `text_encoders/`.
pub const TEXT_ENCODER_W4A8_PREFIX: &str = "qwen3vl_8b_w4a8";
pub const VAE: &str = "qwen_image_2.1_vae_bf16.safetensors";

/// Optional FLUX.2 [klein] model files in ComfyUI's `models/` directory.
pub const FLUX2_KLEIN_4B: &str = "flux-2-klein-base-4b.safetensors";
pub const FLUX2_KLEIN_9B: &str = "flux-2-klein-base-9b.safetensors";
pub const FLUX2_TEXT_ENCODER: &str = "qwen_3_4b.safetensors";
pub const FLUX2_VAE: &str = "flux2-vae.safetensors";

/// Whether `name` refers to a W4A8-quantized Qwen3-VL text encoder.
pub fn is_w4a8_encoder(name: &str) -> bool {
    name.to_ascii_lowercase().contains("w4a8")
}

/// Whether `model_id` requests the optional FLUX.2 [klein] backend.
pub fn is_flux2_override(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower.contains("flux2") || lower.contains("flux-2") || lower.contains("flux_2")
}

/// Resolved FLUX.2 [klein] model filenames inside ComfyUI's `models/` folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flux2Files {
    pub id: String,
    pub label: String,
    pub unet: String,
    pub text_encoder: String,
    pub vae: String,
    pub is_9b: bool,
}

/// Fast or careful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize)]
pub enum Quality {
    /// 8 steps without guidance: about 5–9 s for a 1 MP picture on an RTX 5070 Ti.
    #[default]
    Fast,
    /// 40 steps at guidance 4, the model's defaults: about 40 s. A little more contrast.
    Best,
}

impl Quality {
    pub fn steps(self) -> u32 {
        match self {
            Quality::Fast => 8,
            Quality::Best => 40,
        }
    }

    pub fn cfg(self) -> f32 {
        match self {
            Quality::Fast => 1.0,
            Quality::Best => 4.0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Quality::Fast => "Fast",
            Quality::Best => "Best",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Quality::Fast => "8 steps: a few seconds.",
            Quality::Best => "40 steps: about 40 seconds, a little more contrast and finish.",
        }
    }
}

/// The size an edit is made at: the picture is resized to about `side` × `side` pixels,
/// keeping its shape.
pub const SIZES: [u32; 3] = [1024, 1536, 2048];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    pub prompt: String,
    pub quality: Quality,
    pub side: u32,
    pub seed: u64,
    /// A LoRA from ComfyUI's `loras` folder, applied to the model.
    pub lora: Option<Lora>,
    /// Optional grayscale mask image (white = edited area, black = keep original pixels).
    pub mask: Option<PathBuf>,
    /// A place the user marked to be filled in; everything around it stays as it is.
    pub area: Option<Area>,
    /// More pictures to take things from: "the jacket from the second picture".
    pub refs: Vec<PathBuf>,
    /// Optional model override from the contextual registry (e.g. `"flux2-klein-4b"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
}

/// How many of those there can be.
pub const MAX_REFS: usize = 9;

impl Default for Choices {
    fn default() -> Self {
        Self { prompt: String::new(), quality: Quality::Fast, side: 1024, seed: 42, lora: None, mask: None, area: None, refs: Vec::new(), model_override: None }
    }
}

impl Comfy {
    /// Preferred Qwen3-VL text encoder installed in `text_encoders/` (prefers W4A8 for lower VRAM).
    pub fn qwen_text_encoder(&self) -> Option<String> {
        let encoders = comfy::list_safetensors(&self.models.join("text_encoders"));
        if let Some(w4a8) = encoders.iter().find(|f| f.to_ascii_lowercase().contains(TEXT_ENCODER_W4A8_PREFIX)) {
            return Some(w4a8.clone());
        }
        if self.models.join("text_encoders").join(TEXT_ENCODER).is_file() {
            return Some(TEXT_ENCODER.to_string());
        }
        encoders.into_iter().find(|f| f.to_ascii_lowercase().contains("qwen3vl_8b"))
    }

    /// Resolves FLUX.2 [klein] 4B or 9B files in `models/`, if installed.
    pub fn find_flux2(&self, model_id: &str) -> Option<Flux2Files> {
        let lower = model_id.to_ascii_lowercase();
        let want_9b = lower.contains("9b");
        let diffusion = comfy::list_safetensors(&self.models.join("diffusion_models"));
        let text_encoders = comfy::list_safetensors(&self.models.join("text_encoders"));
        let vaes = comfy::list_safetensors(&self.models.join("vae"));

        let unet = if want_9b {
            diffusion
                .iter()
                .find(|f| f.eq_ignore_ascii_case(FLUX2_KLEIN_9B))
                .or_else(|| diffusion.iter().find(|f| is_flux2_override(f) && f.to_ascii_lowercase().contains("9b")))
        } else {
            diffusion
                .iter()
                .find(|f| f.eq_ignore_ascii_case(FLUX2_KLEIN_4B))
                .or_else(|| diffusion.iter().find(|f| is_flux2_override(f) && f.to_ascii_lowercase().contains("4b")))
        }?
        .clone();

        let text_encoder = text_encoders
            .iter()
            .find(|f| f.eq_ignore_ascii_case(FLUX2_TEXT_ENCODER))
            .or_else(|| text_encoders.iter().find(|f| f.to_ascii_lowercase().contains("qwen_3_4b") || f.to_ascii_lowercase().contains("qwen3_4b")))
            .or_else(|| want_9b.then(|| text_encoders.iter().find(|f| f.to_ascii_lowercase().contains("qwen_3_8b") || f.to_ascii_lowercase().contains("qwen3_8b"))).flatten())?
            .clone();

        let vae = vaes
            .iter()
            .find(|f| f.eq_ignore_ascii_case(FLUX2_VAE))
            .or_else(|| vaes.iter().find(|f| is_flux2_override(f)))?
            .clone();

        Some(Flux2Files {
            id: if want_9b { "flux2-klein-9b".into() } else { "flux2-klein-4b".into() },
            label: if want_9b { "FLUX.2 [klein] 9B".into() } else { "FLUX.2 [klein] 4B".into() },
            unet,
            text_encoder,
            vae,
            is_9b: want_9b,
        })
    }

    /// Qwen-Image-2.1 model files that are missing, as `folder/file`.
    pub fn missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if !self.models.join("diffusion_models").join(DIFFUSION_MODEL).is_file() {
            missing.push(format!("diffusion_models/{DIFFUSION_MODEL}"));
        }
        if self.qwen_text_encoder().is_none() {
            missing.push(format!("text_encoders/{TEXT_ENCODER}"));
        }
        if !self.models.join("vae").join(VAE).is_file() {
            missing.push(format!("vae/{VAE}"));
        }
        missing
    }

    /// The LoRAs in the `loras` folder matched against Qwen-Image-2.1.
    pub fn loras(&self) -> Vec<LoraFile> {
        self.loras_for(DIFFUSION_MODEL)
    }

    /// A short "ready" or "what is missing" for `upscaler check`.
    pub fn describe(&self) -> String {
        let missing = self.missing();
        if missing.is_empty() {
            format!("ready: ComfyUI in {}, Qwen-Image-2.1 in {}", self.root.display(), self.models.display())
        } else {
            format!("ComfyUI found, but missing in {}: {}", self.models.display(), missing.join(", "))
        }
    }
}

/// A mask in ComfyUI's input folder, and the size the edit is made at.
pub struct Within {
    pub name: String,
    pub size: (u32, u32),
    /// How far around the mask the model may also work, in its pixels.
    pub grow: u32,
}

/// The size `TextEncodeQwenImage21` gives a picture: about `side` × `side`, in steps of 32.
pub(crate) fn working_size((w, h): (u32, u32), side: u32) -> (u32, u32) {
    let (area, ratio) = (f64::from(side).powi(2), f64::from(w.max(1)) / f64::from(h.max(1)));
    let snap = |v: f64| ((v / 32.0).round_ties_even().max(1.0) as u32) * 32;
    (snap((area * ratio).sqrt()), snap((area / ratio).sqrt()))
}

/// Safe `TextEncodeQwenImage21.resolution` value guarding against ComfyUI #16435
/// (where `resolution = 1024` causes splicing/grid artifacts on Qwen-Image-2.1).
///
/// Never returns `1024`. All non-zero values are exact multiples of `32` within `256..=4096`.
pub fn safe_qwen_resolution(source_size: Option<(u32, u32)>, quality: Quality, requested_side: u32, is_masked_crop: bool) -> u32 {
    if is_masked_crop {
        return 0;
    }
    match source_size {
        Some((w, h)) => {
            if u64::from(w) * u64::from(h) <= 2_200_000 {
                0
            } else {
                match quality {
                    Quality::Fast => 1056,
                    Quality::Best => {
                        if requested_side >= 1536 {
                            1536
                        } else {
                            1408
                        }
                    }
                }
            }
        }
        None => {
            if requested_side == 0 {
                0
            } else if requested_side == 1024 {
                match quality {
                    Quality::Fast => 1056,
                    Quality::Best => 1408,
                }
            } else {
                let snapped = ((requested_side.clamp(256, 4096) + 16) / 32) * 32;
                if snapped == 1024 { 1056 } else { snapped }
            }
        }
    }
}

/// Replaces standalone `@1`..`@9` reference mentions in `prompt` with `picture {n + offset}`
/// while leaving emails (`foo@1.com`), larger numbers (`@10`), and out-of-range tokens untouched.
pub fn map_ref_mentions(prompt: &str, offset: usize, max_refs: usize) -> String {
    if max_refs == 0 || !prompt.contains('@') {
        return prompt.to_string();
    }
    let chars: Vec<char> = prompt.chars().collect();
    let mut out = String::with_capacity(prompt.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@'
            && let Some(&d) = chars.get(i + 1)
            && ('1'..='9').contains(&d)
        {
            let n = (d as u8 - b'0') as usize;
            let prev_ok = i == 0 || (!chars[i - 1].is_alphanumeric() && chars[i - 1] != '_');
            let next = chars.get(i + 2).copied();
            let next2 = chars.get(i + 3).copied();
            let next_ok = match next {
                None => true,
                Some('.') if next2.is_some_and(char::is_alphanumeric) => false,
                Some(c) => !c.is_alphanumeric() && c != '_',
            };
            if n <= max_refs && prev_ok && next_ok {
                out.push_str(&format!("picture {}", n + offset));
                i += 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Inserts ComfyUI's stock `QwenImage21Cache` node between the model/LoRA loader and sampler
/// when reference images are attached (`1..=4` refs on GPU, `5..=9` refs on CPU for 16 GB safety).
pub(crate) fn apply_qwen_cache(w: &mut Value, ref_count: usize, text_encoder: &str) {
    if ref_count == 0 {
        return;
    }
    let device = if ref_count <= 4 { "gpu" } else { "cpu" };
    let dtype = if ref_count <= 4 && is_w4a8_encoder(text_encoder) { "default" } else { "int8" };
    let model_in = w["6"]["inputs"]["model"].clone();
    w["cache"] = json!({
        "class_type": "QwenImage21Cache",
        "inputs": { "model": model_in, "device": device, "dtype": dtype }
    });
    w["6"]["inputs"]["model"] = json!(["cache", 0]);
}

/// Shared Qwen-Image-2.1 base graph (loaders, encoder, sampler, decode, save, optional LoRA)
/// used by both [`workflow`] (image editing) and [`crate::create::picture_workflow`] (text-to-image).
#[allow(clippy::too_many_arguments)]
pub(crate) fn base_workflow_with_encoder(
    prompt: &str,
    resolution: u32,
    steps: u32,
    cfg: f32,
    seed: u64,
    latent: Value,
    lora: Option<&Lora>,
    text_encoder: &str,
    prefix: &str,
) -> Value {
    let mut w = json!({
        "1": {"class_type": "UNETLoader", "inputs": {"unet_name": DIFFUSION_MODEL, "weight_dtype": "default"}},
        "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": text_encoder, "type": "qwen_image"}},
        "3": {"class_type": "VAELoader", "inputs": {"vae_name": VAE}},
        "5": {"class_type": "TextEncodeQwenImage21", "inputs": {
            "clip": ["2", 0], "prompt": prompt, "negative_prompt": "", "vae": ["3", 0],
            "resolution": resolution}},
        "6": {"class_type": "KSampler", "inputs": {
            "model": ["1", 0], "seed": seed, "steps": steps, "cfg": cfg,
            "sampler_name": "euler", "scheduler": "simple",
            "positive": ["5", 0], "negative": ["5", 1], "latent_image": latent, "denoise": 1.0}},
        "7": {"class_type": "VAEDecode", "inputs": {"samples": ["6", 0], "vae": ["3", 0]}},
        "8": {"class_type": "SaveImage", "inputs": {"images": ["7", 0], "filename_prefix": prefix}},
    });
    if let Some(lora) = lora {
        w["9"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": lora.name, "strength_model": lora.strength}});
        w["6"]["inputs"]["model"] = json!(["9", 0]);
    }
    w
}

/// Shared stock ComfyUI `FLUX.2 [klein]` workflow graph used by both [`flux2_workflow`] (edit)
/// and [`crate::create::flux2_workflow`] (create).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_flux2_workflow(
    files: &Flux2Files,
    prompt: &str,
    (width, height): (u32, u32),
    steps: u32,
    guidance: f32,
    seed: u64,
    lora: Option<&Lora>,
    ref_images: &[String],
    prefix: &str,
) -> Value {
    let mut w = json!({
        "1": {"class_type": "UNETLoader", "inputs": {"unet_name": files.unet, "weight_dtype": "default"}},
        "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": files.text_encoder, "type": "flux2"}},
        "3": {"class_type": "VAELoader", "inputs": {"vae_name": files.vae}},
        "4": {"class_type": "EmptyFlux2LatentImage", "inputs": {"width": width, "height": height, "batch_size": 1}},
        "5": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": prompt}},
        "5n": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["2", 0], "text": ""}},
        "5g": {"class_type": "FluxGuidance", "inputs": {"conditioning": ["5", 0], "guidance": guidance}},
        "s1": {"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler"}},
        "s2": {"class_type": "Flux2Scheduler", "inputs": {"steps": steps, "width": width, "height": height}},
    });
    let mut model_ref = json!(["1", 0]);
    if let Some(lora) = lora {
        w["9"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": model_ref, "lora_name": lora.name, "strength_model": lora.strength}});
        model_ref = json!(["9", 0]);
    }
    let mut pos_ref = json!(["5g", 0]);
    let mut neg_ref = json!(["5n", 0]);
    if !ref_images.is_empty() {
        w["kv"] = json!({"class_type": "FluxKVCache", "inputs": {"model": model_ref}});
        model_ref = json!(["kv", 0]);
        for (i, name) in ref_images.iter().enumerate() {
            let load_id = format!("r{i}");
            let enc_id = format!("re{i}");
            let pos_id = format!("rp{i}");
            let neg_id = format!("rn{i}");
            w[&load_id] = json!({"class_type": "LoadImage", "inputs": {"image": name}});
            w[&enc_id] = json!({"class_type": "VAEEncode", "inputs": {"pixels": [&load_id, 0], "vae": ["3", 0]}});
            w[&pos_id] = json!({"class_type": "ReferenceLatent", "inputs": {"conditioning": pos_ref, "latent": [&enc_id, 0]}});
            w[&neg_id] = json!({"class_type": "ReferenceLatent", "inputs": {"conditioning": neg_ref, "latent": [&enc_id, 0]}});
            pos_ref = json!([pos_id, 0]);
            neg_ref = json!([neg_id, 0]);
        }
    }
    w["6"] = json!({"class_type": "SamplerCustom", "inputs": {
        "model": model_ref,
        "add_noise": true,
        "noise_seed": seed,
        "cfg": 1.0,
        "positive": pos_ref,
        "negative": neg_ref,
        "sampler": ["s1", 0],
        "sigmas": ["s2", 0],
        "latent_image": ["4", 0],
    }});
    w["7"] = json!({"class_type": "VAEDecode", "inputs": {"samples": ["6", 0], "vae": ["3", 0]}});
    w["8"] = json!({"class_type": "SaveImage", "inputs": {"images": ["7", 0], "filename_prefix": prefix}});
    w
}

/// Deterministic content-addressed filename (`ref-<sha256_16>.png`) for staging reference images
/// in ComfyUI's `input/` folder so identical reference sets reuse ComfyUI's execution cache.
pub fn content_ref_name(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let hex: String = hash.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect();
    Ok(format!("ref-{hex}.png"))
}

/// Shows the model more pictures, the first of them as picture `from`.
pub(crate) fn with_pictures(w: &mut Value, names: &[String], from: usize) {
    for (n, name) in names.iter().enumerate() {
        let node = format!("r{n}");
        w["5"]["inputs"][format!("images.image_{}", n + from)] = json!([node, 0]);
        w[node] = json!({"class_type": "LoadImage", "inputs": {"image": name}});
    }
}

/// Stages pictures into ComfyUI's input folder using deterministic SHA-256 names (`ref-<sha256_16>.png`)
/// so iterative prompt tweaks reuse ComfyUI's execution cache and `QwenImage21Cache`.
pub(crate) fn put_pictures<'a>(server: &Server, tools: &Tools, pictures: impl Iterator<Item = &'a Path>) -> Result<(Vec<String>, TempFiles)> {
    let stamp = comfy::stamp();
    let mut names = Vec::new();
    for (n, p) in pictures.enumerate() {
        let name = content_ref_name(p)?;
        let dst = server.input_dir().join(&name);
        if !dst.is_file() {
            let tmp = server.input_dir().join(format!("ref-tmp-{stamp}-{n}.png"));
            if let Err(e) = comfy::prepare_png(tools, p, &tmp, None, None, true) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            if std::fs::rename(&tmp, &dst).is_err() && !dst.is_file() {
                let _ = std::fs::copy(&tmp, &dst);
                let _ = std::fs::remove_file(&tmp);
            }
        }
        names.push(name);
    }
    Ok((names, TempFiles::new()))
}

/// Builds a stock ComfyUI `FLUX.2 [klein]` workflow for unmasked single/multi-reference image editing.
pub fn flux2_workflow(files: &Flux2Files, input: &str, refs: &[String], size: (u32, u32), c: &Choices, prefix: &str) -> Value {
    let prompt = if refs.is_empty() { c.prompt.clone() } else { map_ref_mentions(&c.prompt, 1, refs.len()) };
    let (steps, guidance) = match c.quality {
        Quality::Fast => (8, 3.5),
        Quality::Best => (28, 3.5),
    };
    let mut all_refs = Vec::with_capacity(1 + refs.len());
    all_refs.push(input.to_string());
    all_refs.extend_from_slice(refs);
    build_flux2_workflow(files, &prompt, size, steps, guidance, c.seed, c.lora.as_ref(), &all_refs, prefix)
}

/// The ComfyUI workflow (API form) for one Qwen-Image-2.1 edit of `input`, with explicit
/// `source_size` (for [`safe_qwen_resolution`]) and `text_encoder` (for W4A8 + `QwenImage21Cache`).
pub fn workflow_for(input: &str, refs: &[String], within: Option<&Within>, source_size: Option<(u32, u32)>, text_encoder: &str, c: &Choices, prefix: &str) -> Value {
    let prompt = if refs.is_empty() { c.prompt.clone() } else { map_ref_mentions(&c.prompt, 1, refs.len()) };
    let resolution = safe_qwen_resolution(source_size, c.quality, c.side, within.is_some());
    let mut w = base_workflow_with_encoder(&prompt, resolution, c.quality.steps(), c.quality.cfg(), c.seed, json!(["5", 2]), c.lora.as_ref(), text_encoder, prefix);
    w["4"] = json!({"class_type": "LoadImage", "inputs": {"image": input}});
    w["5"]["inputs"]["images.image_1"] = json!(["4", 0]);
    with_pictures(&mut w, refs, 2);
    apply_qwen_cache(&mut w, refs.len(), text_encoder);
    if let Some(m) = within {
        // The model starts from the picture itself and only gets to redo what is under the mask.
        w["m1"] = json!({"class_type": "LoadImage", "inputs": {"image": m.name}});
        w["m6"] = json!({"class_type": "ImageScale", "inputs": {"image": ["m1", 0], "upscale_method": "bilinear", "width": m.size.0, "height": m.size.1, "crop": "disabled"}});
        w["m7"] = json!({"class_type": "ImageToMask", "inputs": {"image": ["m6", 0], "channel": "red"}});
        w["m2"] = json!({"class_type": "GrowMask", "inputs": {"mask": ["m7", 0], "expand": m.grow, "tapered_corners": true}});
        w["m3"] = json!({"class_type": "ImageScale", "inputs": {"image": ["4", 0], "upscale_method": "lanczos", "width": m.size.0, "height": m.size.1, "crop": "disabled"}});
        w["m4"] = json!({"class_type": "VAEEncode", "inputs": {"pixels": ["m3", 0], "vae": ["3", 0]}});
        w["m5"] = json!({"class_type": "SetLatentNoiseMask", "inputs": {"samples": ["m4", 0], "mask": ["m2", 0]}});
        w["6"]["inputs"]["latent_image"] = json!(["m5", 0]);
    }
    w
}

/// The ComfyUI workflow (API form) for one Qwen-Image-2.1 edit of `input`, all of it or what
/// is `within` a mask.
pub fn workflow(input: &str, refs: &[String], within: Option<&Within>, c: &Choices, prefix: &str) -> Value {
    workflow_for(input, refs, within, None, TEXT_ENCODER, c, prefix)
}

/// A finished edit: ComfyUI's PNG, and anything the user should know about how it went.
#[derive(Debug, Clone)]
pub struct Edited {
    pub path: PathBuf,
    pub warning: Option<String>,
}

/// An edit under a mask, made on the part of the picture around it and put back in place.
#[allow(clippy::too_many_arguments)]
fn edit_part(tools: &Tools, comfy: &Comfy, scratch: &Path, shown: &Path, (picture, size): (&Path, (u32, u32)), mask: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    let small = crate::preview::original_picture(tools, mask, (256, 256))?;
    let levels: Vec<u8> = small.rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
    let part = around(&levels, (small.width, small.height), size).context("The mask is black all over, so there is nothing to change.")?;
    let dir = scratch.join(format!("upscaler-part-{}", crate::library::new_key()));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    // A covered place is redone with a rim around it, or the cover's colour shines through.
    let grow = if shown == picture { 8 } else { 48 };
    let result = (|| {
        let file = |name: &str| dir.join(name);
        ffmpeg(tools, cut_args(shown, part, None, &file("shown.png")), "cut out the part to edit")?;
        ffmpeg(tools, cut_args(mask, part, Some(size), &file("mask.png")), "cut out the mask")?;
        let text_encoder = comfy.qwen_text_encoder().unwrap_or_else(|| TEXT_ENCODER.to_string());
        let made = with_server(comfy, scratch, cancel, report, |server, report| {
            run_on_server(server, tools, &file("shown.png"), Some((&file("mask.png"), (part.w, part.h), grow)), Some((part.w, part.h)), &text_encoder, choices, cancel, report)
        })?;
        report(Progress { stage: "Putting it in place".into(), fraction: Some(1.0), ..Progress::default() });
        let whole = made.path.with_extension("masked.png");
        let put = ffmpeg(tools, put_back_args(picture, &made.path, &file("mask.png"), part, &whole), "put the edit in place");
        let _ = std::fs::remove_file(&made.path);
        put.map(|()| Edited { path: whole, warning: made.warning })
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// The part of a picture to work on for a mask: around what is white, with as much again for
/// the model to see where it is. A small place then gets all the detail the model has.
/// `mask` is grey levels by row. None when nothing is white.
fn around(mask: &[u8], (mw, mh): (u32, u32), (w, h): (u32, u32)) -> Option<Area> {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for (i, _) in mask.iter().enumerate().filter(|(_, v)| **v > 8) {
        let (x, y) = (i as u32 % mw, i as u32 / mw);
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
    }
    if x1 == 0 {
        return None;
    }
    let span = |from: u32, to: u32, masked: u32, size: u32| {
        let k = f64::from(size) / f64::from(masked);
        let (a, b) = (f64::from(from) * k, f64::from(to) * k);
        let room = ((b - a) * 0.6).max(f64::from(size) * 0.08).max(64.0);
        // Even numbers: FFmpeg crops some formats only there.
        let (a, b) = (((a - room).max(0.0) as u32) & !1, ((b + room).ceil() as u32).min(size));
        (a, (b - a).max(2))
    };
    let ((x, aw), (y, ah)) = (span(x0, x1, mw, w), span(y0, y1, mh, h));
    // Nothing is gained by cutting off a little.
    if u64::from(aw) * u64::from(ah) * 10 > u64::from(w) * u64::from(h) * 7 {
        return Some(Area { x: 0, y: 0, w, h });
    }
    Some(Area { x, y, w: aw, h: ah })
}

/// `picture`, `mask` and result of an edit of a part, cut out; [`put_back_args`] is the way back.
fn cut_args(from: &Path, a: Area, scale_to: Option<(u32, u32)>, to: &Path) -> Vec<String> {
    let scale = scale_to.map(|(w, h)| format!("scale={w}:{h}:flags=bilinear,format=gray,")).unwrap_or_default();
    let mut v: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).into();
    v.push(from.display().to_string());
    v.extend(["-vf".into(), format!("{scale}crop={}:{}:{}:{}:exact=1", a.w, a.h, a.x, a.y)]);
    v.extend(["-frames:v", "1", "-update", "1"].map(String::from));
    v.push(to.display().to_string());
    v
}

fn ffmpeg(tools: &Tools, args: Vec<String>, what: &str) -> Result<()> {
    let out = tools.ffmpeg().args(args).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not {what}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_on_server(
    server: &mut Server,
    tools: &Tools,
    picture: &Path,
    mask: Option<(&Path, (u32, u32), u32)>,
    source_size: Option<(u32, u32)>,
    text_encoder: &str,
    choices: &Choices,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<Edited> {
    if choices.prompt.trim().is_empty() {
        bail!("Say what to change first.");
    }
    let stamp = comfy::stamp();
    let (names, mut temp) = put_pictures(server, tools, std::iter::once(picture).chain(choices.refs.iter().take(MAX_REFS).map(PathBuf::as_path)))?;
    let within = if let Some((mask, size, grow)) = mask {
        let name = format!("edit-{stamp}-mask.png");
        let dst = server.input_dir().join(&name);
        temp.push(dst.clone());
        comfy::prepare_png(tools, mask, &dst, None, None, true)?;
        Some(Within { name, size: working_size(size, choices.side), grow })
    } else {
        None
    };
    let prefix = format!("edited-{stamp}");
    let wf = workflow_for(&names[0], &names[1..], within.as_ref(), source_size, text_encoder, choices, &prefix);
    let res = server.submit_and_wait(DIFFUSION_MODEL, wf, "Preparing the edit", "Editing", cancel, report)?;
    Ok(Edited { path: res.path, warning: comfy::lora_warning(choices.lora.as_ref(), res.lora_misses) })
}

/// Lays an edited part over the original at `part`, as far as the mask (the same part) is white.
/// Everything else stays as it is, to the pixel.
fn put_back_args(original: &Path, edited: &Path, mask: &Path, part: Area, out: &Path) -> Vec<String> {
    let Area { x, y, w, h } = part;
    let filter = format!(
        "[1:v]scale={w}:{h}:flags=lanczos,format=rgba[ed];[2:v]format=gray,gblur=sigma=2[mask];[ed][mask]alphamerge[fg];[0:v]format=rgba[bg];[bg][fg]overlay={x}:{y}:format=rgb[out]"
    );
    let mut v: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"].map(String::from).into();
    for f in [original, edited, mask] {
        v.extend(["-i".into(), f.display().to_string()]);
    }
    v.extend(["-filter_complex".into(), filter]);
    v.extend(["-map", "[out]", "-frames:v", "1", "-update", "1"].map(String::from));
    v.push(out.display().to_string());
    v
}

/// What the model is asked for a marked area. It sees the place covered in one colour, so that
/// it can't keep what was there and knows where it is without being told.
const FILL_IN: &str = "Remove the solid magenta rectangle. Replace it with what would naturally be behind it, continuing the surroundings seamlessly. Keep everything else exactly the same.";

/// The picture with `area` covered, and the mask for it, from one FFmpeg run.
fn cover_args(picture: &Path, a: Area, covered: &Path, mask: &Path) -> Vec<String> {
    let rect = format!("x={}:y={}:w={}:h={}", a.x, a.y, a.w, a.h);
    let filter = format!("[0:v]format=rgba,split[p][q];[p]drawbox={rect}:color=magenta:t=fill[c];[q]drawbox=color=black:t=fill,drawbox={rect}:color=white:t=fill,format=gray[m]");
    let mut v: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"].map(String::from).into();
    v.push(picture.display().to_string());
    v.extend(["-filter_complex".to_string(), filter]);
    for (label, file) in [("[c]", covered), ("[m]", mask)] {
        v.extend(["-map", label, "-frames:v", "1", "-update", "1"].map(String::from));
        v.push(file.display().to_string());
    }
    v
}

#[allow(clippy::too_many_arguments)]
/// Fills in the marked area: covers it, has the model edit that, and puts only the marked
/// place of the result into the original.
fn fill_in(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, area: Area, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = scratch.join(format!("upscaler-fill-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let result = (|| {
        let (covered, mask) = (dir.join("covered.png"), dir.join("mask.png"));
        let out = tools.ffmpeg().args(cover_args(picture, area, &covered, &mask)).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
        if !out.status.success() {
            bail!("FFmpeg could not mark the area: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let extra = choices.prompt.trim();
        let prompt = if extra.is_empty() { FILL_IN.to_string() } else { format!("{FILL_IN} {extra}") };
        let c = Choices { prompt, mask: Some(mask), area: None, ..choices.clone() };
        edit_with(tools, comfy, scratch, &covered, picture, &c, cancel, report)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Edits `picture` with the kept ComfyUI server.
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    if let Some(override_id) = choices.model_override.as_deref()
        && is_flux2_override(override_id)
    {
        return run_flux2(tools, comfy, scratch, picture, override_id, choices, cancel, report);
    }
    let missing = comfy.missing();
    if !missing.is_empty() {
        bail!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}. Download them in ComfyUI (the Qwen Image 2.1 edit template lists them).", comfy.models.display(), missing.join(", "));
    }
    comfy::check_lora(comfy, choices.lora.as_ref())?;
    if let Some(mask) = &choices.mask
        && !mask.is_file()
    {
        bail!("The mask image {} isn't there.", mask.display());
    }
    if let Some(area) = choices.area {
        return fill_in(tools, comfy, scratch, picture, area, choices, cancel, report);
    }
    edit_with(tools, comfy, scratch, picture, picture, choices, cancel, report)
}

#[allow(clippy::too_many_arguments)]
fn run_flux2(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, override_id: &str, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    if choices.prompt.trim().is_empty() {
        bail!("Say what to change first.");
    }
    if choices.mask.is_some() || choices.area.is_some() {
        bail!("FLUX.2 [klein] supports unmasked edits only. Switch back to Qwen-Image-2.1 for masked or area edits.");
    }
    let files = comfy
        .find_flux2(override_id)
        .with_context(|| format!("ComfyUI is missing FLUX.2 [klein] files for {override_id} in {} (diffusion_models/, text_encoders/{FLUX2_TEXT_ENCODER}, vae/{FLUX2_VAE}).", comfy.models.display()))?;
    if files.is_9b {
        crate::vram::check_ram_for(&files.label, crate::vram::HIGH_RAM_MODEL_MIN_MB)?;
    }
    comfy::check_lora(comfy, choices.lora.as_ref())?;
    let video = crate::media::Media::probe(tools, picture)?.video;
    let size = working_size((video.width, video.height), choices.side);
    let stamp = comfy::stamp();
    let res = with_server(comfy, scratch, cancel, report, |server, report| {
        let (names, _temp) = put_pictures(server, tools, std::iter::once(picture).chain(choices.refs.iter().take(MAX_REFS).map(PathBuf::as_path)))?;
        let wf = flux2_workflow(&files, &names[0], &names[1..], size, choices, &format!("edited-{stamp}"));
        server.submit_and_wait(&files.unet, wf, "Preparing the edit", "Editing", cancel, report)
    })?;
    Ok(Edited { path: res.path, warning: comfy::lora_warning(choices.lora.as_ref(), res.lora_misses) })
}

/// Edits what the model is `shown`. With a mask, the rest comes from `picture`.
#[allow(clippy::too_many_arguments)]
fn edit_with(tools: &Tools, comfy: &Comfy, scratch: &Path, shown: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    let video = crate::media::Media::probe(tools, picture)?.video;
    let (alpha, size) = (video.alpha, (video.width, video.height));
    let text_encoder = comfy.qwen_text_encoder().unwrap_or_else(|| TEXT_ENCODER.to_string());
    let Edited { path: made, warning } = match &choices.mask {
        None => with_server(comfy, scratch, cancel, report, |server, report| run_on_server(server, tools, shown, None, Some(size), &text_encoder, choices, cancel, report))?,
        Some(mask) => edit_part(tools, comfy, scratch, shown, (picture, size), mask, choices, cancel, report)?,
    };
    if alpha {
        return Ok(Edited { path: made, warning });
    }
    let opaque = made.with_extension("rgb.png");
    let conv = comfy::prepare_png(tools, &made, &opaque, None, None, false);
    let _ = std::fs::remove_file(&made);
    conv?;
    Ok(Edited { path: opaque, warning })
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::time::Instant;

    use super::*;
    use crate::comfy::{Console, dechunk_bytes, finished_media};
    use crate::job::Cancelled;

    fn feed(console: &mut Console, text: &str) {
        for piece in std::io::BufReader::new(text.as_bytes()).split(b'\r').flat_map(|p| p.ok()) {
            for line in String::from_utf8_lossy(&piece).lines() {
                console.take(line);
            }
        }
    }

    #[test]
    fn the_workflow_wires_the_picture_into_the_edit() {
        let c = Choices { prompt: "make the sky stormy".into(), quality: Quality::Best, side: 1536, seed: 7, lora: None, mask: None, refs: Vec::new(), area: None, model_override: None };
        let w = workflow("in.png", &[], None, &c, "edited-1");
        assert!(w.get("9").is_none(), "no LoRA node without a LoRA");
        assert!(w.get("cache").is_none(), "no QwenImage21Cache without refs");
        assert_eq!(w["6"]["inputs"]["model"], json!(["1", 0]));
        assert_eq!(w["4"]["inputs"]["image"], "in.png");
        assert_eq!(w["5"]["inputs"]["prompt"], "make the sky stormy");
        assert_eq!(w["5"]["inputs"]["resolution"], 1536);
        assert_eq!(w["5"]["inputs"]["images.image_1"], json!(["4", 0]));
        assert_eq!(w["6"]["inputs"]["steps"], 40);
        assert_eq!(w["6"]["inputs"]["cfg"], 4.0);
        assert_eq!(w["6"]["inputs"]["seed"], 7);
        assert_eq!(w["6"]["inputs"]["latent_image"], json!(["5", 2]));
        assert_eq!(w["8"]["inputs"]["filename_prefix"], "edited-1");
        let fast = workflow("in.png", &[], None, &Choices::default(), "p");
        assert_eq!((fast["6"]["inputs"]["steps"].as_u64(), fast["6"]["inputs"]["cfg"].as_f64()), (Some(8), Some(1.0)));
        assert_ne!(fast["5"]["inputs"]["resolution"], 1024, "ComfyUI #16435 guard: never 1024");
    }

    #[test]
    fn safe_qwen_resolution_never_returns_1024() {
        // Masked crops always use 0 (native mod-32).
        assert_eq!(safe_qwen_resolution(Some((4000, 3000)), Quality::Best, 1536, true), 0);
        assert_eq!(safe_qwen_resolution(None, Quality::Fast, 1024, true), 0);
        // <= 2.2 MP full-frame uses 0.
        assert_eq!(safe_qwen_resolution(Some((1920, 1080)), Quality::Fast, 1024, false), 0);
        assert_eq!(safe_qwen_resolution(Some((1480, 1480)), Quality::Best, 1536, false), 0);
        // > 2.2 MP full-frame uses 1056 (Fast), 1408 or 1536 (Best).
        assert_eq!(safe_qwen_resolution(Some((3840, 2160)), Quality::Fast, 1024, false), 1056);
        assert_eq!(safe_qwen_resolution(Some((3840, 2160)), Quality::Best, 1024, false), 1408);
        assert_eq!(safe_qwen_resolution(Some((3840, 2160)), Quality::Best, 1536, false), 1536);
        // From scratch (None) never returns 1024.
        for side in [0, 512, 1008, 1024, 1040, 1056, 1408, 1536, 2048] {
            for q in [Quality::Fast, Quality::Best] {
                let r = safe_qwen_resolution(None, q, side, false);
                assert_ne!(r, 1024, "side={side} q={q:?}");
                assert_eq!(r % 32, 0, "side={side} q={q:?} r={r}");
            }
        }
    }

    #[test]
    fn map_ref_mentions_rewrites_standalone_tokens_only() {
        assert_eq!(map_ref_mentions("put @1 on @2.", 1, 2), "put picture 2 on picture 3.");
        assert_eq!(map_ref_mentions("@1 wearing @2's coat", 0, 2), "picture 1 wearing picture 2's coat");
        assert_eq!(map_ref_mentions("contact foo@1.com or @1.com and @10", 1, 9), "contact foo@1.com or @1.com and @10");
        assert_eq!(map_ref_mentions("keep @3 out of bounds", 1, 2), "keep @3 out of bounds");
        assert_eq!(map_ref_mentions("(@1, @2)", 1, 2), "(picture 2, picture 3)");
    }

    #[test]
    fn qwen_cache_selects_gpu_for_up_to_4_refs_and_cpu_for_5_to_9() {
        let c = Choices { prompt: "wear @1's jacket".into(), ..Choices::default() };
        let two_refs = vec!["ref-a.png".into(), "ref-b.png".into()];
        let w = workflow_for("in.png", &two_refs, None, Some((1920, 1080)), TEXT_ENCODER, &c, "p");
        assert_eq!(w["5"]["inputs"]["prompt"], "wear picture 2's jacket");
        assert_eq!(w["5"]["inputs"]["resolution"], 0);
        assert_eq!(w["cache"]["class_type"], "QwenImage21Cache");
        assert_eq!(w["cache"]["inputs"]["device"], "gpu");
        assert_eq!(w["cache"]["inputs"]["dtype"], "int8");
        assert_eq!(w["6"]["inputs"]["model"], json!(["cache", 0]));

        // With W4A8 encoder and 1..=4 refs, dtype stays "default".
        let w4 = workflow_for("in.png", &two_refs, None, Some((1920, 1080)), "qwen3vl_8b_w4a8_fp8.safetensors", &c, "p");
        assert_eq!(w4["2"]["inputs"]["clip_name"], "qwen3vl_8b_w4a8_fp8.safetensors");
        assert_eq!(w4["cache"]["inputs"]["device"], "gpu");
        assert_eq!(w4["cache"]["inputs"]["dtype"], "default");

        // With 5..=9 refs, cache moves to CPU to stay under 16 GB VRAM.
        let five_refs: Vec<String> = (0..5).map(|i| format!("r{i}.png")).collect();
        let w5 = workflow_for("in.png", &five_refs, None, Some((1920, 1080)), TEXT_ENCODER, &c, "p");
        assert_eq!(w5["cache"]["inputs"]["device"], "cpu");
        assert_eq!(w5["cache"]["inputs"]["dtype"], "int8");
    }

    #[test]
    fn flux2_edit_workflow_wires_kv_cache_and_reference_latents() {
        let files = Flux2Files {
            id: "flux2-klein-4b".into(),
            label: "FLUX.2 [klein] 4B".into(),
            unet: FLUX2_KLEIN_4B.into(),
            text_encoder: FLUX2_TEXT_ENCODER.into(),
            vae: FLUX2_VAE.into(),
            is_9b: false,
        };
        let c = Choices { prompt: "swap jacket from @1".into(), ..Choices::default() };
        let w = flux2_workflow(&files, "in.png", &["ref1.png".into()], (1024, 1024), &c, "ed");
        assert_eq!(w["2"]["inputs"]["type"], "flux2");
        assert_eq!(w["4"]["class_type"], "EmptyFlux2LatentImage");
        assert_eq!(w["s2"]["class_type"], "Flux2Scheduler");
        assert_eq!(w["5g"]["class_type"], "FluxGuidance");
        assert_eq!(w["kv"]["class_type"], "FluxKVCache");
        assert_eq!(w["5"]["inputs"]["text"], "swap jacket from picture 2");
        assert_eq!(w["6"]["inputs"]["model"], json!(["kv", 0]));
        assert_eq!(w["6"]["inputs"]["positive"], json!(["rp1", 0]));
    }

    #[test]
    fn content_ref_name_is_deterministic() {
        let dir = std::env::temp_dir().join(format!("upscaler-refhash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        std::fs::write(&a, b"same-image-bytes").unwrap();
        std::fs::write(&b, b"same-image-bytes").unwrap();
        let na = content_ref_name(&a).unwrap();
        let nb = content_ref_name(&b).unwrap();
        assert_eq!(na, nb);
        assert!(na.starts_with("ref-") && na.ends_with(".png") && na.len() == 4 + 16 + 4, "{na}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lora_goes_between_the_model_and_the_sampler() {
        let c = Choices { prompt: "x".into(), lora: Some(Lora { name: "styles\\film.safetensors".into(), strength: 0.75 }), ..Choices::default() };
        let w = workflow("in.png", &[], None, &c, "p");
        assert_eq!(w["9"]["class_type"], "LoraLoaderModelOnly");
        assert_eq!(w["9"]["inputs"]["model"], json!(["1", 0]));
        assert_eq!(w["9"]["inputs"]["lora_name"], "styles\\film.safetensors");
        assert_eq!(w["9"]["inputs"]["strength_model"], 0.75);
        assert_eq!(w["6"]["inputs"]["model"], json!(["9", 0]));
    }

    #[test]
    fn lora_layers_are_matched_to_the_model_by_name_and_shape() {
        let model = json!({
            "transformer_blocks.0.attn.to_k.weight": {"dtype": "I8", "shape": [4096, 4096]},
            "transformer_blocks.0.img_mlp.out.weight": {"dtype": "I8", "shape": [4096, 12288]},
            "transformer_blocks.0.img_mlp.gate_up.weight": {"dtype": "I8", "shape": [24576, 4096]},
        });
        let model = model.as_object().unwrap();
        let fits = json!({
            "diffusion_model.transformer_blocks.0.attn.to_k.lora_A.weight": {"shape": [16, 4096]},
            "diffusion_model.transformer_blocks.0.attn.to_k.lora_B.weight": {"shape": [4096, 16]},
            "transformer.transformer_blocks.0.img_mlp.out.lora_down.weight": {"shape": [16, 12288]},
            "transformer.transformer_blocks.0.img_mlp.out.lora_up.weight": {"shape": [4096, 16]},
            "transformer.transformer_blocks.0.img_mlp.proj.lora_A.weight": {"shape": [16, 4096]},
            "transformer.transformer_blocks.0.img_mlp.proj.lora_B.weight": {"shape": [12288, 16]},
            "transformer.transformer_blocks.0.img_mlp.gate_layer.lora_A.weight": {"shape": [16, 4096]},
            "transformer.transformer_blocks.0.img_mlp.gate_layer.lora_B.weight": {"shape": [12288, 16]},
            "transformer.transformer_blocks.0.attn.add_k_proj.lora_A.weight": {"shape": [16, 4096]},
            "transformer.transformer_blocks.0.attn.add_k_proj.lora_B.weight": {"shape": [4096, 16]},
        });
        let fit = lora_fit(model, fits.as_object().unwrap());
        assert_eq!(fit, Fit { fits: 4, layers: 5 });
        assert!(fit.usable() && fit.note().unwrap().contains("4 of its 5"));
        let other = json!({
            "diffusion_model.blocks.0.attn.wk.lora_A.weight": {"shape": [256, 6144]},
            "diffusion_model.blocks.0.attn.wk.lora_B.weight": {"shape": [6144, 256]},
            "diffusion_model.transformer_blocks.0.attn.to_k.lora_A.weight": {"shape": [16, 3072]},
            "diffusion_model.transformer_blocks.0.attn.to_k.lora_B.weight": {"shape": [3072, 16]},
        });
        let fit = lora_fit(model, other.as_object().unwrap());
        assert_eq!(fit, Fit { fits: 0, layers: 2 });
        assert!(!fit.usable() && fit.note().unwrap().contains("another model"));
        assert_eq!(Fit { fits: 4, layers: 4 }.note(), None);
    }

    #[test]
    fn unused_lora_layers_are_reported() {
        let mut c = Console::default();
        feed(&mut c, "lora key not loaded: a\nlora key not loaded: b\ngot prompt\n");
        assert_eq!(c.lora_misses, 2);
        let with = Choices { lora: Some(Lora { name: "x.safetensors".into(), strength: 1.0 }), ..Choices::default() };
        assert!(comfy::lora_warning(with.lora.as_ref(), 2).unwrap().contains("2 layers"));
        assert_eq!(comfy::lora_warning(with.lora.as_ref(), 0), None);
        assert_eq!(comfy::lora_warning(None, 2), None);
    }

    #[test]
    fn step_counts_are_read_from_the_console() {
        assert_eq!(parse_step(" 38%|███▊      | 3/8 [00:01<00:02,  2.01it/s]"), Some((3, 8)));
        assert_eq!(parse_step("100%|██████████| 40/40 [00:38<00:00,  1.04it/s]"), Some((40, 40)));
        assert_eq!(parse_step("Prompt executed in 4.95 seconds"), None);
        assert_eq!(parse_step("got prompt"), None);
        let mut c = Console::default();
        feed(&mut c, "got prompt\n  0%|          | 0/8 [00:00<?, ?it/s]\r 25%|██▌       | 2/8 [00:01<00:03,  2.0it/s]\rPrompt executed in 5 seconds\n");
        assert_eq!(c.step, Some((2, 8)));
        assert_eq!(c.tail, ["got prompt", "Prompt executed in 5 seconds"]);
    }

    #[test]
    fn chunked_replies_are_joined() {
        assert_eq!(dechunk_bytes(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"), b"hello world");
    }

    #[test]
    fn a_failed_edit_says_why() {
        let entry = json!({"status": {"status_str": "error", "messages": [["execution_start", {}], ["execution_error", {"exception_message": "out of memory\n", "node_type": "KSampler"}]]}, "outputs": {}});
        let e = finished_media(&entry, Path::new("out"), "").unwrap_err().to_string();
        assert!(e.contains("out of memory in KSampler"), "{e}");
        let ok = json!({"status": {"status_str": "success"}, "outputs": {"8": {"images": [{"filename": "edited-1_00001_.png", "subfolder": "", "type": "output"}]}}});
        assert_eq!(finished_media(&ok, Path::new("out"), "").unwrap(), Path::new("out").join("").join("edited-1_00001_.png"));
    }

    #[test]
    fn a_marked_area_is_covered_and_masked() {
        let joined = cover_args(Path::new("a.jpg"), Area { x: 3, y: 4, w: 50, h: 60 }, Path::new("c.png"), Path::new("m.png")).join(" ");
        assert!(joined.contains("[p]drawbox=x=3:y=4:w=50:h=60:color=magenta:t=fill[c]") && joined.contains("drawbox=x=3:y=4:w=50:h=60:color=white:t=fill,format=gray[m]"), "{joined}");
        assert!(joined.contains("-map [c] -frames:v 1 -update 1 c.png -map [m]") && joined.ends_with("m.png"), "{joined}");
    }

    #[test]
    fn an_edit_under_a_mask_starts_from_the_picture() {
        let within = Within { name: "m.png".into(), size: working_size((1000, 500), 1024), grow: 8 };
        assert_eq!(within.size, (1440, 736));
        let w = workflow("in.png", &["two.png".into()], Some(&within), &Choices::default(), "p");
        assert_eq!(w["6"]["inputs"]["latent_image"], json!(["m5", 0]));
        assert_eq!((&w["m3"]["inputs"]["width"], &w["m3"]["inputs"]["height"]), (&json!(1440), &json!(736)));
        assert_eq!(w["5"]["inputs"]["images.image_2"], json!(["r0", 0]));
        assert!(put_back_args(Path::new("o"), Path::new("e"), Path::new("m"), Area { x: 4, y: 6, w: 100, h: 50 }, Path::new("out")).join(" ").contains("overlay=4:6"));
    }

    #[test]
    fn a_small_mask_is_worked_on_up_close() {
        let mask = |x: std::ops::Range<u32>, y: std::ops::Range<u32>| (0..100 * 100).map(|i| if x.contains(&(i % 100)) && y.contains(&(i / 100)) { 255 } else { 0 }).collect::<Vec<u8>>();
        let part = around(&mask(40..50, 60..70), (100, 100), (4000, 2000)).unwrap();
        // The mask is 400 × 200 at 1600, 1200; there is room around it on each side.
        assert!(part.x < 1400 && part.x + part.w > 2200 && part.y < 1100 && part.y + part.h > 1500, "{part:?}");
        assert!(part.w < 1300 && part.h < 700 && part.x.is_multiple_of(2) && part.y.is_multiple_of(2), "{part:?}");
        let corner = around(&mask(95..100, 0..5), (100, 100), (4000, 2000)).unwrap();
        assert!(corner.x + corner.w == 4000 && corner.y == 0);
        assert_eq!(around(&mask(5..90, 5..90), (100, 100), (4000, 2000)), Some(Area { x: 0, y: 0, w: 4000, h: 2000 }));
        assert_eq!(around(&mask(0..0, 0..0), (100, 100), (4000, 2000)), None);
    }

    #[test]
    #[ignore]
    fn edits_a_picture_in_comfyui() {
        let image = PathBuf::from(std::env::var("UPSCALER_TEST_IMAGE").expect("UPSCALER_TEST_IMAGE"));
        let tools = Tools::find(&crate::config::Config::default()).expect("FFmpeg");
        let comfy = Comfy::find(Path::new(""), Path::new("")).expect("ComfyUI");
        assert!(comfy.missing().is_empty(), "{}", comfy.describe());
        let scratch = std::env::temp_dir();
        let choices = Choices { prompt: "Make the sky dark and stormy. Keep everything else the same.".into(), ..Choices::default() };
        let made = run(&tools, &comfy, &scratch, &image, &choices, &Cancel::default(), &mut |p| eprint!("\r{:40}", p.stage)).expect("edit").path;
        let t = Instant::now();
        assert!(made.is_file() && t.elapsed() < std::time::Duration::from_secs(60));
        let cancel = Cancel::default();
        cancel.cancel();
        let e = run(&tools, &comfy, &scratch, &image, &choices, &cancel, &mut |_| {}).unwrap_err();
        assert!(e.is::<Cancelled>(), "{e:#}");
        stop_server();
    }
}
