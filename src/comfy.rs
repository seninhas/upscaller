//! Shared headless ComfyUI runtime used by AI image editing (`crate::edit`) and AI
//! image-to-video (`crate::animate`).
//!
//! Finds the user's local Comfy Desktop install (or configured `comfyui` path), spawns one
//! headless ComfyUI server on a free localhost port, handles HTTP `/prompt` / `/history` /
//! `/interrupt` / `/free`, parses console step bars and LoRA load warnings, and automatically
//! unloads VRAM when switching between model families (e.g. Qwen-Image-2.1 ↔ Wan 2.2).

use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::job::{Cancel, Cancelled, Progress};
use crate::tools;

/// How long ComfyUI may take to boot (importing PyTorch + built-in nodes).
const START_TIMEOUT: Duration = Duration::from_secs(240);

/// A LoRA and how strongly it applies (1 as trained; 0 turns it off).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lora {
    /// Its relative path inside ComfyUI's `loras` folder.
    pub name: String,
    pub strength: f32,
}

/// The strengths offered: 0 to 2.
pub const LORA_STRENGTH: std::ops::RangeInclusive<f32> = 0.0..=2.0;

/// A LoRA file found in the `loras` folder, and how many of its layers fit a target model.
#[derive(Debug, Clone, PartialEq)]
pub struct LoraFile {
    pub name: String,
    pub fit: Fit,
}

impl LoraFile {
    /// The filename without folder or extension, for showing in dropdowns.
    pub fn label(&self) -> String {
        Path::new(&self.name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| self.name.clone())
    }
}

/// How a LoRA's layers match a diffusion model's weights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fit {
    pub fits: usize,
    pub layers: usize,
}

impl Fit {
    pub fn usable(self) -> bool {
        self.fits > 0
    }

    /// Why a LoRA can't be used or may not work fully against `model_name`.
    pub fn note_for(self, model_name: &str) -> Option<String> {
        if self.layers == 0 {
            Some("No LoRA layers were found in this file.".into())
        } else if self.fits == 0 {
            Some(format!("Made for another model: none of its layers fit {model_name}."))
        } else if self.fits < self.layers {
            Some(format!("Only {} of its {} layers fit {model_name}; ComfyUI reports after running if it skipped the rest.", self.fits, self.layers))
        } else {
            None
        }
    }

    /// Default note naming Qwen-Image-2.1 (backwards-compatible helper).
    pub fn note(self) -> Option<String> {
        self.note_for("Qwen-Image-2.1")
    }
}

/// Matches a LoRA's layers (`lora_A`/`lora_B` or `lora_down`/`lora_up`) to a model's weight
/// shapes from the two `.safetensors` headers.
pub fn lora_fit(model: &serde_json::Map<String, Value>, lora: &serde_json::Map<String, Value>) -> Fit {
    let shape = |m: &serde_json::Map<String, Value>, k: &str| -> Option<Vec<u64>> { m.get(k)?.get("shape")?.as_array()?.iter().map(Value::as_u64).collect() };
    let mut fit = Fit::default();
    for key in lora.keys() {
        let Some((layer, a, b)) = [(".lora_A.weight", ".lora_B.weight"), (".lora_down.weight", ".lora_up.weight")].into_iter().find_map(|(a, b)| key.strip_suffix(a).map(|l| (l, a, b))) else { continue };
        fit.layers += 1;
        let bare = ["diffusion_model.", "transformer.", "model.diffusion_model.", "model."].into_iter().find_map(|p| layer.strip_prefix(p)).unwrap_or(layer);
        // Qwen-Image-2.1 fuses MLP gate_layer + proj into one gate_up layer.
        let (target, half) = match ["gate_layer", "proj"].into_iter().find_map(|h| bare.strip_suffix(h).filter(|b| b.ends_with(".img_mlp."))) {
            Some(mlp) => (format!("{mlp}gate_up.weight"), true),
            None => (format!("{bare}.weight"), false),
        };
        let (Some(down), Some(up)) = (shape(lora, &format!("{layer}{a}")), shape(lora, &format!("{layer}{b}"))) else { continue };
        let Some(mut weight) = shape(model, &target)
            .or_else(|| shape(model, &format!("model.diffusion_model.{target}")))
            .or_else(|| shape(model, &format!("diffusion_model.{target}")))
        else {
            continue;
        };
        if half && let Some(out) = weight.first_mut() {
            *out /= 2;
        }
        if weight.len() >= 2 && down.len() >= 2 && up.len() >= 2 && weight[0] == up[0] && weight[1] == down[1] {
            fit.fits += 1;
        }
    }
    fit
}

/// Reads the JSON tensor header of a `.safetensors` file (fast: reads only the header bytes).
pub fn safetensors_header(path: &Path) -> Result<serde_json::Map<String, Value>> {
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

/// Recursively collects `.safetensors` relative paths inside `dir`, sorted case-insensitively.
pub fn list_safetensors(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("safetensors"))
                && let Ok(rel) = path.strip_prefix(dir)
            {
                files.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    files.sort_by_key(|s| s.to_lowercase());
    files
}

/// The step counter in ComfyUI's console output, e.g. ` 38%|███▊      | 3/8 [00:01<00:02]` → (3, 8).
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

/// A local ComfyUI install and its shared models directory.
#[derive(Debug, Clone)]
pub struct Comfy {
    /// The folder containing `main.py`.
    pub root: PathBuf,
    /// Its Python executable with PyTorch.
    pub python: PathBuf,
    /// The models directory containing `diffusion_models`, `text_encoders`, `vae`, `loras`.
    pub models: PathBuf,
}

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

    /// Lists LoRAs in `models/loras` matched against a specific diffusion model file.
    pub fn loras_for(&self, diffusion_model_rel: &str) -> Vec<LoraFile> {
        let dir = self.models.join("loras");
        let model = safetensors_header(&self.models.join("diffusion_models").join(diffusion_model_rel)).unwrap_or_default();
        list_safetensors(&dir)
            .into_iter()
            .map(|name| {
                let fit = safetensors_header(&dir.join(&name)).map(|h| lora_fit(&model, &h)).unwrap_or_default();
                LoraFile { name, fit }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------------------
// HTTP & Server lifecycle

fn http(port: u16, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1))?;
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

pub(crate) fn dechunk(mut s: &str) -> String {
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

#[derive(Default)]
pub(crate) struct Console {
    pub step: Option<(u32, u32)>,
    pub tail: Vec<String>,
    pub lora_misses: usize,
}

impl Console {
    pub fn take(&mut self, line: &str) {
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

/// The running ComfyUI subprocess kept alive between edits / animations.
pub struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
    console: Arc<Mutex<Console>>,
    /// Tracks which model family was last loaded (`"qwen-edit"` vs `"wan-i2v"`) so switching
    /// workloads unloads VRAM cleanly before submitting the next prompt.
    loaded_family: Option<&'static str>,
    /// When the last job on it ended.
    used: Instant,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Result of one executed ComfyUI prompt.
pub struct PromptResult {
    pub path: PathBuf,
    pub lora_misses: usize,
}

impl Server {
    pub fn start(comfy: &Comfy, scratch: &Path, cancel: &Cancel) -> Result<Server> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let dir = scratch.join(format!("upscaler-comfy-{}", std::process::id()));
        for sub in ["in", "out", "user", "nodes"] {
            std::fs::create_dir_all(dir.join(sub)).with_context(|| format!("creating {}", dir.display()))?;
        }
        let paths = dir.join("models.yaml");
        let models = comfy.models.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &paths,
            format!(
                "upscaler:\n  base_path: \"{models}\"\n  checkpoints: checkpoints\n  diffusion_models: diffusion_models\n  text_encoders: text_encoders\n  clip_vision: clip_vision\n  vae: vae\n  loras: loras\n  frame_interpolation: frame_interpolation\nupscaler_nodes:\n  base_path: \"{}\"\n  custom_nodes: nodes\n",
                dir.to_string_lossy().replace('\\', "/")
            ),
        )?;
        std::fs::write(dir.join("nodes").join("upscaler_smooth.py"), crate::smooth::NODE)?;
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
            .env("UPSCALER_PID", std::process::id().to_string())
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
        let mut server = Server { child, port, dir, console, loaded_family: None, used: Instant::now() };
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

    pub fn input_dir(&self) -> PathBuf {
        self.dir.join("in")
    }

    /// Where the app's own node looks for what to do.
    pub fn node_dir(&self) -> PathBuf {
        self.dir.join("nodes")
    }

    pub fn output_dir(&self) -> PathBuf {
        self.dir.join("out")
    }

    fn tail(&self) -> String {
        self.console.lock().map(|c| c.tail.join("\n")).unwrap_or_default()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Unloads models from VRAM when switching between incompatible model families.
    fn ensure_family(&mut self, family: &'static str) {
        if self.loaded_family.is_some_and(|prev| prev != family) {
            let body = json!({ "unload_models": true, "free_memory": true });
            let _ = http(self.port, "POST", "/free", Some(&body));
        }
        self.loaded_family = Some(family);
    }

    /// Submits a ComfyUI API workflow JSON, streams step progress until completion or cancel,
    /// and returns the first saved image or video file from `/history/{id}`.
    pub fn submit_and_wait(
        &mut self,
        family: &'static str,
        workflow: Value,
        prep_label: &str,
        step_prefix: &str,
        cancel: &Cancel,
        report: &mut dyn FnMut(Progress),
    ) -> Result<PromptResult> {
        let entry = self.finish(family, workflow, prep_label, step_prefix, cancel, report)?;
        let lora_misses = self.console.lock().map(|c| c.lora_misses).unwrap_or(0);
        let path = finished_media(&entry, &self.output_dir(), &self.tail())?;
        Ok(PromptResult { path, lora_misses })
    }

    /// The same for a workflow whose `node` shows a text.
    pub fn submit_for_text(&mut self, family: &'static str, workflow: Value, node: &str, prep_label: &str, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<String> {
        let entry = self.finish(family, workflow, prep_label, "", cancel, report)?;
        succeeded(&entry, &self.tail())?;
        Ok(entry["outputs"][node]["text"][0].as_str().context("ComfyUI gave no text")?.to_string())
    }

    /// Runs a workflow to its end and returns its `/history/{id}` entry.
    fn finish(&mut self, family: &'static str, workflow: Value, prep_label: &str, step_prefix: &str, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Value> {
        self.ensure_family(family);
        if let Ok(mut c) = self.console.lock() {
            c.step = None;
            c.lora_misses = 0;
        }
        let reply = json_call(self.port, "POST", "/prompt", Some(&json!({ "prompt": workflow })))?;
        let id = reply.get("prompt_id").and_then(Value::as_str).context("ComfyUI didn't accept the prompt")?.to_string();
        let started = Instant::now();
        loop {
            if cancel.is_cancelled() {
                let _ = json_call(self.port, "POST", "/interrupt", Some(&json!({})));
                let _ = json_call(self.port, "POST", "/queue", Some(&json!({ "delete": [id] })));
                return Err(Cancelled.into());
            }
            if !self.alive() {
                bail!("ComfyUI stopped while running:\n{}", self.tail());
            }
            let mut history = json_call(self.port, "GET", &format!("/history/{id}"), None)?;
            if let Some(entry) = history.get_mut(&id) {
                return Ok(entry.take());
            }
            let step = self.console.lock().ok().and_then(|c| c.step);
            let (stage, fraction) = match step {
                Some((done, total)) => (format!("{step_prefix}: step {done} of {total}"), Some(done as f32 / total as f32)),
                None => (prep_label.to_string(), None),
            };
            let eta = step.filter(|&(d, _)| d > 0).map(|(d, t)| started.elapsed().mul_f64(f64::from(t - d) / f64::from(d)));
            report(Progress { stage, fraction, eta, ..Progress::default() });
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Why a `/history/{id}` entry says the workflow failed, if it did.
fn succeeded(entry: &Value, tail: &str) -> Result<()> {
    let status = &entry["status"];
    if status["status_str"].as_str() != Some("success") {
        let why = status["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m[0] == "execution_error")
            .map(|m| format!("{} in {}", m[1]["exception_message"].as_str().unwrap_or("an error").trim(), m[1]["node_type"].as_str().unwrap_or("a node")))
            .unwrap_or_else(|| tail.to_string());
        bail!("ComfyUI failed: {why}");
    }
    Ok(())
}

/// Extracts the first saved output file (video, gif, or image) from a ComfyUI `/history/{id}` entry.
pub fn finished_media(entry: &Value, out_dir: &Path, tail: &str) -> Result<PathBuf> {
    succeeded(entry, tail)?;
    let item = entry["outputs"]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .flat_map(|node_out| {
            ["videos", "gifs", "images"]
                .into_iter()
                .filter_map(|key| node_out.get(key).and_then(Value::as_array))
                .flatten()
        })
        .next()
        .context("ComfyUI produced no output file")?;
    let file = item["filename"].as_str().context("ComfyUI output has no filename")?;
    let sub = item["subfolder"].as_str().unwrap_or("");
    Ok(out_dir.join(sub).join(file))
}

/// Moves a generated artifact atomically to `output` (cross-drive safe via `.partial`).
pub fn save_file(made: &Path, output: &Path) -> Result<()> {
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let partial = crate::job::partial_path(output);
    if std::fs::rename(made, &partial).is_err() {
        std::fs::copy(made, &partial).with_context(|| format!("copying output to {}", output.display()))?;
        let _ = std::fs::remove_file(made);
    }
    std::fs::rename(&partial, output).with_context(|| format!("renaming {} into place", partial.display()))
}

// ---------------------------------------------------------------------------------------
// Shared kept ComfyUI server singleton

static SERVER: Mutex<Option<Server>> = Mutex::new(None);

/// Runs `f` with the shared kept ComfyUI server, starting it if needed.
pub fn with_server<T>(
    comfy: &Comfy,
    scratch: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
    f: impl FnOnce(&mut Server, &mut dyn FnMut(Progress)) -> Result<T>,
) -> Result<T> {
    let _turn = crate::vram::turn(cancel, report)?;
    let mut kept = SERVER.lock().map_err(|_| anyhow::anyhow!("the ComfyUI server is in a bad state"))?;
    if kept.as_mut().is_none_or(|s| !s.alive()) {
        *kept = None;
        report(Progress { stage: "Starting ComfyUI".into(), ..Progress::default() });
        let server = Server::start(comfy, scratch, cancel)?;
        announce(server.port);
        *kept = Some(server);
    }
    let server = kept.as_mut().context("no ComfyUI server")?;
    let done = f(server, report);
    server.used = Instant::now();
    done
}

/// Stops the server if nothing used it for `idle`.
pub fn stop_if_idle(idle: Duration) {
    let unused = SERVER.try_lock().is_ok_and(|s| s.as_ref().is_some_and(|s| s.used.elapsed() >= idle));
    if unused {
        tracing::info!("closing ComfyUI, as nothing used it for a while");
        stop_server();
    }
}

/// Where a program writes down the port of the ComfyUI it keeps, for the others.
fn announced(pid: u32) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join(format!("comfyui-{pid}.port")))
}

fn announce(port: u16) {
    if let Some(p) = announced(std::process::id()) {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(&p, port.to_string());
    }
}

/// Asks the ComfyUIs that the app's other programs keep to let go of the graphics memory.
/// Called when this program gets its turn, so they are idle.
pub(crate) fn free_others() {
    for (file, port) in others() {
        match port {
            Some(p) => {
                let _ = http(p, "POST", "/free", Some(&json!({ "unload_models": true, "free_memory": true })));
            }
            None => {
                let _ = std::fs::remove_file(&file);
            }
        }
    }
}

/// The files in which the app's other programs wrote down their ComfyUI's port. No port: nothing
/// is there any more, or something else took it.
fn others() -> Vec<(PathBuf, Option<u16>)> {
    let Some(own) = announced(std::process::id()) else { return Vec::new() };
    let Some(files) = own.parent().and_then(|d| std::fs::read_dir(d).ok()) else { return Vec::new() };
    let ours = |f: &PathBuf| {
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        *f != own && name.starts_with("comfyui-") && name.ends_with(".port")
    };
    let alive = |p: &u16| http(*p, "GET", "/system_stats", None).is_ok_and(|(s, body)| s == 200 && body.contains("comfyui_version"));
    let port = |f: &PathBuf| std::fs::read_to_string(f).ok().and_then(|t| t.trim().parse::<u16>().ok()).filter(alive);
    files.flatten().map(|e| e.path()).filter(ours).map(|f| { let p = port(&f); (f, p) }).collect()
}

/// Whether a ComfyUI that the app's programs keep may have models on the card. Its own figures
/// don't tell: it reported 0.6 GB while it used about 10.
pub(crate) fn may_hold_memory() -> bool {
    let own = SERVER.try_lock().map_or(true, |s| s.as_ref().is_some_and(|s| s.loaded_family.is_some()));
    own || others().iter().any(|(_, port)| port.is_some())
}

/// Whether the ComfyUI kept by this program is starting or working.
pub fn working() -> bool {
    matches!(SERVER.try_lock(), Err(std::sync::TryLockError::WouldBlock))
}

/// Whether the ComfyUI the user runs by themselves (at its usual addresses) is working.
pub fn users_comfy_busy() -> bool {
    [8188, 8000].iter().any(|&p| json_call(p, "GET", "/queue", None).is_ok_and(|q| ["queue_running", "queue_pending"].iter().any(|k| q[k].as_array().is_some_and(|a| !a.is_empty()))))
}

/// Stops the server, if running, freeing all VRAM and RAM.
pub fn stop_server() {
    if let Ok(mut kept) = SERVER.lock()
        && kept.take().is_some()
        && let Some(p) = announced(std::process::id())
    {
        let _ = std::fs::remove_file(p);
    }
}

/// Unloads models from VRAM without stopping ComfyUI (falls back to stopping if `/free` fails).
pub fn free_vram() {
    let Ok(mut kept) = SERVER.try_lock() else { return };
    let Some(server) = kept.as_mut() else { return };
    if !server.alive() {
        *kept = None;
        return;
    }
    let body = json!({ "unload_models": true, "free_memory": true });
    match http(server.port, "POST", "/free", Some(&body)) {
        Ok((200..300, _)) => {
            server.loaded_family = None;
            tracing::info!("unloaded ComfyUI models from VRAM");
        }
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

/// Whether a ComfyUI server is currently running.
pub fn server_running() -> bool {
    SERVER.try_lock().is_ok_and(|s| s.is_some())
}
