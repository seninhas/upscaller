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

/// Makes the model need 8 steps instead of 25 to 40. Used for [`Quality::Fast`] when it is there.
pub const TURBO: &str = "qwen_image_2.1_turbo_lora_avg_rank_178_bf16.safetensors";
/// The noise at each of its steps, from ComfyUI's own workflow for it. It was made for these.
const TURBO_SIGMAS: &str = "1.0, 0.978453, 0.95418, 0.926626, 0.89508, 0.845148, 0.704534, 0.414568, 0";

/// Makes a picture workflow run with [`TURBO`]. Its sampler is node 6 and its model is node 1.
pub(crate) fn with_turbo(w: &mut Value) {
    w["t1"] = json!({"class_type": "LoraLoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": TURBO, "strength_model": 1.0}});
    // Another LoRA goes on top of it.
    let model = if w.get("9").is_some() {
        w["9"]["inputs"]["model"] = json!(["t1", 0]);
        json!(["9", 0])
    } else {
        json!(["t1", 0])
    };
    w["t2"] = json!({"class_type": "ManualSigmas", "inputs": {"sigmas": TURBO_SIGMAS}});
    w["t3"] = json!({"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler"}});
    let old = w["6"]["inputs"].take();
    w["6"] = json!({"class_type": "SamplerCustom", "inputs": {
        "model": model, "add_noise": true, "noise_seed": old["seed"], "cfg": 1.0,
        "positive": old["positive"], "negative": old["negative"], "latent_image": old["latent_image"],
        "sampler": ["t3", 0], "sigmas": ["t2", 0]}});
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

    /// Whether pictures of this quality are made with [`TURBO`].
    pub fn turbo(&self, quality: Quality) -> bool {
        quality == Quality::Fast && self.models.join("loras").join(TURBO).is_file()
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
fn working_size((w, h): (u32, u32), side: u32) -> (u32, u32) {
    let (area, ratio) = (f64::from(side).powi(2), f64::from(w.max(1)) / f64::from(h.max(1)));
    let snap = |v: f64| ((v / 32.0).round_ties_even().max(1.0) as u32) * 32;
    (snap((area * ratio).sqrt()), snap((area / ratio).sqrt()))
}

/// The ComfyUI workflow (API form) for one Qwen-Image-2.1 edit of `input`, all of it or what
/// is `within` a mask.
pub fn workflow(input: &str, refs: &[String], within: Option<&Within>, c: &Choices, prefix: &str) -> Value {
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
        let made = with_server(comfy, scratch, cancel, report, |server, report| run_on_server(server, tools, comfy.turbo(choices.quality), &file("shown.png"), Some((&file("mask.png"), (part.w, part.h), grow)), choices, cancel, report))?;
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
fn run_on_server(server: &mut Server, tools: &Tools, turbo: bool, picture: &Path, mask: Option<(&Path, (u32, u32), u32)>, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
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
    let mut within = None;
    if let (Some((mask, size, grow)), Ok(())) = (mask, &sent) {
        let name = format!("edit-{stamp}-mask.png");
        sent = to_png(tools, mask, &server.input_dir().join(&name));
        names.push(name.clone());
        within = Some(Within { name, size: working_size(size, choices.side), grow });
    }
    let pictures = names.len() - usize::from(within.is_some());
    let prefix = format!("edited-{stamp}");
    let mut w = workflow(&names[0], &names[1..pictures], within.as_ref(), choices, &prefix);
    if turbo {
        with_turbo(&mut w);
    }
    let res = sent.and_then(|()| server.submit_and_wait("qwen-edit", w, "Preparing the edit", "Editing", cancel, report));
    for n in &names {
        let _ = std::fs::remove_file(server.input_dir().join(n));
    }
    let res = res?;
    Ok(Edited { path: res.path, warning: lora_warning(choices, res.lora_misses) })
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
    let video = crate::media::Media::probe(tools, picture)?.video;
    let (alpha, size) = (video.alpha, (video.width, video.height));
    let Edited { path: made, warning } = match &choices.mask {
        None => with_server(comfy, scratch, cancel, report, |server, report| run_on_server(server, tools, comfy.turbo(choices.quality), shown, None, choices, cancel, report))?,
        Some(mask) => edit_part(tools, comfy, scratch, shown, (picture, size), mask, choices, cancel, report)?,
    };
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
        let w = workflow("in.png", &[], None, &c, "edited-1");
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
        let fast = workflow("in.png", &[], None, &Choices::default(), "p");
        assert_eq!((fast["6"]["inputs"]["steps"].as_u64(), fast["6"]["inputs"]["cfg"].as_f64()), (Some(8), Some(1.0)));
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
        assert!(lora_warning(&with, 2).unwrap().contains("2 layers"));
        assert_eq!(lora_warning(&with, 0), None);
        assert_eq!(lora_warning(&Choices::default(), 2), None);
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
