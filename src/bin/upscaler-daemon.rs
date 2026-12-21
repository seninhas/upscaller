//! `upscaler-daemon`: low-energy, windowless Windows background companion proxy.
//!
//! Starts silently with no console window and holds zero GPU memory while idle. Listens on the
//! local Wi-Fi LAN for links and photos/videos from the Android companion app, runs `yt-dlp` /
//! FFmpeg downloads into `Videos\Downloaded`, and optionally upscales them on the RTX 5070 Ti.
//!
//! Uses a single-instance lock file under `%LOCALAPPDATA%\Upscaler\daemon.lock` so launching it
//! more than once exits quietly.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use std::sync::Arc;

use upscaler::config::Config;
use upscaler::fetch::SignIn;
use upscaler::options::Preferred;
use upscaler::picture;
use upscaler::queue::Queue;
use upscaler::server;
use upscaler::tools::Tools;

fn lock_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(upscaler::APP_NAME)
        .join("daemon.lock")
}

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("UPSCALER_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    if let Err(e) = run() {
        tracing::error!("upscaler-daemon stopped: {e:#}");
    }
}

fn run() -> Result<()> {
    let lp = lock_path();
    if let Some(dir) = lp.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lp).with_context(|| format!("opening {}", lp.display()))?;
    if lock.try_lock().is_err() {
        tracing::info!("another upscaler-daemon instance is already running; exiting");
        return Ok(());
    }

    let config = Config::load(None).unwrap_or_default();
    let tools = Tools::find(&config)?;
    let sign_in = SignIn::parse(&config.sign_in_browser).ok().flatten();
    let token = server::resolve_token(&config.companion)?;

    // Lazy GPU detection (None): keeps daemon VRAM at 0 MB and startup instant when idle.
    let queue = Queue::new(config.clone(), tools, None, sign_in, Preferred::default(), picture::Preferred::default());
    let c = &config.companion;
    let _srv = server::start(Arc::new(queue), &c.bind, c.port, token, c.default_mode, c.max_upload_bytes, c.advertise_mdns)?;

    // Sleep quietly in the background; all work happens on demand in worker threads.
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}
