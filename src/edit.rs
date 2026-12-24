//! AI editing of pictures by text prompt: Qwen-Image-2.1 in the user's own ComfyUI.
//!
//! Shares the headless ComfyUI runtime in [`crate::comfy`] with [`crate::animate`].

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use crate::comfy::{Comfy, Fit, LORA_STRENGTH, Lora, LoraFile, free_vram, lora_fit, parse_step, server_running, stop_server, with_server};
use crate::comfy::Server;
use crate::job::{Cancel, Progress};
use crate::options::Area;
use crate::tools::Tools;

/// The files Qwen-Image-2.1 needs, by ComfyUI's model folder.
pub const DIFFUSION_MODEL: &str = "qwen_image_2.1_int8_convrot.safetensors";
pub const TEXT_ENCODER: &str = "qwen3vl_8b_int8_convrot.safetensors";
pub const VAE: &str = "qwen_image_2.1_vae_bf16.safetensors";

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
}

/// How many of those there can be.
pub const MAX_REFS: usize = 9;

impl Default for Choices {
    fn default() -> Self {
        Self { prompt: String::new(), quality: Quality::Fast, side: 1024, seed: 42, lora: None, mask: None, area: None, refs: Vec::new() }
    }
}

impl Comfy {
    /// Qwen-Image-2.1 model files that are missing, as `folder/file`.
    pub fn missing(&self) -> Vec<String> {
        [("diffusion_models", DIFFUSION_MODEL), ("text_encoders", TEXT_ENCODER), ("vae", VAE)]
            .into_iter()
            .filter(|(dir, file)| !self.models.join(dir).join(file).is_file())
            .map(|(dir, file)| format!("{dir}/{file}"))
            .collect()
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

/// The ComfyUI workflow (API form) for one Qwen-Image-2.1 edit of `input`.
pub fn workflow(input: &str, refs: &[String], c: &Choices, prefix: &str) -> Value {
    let mut w = json!({
        "1": {"class_type": "UNETLoader", "inputs": {"unet_name": DIFFUSION_MODEL, "weight_dtype": "default"}},
        "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": TEXT_ENCODER, "type": "qwen_image"}},
        "3": {"class_type": "VAELoader", "inputs": {"vae_name": VAE}},
        "4": {"class_type": "LoadImage", "inputs": {"image": input}},
        "9": {"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": "", "strength_model": 1.0}},
        "5": {"class_type": "TextEncodeQwenImage21", "inputs": {
            "clip": ["2", 0], "prompt": c.prompt, "negative_prompt": "", "vae": ["3", 0],
            "resolution": c.side, "images.image_1": ["4", 0]}},
        "6": {"class_type": "KSampler", "inputs": {
            "model": ["1", 0], "seed": c.seed, "steps": c.quality.steps(), "cfg": c.quality.cfg(),
            "sampler_name": "euler", "scheduler": "simple",
            "positive": ["5", 0], "negative": ["5", 1], "latent_image": ["5", 2], "denoise": 1.0}},
        "7": {"class_type": "VAEDecode", "inputs": {"samples": ["6", 0], "vae": ["3", 0]}},
        "8": {"class_type": "SaveImage", "inputs": {"images": ["7", 0], "filename_prefix": prefix}},
    });
    for (n, name) in refs.iter().enumerate() {
        let node = format!("r{n}");
        w["5"]["inputs"][format!("images.image_{}", n + 2)] = json!([node, 0]);
        w[node] = json!({"class_type": "LoadImage", "inputs": {"image": name}});
    }
    match &c.lora {
        Some(lora) => {
            w["9"]["inputs"]["lora_name"] = json!(lora.name);
            w["9"]["inputs"]["strength_model"] = json!(lora.strength);
            w["6"]["inputs"]["model"] = json!(["9", 0]);
        }
        None => {
            w.as_object_mut().map(|o| o.remove("9"));
        }
    }
    w
}

/// `holiday.jpg` → `holiday (edited).png`, or `holiday (edited 2).png` and so on when taken.
pub fn default_output(original: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let stem = original.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "picture".into());
    let dir = original.parent().unwrap_or(Path::new(""));
    (1..)
        .map(|n| dir.join(if n == 1 { format!("{stem} (edited).png") } else { format!("{stem} (edited {n}).png") }))
        .find(|p| !taken(p))
        .unwrap_or_default()
}

/// A finished edit: ComfyUI's PNG, and anything the user should know about how it went.
#[derive(Debug, Clone)]
pub struct Edited {
    pub path: PathBuf,
    pub warning: Option<String>,
}

fn lora_warning(choices: &Choices, misses: usize) -> Option<String> {
    let lora = choices.lora.as_ref()?;
    (misses > 0).then(|| format!("ComfyUI couldn't use {misses} layers of the LoRA {}: it may be made for another model, so it may have had little or no effect.", lora.name))
}

fn to_png(tools: &Tools, picture: &Path, to: &Path) -> Result<()> {
    let out = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(picture)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(to)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting FFmpeg")?;
    if !out.status.success() {
        bail!("FFmpeg could not read {}: {}", picture.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn run_on_server(server: &mut Server, tools: &Tools, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    if choices.prompt.trim().is_empty() {
        bail!("Say what to change first.");
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut names = Vec::new();
    let mut sent = Ok(());
    for (n, p) in std::iter::once(picture).chain(choices.refs.iter().take(MAX_REFS).map(PathBuf::as_path)).enumerate() {
        let name = format!("edit-{stamp}-{n}.png");
        sent = to_png(tools, p, &server.input_dir().join(&name));
        names.push(name);
        if sent.is_err() {
            break;
        }
    }
    let prefix = format!("edited-{stamp}");
    let res = sent.and_then(|()| server.submit_and_wait("qwen-edit", workflow(&names[0], &names[1..], choices, &prefix), "Preparing the edit", "Editing", cancel, report));
    for n in &names {
        let _ = std::fs::remove_file(server.input_dir().join(n));
    }
    let res = res?;
    Ok(Edited { path: res.path, warning: lora_warning(choices, res.lora_misses) })
}

/// FFmpeg arguments that composite `edited` over `original` through grayscale `mask`
/// (white = edited region, black = original pixels), with a slight soft feather (`gblur=sigma=2`).
pub fn mask_composite_args(original: &Path, edited: &Path, mask: &Path, out: &Path) -> Vec<String> {
    let filter = "[1:v][0:v]scale2ref=flags=lanczos[ed][orig1];\
                  [2:v][orig1]scale2ref=flags=bilinear[ms][orig];\
                  [ed]format=rgba[ed_rgba];\
                  [ms]format=gray,gblur=sigma=2[mask];\
                  [ed_rgba][mask]alphamerge[fg];\
                  [orig]format=rgba[bg];\
                  [bg][fg]overlay=0:0:format=rgb[out]";
    vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        original.display().to_string(),
        "-i".into(),
        edited.display().to_string(),
        "-i".into(),
        mask.display().to_string(),
        "-filter_complex".into(),
        filter.into(),
        "-map".into(),
        "[out]".into(),
        "-frames:v".into(),
        "1".into(),
        "-update".into(),
        "1".into(),
        out.display().to_string(),
    ]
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
    let _gpu = crate::vram::claim_edit();
    let missing = comfy.missing();
    if !missing.is_empty() {
        bail!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}. Download them in ComfyUI (the Qwen Image 2.1 edit template lists them).", comfy.models.display(), missing.join(", "));
    }
    if let Some(lora) = &choices.lora
        && !comfy.models.join("loras").join(&lora.name).is_file()
    {
        bail!("The LoRA {} isn't in {}.", lora.name, comfy.models.join("loras").display());
    }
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

/// Edits what the model is `shown`. With a mask, the rest comes from `picture`.
#[allow(clippy::too_many_arguments)]
fn edit_with(tools: &Tools, comfy: &Comfy, scratch: &Path, shown: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    let alpha = crate::media::Media::probe(tools, picture)?.video.alpha;
    let Edited { path: mut made, warning } = with_server(comfy, scratch, cancel, report, |server, report| run_on_server(server, tools, shown, choices, cancel, report))?;
    if let Some(mask) = &choices.mask {
        report(Progress { stage: "Compositing mask".into(), fraction: Some(1.0), ..Progress::default() });
        let composited = made.with_extension("masked.png");
        let out = tools
            .ffmpeg()
            .args(mask_composite_args(picture, &made, mask, &composited))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("starting FFmpeg")?;
        let _ = std::fs::remove_file(&made);
        if !out.status.success() {
            let _ = std::fs::remove_file(&composited);
            bail!("FFmpeg could not composite the mask: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        made = composited;
    }
    if alpha {
        return Ok(Edited { path: made, warning });
    }
    let opaque = made.with_extension("rgb.png");
    let out = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(&made)
        .args(["-frames:v", "1", "-update", "1", "-pix_fmt", "rgb24"])
        .arg(&opaque)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("starting FFmpeg")?;
    let _ = std::fs::remove_file(&made);
    if !out.status.success() {
        bail!("FFmpeg could not save the edit: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(Edited { path: opaque, warning })
}

/// Moves a finished edit to `output`, across drives if needed, through a partial file.
pub fn save(made: &Path, output: &Path) -> Result<()> {
    crate::comfy::save_file(made, output)
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::time::Instant;

    use super::*;
    use crate::comfy::{Console, dechunk, finished_media};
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
        let c = Choices { prompt: "make the sky stormy".into(), quality: Quality::Best, side: 1536, seed: 7, lora: None, mask: None, refs: Vec::new(), area: None };
        let w = workflow("in.png", &[], &c, "edited-1");
        assert!(w.get("9").is_none(), "no LoRA node without a LoRA");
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
        let fast = workflow("in.png", &[], &Choices::default(), "p");
        assert_eq!((fast["6"]["inputs"]["steps"].as_u64(), fast["6"]["inputs"]["cfg"].as_f64()), (Some(8), Some(1.0)));
    }

    #[test]
    fn a_lora_goes_between_the_model_and_the_sampler() {
        let c = Choices { prompt: "x".into(), lora: Some(Lora { name: "styles\\film.safetensors".into(), strength: 0.75 }), ..Choices::default() };
        let w = workflow("in.png", &[], &c, "p");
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
        assert!(lora_warning(&with, 2).unwrap().contains("2 layers"));
        assert_eq!(lora_warning(&with, 0), None);
        assert_eq!(lora_warning(&Choices::default(), 2), None);
    }

    #[test]
    fn edits_are_named_after_the_original_without_replacing_others() {
        let o = Path::new("D:/pics/holiday.jpg");
        assert_eq!(default_output(o, |_| false), Path::new("D:/pics/holiday (edited).png"));
        let taken = |p: &Path| p.ends_with("holiday (edited).png") || p.ends_with("holiday (edited 2).png");
        assert_eq!(default_output(o, taken), Path::new("D:/pics/holiday (edited 3).png"));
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
        assert_eq!(dechunk("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"), "hello world");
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
    fn mask_composite_builds_feathered_alphamerge_overlay() {
        let args = mask_composite_args(Path::new("orig.jpg"), Path::new("ed.png"), Path::new("mask.png"), Path::new("out.png"));
        let joined = args.join(" ");
        assert!(joined.contains("-i orig.jpg -i ed.png -i mask.png"), "{joined}");
        assert!(joined.contains("-filter_complex"), "{joined}");
        assert!(joined.contains("scale2ref"), "{joined}");
        assert!(joined.contains("gblur=sigma=2"), "{joined}");
        assert!(joined.contains("alphamerge"), "{joined}");
        assert!(joined.contains("overlay=0:0:format=rgb"), "{joined}");
        assert_eq!(args.last().map(String::as_str), Some("out.png"));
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
