//! Windows login startup registration for `upscaler-daemon.exe` via the per-user Registry
//! `Run` key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`), replacing legacy `.vbs`
//! Startup scripts.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "Upscaler Companion";

#[cfg(windows)]
fn legacy_vbs_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup\Upscaler Companion.vbs"))
}

/// Registers `upscaler-daemon.exe` to start silently on Windows login via the current user's
/// `Run` registry key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Upscaler Companion`),
/// and cleans up any legacy `.vbs` launcher in the Startup folder.
#[cfg(windows)]
pub fn install_startup(daemon_exe: &Path) -> Result<PathBuf> {
    let quoted = format!("\"{}\"", daemon_exe.display());
    let out = crate::tools::command(Path::new("reg.exe"))
        .args(["add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &quoted, "/f"])
        .output()
        .context("running reg.exe to register Windows Startup entry")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("failed to register Windows Startup entry: {err}");
    }
    if let Some(vbs) = legacy_vbs_path()
        && vbs.exists()
    {
        let _ = std::fs::remove_file(&vbs);
    }
    Ok(PathBuf::from(format!(r"{RUN_KEY}\{RUN_VALUE}")))
}

#[cfg(not(windows))]
pub fn install_startup(_daemon_exe: &Path) -> Result<PathBuf> {
    bail!("Windows Startup registration is only supported on Windows")
}

/// Removes the Windows Startup registry entry (and any legacy `.vbs` script) if present.
#[cfg(windows)]
pub fn uninstall_startup() -> Result<bool> {
    let reg_removed = crate::tools::command(Path::new("reg.exe"))
        .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let mut vbs_removed = false;
    if let Some(vbs) = legacy_vbs_path()
        && vbs.exists()
    {
        std::fs::remove_file(&vbs).with_context(|| format!("removing legacy {}", vbs.display()))?;
        vbs_removed = true;
    }
    Ok(reg_removed || vbs_removed)
}

#[cfg(not(windows))]
pub fn uninstall_startup() -> Result<bool> {
    Ok(false)
}

/// Reports whether the Windows Startup launcher for `upscaler-daemon` is currently installed.
#[cfg(windows)]
pub fn is_startup_installed() -> bool {
    let in_reg = crate::tools::command(Path::new("reg.exe"))
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .output()
        .is_ok_and(|o| o.status.success());
    in_reg || legacy_vbs_path().is_some_and(|p| p.is_file())
}

#[cfg(not(windows))]
pub fn is_startup_installed() -> bool {
    false
}
