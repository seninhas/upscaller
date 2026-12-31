//! Handing files to Windows: opening one, showing it in its folder, and the Recycle Bin.

use std::path::{Path, PathBuf};

use crate::tools;

/// Explorer's `/select,` must be unquoted with only the path in quotes. `Command::arg` would quote
/// the whole argument when the path has spaces, and Explorer then opens Documents instead.
/// Windows paths can't contain `"`, so wrapping the path is enough.
fn explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", path.display())
}

pub fn reveal(path: &Path) {
    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        tools::command("explorer".as_ref()).raw_arg(explorer_select_arg(path)).spawn()
    };
    #[cfg(not(windows))]
    let result = tools::command("xdg-open".as_ref()).arg(path.parent().unwrap_or(Path::new("."))).spawn();
    if let Err(e) = result {
        tracing::warn!("could not open the folder: {e}");
    }
}

/// Sends a file to the Recycle Bin, so a delete can be undone from there.
pub fn recycle(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        trash::delete(path).map_err(|e| format!("Couldn't move {} to the Recycle Bin. Is it open in a player? {e}", path.display()))
    }
    #[cfg(not(windows))]
    std::fs::remove_file(path).map_err(|e| format!("Couldn't delete {}: {e}", path.display()))
}

/// Sends multiple files to the Recycle Bin in a single shell operation.
pub fn recycle_many(paths: &[PathBuf]) -> Result<(), String> {
    let existing: Vec<&Path> = paths.iter().map(PathBuf::as_path).filter(|p| p.exists()).collect();
    let count = existing.len();
    if count == 0 {
        return Ok(());
    }
    #[cfg(windows)]
    {
        trash::delete_all(existing).map_err(|e| format!("Couldn't move {count} file(s) to the Recycle Bin: {e}"))
    }
    #[cfg(not(windows))]
    {
        for path in existing {
            std::fs::remove_file(path).map_err(|e| format!("Couldn't delete {}: {e}", path.display()))?;
        }
        Ok(())
    }
}

pub fn play(path: &Path) {
    #[cfg(windows)]
    let result = tools::command("explorer".as_ref()).arg(path).spawn();
    #[cfg(not(windows))]
    let result = tools::command("xdg-open".as_ref()).arg(path).spawn();
    if let Err(e) = result {
        tracing::warn!("could not open the video: {e}");
    }
}

/// A video player that can be told where to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Player {
    pub name: &'static str,
    program: PathBuf,
}

/// The first one of them that is installed. The players that come with Windows can't do it.
pub fn player() -> Option<Player> {
    let known = [("VLC", "VideoLAN\\VLC\\vlc.exe"), ("MPC-HC", "MPC-HC\\mpc-hc64.exe"), ("MPC-BE", "MPC-BE x64\\mpc-be64.exe"), ("mpv", "mpv\\mpv.exe")];
    let roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect();
    known.iter().find_map(|(name, file)| roots.iter().map(|r| r.join(file)).find(|p| p.is_file()).map(|program| Player { name, program }))
}

impl Player {
    fn start(&self, seconds: f64) -> Vec<String> {
        match self.name {
            "VLC" => vec![format!("--start-time={seconds:.1}")],
            "mpv" => vec![format!("--start={seconds:.1}")],
            _ => vec!["/start".into(), format!("{:.0}", seconds * 1000.0)],
        }
    }

    pub fn play(&self, path: &Path, seconds: f64) -> Result<(), String> {
        let mut cmd = tools::command(&self.program);
        // As a full path it can't be taken for an option.
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        cmd.arg(path).args(self.start(seconds)).spawn().map(drop).map_err(|e| format!("{} didn't start: {e}", self.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Puts a small file in the real Recycle Bin, so not run by default:
    /// `cargo test --lib recycle -- --ignored`.
    #[test]
    #[ignore]
    fn recycle_moves_awkward_names_to_the_recycle_bin() {
        let dir = std::env::temp_dir().join(format!("upscaler-recycle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("it's 𝐉𝐃 ✨ $env_x [1].mp4");
        std::fs::write(&file, b"x").unwrap();
        recycle(&file).unwrap();
        assert!(!file.exists());
        recycle(&file).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn explorer_select_quotes_only_the_path() {
        let p = Path::new(r"C:\My Videos\clip (upscaled 3840x2160).mkv");
        assert_eq!(explorer_select_arg(p), r#"/select,"C:\My Videos\clip (upscaled 3840x2160).mkv""#);
    }
}
