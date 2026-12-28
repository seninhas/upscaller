//! Windows login startup registration for `officina-daemon.exe` via the per-user Registry
//! `Run` key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`), cleaning up any legacy
//! `"Upscaler Companion"` Registry value or `.vbs` Startup script so upgrading never runs
//! two daemons at login.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "Officina Companion";
#[cfg(windows)]
const LEGACY_RUN_VALUE: &str = "Upscaler Companion";

#[cfg(windows)]
fn legacy_vbs_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup\Upscaler Companion.vbs"))
}

#[cfg(windows)]
fn delete_run_value(value: &str) -> bool {
    crate::tools::command(Path::new("reg.exe"))
        .args(["delete", RUN_KEY, "/v", value, "/f"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Registers `officina-daemon.exe` to start silently on Windows login via the current user's
/// `Run` registry key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Officina Companion`),
/// and removes any legacy `"Upscaler Companion"` registry value or `.vbs` launcher.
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
    let _ = delete_run_value(LEGACY_RUN_VALUE);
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

/// Removes both the current `"Officina Companion"` and legacy `"Upscaler Companion"` Windows
/// Startup registry entries (and any legacy `.vbs` script) if present.
#[cfg(windows)]
pub fn uninstall_startup() -> Result<bool> {
    let reg_removed = delete_run_value(RUN_VALUE);
    let legacy_removed = delete_run_value(LEGACY_RUN_VALUE);
    let mut vbs_removed = false;
    if let Some(vbs) = legacy_vbs_path()
        && vbs.exists()
    {
        std::fs::remove_file(&vbs).with_context(|| format!("removing legacy {}", vbs.display()))?;
        vbs_removed = true;
    }
    Ok(reg_removed || legacy_removed || vbs_removed)
}

#[cfg(not(windows))]
pub fn uninstall_startup() -> Result<bool> {
    Ok(false)
}

/// Reports whether the Windows Startup launcher for `officina-daemon` is currently installed.
#[cfg(windows)]
pub fn is_startup_installed() -> bool {
    crate::tools::command(Path::new("reg.exe"))
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(not(windows))]
pub fn is_startup_installed() -> bool {
    false
}
