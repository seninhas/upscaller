//! Pictures and short clips from a description alone, in the user's own ComfyUI: pictures with
//! Qwen-Image-2.1, clips with a Wan 2.2 model that can start from nothing.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::animate::{self, Length, LtxFiles, Resolution, WanBackend};
use crate::comfy::{self, Comfy, Lora, with_server};
use crate::edit::{self, DIFFUSION_MODEL, FLUX2_TEXT_ENCODER, FLUX2_VAE, Flux2Files, MAX_REFS, Quality, TEXT_ENCODER};
use crate::job::{Cancel, Progress};
use crate::tools::Tools;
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
        let (w, h) = crate::edit::working_size(self.ratio(), side);
        (w.max(256), h.max(256))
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
    /// Pictures of who and what is in it, named in the prompt as picture 1, 2 and so on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<PathBuf>,
    /// Optional model override from the contextual registry (e.g. `"flux2-klein-4b"`, `"qwen-2.1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
}

impl Default for PictureChoices {
    fn default() -> Self {
        Self { prompt: String::new(), shape: Shape::Square, side: 1024, quality: Quality::Fast, seed: 42, lora: None, refs: Vec::new(), model_override: None }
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
    /// Optional model override from the contextual registry (e.g. `"ltx-2.3"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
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
            model_override: None,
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

/// `refs` are the names of [`PictureChoices::refs`] in ComfyUI's input folder.
pub fn picture_workflow_with_encoder(c: &PictureChoices, refs: &[String], text_encoder: &str, prefix: &str) -> Value {
    let (width, height) = c.shape.picture_size(c.side);
    let prompt = if refs.is_empty() { c.prompt.clone() } else { edit::map_ref_mentions(&c.prompt, 0, refs.len()) };
    let resolution = if !refs.is_empty() && c.side == 1024 {
        0
    } else {
        edit::safe_qwen_resolution(None, c.quality, c.side, false)
    };
    let mut w = edit::base_workflow_with_encoder(&prompt, resolution, picture_steps(c.quality), c.quality.cfg(), c.seed, json!(["4", 0]), c.lora.as_ref(), text_encoder, prefix);
    w["4"] = json!({"class_type": "EmptyLatentImage", "inputs": {"width": width, "height": height, "batch_size": 1}});
    edit::with_pictures(&mut w, refs, 1);
    edit::apply_qwen_cache(&mut w, refs.len(), text_encoder);
    w
}

/// `refs` are the names of [`PictureChoices::refs`] in ComfyUI's input folder.
pub fn picture_workflow(c: &PictureChoices, refs: &[String], prefix: &str) -> Value {
    picture_workflow_with_encoder(c, refs, TEXT_ENCODER, prefix)
}

/// Stock ComfyUI `FLUX.2 [klein]` text-to-image (and multi-reference) workflow builder.
pub fn flux2_workflow(files: &Flux2Files, c: &PictureChoices, refs: &[String], prefix: &str) -> Value {
    let (width, height) = c.shape.picture_size(c.side);
    let prompt = if refs.is_empty() { c.prompt.clone() } else { edit::map_ref_mentions(&c.prompt, 0, refs.len()) };
    let (steps, guidance) = match c.quality {
        Quality::Fast => (8, 3.5),
        Quality::Best => (28, 3.5),
    };
    edit::build_flux2_workflow(files, &prompt, (width, height), steps, guidance, c.seed, c.lora.as_ref(), refs, prefix)
}

/// Stock ComfyUI `LTX-2.3 / LTX-Video` text-to-video workflow builder.
pub fn ltx_workflow(files: &LtxFiles, c: &ClipChoices, prefix: &str) -> Value {
    let (rw, rh) = c.shape.ratio();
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
    animate::ltx_workflow(files, None, (rw * 100, rh * 100), &a, prefix)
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

/// The clip workflows of [`crate::video_edit`] and [`crate::animate`], without a starting
/// picture or video: those nodes make their own empty start.
pub fn clip_workflow(model: &ClipModel, c: &ClipChoices, prefix: &str) -> Value {
    let size = model.size(c);
    match model {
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
            video_edit::workflow(b, (None, None, None), size, animate::frame_count(c.length.seconds(), b.fps()), &v, prefix)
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
            animate::workflow(b, None, None, size, &a, prefix)
        }
    }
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
    comfy::check_lora(comfy, lora)
}

pub fn picture(tools: &Tools, comfy: &Comfy, scratch: &Path, c: &PictureChoices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Made> {
    check(comfy, &c.prompt, c.lora.as_ref())?;
    if let Some(override_id) = c.model_override.as_deref()
        && edit::is_flux2_override(override_id)
    {
        let files = comfy
            .find_flux2(override_id)
            .with_context(|| format!("ComfyUI is missing FLUX.2 [klein] files for {override_id} in {} (diffusion_models/, text_encoders/{FLUX2_TEXT_ENCODER}, vae/{FLUX2_VAE}).", comfy.models.display()))?;
        if files.is_9b {
            crate::vram::check_ram_for(&files.label, crate::vram::HIGH_RAM_MODEL_MIN_MB)?;
        }
        let res = with_server(comfy, scratch, cancel, report, |server, report| {
            let (refs, _temp) = edit::put_pictures(server, tools, c.refs.iter().take(MAX_REFS).map(PathBuf::as_path))?;
            let w = flux2_workflow(&files, c, &refs, &format!("made-{}", comfy::stamp()));
            server.submit_and_wait(&files.unet, w, "Preparing the picture", "Making the picture", cancel, report)
        })?;
        return Ok(Made { path: res.path, model: files.label, warning: comfy::lora_warning(c.lora.as_ref(), res.lora_misses) });
    }
    let missing = comfy.missing();
    if !missing.is_empty() {
        bail!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}.", comfy.models.display(), missing.join(", "));
    }
    let text_encoder = comfy.qwen_text_encoder().unwrap_or_else(|| TEXT_ENCODER.to_string());
    // LoRAs are made for the usual model, so they get it unless the user explicitly requested Turbo.
    let turbo = match c.model_override.as_deref() {
        Some("qwen-2.1") => false,
        Some("qwen-2.1-turbo") => comfy.has_turbo(),
        _ => c.quality == Quality::Fast && c.lora.is_none() && comfy.has_turbo(),
    };
    let family = if turbo { TURBO } else { DIFFUSION_MODEL };
    let res = with_server(comfy, scratch, cancel, report, |server, report| {
        let (refs, _temp) = edit::put_pictures(server, tools, c.refs.iter().take(MAX_REFS).map(PathBuf::as_path))?;
        let mut w = picture_workflow_with_encoder(c, &refs, &text_encoder, &format!("made-{}", comfy::stamp()));
        if turbo {
            with_turbo(&mut w);
        }
        server.submit_and_wait(family, w, "Preparing the picture", "Making the picture", cancel, report)
    })?;
    Ok(Made { path: res.path, model: if turbo { "Qwen-Image-2.1 Turbo" } else { "Qwen-Image-2.1" }.into(), warning: comfy::lora_warning(c.lora.as_ref(), res.lora_misses) })
}

pub fn clip(comfy: &Comfy, scratch: &Path, c: &ClipChoices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Made> {
    check(comfy, &c.prompt, c.lora.as_ref())?;
    let wanted = c.model_override.as_deref().or(c.model.as_deref());
    if wanted.is_some_and(animate::is_ltx_override) {
        crate::vram::check_ram_for("LTX-2.3", crate::vram::HIGH_RAM_MODEL_MIN_MB)?;
        let files = comfy
            .find_ltx()
            .with_context(|| format!("LTX-2.3 model files missing in {} (checkpoints/ or diffusion_models/ + text_encoders/).", comfy.models.display()))?;
        let w = ltx_workflow(&files, c, &format!("clip-{}", comfy::stamp()));
        let res = with_server(comfy, scratch, cancel, report, |server, report| server.submit_and_wait(&files.id, w, "Loading LTX-2.3 model", "Making the clip", cancel, report))?;
        return Ok(Made { path: res.path, model: files.label, warning: comfy::lora_warning(c.lora.as_ref(), res.lora_misses) });
    }
    let models = comfy.clip_models();
    let model = pick(&models, wanted).context("None of the video models in ComfyUI can make a clip from a description alone. Wan 2.2 Fun VACE or TI2V-5B can.")?;
    let w = clip_workflow(model, c, &format!("clip-{}", comfy::stamp()));
    let res = with_server(comfy, scratch, cancel, report, |server, report| server.submit_and_wait(model.id(), w, "Loading the video model", "Making the clip", cancel, report))?;
    Ok(Made { path: res.path, model: model.label().into(), warning: comfy::lora_warning(c.lora.as_ref(), res.lora_misses) })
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
        let w = picture_workflow(&c, &[], "p");
        whole(&w);
        assert!(w["5"]["inputs"].get("images.image_1").is_none());
        assert_eq!((&w["4"]["inputs"]["width"], &w["4"]["inputs"]["height"]), (&json!(768), &json!(1376)));
        assert_eq!(w["6"]["inputs"]["model"], json!(["9", 0]));
        whole(&picture_workflow(&PictureChoices::default(), &[], "p"));

        // With pictures of who is in it, it still has its own shape, uses QwenImage21Cache,
        // maps @1..@9 to picture 1..9, and avoids resolution = 1024.
        let c_refs = PictureChoices { prompt: "@1 beside @2".into(), ..c.clone() };
        let w = picture_workflow(&c_refs, &["a.png".into(), "b.png".into()], "p");
        whole(&w);
        assert_eq!((&w["r1"]["inputs"]["image"], &w["5"]["inputs"]["images.image_2"]), (&json!("b.png"), &json!(["r1", 0])));
        assert_eq!(w["5"]["inputs"]["prompt"], "picture 1 beside picture 2");
        assert_eq!(w["5"]["inputs"]["resolution"], 0);
        assert_eq!(w["cache"]["class_type"], "QwenImage21Cache");
        assert_eq!(w["cache"]["inputs"]["device"], "gpu");
        assert_eq!(w["6"]["inputs"]["model"], json!(["cache", 0]));
        assert_eq!(w["6"]["inputs"]["latent_image"], json!(["4", 0]));

        // The same with the model for few steps (and with refs, SamplerCustom keeps cache link).
        let mut w = picture_workflow(&c_refs, &["a.png".into()], "p");
        with_turbo(&mut w);
        whole(&w);
        assert_eq!((&w["6"]["class_type"], &w["6"]["inputs"]["noise_seed"], &w["1"]["inputs"]["unet_name"]), (&json!("SamplerCustom"), &json!(c.seed), &json!(TURBO)));
        assert_eq!((&w["6"]["inputs"]["model"], &w["6"]["inputs"]["latent_image"]), (&json!(["cache", 0]), &json!(["4", 0])));

        // FLUX.2 [klein] create workflow.
        let files = Flux2Files {
            id: "flux2-klein-4b".into(),
            label: "FLUX.2 [klein] 4B".into(),
            unet: edit::FLUX2_KLEIN_4B.into(),
            text_encoder: FLUX2_TEXT_ENCODER.into(),
            vae: FLUX2_VAE.into(),
            is_9b: false,
        };
        let wf = flux2_workflow(&files, &c_refs, &["a.png".into()], "p");
        whole(&wf);
        assert_eq!(wf["4"]["class_type"], "EmptyFlux2LatentImage");
        assert_eq!(wf["kv"]["class_type"], "FluxKVCache");
        assert_eq!(wf["5"]["inputs"]["text"], "picture 1 beside @2");
    }

    #[test]
    fn ltx_clip_workflow_builds_valid_graph() {
        let files = LtxFiles {
            id: "ltx-2.3".into(),
            label: "LTX-2.3".into(),
            model: "ltx-2-19b-dev.safetensors".into(),
            is_checkpoint: true,
            text_encoder: "t5xxl_fp8_e4m3fn.safetensors".into(),
            vae: None,
        };
        let c = ClipChoices { prompt: "waves".into(), shape: Shape::Wide, ..Default::default() };
        let w = ltx_workflow(&files, &c, "p");
        whole(&w);
        assert_eq!(w["8"]["class_type"], "EmptyLTXVLatentVideo");
        assert_eq!(w["12"]["class_type"], "LTXVScheduler");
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
