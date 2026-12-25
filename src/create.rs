//! Pictures and short clips from a description alone, in the user's own ComfyUI: pictures with
//! Qwen-Image-2.1, clips with a Wan 2.2 model that can start from nothing.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::animate::{self, Length, Resolution, WanBackend};
use crate::comfy::{Comfy, Lora, with_server};
use crate::edit::{DIFFUSION_MODEL, Quality, TEXT_ENCODER, VAE};
use crate::job::{Cancel, Progress};
use crate::video_edit::{self, V2vBackend};

/// The shape of what is made, as width to height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
pub enum Shape {
    #[default]
    Square,
    Portrait,
    Tall,
    Landscape,
    Wide,
}

impl Shape {
    pub const ALL: [Shape; 5] = [Shape::Tall, Shape::Portrait, Shape::Square, Shape::Landscape, Shape::Wide];

    pub fn ratio(self) -> (u32, u32) {
        match self {
            Shape::Square => (1, 1),
            Shape::Portrait => (3, 4),
            Shape::Tall => (9, 16),
            Shape::Landscape => (4, 3),
            Shape::Wide => (16, 9),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Shape::Square => "1:1",
            Shape::Portrait => "3:4",
            Shape::Tall => "9:16",
            Shape::Landscape => "4:3",
            Shape::Wide => "16:9",
        }
    }

    /// About `side` × `side` pixels in this shape, in steps the picture model works in.
    pub fn picture_size(self, side: u32) -> (u32, u32) {
        let (w, h) = self.ratio();
        let ratio = f64::from(w) / f64::from(h);
        let snap = |v: f64| ((v / 32.0).round().max(8.0) as u32) * 32;
        (snap(f64::from(side) * ratio.sqrt()), snap(f64::from(side) / ratio.sqrt()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PictureChoices {
    pub prompt: String,
    pub shape: Shape,
    /// One of [`crate::edit::SIZES`].
    pub side: u32,
    pub quality: Quality,
    pub seed: u64,
    pub lora: Option<Lora>,
}

impl Default for PictureChoices {
    fn default() -> Self {
        Self { prompt: String::new(), shape: Shape::Square, side: 1024, quality: Quality::Fast, seed: 42, lora: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipChoices {
    pub prompt: String,
    pub negative_prompt: String,
    pub shape: Shape,
    pub length: Length,
    pub resolution: Resolution,
    pub quality: animate::Quality,
    pub seed: u64,
    pub lora: Option<Lora>,
    pub model: Option<String>,
}

impl Default for ClipChoices {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            negative_prompt: animate::DEFAULT_NEGATIVE.into(),
            shape: Shape::Wide,
            length: Length::default(),
            resolution: Resolution::default(),
            quality: animate::Quality::default(),
            seed: 42,
            lora: None,
            model: None,
        }
    }
}

/// Steps for a picture from nothing. With the 8 that do for an edit, a fine grid stays visible;
/// ComfyUI's own workflow for this model takes 25.
pub fn picture_steps(quality: Quality) -> u32 {
    match quality {
        Quality::Fast => 25,
        Quality::Best => quality.steps(),
    }
}

/// The same model, trained further to need 8 steps for a picture from nothing. [`Quality::Fast`]
/// uses it when it is there.
pub const TURBO: &str = "qwen_image_2.1_turbo_int8_convrot.safetensors";
/// The noise at each of its steps, from ComfyUI's own workflow for it. It was made for these.
const TURBO_SIGMAS: &str = "1.0, 0.978453, 0.95418, 0.926626, 0.89508, 0.845148, 0.704534, 0.414568, 0";

impl Comfy {
    pub fn has_turbo(&self) -> bool {
        self.models.join("diffusion_models").join(TURBO).is_file()
    }
}

/// Makes a picture workflow use [`TURBO`].
fn with_turbo(w: &mut Value) {
    w["1"]["inputs"]["unet_name"] = json!(TURBO);
    w["t1"] = json!({"class_type": "ManualSigmas", "inputs": {"sigmas": TURBO_SIGMAS}});
    w["t2"] = json!({"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler"}});
    let old = w["6"]["inputs"].take();
    w["6"] = json!({"class_type": "SamplerCustom", "inputs": {
        "model": old["model"], "add_noise": true, "noise_seed": old["seed"], "cfg": 1.0,
        "positive": old["positive"], "negative": old["negative"], "latent_image": old["latent_image"],
        "sampler": ["t2", 0], "sigmas": ["t1", 0]}});
}

pub fn picture_workflow(c: &PictureChoices, prefix: &str) -> Value {
    let (width, height) = c.shape.picture_size(c.side);
    let mut w = json!({
        "1": {"class_type": "UNETLoader", "inputs": {"unet_name": DIFFUSION_MODEL, "weight_dtype": "default"}},
        "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": TEXT_ENCODER, "type": "qwen_image"}},
        "3": {"class_type": "VAELoader", "inputs": {"vae_name": VAE}},
        "5": {"class_type": "TextEncodeQwenImage21", "inputs": {"clip": ["2", 0], "prompt": c.prompt, "negative_prompt": "", "vae": ["3", 0], "resolution": c.side}},
        "4": {"class_type": "EmptyLatentImage", "inputs": {"width": width, "height": height, "batch_size": 1}},
        "6": {"class_type": "KSampler", "inputs": {
            "model": ["1", 0], "seed": c.seed, "steps": picture_steps(c.quality), "cfg": c.quality.cfg(),
            "sampler_name": "euler", "scheduler": "simple",
            "positive": ["5", 0], "negative": ["5", 1], "latent_image": ["4", 0], "denoise": 1.0}},
        "7": {"class_type": "VAEDecode", "inputs": {"samples": ["6", 0], "vae": ["3", 0]}},
        "8": {"class_type": "SaveImage", "inputs": {"images": ["7", 0], "filename_prefix": prefix}},
    });
    if let Some(lora) = &c.lora {
        w["9"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": lora.name, "strength_model": lora.strength}});
        w["6"]["inputs"]["model"] = json!(["9", 0]);
    }
    w
}

/// A model that can make a clip from nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipModel {
    Vace(V2vBackend),
    Wan5B(WanBackend),
}

impl ClipModel {
    pub fn id(&self) -> &str {
        match self {
            ClipModel::Vace(b) => b.id(),
            ClipModel::Wan5B(b) => b.id(),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            ClipModel::Vace(b) => b.label(),
            ClipModel::Wan5B(b) => b.label(),
        }
    }

    pub fn fps(&self) -> f32 {
        match self {
            ClipModel::Vace(b) => b.fps(),
            ClipModel::Wan5B(b) => b.fps(),
        }
    }

    pub fn has_fast_accel(&self) -> bool {
        match self {
            ClipModel::Vace(b) => b.has_fast_accel(),
            ClipModel::Wan5B(b) => b.has_fast_accel(),
        }
    }

    pub fn diffusion_model(&self) -> &str {
        match self {
            ClipModel::Vace(b) => b.primary_diffusion_model(),
            ClipModel::Wan5B(b) => b.primary_diffusion_model(),
        }
    }

    fn step(&self) -> u32 {
        match self {
            ClipModel::Vace(b) => b.spatial_step(),
            ClipModel::Wan5B(b) => b.spatial_step(),
        }
    }

    pub fn size(&self, c: &ClipChoices) -> (u32, u32) {
        let (w, h) = c.shape.ratio();
        animate::target_size(w * 100, h * 100, c.resolution.short_side(), self.step())
    }
}

impl Comfy {
    /// The models here that can make a clip from a description, best first.
    pub fn clip_models(&self) -> Vec<ClipModel> {
        let vace = self.v2v_inventory().backends.into_iter().filter(V2vBackend::supports_vace_controls).map(ClipModel::Vace);
        let wan = self.wan_inventory().backends.into_iter().filter(|b| matches!(b, WanBackend::Ti2v5B { .. })).map(ClipModel::Wan5B);
        vace.chain(wan).collect()
    }
}

pub fn pick<'a>(models: &'a [ClipModel], id: Option<&str>) -> Option<&'a ClipModel> {
    models.iter().find(|m| Some(m.id()) == id).or(models.first())
}

/// The clip workflows of [`crate::video_edit`] and [`crate::animate`], without what they start
/// from: those nodes then make their own empty start.
pub fn clip_workflow(model: &ClipModel, c: &ClipChoices, prefix: &str) -> Value {
    let size = model.size(c);
    let mut w = match model {
        ClipModel::Vace(b) => {
            let v = video_edit::Choices {
                prompt: c.prompt.clone(),
                negative_prompt: c.negative_prompt.clone(),
                quality: c.quality,
                resolution: c.resolution,
                seed: c.seed,
                lora: c.lora.clone(),
                ..Default::default()
            };
            video_edit::workflow(b, ("", None, None), size, animate::frame_count(c.length.seconds(), b.fps()), &v, prefix)
        }
        ClipModel::Wan5B(b) => {
            let a = animate::Choices {
                prompt: c.prompt.clone(),
                negative_prompt: c.negative_prompt.clone(),
                quality: c.quality,
                resolution: c.resolution,
                length: c.length,
                seed: c.seed,
                lora: c.lora.clone(),
                ..Default::default()
            };
            animate::workflow(b, "", None, size, &a, prefix)
        }
    };
    if let Some(nodes) = w.as_object_mut() {
        nodes.retain(|_, n| !["LoadVideo", "GetVideoComponents", "LoadImage"].iter().any(|k| n["class_type"] == *k));
        for n in nodes.values_mut() {
            if let Some(inputs) = n["inputs"].as_object_mut() {
                inputs.remove("control_video");
                inputs.remove("start_image");
            }
        }
    }
    w
}

/// What was made, still in ComfyUI's output folder.
pub struct Made {
    pub path: PathBuf,
    pub model: String,
    pub warning: Option<String>,
}

fn check(comfy: &Comfy, prompt: &str, lora: Option<&Lora>) -> Result<()> {
    if prompt.trim().is_empty() {
        bail!("Describe what to make first.");
    }
    if let Some(l) = lora
        && !comfy.models.join("loras").join(&l.name).is_file()
    {
        bail!("The LoRA {} isn't in {}.", l.name, comfy.models.join("loras").display());
    }
    Ok(())
}

fn warning(lora: Option<&Lora>, misses: usize) -> Option<String> {
    lora.filter(|_| misses > 0).map(|l| format!("ComfyUI couldn't use {misses} layers of the LoRA {}, so it may not show fully.", l.name))
}

fn stamp() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

pub fn picture(comfy: &Comfy, scratch: &Path, c: &PictureChoices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Made> {
    let _gpu = crate::vram::claim_edit();
    check(comfy, &c.prompt, c.lora.as_ref())?;
    let missing = comfy.missing();
    if !missing.is_empty() {
        bail!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}.", comfy.models.display(), missing.join(", "));
    }
    // The same family as edits: the same model stays loaded.
    let mut w = picture_workflow(c, &format!("made-{}", stamp()));
    // LoRAs are made for the usual model, so they get it.
    let turbo = c.quality == Quality::Fast && c.lora.is_none() && comfy.has_turbo();
    if turbo {
        with_turbo(&mut w);
    }
    let res = with_server(comfy, scratch, cancel, report, |server, report| server.submit_and_wait("qwen-edit", w, "Preparing the picture", "Making the picture", cancel, report))?;
    Ok(Made { path: res.path, model: if turbo { "Qwen-Image-2.1 Turbo" } else { "Qwen-Image-2.1" }.into(), warning: warning(c.lora.as_ref(), res.lora_misses) })
}

pub fn clip(comfy: &Comfy, scratch: &Path, c: &ClipChoices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Made> {
    let _gpu = crate::vram::claim_edit();
    check(comfy, &c.prompt, c.lora.as_ref())?;
    let models = comfy.clip_models();
    let model = pick(&models, c.model.as_deref()).context("None of the video models in ComfyUI can make a clip from a description alone. Wan 2.2 Fun VACE or TI2V-5B can.")?;
    let w = clip_workflow(model, c, &format!("clip-{}", stamp()));
    let family = match model {
        ClipModel::Vace(_) => "wan-v2v",
        ClipModel::Wan5B(_) => "wan-i2v",
    };
    let res = with_server(comfy, scratch, cancel, report, |server, report| server.submit_and_wait(family, w, "Loading the video model", "Making the clip", cancel, report))?;
    Ok(Made { path: res.path, model: model.label().into(), warning: warning(c.lora.as_ref(), res.lora_misses) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every link in a workflow leads to a node that is there.
    fn whole(w: &Value) {
        let nodes = w.as_object().unwrap();
        for (id, n) in nodes {
            for (name, v) in n["inputs"].as_object().unwrap() {
                if let Some([to, _]) = v.as_array().map(Vec::as_slice) {
                    assert!(nodes.contains_key(to.as_str().unwrap()), "{id}.{name} leads to {to}, which isn't there");
                }
            }
        }
    }

    #[test]
    fn shapes_keep_their_ratio_and_size() {
        assert_eq!(Shape::Square.picture_size(1024), (1024, 1024));
        assert_eq!(Shape::Wide.picture_size(1024), (1376, 768));
        for s in Shape::ALL {
            let (w, h) = s.picture_size(1536);
            let (a, b) = s.ratio();
            assert!(w % 32 == 0 && h % 32 == 0);
            assert!((f64::from(w) / f64::from(h) / (f64::from(a) / f64::from(b)) - 1.0).abs() < 0.04, "{s:?} {w}x{h}");
        }
    }

    #[test]
    fn a_picture_starts_from_nothing_in_the_shape_asked_for() {
        let c = PictureChoices { prompt: "a lighthouse".into(), shape: Shape::Tall, lora: Some(Lora { name: "a.safetensors".into(), strength: 0.5 }), ..Default::default() };
        let w = picture_workflow(&c, "p");
        whole(&w);
        assert!(w["5"]["inputs"].get("images.image_1").is_none());
        assert_eq!((&w["4"]["inputs"]["width"], &w["4"]["inputs"]["height"]), (&json!(768), &json!(1376)));
        assert_eq!(w["6"]["inputs"]["model"], json!(["9", 0]));
        whole(&picture_workflow(&PictureChoices::default(), "p"));

        // The same with the model for few steps.
        let mut w = picture_workflow(&c, "p");
        with_turbo(&mut w);
        whole(&w);
        assert_eq!((&w["6"]["class_type"], &w["6"]["inputs"]["noise_seed"], &w["1"]["inputs"]["unet_name"]), (&json!("SamplerCustom"), &json!(c.seed), &json!(TURBO)));
        assert_eq!((&w["6"]["inputs"]["model"], &w["6"]["inputs"]["latent_image"]), (&json!(["9", 0]), &json!(["4", 0])));
    }

    #[test]
    fn clips_leave_out_what_they_would_start_from() {
        let s = String::from;
        let vace = ClipModel::Vace(V2vBackend::WanVace14B {
            id: s("v"), label: s("V"), high_model: s("h"), low_model: s("l"), vae: s("vae"), text_encoder: s("t"), high_lightning: Some(s("hl")), low_lightning: Some(s("ll")),
        });
        let single = ClipModel::Vace(V2vBackend::WanVaceSingle { id: s("o"), label: s("O"), model: s("m"), vae: s("vae"), text_encoder: s("t"), rapid: true });
        let small = ClipModel::Wan5B(WanBackend::Ti2v5B { id: s("5"), label: s("5B"), model: s("m"), vae: s("vae"), text_encoder: s("t") });
        let c = ClipChoices { prompt: "waves".into(), shape: Shape::Tall, ..Default::default() };
        for m in [&vace, &single, &small] {
            let w = clip_workflow(m, &c, "p");
            whole(&w);
            assert!(!w.to_string().contains("LoadVideo") && !w.to_string().contains("LoadImage"), "{w}");
            let (width, height) = m.size(&c);
            assert!(width < height && w.to_string().contains(&format!("\"width\":{width}")), "{w}");
        }
        let all = [vace.clone(), small];
        assert_eq!(pick(&all, Some("5")).unwrap().id(), "5");
        assert_eq!(pick(&all, Some("gone")).unwrap().id(), "v");
    }
}
