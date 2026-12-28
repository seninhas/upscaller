//! Settings: `upscaler.toml` (or the file `UPSCALER_CONFIG` names) over built-in defaults.
//!
//! The window app needs none of it; it is for tool locations that are not next to the app,
//! a scratch folder on a big disk for the AI method, and the defaults of `upscaler watch`.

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
    /// ComfyUI's folder (the one with `main.py`), for AI editing of pictures. Empty: the one
    /// Comfy Desktop installed.
    pub comfyui: PathBuf,
    /// ComfyUI's models folder, with Qwen-Image-2.1 in it. Empty: Comfy Desktop's shared
    /// models folder, else `models` in the ComfyUI folder.
    pub comfyui_models: PathBuf,
    pub watch: Watch,
    pub companion: Companion,
}

/// Settings for the LAN companion HTTP server (`upscaler serve`, `upscaler-daemon`, and
/// the "Phone Companion" option in `upscaler-gui`).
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
    /// `%APPDATA%\Upscaler\companion.toml`.
    pub token: String,
    /// Default action for links and media sent from the Android companion app.
    pub default_mode: IngestMode,
    /// Maximum upload size accepted in bytes (default: 20 GB).
    pub max_upload_bytes: u64,
    /// Advertise `_upscaler._tcp.local.` over mDNS so the Android app finds the PC automatically.
    pub advertise_mdns: bool,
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
            extensions: ["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "wmv", "png", "jpg", "jpeg", "webp", "avif"].map(String::from).into(),
            resolution: 2160,
            method: Method::Fast,
            codec: Codec::Av1,
            quality: Quality::High,
            container: Container::Mkv,
        }
    }
}

impl Config {
    /// First found wins: `explicit` (from `--config`), `UPSCALER_CONFIG`, `upscaler.toml`
    /// next to the app, `upscaler.toml` in the current folder, else the defaults.
    /// Only an explicitly named file is an error when missing.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let named = explicit.map(Path::to_path_buf).or_else(|| std::env::var_os("UPSCALER_CONFIG").map(PathBuf::from));
        if let Some(path) = named {
            return Self::read(&path);
        }
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join("upscaler.toml"));
        }
        candidates.push(PathBuf::from("upscaler.toml"));
        match candidates.into_iter().find(|c| c.is_file()) {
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
        assert_eq!(back.watch.extensions.len(), 13);
    }

    #[test]
    fn the_shipped_example_parses() {
        let config: Config = toml::from_str(include_str!("../upscaler.example.toml")).unwrap();
        assert_eq!(config.watch.input, PathBuf::from(r"D:\Videos\to-upscale"));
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
