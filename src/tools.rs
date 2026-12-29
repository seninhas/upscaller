//! Finding the external programs, AI runtimes, and ONNX models: FFmpeg, ffprobe, yt-dlp,
//! QuickJS, Deno, gallery-dl, Windows 11 WinML / local TensorRT-RTX, and the v1.0 ONNX model
//! matrix.
//!
//! Each binary is looked for in this order: the path set in `upscaler.toml`, the folder the
//! app is in, then `PATH`. Putting `ffmpeg.exe` and `ffprobe.exe` next to the app is the
//! simplest setup.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::gpu::Gpu;
use crate::job::{Cancel, Cancelled, Progress};
use crate::media::Media;
use crate::options::{self, AiEngine, Provider};
use crate::picture;
use crate::smooth::Smoother;

/// Where TensorRT-RTX's files go by default: this folder next to the app (or in
/// `%LOCALAPPDATA%\Officina\tensorrt-rtx\` when installed via [`setup_ai`]).
pub const TENSORRT_RTX_FOLDER: &str = "tensorrt-rtx";
/// The ONNX Runtime plugin in that folder; the DLLs it needs sit beside it.
pub const TENSORRT_RTX_PLUGIN: &str = "onnxruntime_providers_nv_tensorrt_rtx.dll";
/// Where AI model files go by default: this folder next to the app (or in
/// `%LOCALAPPDATA%\Officina\models\`).
pub const MODELS_FOLDER: &str = "models";

/// PyPI JSON metadata endpoint for the official NVIDIA TensorRT-RTX ONNX Runtime EP wheel.
pub const TENSORRT_RTX_PYPI_URL: &str = "https://pypi.org/pypi/onnxruntime-ep-nv-tensorrt-rtx-cu13/json";
/// Minimum TensorRT-RTX EP package version accepted by [`setup_ai`].
pub const TENSORRT_RTX_MIN_VERSION: (u32, u32, u32) = (0, 5, 1);

pub const FFMPEG_DOWNLOAD: &str = "https://www.gyan.dev/ffmpeg/builds/";

#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// The folder holding TensorRT-RTX's ONNX Runtime plugin, when it is there.
    pub tensorrt_rtx: Option<PathBuf>,
    /// The Legacy 4× Sharp model, `realesrgan-x4plus.onnx`, when it is there.
    pub x4plus: Option<PathBuf>,
    /// The 4× SPAN video model (`span4x-tensorrt.onnx` or `span4x-directml.onnx`) for the active provider.
    pub span4x: Option<PathBuf>,
    /// The 4× SPAN picture model (`span4x-rgb.onnx`).
    pub span4x_rgb: Option<PathBuf>,
    /// Optional native 2× SPAN model (`span2x-tensorrt.onnx` or `span2x-directml.onnx`) for the active provider.
    pub span2x: Option<PathBuf>,
    /// Optional v1.0 Balanced style model (`realesr-general-x4v3.onnx`).
    pub srvgg_balanced: Option<PathBuf>,
    /// Optional v1.0 Sharp video model (`plksr-tiny-4x.onnx`).
    pub plksr_tiny: Option<PathBuf>,
    /// Optional v1.0 Sharp photo model (`realplksr-4x-photo.onnx`).
    pub realplksr_photo: Option<PathBuf>,
    /// Optional v1.0 TemporalSPAN multi-frame video model (`temporal-span-4x.onnx`).
    pub temporal_span: Option<PathBuf>,
    /// Optional v1.0 1× SD pre-cleaner model (`preclean-sd-1x.onnx`).
    pub preclean_sd: Option<PathBuf>,
    /// Optional v1.0 ONNX RIFE v4.25 frame interpolation model (`rife-v4.25.onnx`).
    pub rife_onnx: Option<PathBuf>,
    /// Optional ONNX face restoration models (YuNet detector + CodeFormer or GFPGAN 1.4 restorer).
    pub face: Option<crate::face::FaceModels>,
    /// What runs the AI method on this PC, if anything.
    pub ai: Option<AiEngine>,
    /// yt-dlp, for videos from web pages, and its JavaScript runtime (QuickJS preferred, Deno fallback).
    pub ytdlp: Option<PathBuf>,
    pub qjs: Option<PathBuf>,
    pub deno: Option<PathBuf>,
    /// gallery-dl, for pages with many pictures.
    pub gallery_dl: Option<PathBuf>,
}

/// `program` started with no console window (the window app has none to share) and no stdin.
pub fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// `configured` if set; else `name` beside `also_beside`, beside this app, or on `PATH`.
pub fn locate(configured: &Path, name: &str, also_beside: Option<&Path>) -> Option<PathBuf> {
    if !configured.as_os_str().is_empty() {
        return Some(configured.to_path_buf());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = also_beside.and_then(Path::parent) {
        dirs.push(d.to_path_buf());
    }
    if let Ok(me) = std::env::current_exe()
        && let Some(d) = me.parent()
    {
        dirs.push(d.to_path_buf());
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter().map(|d| d.join(exe(name))).find(|p| p.is_file())
}

/// Per-user TensorRT-RTX installation folder (`%LOCALAPPDATA%\Officina\tensorrt-rtx`).
pub fn local_tensorrt_rtx_dir() -> PathBuf {
    crate::local_cache_dir(TENSORRT_RTX_FOLDER)
}

/// Per-user ONNX models folder (`%LOCALAPPDATA%\Officina\models`).
pub fn local_models_dir() -> PathBuf {
    crate::local_cache_dir(MODELS_FOLDER)
}

fn winml_package_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Microsoft").join("WindowsApps"));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(pf).join("WindowsApps"));
    }
    roots
}

fn is_winml_candidate_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("nvtensorrtrtx")
        || lower.starts_with("microsoft.windowsappruntime")
        || lower.contains("winml")
        || lower.contains("onnxruntime")
}

fn find_plugin_under(dir: &Path, depth: usize) -> Option<PathBuf> {
    if dir.join(TENSORRT_RTX_PLUGIN).is_file() {
        return Some(dir.to_path_buf());
    }
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()).then(|| e.path()))
        .collect();
    // Deterministic order: newest versioned package names sort highest.
    subdirs.sort();
    subdirs.reverse();
    for sub in subdirs {
        if let Some(found) = find_plugin_under(&sub, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn probe_winml_roots(roots: &[PathBuf]) -> Option<PathBuf> {
    for root in roots {
        if root.join(TENSORRT_RTX_PLUGIN).is_file() {
            return Some(root.clone());
        }
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                (e.file_type().ok().is_some_and(|ft| ft.is_dir()) && is_winml_candidate_dir(&name)).then(|| e.path())
            })
            .collect();
        candidates.sort();
        candidates.reverse();
        for dir in candidates {
            if let Some(found) = find_plugin_under(&dir, 3) {
                return Some(found);
            }
        }
    }
    None
}

/// Resolves the TensorRT-RTX plugin directory:
/// 1. Explicit `configured` path if non-empty.
/// 2. Windows 11 WinML `NvTensorRtRtx` package paths when `compute >= (8, 6)`.
/// 3. Per-user `%LOCALAPPDATA%\Officina\tensorrt-rtx\`.
/// 4. Sibling `<exe_dir>\tensorrt-rtx\`.
pub fn find_tensorrt_rtx(configured: &Path, compute: Option<(u32, u32)>) -> Option<PathBuf> {
    let sibling = std::env::current_exe().ok().and_then(|me| me.parent().map(|d| d.join(TENSORRT_RTX_FOLDER)));
    let local = local_tensorrt_rtx_dir();
    let winml_roots = if cfg!(windows) { winml_package_roots() } else { Vec::new() };
    find_tensorrt_rtx_in(configured, compute, &winml_roots, Some(&local), sibling.as_deref())
}

fn find_tensorrt_rtx_in(
    configured: &Path,
    compute: Option<(u32, u32)>,
    winml_roots: &[PathBuf],
    local_dir: Option<&Path>,
    sibling_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !configured.as_os_str().is_empty() {
        // ONNX Runtime reads a relative path from the app's folder, not the current one.
        return std::path::absolute(configured).ok().filter(|d| d.join(TENSORRT_RTX_PLUGIN).is_file());
    }
    if compute.is_some_and(|c| c >= (8, 6))
        && let Some(found) = probe_winml_roots(winml_roots)
    {
        return Some(found);
    }
    if let Some(d) = local_dir
        && d.join(TENSORRT_RTX_PLUGIN).is_file()
    {
        return Some(d.to_path_buf());
    }
    if let Some(d) = sibling_dir
        && d.join(TENSORRT_RTX_PLUGIN).is_file()
    {
        return Some(d.to_path_buf());
    }
    None
}

impl Tools {
    /// What is on offer for a video, with the models there are here.
    pub fn video_offer(&self, media: &Media, gpu: &Gpu, smoother: Result<Smoother, String>) -> Result<options::Offer> {
        Ok(options::Offer::new(media, gpu, self.ai)?
            .with_sharp_model(self.x4plus.is_some())
            .with_span2x_model(self.span2x.is_some())
            .with_face_models(self.face.is_some())
            .with_v1_models(self.srvgg_balanced.is_some(), self.plksr_tiny.is_some(), self.temporal_span.is_some(), self.preclean_sd.is_some())
            .with_smoother(smoother))
    }

    /// The same for a picture.
    pub fn picture_offer(&self, media: &Media) -> Result<picture::Offer> {
        Ok(picture::Offer::new(media, self.ai)?.with_sharp_model(self.x4plus.is_some()).with_face_models(self.face.is_some()))
    }

    pub fn find(config: &Config) -> Result<Self> {
        let ffmpeg = locate(&config.ffmpeg, "ffmpeg", None).with_context(|| {
            format!("FFmpeg was not found. Download a \"full\" build from {FFMPEG_DOWNLOAD} and put ffmpeg.exe and ffprobe.exe next to this app.")
        })?;
        let ffprobe = locate(&config.ffprobe, "ffprobe", Some(&ffmpeg)).context("ffprobe.exe was not found next to ffmpeg.exe")?;
        let compute = crate::gpu::quick_compute_cap();
        let tensorrt_rtx = find_tensorrt_rtx(&config.tensorrt_rtx, compute);
        let ai = pick_ai(tensorrt_rtx.is_some());
        let x4plus = find_model(&config.models, crate::onnx::X4PLUS_FILE);
        let span4x = match ai {
            Some(AiEngine::Span(provider)) => find_model(&config.models, crate::onnx::span4x_file(provider)),
            None => None,
        };
        let span4x_rgb = ai.and_then(|_| find_model(&config.models, crate::onnx::SPAN4X_RGB_FILE));
        let span2x = match ai {
            Some(AiEngine::Span(provider)) => find_model(&config.models, crate::onnx::span2x_file(provider)),
            None => None,
        };
        let srvgg_balanced = find_model(&config.models, crate::onnx::SRVGG_BALANCED_FILE);
        let plksr_tiny = find_model(&config.models, crate::onnx::PLKSR_TINY_FILE);
        let realplksr_photo = find_model(&config.models, crate::onnx::REALPLKSR_PHOTO_FILE);
        let temporal_span = find_model(&config.models, crate::onnx::TEMPORAL_SPAN_FILE);
        let preclean_sd = find_model(&config.models, crate::onnx::PRECLEAN_SD_FILE);
        let rife_onnx = find_model(&config.models, crate::onnx::RIFE_V425_FILE);
        let face = crate::face::find(&config.models);
        let ytdlp = locate(&config.ytdlp, "yt-dlp", None);
        let qjs = locate(&config.qjs, "qjs", ytdlp.as_deref()).or_else(|| locate(&config.qjs, "quickjs", ytdlp.as_deref()));
        let deno = locate(&config.deno, "deno", ytdlp.as_deref());
        let gallery_dl = locate(&config.gallery_dl, "gallery-dl", None);
        Ok(Self {
            ffmpeg,
            ffprobe,
            tensorrt_rtx,
            x4plus,
            span4x,
            span4x_rgb,
            span2x,
            srvgg_balanced,
            plksr_tiny,
            realplksr_photo,
            temporal_span,
            preclean_sd,
            rife_onnx,
            face,
            ai,
            ytdlp,
            qjs,
            deno,
            gallery_dl,
        })
    }

    /// With nothing there.
    #[cfg(test)]
    pub fn none() -> Self {
        Self {
            ffmpeg: "ffmpeg.exe".into(),
            ffprobe: "ffprobe.exe".into(),
            tensorrt_rtx: None,
            x4plus: None,
            span4x: None,
            span4x_rgb: None,
            span2x: None,
            srvgg_balanced: None,
            plksr_tiny: None,
            realplksr_photo: None,
            temporal_span: None,
            preclean_sd: None,
            rife_onnx: None,
            face: None,
            ai: None,
            ytdlp: None,
            qjs: None,
            deno: None,
            gallery_dl: None,
        }
    }

    pub fn ffmpeg(&self) -> Command {
        command(&self.ffmpeg)
    }

    pub fn ffprobe(&self) -> Command {
        command(&self.ffprobe)
    }

    pub fn ffmpeg_version(&self) -> String {
        self.ffmpeg()
            .arg("-version")
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(str::to_string))
            .unwrap_or_else(|| "unknown version".into())
    }
}

/// Looks up an external ONNX model (`file`) in the configured models folder, else in `models/`
/// next to the app, `%LOCALAPPDATA%\Officina\models\`, or `assets/onnx/` in dev/test builds.
pub(crate) fn find_model(configured: &Path, file: &str) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if configured.as_os_str().is_empty() {
        if let Some(d) = std::env::current_exe().ok().and_then(|me| me.parent().map(|d| d.join(MODELS_FOLDER))) {
            dirs.push(d);
        }
        dirs.push(local_models_dir());
        if cfg!(any(debug_assertions, test)) {
            dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join("onnx"));
        }
    } else {
        dirs.push(std::path::absolute(configured).unwrap_or_else(|_| configured.to_path_buf()));
    }
    dirs.into_iter().map(|d| d.join(file)).find(|p| p.is_file())
}

/// SPAN in ONNX Runtime: on TensorRT-RTX when its files are there, else on DirectML, which
/// comes with Windows 10 and 11. Off Windows (where the app is only built for its tests), none.
fn pick_ai(tensorrt_rtx: bool) -> Option<AiEngine> {
    if !cfg!(windows) {
        return None;
    }
    Some(AiEngine::Span(if tensorrt_rtx { Provider::TensorRtRtx } else { Provider::DirectMl }))
}

/// Status of one ONNX model in the v1.0 matrix returned by [`setup_ai`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelStatus {
    pub name: &'static str,
    pub file: &'static str,
    pub installed: Option<PathBuf>,
    pub build_hint: &'static str,
}

/// Result of [`setup_ai`]: installed TensorRT-RTX location/version and full model inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupAiReport {
    pub tensorrt_rtx_dir: Option<PathBuf>,
    pub tensorrt_rtx_version: Option<String>,
    pub models_dir: PathBuf,
    pub models: Vec<ModelStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PypiWheel {
    version: String,
    url: String,
    filename: String,
    sha256: String,
    size: u64,
}

fn version_ge(version: &str, min: (u32, u32, u32)) -> bool {
    let mut nums = version.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse::<u32>().ok());
    let major = nums.next().unwrap_or(0);
    let minor = nums.next().unwrap_or(0);
    let patch = nums.next().unwrap_or(0);
    (major, minor, patch) >= min
}

fn parse_pypi_trt_wheel(json: &str) -> Result<PypiWheel> {
    let root: serde_json::Value = serde_json::from_str(json).context("parsing PyPI JSON for TensorRT-RTX")?;
    let version = root
        .get("info")
        .and_then(|v| v.get("version"))
        .and_then(|v| v.as_str())
        .context("PyPI response missing info.version")?
        .to_string();
    if !version_ge(&version, TENSORRT_RTX_MIN_VERSION) {
        bail!(
            "onnxruntime-ep-nv-tensorrt-rtx-cu13 {version} is older than the minimum required {}.{}.{}",
            TENSORRT_RTX_MIN_VERSION.0,
            TENSORRT_RTX_MIN_VERSION.1,
            TENSORRT_RTX_MIN_VERSION.2
        );
    }
    let urls = root.get("urls").and_then(|v| v.as_array()).context("PyPI response missing urls list")?;
    let entry = urls
        .iter()
        .find(|u| {
            let pkg = u.get("packagetype").and_then(|v| v.as_str()) == Some("bdist_wheel");
            let name = u.get("filename").and_then(|v| v.as_str()).unwrap_or("");
            pkg && name.ends_with(".whl") && name.contains("win_amd64")
        })
        .context("no win_amd64 wheel found for onnxruntime-ep-nv-tensorrt-rtx-cu13")?;
    let url = entry.get("url").and_then(|v| v.as_str()).context("wheel missing url")?.to_string();
    if !url.starts_with("https://") {
        bail!("refusing non-HTTPS wheel download URL: {url}");
    }
    let filename = entry.get("filename").and_then(|v| v.as_str()).context("wheel missing filename")?.to_string();
    let sha256 = entry
        .get("digests")
        .and_then(|d| d.get("sha256"))
        .and_then(|v| v.as_str())
        .context("wheel missing sha256 digest")?
        .to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid sha256 digest in PyPI metadata");
    }
    let size = entry.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(PypiWheel { version, url, filename, sha256, size })
}

fn should_keep_wheel_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".dll")
        || lower == "tensorrt-rtx-notice.txt"
        || lower == "tensorrt-rtx-acknowledgements.txt"
        || (lower.contains("tensorrt") && (lower.contains("notice") || lower.contains("acknowledgement")))
}

fn collect_wheel_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_wheel_files(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && should_keep_wheel_file(name)
        {
            out.push(path);
        }
    }
    Ok(())
}

fn extract_wheel_into(whl_path: &Path, work: &Path, dest: &Path, cancel: &Cancel) -> Result<()> {
    let unpacked = work.join("unpacked");
    std::fs::create_dir_all(&unpacked)?;
    let whl_name = whl_path.file_name().context("wheel filename")?.to_string_lossy().into_owned();
    let mut tar = crate::ffmpeg::windows_tool("tar.exe", &unpacked);
    let src = if whl_path.parent() == Some(work) { PathBuf::from("..").join(&whl_name) } else { whl_path.to_path_buf() };
    tar.args(["-xf"]).arg(&src);
    crate::ffmpeg::run(tar, cancel, &mut || {}).context("unpacking TensorRT-RTX wheel failed")?;

    let mut kept = Vec::new();
    collect_wheel_files(&unpacked, &mut kept).context("scanning unpacked wheel")?;
    if !kept.iter().any(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(TENSORRT_RTX_PLUGIN))) {
        bail!("wheel did not contain {TENSORRT_RTX_PLUGIN}");
    }
    std::fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    for src_file in kept {
        let name = src_file.file_name().context("file name")?;
        let dst_file = dest.join(name);
        crate::ffmpeg::move_into_place(&src_file, &dst_file)?;
    }
    Ok(())
}

fn fetch_pypi_json(cancel: &Cancel) -> Result<String> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let curl_bin = Path::new(&root).join("System32").join("curl.exe");
    let mut cmd = command(if curl_bin.is_file() { &curl_bin } else { Path::new("curl") });
    cmd.args([
        "-q",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto-redir",
        "=https",
        "--ssl-revoke-best-effort",
        "--connect-timeout",
        "20",
        TENSORRT_RTX_PYPI_URL,
    ]);
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("querying PyPI for TensorRT-RTX")?;
    if !out.status.success() {
        bail!("PyPI query failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    String::from_utf8(out.stdout).context("PyPI metadata was not valid UTF-8")
}

fn install_tensorrt_rtx_from_pypi(dest: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<String> {
    report(Progress { stage: "Checking TensorRT-RTX release on PyPI".into(), ..Default::default() });
    let json = fetch_pypi_json(cancel)?;
    let wheel = parse_pypi_trt_wheel(&json)?;

    let work = dest.with_file_name(format!("{TENSORRT_RTX_FOLDER}.partial"));
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let lock = std::fs::File::create(work.join("lock")).context("locking TensorRT-RTX installer")?;
    if lock.try_lock().is_err() {
        bail!("Another Officina instance is already installing TensorRT-RTX.");
    }

    let result = (|| -> Result<String> {
        let whl_name = "tensorrt-rtx.whl";
        let whl_path = work.join(whl_name);
        let started = Instant::now();
        let mut curl = crate::ffmpeg::windows_tool("curl.exe", &work);
        curl.args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto-redir",
            "=https",
            "--ssl-revoke-best-effort",
            "--retry",
            "3",
            "--connect-timeout",
            "20",
            "--speed-limit",
            "1000",
            "--speed-time",
            "60",
            "--output",
            whl_name,
            &wheel.url,
        ]);
        let label = format!("Downloading TensorRT-RTX {}", wheel.version);
        crate::ffmpeg::run(curl, cancel, &mut || {
            let have = std::fs::metadata(&whl_path).map_or(0, |m| m.len());
            let fraction = (wheel.size > 0).then(|| (have as f64 / wheel.size as f64).min(1.0) as f32);
            let spent = started.elapsed().as_secs_f64();
            let eta = fraction.filter(|&f| f > 0.01 && spent > 2.0).map(|f| Duration::from_secs_f64(spent * (1.0 - f64::from(f)) / f64::from(f)));
            report(Progress { stage: label.clone(), fraction, eta, ..Default::default() });
        })
        .with_context(|| format!("downloading {}", wheel.filename))?;

        report(Progress { stage: "Verifying TensorRT-RTX SHA-256".into(), ..Default::default() });
        let actual = crate::ffmpeg::checksum(&whl_path, cancel)?;
        if actual != wheel.sha256 {
            bail!("TensorRT-RTX wheel checksum mismatch (expected {}, got {actual})", wheel.sha256);
        }

        report(Progress { stage: "Extracting TensorRT-RTX runtime".into(), ..Default::default() });
        extract_wheel_into(&whl_path, &work, dest, cancel)?;
        Ok(wheel.version)
    })();

    drop(lock);
    crate::ffmpeg::remove_dir_when_free(&work);
    result
}

fn model_inventory(models_dir: &Path) -> Vec<ModelStatus> {
    let entries: &[(&str, &str, &str)] = &[
        ("SPAN 4× (TensorRT-RTX)", crate::onnx::SPAN4X_TENSORRT_FILE, "python scripts/build_onnx_models.py <4xNomosUni_span.onnx>"),
        ("SPAN 4× (DirectML)", crate::onnx::SPAN4X_DIRECTML_FILE, "python scripts/build_onnx_models.py <4xNomosUni_span.onnx>"),
        ("SPAN 4× (Photos RGB)", crate::onnx::SPAN4X_RGB_FILE, "python scripts/build_onnx_models.py <4xNomosUni_span.onnx>"),
        ("SPAN 2× (TensorRT-RTX)", crate::onnx::SPAN2X_TENSORRT_FILE, "python scripts/build_onnx_models.py span2x <2x_span.onnx>"),
        ("SPAN 2× (DirectML)", crate::onnx::SPAN2X_DIRECTML_FILE, "python scripts/build_onnx_models.py span2x <2x_span.onnx>"),
        ("Balanced (SRVGGNetCompact)", crate::onnx::SRVGG_BALANCED_FILE, "python scripts/build_onnx_models.py srvgg <realesr-general-x4v3.pth>"),
        ("Sharp Video (PLKSR-tiny)", crate::onnx::PLKSR_TINY_FILE, "python scripts/build_onnx_models.py plksr <plksr-tiny.onnx>"),
        ("Sharp Photo (RealPLKSR)", crate::onnx::REALPLKSR_PHOTO_FILE, "python scripts/build_onnx_models.py plksr --photo <realplksr.onnx>"),
        ("TemporalSPAN 4×", crate::onnx::TEMPORAL_SPAN_FILE, "python scripts/build_onnx_models.py <temporal-span.onnx>"),
        ("1× SD Pre-Cleaner", crate::onnx::PRECLEAN_SD_FILE, "python scripts/build_onnx_models.py preclean <1x_dejpg.onnx>"),
        ("RIFE v4.25 (ONNX)", crate::onnx::RIFE_V425_FILE, "python scripts/build_onnx_models.py rife <flownet.pkl>"),
        ("Legacy 4× (Real-ESRGAN x4plus)", crate::onnx::X4PLUS_FILE, "python scripts/build_onnx_models.py x4plus <RealESRGAN_x4plus.pth>"),
    ];
    entries
        .iter()
        .map(|&(name, file, build_hint)| {
            let in_local = models_dir.join(file);
            let installed = if in_local.is_file() { Some(in_local) } else { find_model(Path::new(""), file) };
            ModelStatus { name, file, installed, build_hint }
        })
        .collect()
}

/// Installs the TensorRT-RTX ONNX Runtime execution provider (unless `models_only` is true or
/// already discovered) into `%LOCALAPPDATA%\Officina\tensorrt-rtx\` and reports the full v1.0
/// ONNX model inventory in `%LOCALAPPDATA%\Officina\models\`.
pub fn setup_ai(models_only: bool, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<SetupAiReport> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    let models_dir = local_models_dir();
    let _ = std::fs::create_dir_all(&models_dir);

    let (tensorrt_rtx_dir, tensorrt_rtx_version) = if models_only {
        let compute = crate::gpu::quick_compute_cap();
        (find_tensorrt_rtx(Path::new(""), compute), None)
    } else {
        let dest = local_tensorrt_rtx_dir();
        let version = install_tensorrt_rtx_from_pypi(&dest, cancel, report)?;
        (Some(dest), Some(version))
    };

    report(Progress { stage: "Scanning AI model inventory".into(), ..Default::default() });
    let models = model_inventory(&models_dir);
    Ok(SetupAiReport { tensorrt_rtx_dir, tensorrt_rtx_version, models_dir, models })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("officina-tools-{label}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn span_runs_on_tensorrt_when_its_files_are_there() {
        if cfg!(windows) {
            assert_eq!(pick_ai(true), Some(AiEngine::Span(Provider::TensorRtRtx)));
            assert_eq!(pick_ai(false), Some(AiEngine::Span(Provider::DirectMl)));
        } else {
            assert_eq!(pick_ai(true), None);
            assert_eq!(pick_ai(false), None);
        }
    }

    #[test]
    fn a_configured_path_is_taken_as_is() {
        assert_eq!(locate(Path::new("D:/tools/ffmpeg.exe"), "ffmpeg", None), Some(PathBuf::from("D:/tools/ffmpeg.exe")));
    }

    #[test]
    fn winml_tensorrt_discovery_respects_compute_cap_and_fallback_order() {
        let root = temp_dir("winml");
        let winml_root = root.join("WindowsApps");
        let winml_pkg = winml_root.join("Microsoft.WindowsAppRuntime.1.8_1.8.0_x64").join("NvTensorRtRtx");
        let local = root.join("local-trt");
        let sibling = root.join("sibling-trt");
        std::fs::create_dir_all(&winml_pkg).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(winml_pkg.join(TENSORRT_RTX_PLUGIN), b"winml").unwrap();
        std::fs::write(local.join(TENSORRT_RTX_PLUGIN), b"local").unwrap();
        std::fs::write(sibling.join(TENSORRT_RTX_PLUGIN), b"sibling").unwrap();

        // Compute >= 8.6 prefers WinML package first.
        assert_eq!(
            find_tensorrt_rtx_in(Path::new(""), Some((8, 6)), std::slice::from_ref(&winml_root), Some(&local), Some(&sibling)),
            Some(winml_pkg.clone())
        );
        assert_eq!(
            find_tensorrt_rtx_in(Path::new(""), Some((12, 0)), std::slice::from_ref(&winml_root), Some(&local), Some(&sibling)),
            Some(winml_pkg)
        );
        // Compute < 8.6 skips WinML and falls back to local %LOCALAPPDATA%\Officina\tensorrt-rtx\.
        assert_eq!(
            find_tensorrt_rtx_in(Path::new(""), Some((7, 5)), std::slice::from_ref(&winml_root), Some(&local), Some(&sibling)),
            Some(local.clone())
        );
        // Without local install, falls back to sibling tensorrt-rtx\.
        std::fs::remove_file(local.join(TENSORRT_RTX_PLUGIN)).unwrap();
        assert_eq!(
            find_tensorrt_rtx_in(Path::new(""), Some((7, 5)), std::slice::from_ref(&winml_root), Some(&local), Some(&sibling)),
            Some(sibling)
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pypi_wheel_parser_validates_version_https_and_sha256() {
        assert!(version_ge("0.5.1", (0, 5, 1)));
        assert!(version_ge("0.6.0", (0, 5, 1)));
        assert!(version_ge("0.10.0", (0, 5, 1)));
        assert!(version_ge("1.0.0", (0, 5, 1)));
        assert!(!version_ge("0.5.0", (0, 5, 1)));
        assert!(!version_ge("0.4.9", (0, 5, 1)));

        let sha = "a".repeat(64);
        let good = format!(
            r#"{{
                "info": {{"version": "0.5.2"}},
                "urls": [
                    {{"packagetype": "bdist_wheel", "filename": "pkg-0.5.2-cp312-manylinux_x86_64.whl", "url": "https://files.pythonhosted.org/linux.whl", "digests": {{"sha256": "{sha}"}}, "size": 100}},
                    {{"packagetype": "bdist_wheel", "filename": "onnxruntime_ep_nv_tensorrt_rtx_cu13-0.5.2-py3-none-win_amd64.whl", "url": "https://files.pythonhosted.org/win.whl", "digests": {{"sha256": "{sha}"}}, "size": 12345}}
                ]
            }}"#
        );
        let w = parse_pypi_trt_wheel(&good).unwrap();
        assert_eq!(w.version, "0.5.2");
        assert_eq!(w.url, "https://files.pythonhosted.org/win.whl");
        assert_eq!(w.sha256, sha);
        assert_eq!(w.size, 12345);

        let too_old = good.replace("0.5.2", "0.5.0");
        assert!(parse_pypi_trt_wheel(&too_old).is_err());

        let http_only = good.replace("https://files.pythonhosted.org/win.whl", "http://files.pythonhosted.org/win.whl");
        assert!(parse_pypi_trt_wheel(&http_only).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn wheel_extraction_keeps_dlls_and_nvidia_notices() {
        let root = temp_dir("wheel");
        let pkg = root.join("onnxruntime_ep_nv_tensorrt_rtx");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join(TENSORRT_RTX_PLUGIN), b"plugin").unwrap();
        std::fs::write(pkg.join("nvinfer_rtx.dll"), b"nvinfer").unwrap();
        std::fs::write(pkg.join("TensorRT-RTX-NOTICE.txt"), b"notice").unwrap();
        std::fs::write(pkg.join("TensorRT-RTX-Acknowledgements.txt"), b"ack").unwrap();
        std::fs::write(pkg.join("ignored.py"), b"print(1)").unwrap();

        let mut tar = crate::ffmpeg::windows_tool("tar.exe", &root);
        tar.args(["-a", "-cf", "ep.whl", "onnxruntime_ep_nv_tensorrt_rtx"]);
        crate::ffmpeg::run(tar, &Cancel::default(), &mut || {}).unwrap();

        let work = root.join("work");
        let dest = root.join("dest");
        std::fs::create_dir_all(&work).unwrap();
        extract_wheel_into(&root.join("ep.whl"), &work, &dest, &Cancel::default()).unwrap();

        assert!(dest.join(TENSORRT_RTX_PLUGIN).is_file());
        assert!(dest.join("nvinfer_rtx.dll").is_file());
        assert!(dest.join("TensorRT-RTX-NOTICE.txt").is_file());
        assert!(dest.join("TensorRT-RTX-Acknowledgements.txt").is_file());
        assert!(!dest.join("ignored.py").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn setup_ai_models_only_reports_inventory_without_network() {
        let report = setup_ai(true, &Cancel::default(), &mut |_| {}).unwrap();
        assert!(report.models.iter().any(|m| m.file == crate::onnx::PLKSR_TINY_FILE));
        assert!(report.models.iter().any(|m| m.file == crate::onnx::SRVGG_BALANCED_FILE));
        assert!(report.models.iter().any(|m| m.file == crate::onnx::RIFE_V425_FILE));
    }
}
