//! AI editing of pictures by text prompt: Qwen-Image-2.1 in the user's own ComfyUI.
//!
//! The app doesn't ship the model (its licence is for research and personal use) or Python.
//! It finds the ComfyUI that Comfy Desktop installed, starts it headless on a free localhost
//! port with its input and output in a scratch folder, and sends it a workflow over its HTTP
//! API. The server stays up between edits, so the model stays loaded, and is stopped with
//! [`stop_server`] (or when the app exits). Progress comes from the step counter ComfyUI
//! prints; Cancel is ComfyUI's `/interrupt`. See `docs/ai-editing.md`.

use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::job::{Cancel, Cancelled, Progress};
use crate::tools::{self, Tools};

/// The files Qwen-Image-2.1 needs, by ComfyUI's model folder, as ComfyUI's own downloads name
/// them.
pub const DIFFUSION_MODEL: &str = "qwen_image_2.1_int8_convrot.safetensors";
pub const TEXT_ENCODER: &str = "qwen3vl_8b_int8_convrot.safetensors";
pub const VAE: &str = "qwen_image_2.1_vae_bf16.safetensors";

/// How long the server may take to start: importing PyTorch and the custom nodes.
const START_TIMEOUT: Duration = Duration::from_secs(240);

/// Fast or careful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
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
/// keeping its shape. The model's native size is 2048; 1024 is quick, and the result can be
/// upscaled afterwards.
pub const SIZES: [u32; 3] = [1024, 1536, 2048];

#[derive(Debug, Clone, PartialEq)]
pub struct Choices {
    pub prompt: String,
    pub quality: Quality,
    pub side: u32,
    pub seed: u64,
    /// A LoRA from ComfyUI's `loras` folder, applied to the model.
    pub lora: Option<Lora>,
    /// Optional grayscale mask image (white = edited area, black = keep original pixels).
    pub mask: Option<PathBuf>,
}

impl Default for Choices {
    fn default() -> Self {
        Self { prompt: String::new(), quality: Quality::Fast, side: 1024, seed: 42, lora: None, mask: None }
    }
}

/// A LoRA and how strongly it applies (1 as trained; 0 turns it off).
#[derive(Debug, Clone, PartialEq)]
pub struct Lora {
    /// Its path inside the `loras` folder, as ComfyUI names it.
    pub name: String,
    pub strength: f32,
}

/// The strengths offered: 0 to 2.
pub const LORA_STRENGTH: std::ops::RangeInclusive<f32> = 0.0..=2.0;

/// A LoRA file found in the `loras` folder, and how many of its layers fit the model.
#[derive(Debug, Clone, PartialEq)]
pub struct LoraFile {
    pub name: String,
    pub fit: Fit,
}

impl LoraFile {
    /// The name without folder or extension, for showing.
    pub fn label(&self) -> String {
        Path::new(&self.name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| self.name.clone())
    }
}

/// How a LoRA's layers match the model's: `fits` of `layers` have a layer of the right shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fit {
    pub fits: usize,
    pub layers: usize,
}

impl Fit {
    pub fn usable(self) -> bool {
        self.fits > 0
    }

    /// Why a LoRA can't be used or may not work fully, if so.
    pub fn note(self) -> Option<String> {
        if self.layers == 0 {
            Some("No LoRA layers were found in this file.".into())
        } else if self.fits == 0 {
            Some("Made for another model: none of its layers fit Qwen-Image-2.1.".into())
        } else if self.fits < self.layers {
            Some(format!("Only {} of its {} layers fit Qwen-Image-2.1; ComfyUI says after the edit if it couldn't use the rest.", self.fits, self.layers))
        } else {
            None
        }
    }
}

/// Matches a LoRA's layers (`<layer>.lora_A.weight` [rank, in] and `lora_B` [out, rank],
/// under a `diffusion_model.` or `transformer.` prefix, or kohya's `lora_down`/`lora_up`) to
/// the model's `<layer>.weight` [out, in], from the two files' headers.
pub fn lora_fit(model: &serde_json::Map<String, Value>, lora: &serde_json::Map<String, Value>) -> Fit {
    let shape = |m: &serde_json::Map<String, Value>, k: &str| -> Option<Vec<u64>> { m.get(k)?.get("shape")?.as_array()?.iter().map(Value::as_u64).collect() };
    let mut fit = Fit::default();
    for key in lora.keys() {
        let Some((layer, a, b)) = [(".lora_A.weight", ".lora_B.weight"), (".lora_down.weight", ".lora_up.weight")].into_iter().find_map(|(a, b)| key.strip_suffix(a).map(|l| (l, a, b))) else { continue };
        fit.layers += 1;
        let bare = ["diffusion_model.", "transformer.", "model.diffusion_model.", "model."].into_iter().find_map(|p| layer.strip_prefix(p)).unwrap_or(layer);
        // Qwen-Image-2.1 fuses the MLP's gate_layer and proj into one gate_up layer when it
        // loads; LoRAs address the halves, and ComfyUI splits them the same way.
        let (target, half) = match ["gate_layer", "proj"].into_iter().find_map(|h| bare.strip_suffix(h).filter(|b| b.ends_with(".img_mlp."))) {
            Some(mlp) => (format!("{mlp}gate_up.weight"), true),
            None => (format!("{bare}.weight"), false),
        };
        let (Some(down), Some(up), Some(mut weight)) = (shape(lora, &format!("{layer}{a}")), shape(lora, &format!("{layer}{b}")), shape(model, &target)) else { continue };
        if half && let Some(out) = weight.first_mut() {
            *out /= 2;
        }
        if weight.len() >= 2 && down.len() >= 2 && up.len() >= 2 && weight[0] == up[0] && weight[1] == down[1] {
            fit.fits += 1;
        }
    }
    fit
}

/// The JSON header of a `.safetensors` file: each tensor's name, type and shape.
fn safetensors_header(path: &Path) -> Result<serde_json::Map<String, Value>> {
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
        Value::Object(mut m) => {
            m.remove("__metadata__");
            Ok(m)
        }
        _ => bail!("{} has no tensor list", path.display()),
    }
}

/// The ComfyUI workflow (in its API form) for one edit of the picture `input`, a file name
/// in ComfyUI's input folder. The output is saved under `prefix` in its output folder.
pub fn workflow(input: &str, c: &Choices, prefix: &str) -> Value {
    let w = json!({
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
    let mut w = w;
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

/// The step counter in ComfyUI's console output, e.g. ` 38%|███▊      | 3/8 [00:01<00:02,
/// 2.01it/s]` → (3, 8).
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

/// A ComfyUI install that can run the edit.
#[derive(Debug, Clone)]
pub struct Comfy {
    /// The folder with `main.py`.
    pub root: PathBuf,
    /// Its Python, with PyTorch.
    pub python: PathBuf,
    /// The models folder, with `diffusion_models`, `text_encoders` and `vae` in it.
    pub models: PathBuf,
}

/// Where Comfy Desktop keeps its install and models, from its own settings files.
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
    /// `root` and `models` from `upscaler.toml`, or (when empty) Comfy Desktop's install.
    pub fn find(root: &Path, models: &Path) -> Result<Comfy> {
        let desktop = comfy_desktop();
        let root = if root.as_os_str().is_empty() {
            desktop.as_ref().map(|d| d.0.clone()).context("ComfyUI was not found. Install Comfy Desktop, or set comfyui in upscaler.toml to the folder with ComfyUI's main.py.")?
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

    /// The model files that are missing, as `folder/file`.
    pub fn missing(&self) -> Vec<String> {
        [("diffusion_models", DIFFUSION_MODEL), ("text_encoders", TEXT_ENCODER), ("vae", VAE)]
            .into_iter()
            .filter(|(dir, file)| !self.models.join(dir).join(file).is_file())
            .map(|(dir, file)| format!("{dir}/{file}"))
            .collect()
    }

    /// The LoRAs in the `loras` folder (and folders in it), by name, with how each fits.
    pub fn loras(&self) -> Vec<LoraFile> {
        let dir = self.models.join("loras");
        let model = safetensors_header(&self.models.join("diffusion_models").join(DIFFUSION_MODEL)).unwrap_or_default();
        let mut files = Vec::new();
        let mut folders = vec![dir.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("safetensors")) {
                    let Ok(name) = path.strip_prefix(&dir) else { continue };
                    let fit = safetensors_header(&path).map(|h| lora_fit(&model, &h)).unwrap_or_default();
                    files.push(LoraFile { name: name.to_string_lossy().into_owned(), fit });
                }
            }
        }
        files.sort_by_key(|f| f.name.to_lowercase());
        files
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

// ---------------------------------------------------------------------------------------
// Talking to the server

/// One HTTP/1.1 request to the local server, returning the status and the body.
fn http(port: u16, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let body = body.map(Value::to_string).unwrap_or_default();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").context("a reply from ComfyUI without headers")?;
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).context("a reply from ComfyUI without a status")?;
    let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    Ok((status, if chunked { dechunk(body) } else { body.to_string() }))
}

/// The body of a chunked reply.
fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let Ok(n) = usize::from_str_radix(size.trim(), 16) else { break };
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

fn json_call(port: u16, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let (status, text) = http(port, method, path, body)?;
    if !(200..300).contains(&status) {
        bail!("ComfyUI answered {status}: {}", text.chars().take(1500).collect::<String>());
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).with_context(|| format!("reading ComfyUI's reply: {}", text.chars().take(300).collect::<String>()))
}

/// The ComfyUI server this app started.
pub struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
    /// The latest step count it printed, and the last lines of its output for errors.
    console: Arc<Mutex<Console>>,
}

#[derive(Default)]
struct Console {
    step: Option<(u32, u32)>,
    tail: Vec<String>,
    /// "lora key not loaded" lines since the edit started: layers of the LoRA ComfyUI couldn't use.
    lora_misses: usize,
}

impl Console {
    fn take(&mut self, line: &str) {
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

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Reads `from` in pieces split at `\r` and `\n` (the step bar rewrites its line with `\r`).
fn follow(from: impl Read + Send + 'static, console: Arc<Mutex<Console>>) {
    let _ = std::thread::Builder::new().name("upscaler-comfy-log".into()).spawn(move || {
        let mut reader = BufReader::new(from);
        let mut piece = Vec::new();
        loop {
            piece.clear();
            let mut byte = [0u8; 1];
            loop {
                match reader.read(&mut byte) {
                    Ok(1) if byte[0] != b'\r' && byte[0] != b'\n' => piece.push(byte[0]),
                    Ok(1) => break,
                    _ => return,
                }
            }
            if let Ok(mut c) = console.lock() {
                c.take(&String::from_utf8_lossy(&piece));
            }
        }
    });
}

impl Server {
    /// Starts ComfyUI on a free localhost port, with its input, output and user folders in a
    /// new folder under `scratch`, and waits until it answers.
    pub fn start(comfy: &Comfy, scratch: &Path, cancel: &Cancel) -> Result<Server> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let dir = scratch.join(format!("upscaler-comfy-{}", std::process::id()));
        for sub in ["in", "out", "user"] {
            std::fs::create_dir_all(dir.join(sub)).with_context(|| format!("creating {}", dir.display()))?;
        }
        let paths = dir.join("models.yaml");
        let models = comfy.models.to_string_lossy().replace('\\', "/");
        std::fs::write(&paths, format!("upscaler:\n  base_path: \"{models}\"\n  diffusion_models: diffusion_models\n  text_encoders: text_encoders\n  vae: vae\n  loras: loras\n"))?;
        let mut cmd = tools::command(&comfy.python);
        cmd.current_dir(&comfy.root)
            .args(["-s", "main.py", "--listen", "127.0.0.1", "--port", &port.to_string(), "--disable-auto-launch", "--extra-model-paths-config"])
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
        let mut server = Server { child, port, dir, console };
        let started = Instant::now();
        loop {
            if http(port, "GET", "/system_stats", None).is_ok_and(|(s, _)| s == 200) {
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

    fn tail(&self) -> String {
        self.console.lock().map(|c| c.tail.join("\n")).unwrap_or_default()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Edits `picture` (any format FFmpeg reads; turned upright) and returns the PNG ComfyUI
    /// made, in this server's output folder.
    pub fn edit(&mut self, tools: &Tools, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
        if choices.prompt.trim().is_empty() {
            bail!("Say what to change first.");
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let name = format!("edit-{stamp}.png");
        let input = self.dir.join("in").join(&name);
        // FFmpeg reads every format the app takes, applies the EXIF rotation and keeps alpha.
        let out = tools.ffmpeg().args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"]).arg(picture).args(["-frames:v", "1", "-update", "1"]).arg(&input).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
        if !out.status.success() {
            bail!("FFmpeg could not read the picture: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let prefix = format!("edited-{stamp}");
        if let Ok(mut c) = self.console.lock() {
            c.step = None;
            c.lora_misses = 0;
        }
        let reply = json_call(self.port, "POST", "/prompt", Some(&json!({ "prompt": workflow(&name, choices, &prefix) })))?;
        let id = reply.get("prompt_id").and_then(Value::as_str).context("ComfyUI didn't take the edit")?.to_string();
        let started = Instant::now();
        let result = loop {
            if cancel.is_cancelled() {
                let _ = json_call(self.port, "POST", "/interrupt", Some(&json!({})));
                let _ = json_call(self.port, "POST", "/queue", Some(&json!({ "delete": [id] })));
                break Err(Cancelled.into());
            }
            if !self.alive() {
                break Err(anyhow::anyhow!("ComfyUI stopped during the edit:\n{}", self.tail()));
            }
            let history = json_call(self.port, "GET", &format!("/history/{id}"), None)?;
            if let Some(entry) = history.get(&id) {
                let misses = self.console.lock().map(|c| c.lora_misses).unwrap_or(0);
                break finished(entry, &self.dir.join("out"), &self.tail()).map(|path| Edited { path, warning: lora_warning(choices, misses) });
            }
            let step = self.console.lock().ok().and_then(|c| c.step);
            let (stage, fraction) = match step {
                Some((done, total)) => (format!("Editing: step {done} of {total}"), Some(done as f32 / total as f32)),
                None => ("Preparing the edit".to_string(), None),
            };
            let eta = step.filter(|&(d, _)| d > 0).map(|(d, t)| started.elapsed().mul_f64(f64::from(t - d) / f64::from(d)));
            report(Progress { stage, fraction, eta, ..Progress::default() });
            std::thread::sleep(Duration::from_millis(250));
        };
        let _ = std::fs::remove_file(&input);
        result
    }
}

/// A finished edit: ComfyUI's PNG, and anything the user should know about how it went.
#[derive(Debug, Clone)]
pub struct Edited {
    pub path: PathBuf,
    pub warning: Option<String>,
}

/// What to say when ComfyUI couldn't apply some of a LoRA's layers.
fn lora_warning(choices: &Choices, misses: usize) -> Option<String> {
    let lora = choices.lora.as_ref()?;
    (misses > 0).then(|| format!("ComfyUI couldn't use {misses} layers of the LoRA {}: it may be made for another model, so it may have had little or no effect.", lora.name))
}

/// The picture a finished prompt saved, or why it failed.
fn finished(entry: &Value, out_dir: &Path, tail: &str) -> Result<PathBuf> {
    let status = &entry["status"];
    if status["status_str"].as_str() != Some("success") {
        let why = status["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m[0] == "execution_error")
            .map(|m| format!("{} in {}", m[1]["exception_message"].as_str().unwrap_or("an error").trim(), m[1]["node_type"].as_str().unwrap_or("a node")))
            .unwrap_or_else(|| tail.to_string());
        bail!("ComfyUI could not make the edit: {why}");
    }
    let image = entry["outputs"].as_object().into_iter().flat_map(|o| o.values()).filter_map(|o| o["images"].as_array()).flatten().next().context("ComfyUI made no picture")?;
    let file = image["filename"].as_str().context("ComfyUI's picture has no name")?;
    let sub = image["subfolder"].as_str().unwrap_or("");
    Ok(out_dir.join(sub).join(file))
}

// ---------------------------------------------------------------------------------------
// The server kept between edits

static SERVER: Mutex<Option<Server>> = Mutex::new(None);

/// Runs `f` with a running server, starting one (and reporting that) if needed.
pub fn with_server<T>(comfy: &Comfy, scratch: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress), f: impl FnOnce(&mut Server, &mut dyn FnMut(Progress)) -> Result<T>) -> Result<T> {
    let mut kept = SERVER.lock().map_err(|_| anyhow::anyhow!("the ComfyUI server is in a bad state"))?;
    if kept.as_mut().is_none_or(|s| !s.alive()) {
        *kept = None;
        report(Progress { stage: "Starting ComfyUI".into(), ..Progress::default() });
        *kept = Some(Server::start(comfy, scratch, cancel)?);
    }
    let server = kept.as_mut().context("no ComfyUI server")?;
    f(server, report)
}

/// Stops the server, if one is running, freeing the graphics memory it holds.
pub fn stop_server() {
    if let Ok(mut kept) = SERVER.lock() {
        *kept = None;
    }
}

/// Asks a running ComfyUI server to unload its models from VRAM without exiting Python, so a
/// video or picture upscale has the full card and the next edit still starts quickly. If the
/// server doesn't answer, it is stopped instead.
pub fn free_vram() {
    let Ok(mut kept) = SERVER.try_lock() else { return };
    let Some(server) = kept.as_mut() else { return };
    if !server.alive() {
        *kept = None;
        return;
    }
    let body = json!({ "unload_models": true, "free_memory": true });
    match http(server.port, "POST", "/free", Some(&body)) {
        Ok((200..300, _)) => tracing::info!("unloaded ComfyUI models from VRAM"),
        Ok((status, _)) => {
            tracing::warn!(status, "ComfyUI /free failed; stopping server to free VRAM");
            *kept = None;
        }
        Err(e) => {
            tracing::warn!("ComfyUI /free failed ({e}); stopping server to free VRAM");
            *kept = None;
        }
    }
}

/// Whether a server is running (and holding graphics memory).
pub fn server_running() -> bool {
    SERVER.try_lock().is_ok_and(|s| s.is_some())
}

/// FFmpeg arguments that composite `edited` over `original` through grayscale `mask`
/// (white = edited region, black = original pixels), with a slight soft feather
/// (`gblur=sigma=2`), so unmasked pixels remain 100% original.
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

/// Edits `picture` with the kept server: the whole job, for the window and the command line.
/// Returns ComfyUI's PNG in its output folder; the caller moves it where it belongs.
pub fn run(tools: &Tools, comfy: &Comfy, scratch: &Path, picture: &Path, choices: &Choices, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Edited> {
    let _gpu = crate::vram::claim_edit();
    let missing = comfy.missing();
    if !missing.is_empty() {
        bail!("ComfyUI is missing Qwen-Image-2.1's files in {}: {}. Download them in ComfyUI (the Qwen Image 2.1 edit template lists them).", comfy.models.display(), missing.join(", "));
    }
    let alpha = crate::media::Media::probe(tools, picture)?.video.alpha;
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
    let Edited { path: mut made, warning } = with_server(comfy, scratch, cancel, report, |server, report| server.edit(tools, picture, choices, cancel, report))?;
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
    // Qwen-Image saves RGBA, and its alpha isn't quite opaque (243–255 measured on a JPEG), so
    // an edit of an opaque picture would come out a little see-through: drop the alpha.
    let opaque = made.with_extension("rgb.png");
    let out = tools.ffmpeg().args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"]).arg(&made).args(["-frames:v", "1", "-update", "1", "-pix_fmt", "rgb24"]).arg(&opaque).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    let _ = std::fs::remove_file(&made);
    if !out.status.success() {
        bail!("FFmpeg could not save the edit: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(Edited { path: opaque, warning })
}

/// Moves a finished edit to `output`, across drives if needed, through a partial file.
pub fn save(made: &Path, output: &Path) -> Result<()> {
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let partial = crate::job::partial_path(output);
    if std::fs::rename(made, &partial).is_err() {
        std::fs::copy(made, &partial).with_context(|| format!("copying the edit to {}", output.display()))?;
        let _ = std::fs::remove_file(made);
    }
    std::fs::rename(&partial, output).with_context(|| format!("renaming {} into place", partial.display()))
}

/// Feeds console output to a [`Console`] as the reading thread does, for the tests.
#[cfg(test)]
fn feed(console: &mut Console, text: &str) {
    use std::io::BufRead;
    for piece in BufReader::new(text.as_bytes()).split(b'\r').flat_map(|p| p.ok()) {
        for line in String::from_utf8_lossy(&piece).lines() {
            console.take(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflow_wires_the_picture_into_the_edit() {
        let c = Choices { prompt: "make the sky stormy".into(), quality: Quality::Best, side: 1536, seed: 7, lora: None, mask: None };
        let w = workflow("in.png", &c, "edited-1");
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
        let fast = workflow("in.png", &Choices::default(), "p");
        assert_eq!((fast["6"]["inputs"]["steps"].as_u64(), fast["6"]["inputs"]["cfg"].as_f64()), (Some(8), Some(1.0)));
    }

    #[test]
    fn a_lora_goes_between_the_model_and_the_sampler() {
        let c = Choices { prompt: "x".into(), lora: Some(Lora { name: "styles\\film.safetensors".into(), strength: 0.75 }), ..Choices::default() };
        let w = workflow("in.png", &c, "p");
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
        // gate_layer and proj are the two halves of the fused gate_up; add_k_proj isn't there.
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
        let e = finished(&entry, Path::new("out"), "").unwrap_err().to_string();
        assert!(e.contains("out of memory in KSampler"), "{e}");
        let ok = json!({"status": {"status_str": "success"}, "outputs": {"8": {"images": [{"filename": "edited-1_00001_.png", "subfolder": "", "type": "output"}]}}});
        assert_eq!(finished(&ok, Path::new("out"), "").unwrap(), Path::new("out").join("").join("edited-1_00001_.png"));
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

    /// Runs a real edit in the ComfyUI on this PC, so not by default:
    /// `UPSCALER_TEST_IMAGE=photo.jpg cargo test --lib edit -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn edits_a_picture_in_comfyui() {
        let image = PathBuf::from(std::env::var("UPSCALER_TEST_IMAGE").expect("UPSCALER_TEST_IMAGE"));
        let tools = Tools::find(&crate::config::Config::default()).expect("FFmpeg");
        let comfy = Comfy::find(Path::new(""), Path::new("")).expect("ComfyUI");
        assert!(comfy.missing().is_empty(), "{}", comfy.describe());
        let scratch = std::env::temp_dir();
        let choices = Choices { prompt: "Make the sky dark and stormy. Keep everything else the same.".into(), ..Choices::default() };
        for round in 0..2 {
            let t = Instant::now();
            let made = run(&tools, &comfy, &scratch, &image, &choices, &Cancel::default(), &mut |p| eprint!("\r{:40}", p.stage)).expect("edit").path;
            eprintln!("\nround {round}: {:.1} s, {}", t.elapsed().as_secs_f64(), made.display());
            assert!(made.is_file());
        }
        // Cancel partway through a long edit; the next edit still works.
        let cancel = Cancel::default();
        let stopper = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            stopper.cancel();
        });
        let best = Choices { quality: Quality::Best, seed: 3, ..choices.clone() };
        let t = Instant::now();
        let e = run(&tools, &comfy, &scratch, &image, &best, &cancel, &mut |_| {}).unwrap_err();
        assert!(e.is::<Cancelled>(), "{e:#}");
        eprintln!("cancelled after {:.1} s", t.elapsed().as_secs_f64());
        assert!(t.elapsed() < Duration::from_secs(15));
        let again = Choices { seed: 9, ..choices };
        let made = run(&tools, &comfy, &scratch, &image, &again, &Cancel::default(), &mut |_| {}).expect("edit after cancel").path;
        assert!(made.is_file());
        stop_server();
    }
}
