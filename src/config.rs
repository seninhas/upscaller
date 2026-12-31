//! Settings: `officina.toml` (or legacy `upscaler.toml`, or `OFFICINA_CONFIG` / `UPSCALER_CONFIG`)
//! over built-in defaults.
//!
//! The window app needs none of it; it is for tool locations that are not next to the app,
//! a scratch folder on a big disk for the AI method, and the defaults of `officina watch`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::options::{Codec, Container, Method, Quality};
use crate::queue::IngestMode;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `ffmpeg.exe`. Empty: next to the app, then `PATH`.
    pub ffmpeg: PathBuf,
    /// `ffprobe.exe`. Empty: next to `ffmpeg.exe`, then `PATH`.
    pub ffprobe: PathBuf,
    /// Deprecated: `realesrgan-ncnn-vulkan` was retired; accepted and ignored so legacy
    /// `upscaler.toml` files still load.
    #[serde(default, skip_serializing)]
    pub ai_engine: Option<String>,
    /// Folder with NVIDIA's TensorRT-RTX files for ONNX Runtime
    /// (`onnxruntime_providers_nv_tensorrt_rtx.dll` and the DLLs beside it). Empty: the
    /// `tensorrt-rtx` folder next to the app.
    pub tensorrt_rtx: PathBuf,
    /// Deprecated: accepted and ignored for legacy `upscaler.toml` files.
    #[serde(default, skip_serializing)]
    pub realesrgan: PathBuf,
    /// Deprecated: accepted and ignored for legacy `upscaler.toml` files.
    #[serde(default, skip_serializing)]
    pub realesrgan_model: String,
    /// Where the AI method keeps its work. Empty: finished segments go in a folder beside the
    /// output.
    pub work_dir: PathBuf,
    /// The folder with the ONNX AI models (`span4x-*.onnx`, `realesrgan-x4plus.onnx`, and
    /// optional `span2x-*.onnx`). Empty: `models` next to the app.
    pub models: PathBuf,
    /// `yt-dlp.exe`, for videos from web pages. Empty: next to the app, then `PATH`.
    pub ytdlp: PathBuf,
    /// `qjs.exe` (QuickJS), the preferred JavaScript runtime for yt-dlp. Empty: next to yt-dlp, the app, then `PATH`.
    #[serde(default)]
    pub qjs: PathBuf,
    /// `deno.exe`, fallback JavaScript runtime for yt-dlp when QuickJS is absent. Empty: next to yt-dlp, the app, then `PATH`.
    pub deno: PathBuf,
    /// `gallery-dl.exe`, for pages with many pictures. Empty: next to the app, then `PATH`.
    pub gallery_dl: PathBuf,
    /// Where videos from links are saved. Empty: a "Downloaded" folder in your Videos folder.
    pub download_dir: PathBuf,
    /// Use this browser's sign-ins for videos from web pages (`upscaler run <link>`):
    /// "firefox", "edge", "chrome" or "brave", or the path of a cookies.txt file. Empty:
    /// download as a guest. The window app has its own setting.
    pub sign_in_browser: String,
    /// Where the phone app's photo backup goes. Empty: "From phone" in your Pictures folder.
    pub phone_folder: PathBuf,
    /// ComfyUI's folder (the one with `main.py`), for AI editing of pictures. Empty: the one
    /// Comfy Desktop installed.
    pub comfyui: PathBuf,
    /// ComfyUI's models folder, with Qwen-Image-2.1 in it. Empty: Comfy Desktop's shared
    /// models folder, else `models` in the ComfyUI folder.
    pub comfyui_models: PathBuf,
    pub watch: Watch,
    pub companion: Companion,
}

/// Settings for the LAN companion HTTP server (`officina serve`, `officina-daemon`, and
/// the "Nuntius" companion option in `officina-gui`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Companion {
    /// Start the companion server automatically in the window app.
    pub enabled: bool,
    /// Address to listen on (`0.0.0.0` for Wi-Fi LAN, `127.0.0.1` for local only).
    pub bind: String,
    /// TCP port (default: 7865).
    pub port: u16,
    /// Shared secret for `Authorization: Bearer <token>`. Empty: loaded from or generated in
    /// `%APPDATA%\Officina\companion.toml`.
    pub token: String,
    /// Default action for links and media sent from the Nuntius Android companion app.
    pub default_mode: IngestMode,
    /// Maximum upload size accepted in bytes (default: 20 GB).
    pub max_upload_bytes: u64,
    /// Advertise `_upscaler._tcp.local.` over mDNS so Nuntius finds the PC automatically.
    pub advertise_mdns: bool,
    /// Require TLS 1.3 on non-loopback LAN/Tailscale connections (loopback `127.0.0.1` always allows HTTP).
    pub require_tls: bool,
}

impl Default for Companion {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "0.0.0.0".into(),
            port: 7865,
            token: String::new(),
            default_mode: IngestMode::Queue,
            max_upload_bytes: 20 * 1024 * 1024 * 1024,
            advertise_mdns: true,
            require_tls: true,
        }
    }
}

/// Defaults for `upscaler watch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watch {
    pub input: PathBuf,
    pub output: PathBuf,
    pub poll_seconds: u64,
    /// File extensions (no dot) picked up from `input`.
    pub extensions: Vec<String>,
    /// Short side of the output, e.g. 2160 for 4K.
    pub resolution: u32,
    pub method: Method,
    pub codec: Codec,
    pub quality: Quality,
    pub container: Container,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ffmpeg: PathBuf::new(),
            ffprobe: PathBuf::new(),
            ai_engine: None,
            tensorrt_rtx: PathBuf::new(),
            realesrgan: PathBuf::new(),
            realesrgan_model: String::new(),
            work_dir: PathBuf::new(),
            phone_folder: PathBuf::new(),
            models: PathBuf::new(),
            ytdlp: PathBuf::new(),
            gallery_dl: PathBuf::new(),
            qjs: PathBuf::new(),
            deno: PathBuf::new(),
            download_dir: PathBuf::new(),
            sign_in_browser: String::new(),
            comfyui: PathBuf::new(),
            comfyui_models: PathBuf::new(),
            watch: Watch::default(),
            companion: Companion::default(),
        }
    }
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            input: PathBuf::new(),
            output: PathBuf::new(),
            poll_seconds: 10,
            extensions: ["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "wmv", "png", "jpg", "jpeg", "webp", "avif", "heic", "heif"].map(String::from).into(),
            resolution: 2160,
            method: Method::Fast,
            codec: Codec::Av1,
            quality: Quality::High,
            container: Container::Mkv,
        }
    }
}

/// First found wins:
/// 1. `explicit` (`--config`)
/// 2. `OFFICINA_CONFIG`
/// 3. `UPSCALER_CONFIG` (legacy fallback)
/// 4. `<exe_dir>/officina.toml`, then `<exe_dir>/upscaler.toml`
/// 5. `./officina.toml`, then `./upscaler.toml`
/// 6. Built-in defaults
fn resolve_path(
    explicit: Option<&Path>,
    officina_env: Option<PathBuf>,
    upscaler_env: Option<PathBuf>,
    exe_dir: Option<&Path>,
    cwd: &Path,
) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Some(p) = officina_env.filter(|p| !p.as_os_str().is_empty()) {
        return Some(p);
    }
    if let Some(p) = upscaler_env.filter(|p| !p.as_os_str().is_empty()) {
        return Some(p);
    }
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("officina.toml"));
        candidates.push(dir.join("upscaler.toml"));
    }
    candidates.push(cwd.join("officina.toml"));
    candidates.push(cwd.join("upscaler.toml"));
    candidates.into_iter().find(|c| c.is_file())
}

impl Config {
    /// First found wins: `explicit` (from `--config`), `OFFICINA_CONFIG`, `UPSCALER_CONFIG`,
    /// `officina.toml` / `upscaler.toml` next to the app, `officina.toml` / `upscaler.toml` in
    /// the current folder, else the defaults. Only an explicitly named file is an error when
    /// missing.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let exe = std::env::current_exe().ok();
        let exe_dir = exe.as_deref().and_then(Path::parent);
        let path = resolve_path(
            explicit,
            std::env::var_os("OFFICINA_CONFIG").map(PathBuf::from),
            std::env::var_os("UPSCALER_CONFIG").map(PathBuf::from),
            exe_dir,
            Path::new("."),
        );
        match path {
            Some(path) => Self::read(&path),
            None => Ok(Self::default()),
        }
    }

    fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        tracing::info!(path = %path.display(), "loaded settings");
        Ok(config)
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_the_defaults() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.watch.resolution, 2160);
        assert_eq!(config.watch.codec, Codec::Av1);
    }

    #[test]
    fn defaults_round_trip_through_toml() {
        let back: Config = toml::from_str(&Config::default().to_toml().unwrap()).unwrap();
        assert_eq!(back.watch.extensions.len(), 15);
    }

    #[test]
    fn the_shipped_example_parses() {
        let officina: Config = toml::from_str(include_str!("../officina.example.toml")).unwrap();
        assert_eq!(officina.watch.input, PathBuf::from(r"D:\Videos\to-upscale"));
        assert!(officina.companion.require_tls);
        assert!(officina.watch.extensions.iter().any(|e| e == "heic"));
    }

    #[test]
    fn config_precedence_prefers_officina_with_legacy_fallbacks() {
        let root = std::env::temp_dir().join(format!("officina-cfg-prec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let exe_dir = root.join("exe");
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let explicit = root.join("explicit.toml");
        let off_env = root.join("env-officina.toml");
        let up_env = root.join("env-upscaler.toml");

        // 6. None -> defaults.
        assert_eq!(resolve_path(None, None, None, Some(&exe_dir), &cwd), None);

        // 5b. ./upscaler.toml
        let cwd_up = cwd.join("upscaler.toml");
        std::fs::write(&cwd_up, "").unwrap();
        assert_eq!(resolve_path(None, None, None, Some(&exe_dir), &cwd), Some(cwd_up.clone()));

        // 5a. ./officina.toml beats ./upscaler.toml
        let cwd_off = cwd.join("officina.toml");
        std::fs::write(&cwd_off, "").unwrap();
        assert_eq!(resolve_path(None, None, None, Some(&exe_dir), &cwd), Some(cwd_off));

        // 4b. <exe_dir>/upscaler.toml beats ./officina.toml
        let exe_up = exe_dir.join("upscaler.toml");
        std::fs::write(&exe_up, "").unwrap();
        assert_eq!(resolve_path(None, None, None, Some(&exe_dir), &cwd), Some(exe_up));

        // 4a. <exe_dir>/officina.toml beats <exe_dir>/upscaler.toml
        let exe_off = exe_dir.join("officina.toml");
        std::fs::write(&exe_off, "").unwrap();
        assert_eq!(resolve_path(None, None, None, Some(&exe_dir), &cwd), Some(exe_off));

        // 3. UPSCALER_CONFIG beats files on disk (empty OFFICINA_CONFIG ignored).
        assert_eq!(
            resolve_path(None, Some(PathBuf::new()), Some(up_env.clone()), Some(&exe_dir), &cwd),
            Some(up_env.clone())
        );

        // 2. OFFICINA_CONFIG beats UPSCALER_CONFIG.
        assert_eq!(
            resolve_path(None, Some(off_env.clone()), Some(up_env.clone()), Some(&exe_dir), &cwd),
            Some(off_env.clone())
        );

        // 1. Explicit --config beats everything.
        assert_eq!(
            resolve_path(Some(&explicit), Some(off_env), Some(up_env), Some(&exe_dir), &cwd),
            Some(explicit)
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(toml::from_str::<Config>("qualty = 3").is_err());
    }

    #[test]
    fn legacy_realesrgan_keys_parse_and_are_ignored() {
        let legacy = r#"
            ai_engine = "realesrgan"
            realesrgan = 'C:\tools\realesrgan-ncnn-vulkan.exe'
            realesrgan_model = "realesr-animevideov3"
        "#;
        let config: Config = toml::from_str(legacy).unwrap();
        let serialized = config.to_toml().unwrap();
        assert!(!serialized.contains("ai_engine"));
        assert!(!serialized.contains("realesrgan"));
    }
}
