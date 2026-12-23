//! Sleep or shut down when everything is done.

use anyhow::{Context, Result, bail};

use crate::tools;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WhenDone {
    #[default]
    Nothing,
    Sleep,
    ShutDown,
}

impl WhenDone {
    pub fn label(self) -> &'static str {
        match self {
            Self::Nothing => "Do nothing",
            Self::Sleep => "Sleep",
            Self::ShutDown => "Shut down",
        }
    }
}

/// Sleeps or shuts down now. With `UPSCALER_POWER_DRY_RUN` set it only says so in the log.
pub fn now(what: WhenDone) -> Result<()> {
    if std::env::var_os("UPSCALER_POWER_DRY_RUN").is_some() {
        tracing::info!("everything is done; this would now: {}", what.label());
        return Ok(());
    }
    let mut cmd = match what {
        WhenDone::Nothing => return Ok(()),
        // Real sleep (not hibernation), with wake events left on: a phone can wake the PC again.
        WhenDone::Sleep => {
            let mut c = tools::command("powershell".as_ref());
            c.args(["-NoProfile", "-NonInteractive", "-Command", "Add-Type -AssemblyName System.Windows.Forms; if (-not [System.Windows.Forms.Application]::SetSuspendState('Suspend', $false, $false)) { exit 1 }"]);
            c
        }
        WhenDone::ShutDown => {
            let mut c = tools::command("shutdown".as_ref());
            c.args(["/s", "/t", "0"]);
            c
        }
    };
    let status = cmd.status().context("asking Windows")?;
    if !status.success() {
        bail!("Windows refused to {}", what.label().to_lowercase());
    }
    Ok(())
}
