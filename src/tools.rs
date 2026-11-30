//! Finding the external programs: FFmpeg, ffprobe, and optionally Real-ESRGAN.
//!
//! Each is looked for in this order: the path set in `upscaler.toml`, the folder the app is in,
//! then `PATH`. Putting `ffmpeg.exe` and `ffprobe.exe` next to the app is the simplest setup.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::config::Config;

pub const FFMPEG_DOWNLOAD: &str = "https://www.gyan.dev/ffmpeg/builds/";
pub const REALESRGAN_DOWNLOAD: &str = "https://github.com/xinntao/Real-ESRGAN/releases";

#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub realesrgan: Option<PathBuf>,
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
    pub fn find(config: &Config) -> Result<Self> {
        let ffmpeg = locate(&config.ffmpeg, "ffmpeg", None).with_context(|| {
            format!("FFmpeg was not found. Download a \"full\" build from {FFMPEG_DOWNLOAD} and put ffmpeg.exe and ffprobe.exe next to this app.")
        })?;
        let ffprobe = locate(&config.ffprobe, "ffprobe", Some(&ffmpeg)).context("ffprobe.exe was not found next to ffmpeg.exe")?;
        let realesrgan = locate(&config.realesrgan, "realesrgan-ncnn-vulkan", None);
        Ok(Self { ffmpeg, ffprobe, realesrgan })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_path_is_taken_as_is() {
        assert_eq!(locate(Path::new("D:/tools/ffmpeg.exe"), "ffmpeg", None), Some(PathBuf::from("D:/tools/ffmpeg.exe")));
    }
}
