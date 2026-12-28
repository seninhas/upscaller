//! Finding the external programs: FFmpeg, ffprobe, yt-dlp, QuickJS, Deno, and gallery-dl.
//!
//! Each is looked for in this order: the path set in `upscaler.toml`, the folder the app is in,
//! then `PATH`. Putting `ffmpeg.exe` and `ffprobe.exe` next to the app is the simplest setup.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::config::Config;
use crate::gpu::Gpu;
use crate::media::Media;
use crate::options::{self, AiEngine, Provider};
use crate::picture;
use crate::smooth::Smoother;

/// Where TensorRT-RTX's files go by default: this folder next to the app.
pub const TENSORRT_RTX_FOLDER: &str = "tensorrt-rtx";
/// The ONNX Runtime plugin in that folder; the DLLs it needs sit beside it.
pub const TENSORRT_RTX_PLUGIN: &str = "onnxruntime_providers_nv_tensorrt_rtx.dll";
/// Where AI model files go by default: this folder next to the app.
pub const MODELS_FOLDER: &str = "models";

pub const FFMPEG_DOWNLOAD: &str = "https://www.gyan.dev/ffmpeg/builds/";

#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// The folder holding TensorRT-RTX's ONNX Runtime plugin, when it is there.
    pub tensorrt_rtx: Option<PathBuf>,
    /// The Sharp style's model, `realesrgan-x4plus.onnx`, when it is there.
    pub x4plus: Option<PathBuf>,
    /// The 4× SPAN video model (`span4x-tensorrt.onnx` or `span4x-directml.onnx`) for the active provider.
    pub span4x: Option<PathBuf>,
    /// The 4× SPAN picture model (`span4x-rgb.onnx`).
    pub span4x_rgb: Option<PathBuf>,
    /// Optional native 2× SPAN model (`span2x-tensorrt.onnx` or `span2x-directml.onnx`) for the active provider.
    pub span2x: Option<PathBuf>,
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

impl Tools {
    /// What is on offer for a video, with the models there are here.
    pub fn video_offer(&self, media: &Media, gpu: &Gpu, smoother: Result<Smoother, String>) -> Result<options::Offer> {
        Ok(options::Offer::new(media, gpu, self.ai)?
            .with_sharp_model(self.x4plus.is_some())
            .with_span2x_model(self.span2x.is_some())
            .with_face_models(self.face.is_some())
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
        let tensorrt_rtx = if config.tensorrt_rtx.as_os_str().is_empty() {
            std::env::current_exe().ok().and_then(|me| me.parent().map(|d| d.join(TENSORRT_RTX_FOLDER)))
        } else {
            // ONNX Runtime reads a relative path from the app's folder, not the current one.
            std::path::absolute(&config.tensorrt_rtx).ok()
        }
        .filter(|d| d.join(TENSORRT_RTX_PLUGIN).is_file());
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
        let face = crate::face::find(&config.models);
        let ytdlp = locate(&config.ytdlp, "yt-dlp", None);
        let qjs = locate(&config.qjs, "qjs", ytdlp.as_deref()).or_else(|| locate(&config.qjs, "quickjs", ytdlp.as_deref()));
        let deno = locate(&config.deno, "deno", ytdlp.as_deref());
        let gallery_dl = locate(&config.gallery_dl, "gallery-dl", None);
        Ok(Self { ffmpeg, ffprobe, tensorrt_rtx, x4plus, span4x, span4x_rgb, span2x, face, ai, ytdlp, qjs, deno, gallery_dl })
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

/// Looks up an external ONNX model (`file`) in the configured models folder, else in `models`
/// next to the app. Built for development or tests, the copy in `assets/onnx` is used too, so
/// `cargo run` and `cargo test` work without copying it.
pub(crate) fn find_model(configured: &Path, file: &str) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if configured.as_os_str().is_empty() {
        if let Some(d) = std::env::current_exe().ok().and_then(|me| me.parent().map(|d| d.join(MODELS_FOLDER))) {
            dirs.push(d);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
