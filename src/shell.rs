//! Handing files to Windows: opening one, showing it in its folder, and the Recycle Bin.

use std::path::Path;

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
        // The path goes in through the environment, so no character in it needs quoting.
        let script = "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($env:UPSCALER_RECYCLE, 'OnlyErrorDialogs', 'SendToRecycleBin')";
        let out = tools::command("powershell".as_ref())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("UPSCALER_RECYCLE", path)
            .output()
            .map_err(|e| format!("Couldn't start PowerShell to delete it: {e}"))?;
        if path.exists() {
            let why = String::from_utf8_lossy(&out.stderr).lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            return Err(format!("Couldn't move {} to the Recycle Bin. Is it open in a player? {why}", path.display()));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    std::fs::remove_file(path).map_err(|e| format!("Couldn't delete {}: {e}", path.display()))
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
