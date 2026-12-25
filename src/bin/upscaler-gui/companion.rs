//! Bridges the LAN companion HTTP server (`upscaler::server`) to the live `upscaler-gui` queue
//! and renders the pairing QR texture.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use eframe::egui;

use upscaler::client::Client;
use upscaler::config::Config;
use upscaler::fetch::{self, SignIn};
use upscaler::job::{Cancel, Progress};
use upscaler::library::Origin;
use upscaler::media::Media;
use upscaler::options::Wish;
use upscaler::queue::{CompanionBackend, HealthSnapshot, IngestMode, ItemSnapshot, ItemState, QueueEvent};
use upscaler::report::{self, PhoneReport};
use upscaler::server::{self, RunningServer};
use upscaler::tools::Tools;

use crate::{Item, Msg, Status};

/// Commands arriving from the Android companion app into the live GUI queue.
pub enum RemoteCmd {
    IngestLink(String, IngestMode, Wish, Option<Origin>),
    IngestFile(PathBuf, IngestMode, Wish, Option<Origin>),
    /// From the watched folder, and where the result goes.
    IngestWatched(PathBuf, PathBuf),
    Start(u64),
    StartAll,
    Cancel(u64),
    Retry(u64),
    Remove(u64),
    PhoneReport(PhoneReport),
}

struct SharedState {
    health: HealthSnapshot,
    items: Vec<ItemSnapshot>,
    outputs: HashMap<u64, PathBuf>,
    thumbs: HashMap<u64, Vec<u8>>,
    listeners: Vec<Sender<QueueEvent>>,
    tools: Option<Tools>,
    sign_in: Option<SignIn>,
}

/// Implements [`CompanionBackend`] backed by snapshots synced from the GUI's `App`.
pub struct GuiBridge {
    config: Config,
    tx: Sender<Msg>,
    ctx: egui::Context,
    shared: Mutex<SharedState>,
}

impl GuiBridge {
    pub fn new(config: Config, tx: Sender<Msg>, ctx: egui::Context) -> Arc<Self> {
        let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "Upscaler PC".into());
        let dl_dir = fetch::download_dir(&config);
        Arc::new(Self {
            config: config.clone(),
            tx,
            ctx,
            shared: Mutex::new(SharedState {
                health: HealthSnapshot {
                    app: upscaler::APP_NAME.into(),
                    host_name: host,
                    gpu: "Checking…".into(),
                    has_nvenc: true,
                    ai_engine: None,
                    ytdlp_ready: false,
                    deno_ready: false,
                    comfy_ready: false,
                    free_download_bytes: upscaler::job::free_space(&dl_dir),
                    active_downloads: 0,
                    active_upscale: false,
                    queued_count: 0,
                    default_mode: config.companion.default_mode,
                },
                items: Vec::new(),
                outputs: HashMap::new(),
                thumbs: HashMap::new(),
                listeners: Vec::new(),
                tools: None,
                sign_in: None,
            }),
        })
    }

    pub fn sync_from_app(&self, items: &[Item], tools: Option<&Tools>, gpu_summary: Option<(String, bool)>, comfy_ready: bool, sign_in: Option<SignIn>) {
        let snaps: Vec<ItemSnapshot> = items.iter().map(snapshot_of).collect();
        let mut outputs = HashMap::new();
        for item in items {
            if let Status::Done(d) = &item.status
                && d.output.is_file()
            {
                outputs.insert(item.id, d.output.clone());
            } else if !item.path.as_os_str().is_empty() && item.path.is_file() {
                outputs.insert(item.id, item.path.clone());
            }
        }
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let changed = st.items.len() != snaps.len()
            || st
                .items
                .iter()
                .zip(&snaps)
                .any(|(a, b)| a.id != b.id || a.state != b.state || a.stage != b.stage || a.fraction != b.fraction || a.error != b.error);
        st.tools = tools.cloned();
        st.sign_in = sign_in;
        if let Some((summary, has_nvenc)) = gpu_summary {
            st.health.gpu = summary;
            st.health.has_nvenc = has_nvenc;
        }
        if let Some(t) = tools {
            st.health.ai_engine = t.ai.map(|a| a.label());
            st.health.ytdlp_ready = t.ytdlp.is_some();
            st.health.deno_ready = t.deno.is_some();
        }
        st.health.comfy_ready = comfy_ready;
        st.health.active_downloads = snaps.iter().filter(|i| i.state == ItemState::Downloading).count();
        st.health.active_upscale = snaps.iter().any(|i| i.state == ItemState::Working);
        st.health.queued_count = snaps.iter().filter(|i| matches!(i.state, ItemState::Queued | ItemState::Ready | ItemState::DownloadWaiting)).count();
        st.outputs = outputs;
        if changed {
            st.items = snaps.clone();
            let ev = QueueEvent::Snapshot { items: snaps };
            st.listeners.retain(|tx| tx.send(ev.clone()).is_ok());
        }
    }

    pub fn set_thumb_png(&self, id: u64, png: Vec<u8>) {
        if let Ok(mut st) = self.shared.lock() {
            st.thumbs.insert(id, png);
        }
    }

    fn send_cmd(&self, cmd: RemoteCmd) {
        let _ = self.tx.send(Msg::Remote(cmd));
        self.ctx.request_repaint();
    }
}

impl CompanionBackend for GuiBridge {
    fn make_picture(&self, request: &upscaler::studio::Request, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
        // Asked for, or left over from last time, while the window is still looking for its tools.
        let since = Instant::now();
        let tools = loop {
            if cancel.is_cancelled() {
                return Err(upscaler::job::Cancelled.into());
            }
            match self.tools() {
                Some(tools) => break tools,
                None if since.elapsed() > Duration::from_secs(60) => bail!("Upscaler hasn't found FFmpeg yet. Open it on the PC to see what is missing."),
                None => std::thread::sleep(Duration::from_millis(200)),
            }
        };
        upscaler::make::produce(&self.config, &tools, request, cancel, report)
    }

    fn why_no_pictures(&self) -> Option<String> {
        upscaler::make::why_not(&self.config)
    }

    fn health(&self) -> HealthSnapshot {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).health.clone()
    }

    fn link_info(&self, url: &str) -> Result<fetch::LinkInfo> {
        let (tools, sign_in) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (st.tools.clone(), st.sign_in.clone())
        };
        let Some(tools) = tools else {
            bail!("Upscaler is still starting up");
        };
        let url = url.trim();
        if let Some(why) = fetch::why_not(&tools, url) {
            bail!("{why}");
        }
        if fetch::is_direct(url) {
            let m = Media::probe(&tools, Path::new(fetch::plain_link(url)))?;
            return Ok(fetch::LinkInfo {
                site: "Direct link".into(),
                title: fetch::direct_name(url),
                seconds: m.duration,
                width: Some(m.video.width),
                height: Some(m.video.height),
                fps: (!m.is_image()).then_some(m.video.fps),
                video_codec: Some(m.video.codec),
                audio_codec: m.audio.first().map(|a| a.codec.clone()),
                size: (m.file_size > 0).then_some(m.file_size),
            });
        }
        fetch::link_info(&tools, url, sign_in.as_ref())
    }

    fn items(&self) -> Vec<ItemSnapshot> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).items.clone()
    }

    fn ingest_link(&self, url: String, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
        let url = url.trim().to_string();
        if !fetch::is_link(&url) {
            bail!("That is not a web link.");
        }
        // In the queue already, perhaps from another phone: then it keeps the name it has.
        let there = self.items().into_iter().find(|i| i.link.as_deref() == Some(&url) && i.state != ItemState::Done && i.key.is_some());
        self.send_cmd(RemoteCmd::IngestLink(url.clone(), mode, wish, from.clone()));
        Ok(there.unwrap_or_else(|| placeholder(url, mode, from.as_ref())))
    }

    fn ingest_file(&self, path: PathBuf, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let snap = placeholder(name, mode, from.as_ref());
        self.send_cmd(RemoteCmd::IngestFile(path, mode, wish, from));
        Ok(snap)
    }

    fn ingest_watched(&self, path: PathBuf, out_dir: PathBuf) -> Result<()> {
        self.send_cmd(RemoteCmd::IngestWatched(path, out_dir));
        Ok(())
    }

    fn playlist(&self, url: &str, max: usize) -> Result<fetch::Playlist> {
        let (tools, sign_in) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (st.tools.clone(), st.sign_in.clone())
        };
        fetch::playlist(&tools.context("Upscaler is still starting up")?, url, sign_in.as_ref(), max)
    }

    fn start_item(&self, id: u64) -> Result<ItemSnapshot> {
        self.send_cmd(RemoteCmd::Start(id));
        Ok(self.items().into_iter().find(|i| i.id == id).unwrap_or_else(|| ItemSnapshot::placeholder(id, String::new(), IngestMode::Queue)))
    }

    fn start_all(&self) -> usize {
        self.send_cmd(RemoteCmd::StartAll);
        1
    }

    fn cancel_item(&self, id: u64) -> Result<()> {
        self.send_cmd(RemoteCmd::Cancel(id));
        Ok(())
    }

    fn retry_item(&self, id: u64) -> Result<()> {
        self.send_cmd(RemoteCmd::Retry(id));
        Ok(())
    }

    fn remove_item(&self, id: u64) -> Result<()> {
        self.send_cmd(RemoteCmd::Remove(id));
        Ok(())
    }

    fn thumbnail_png(&self, id: u64) -> Option<Vec<u8>> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).thumbs.get(&id).cloned()
    }

    fn output_file(&self, id: u64) -> Option<PathBuf> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).outputs.get(&id).cloned()
    }

    fn update_ytdlp(&self) -> Result<String> {
        let tools = self.shared.lock().unwrap_or_else(|e| e.into_inner()).tools.clone();
        let Some(tools) = tools else {
            bail!("Upscaler is still starting up");
        };
        fetch::update_ytdlp(&tools)
    }

    fn subscribe(&self) -> Receiver<QueueEvent> {
        let (tx, rx) = mpsc::channel();
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let _ = tx.send(QueueEvent::Snapshot { items: st.items.clone() });
        st.listeners.push(tx);
        rx
    }

    fn download_dir(&self) -> PathBuf {
        fetch::download_dir(&self.config)
    }

    fn tools(&self) -> Option<Tools> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).tools.clone()
    }

    fn phone_report(&self, report: PhoneReport) {
        self.send_cmd(RemoteCmd::PhoneReport(report));
    }
}

/// The answer for an item the window hasn't taken up yet.
fn placeholder(name: String, mode: IngestMode, from: Option<&Origin>) -> ItemSnapshot {
    ItemSnapshot { key: from.map(|f| f.key.clone()), phone: from.map(Origin::tag), ..ItemSnapshot::placeholder(0, name, mode) }
}

pub fn state_of(status: &Status) -> ItemState {
    match status {
        Status::DownloadWaiting => ItemState::DownloadWaiting,
        Status::Downloading(_) => ItemState::Downloading,
        Status::DownloadFailed(_) => ItemState::DownloadFailed,
        Status::Analysing => ItemState::Analysing,
        Status::Unusable(_) => ItemState::Unusable,
        Status::Ready => ItemState::Ready,
        Status::Queued => ItemState::Queued,
        Status::Working(_) => ItemState::Working,
        Status::Done(_) => ItemState::Done,
        Status::Failed(_) => ItemState::Failed,
    }
}

fn snapshot_of(item: &Item) -> ItemSnapshot {
    let media = item.media();
    let out_size = match &item.status {
        // Kept as it is.
        Status::Done(d) if d.output == item.path => media.map(|m| (m.video.width, m.video.height)),
        _ => item.out_size(),
    };
    let (state, stage, fraction, fps, speed, eta_secs, error, out_bytes, has_output, output_name) = match &item.status {
        Status::DownloadWaiting => (ItemState::DownloadWaiting, "Waiting to download".into(), None, None, None, None, None, None, false, None),
        Status::Downloading(w) => (ItemState::Downloading, w.progress.stage.clone(), w.progress.fraction, None, None, w.progress.eta.map(|d| d.as_secs()), None, None, false, None),
        Status::DownloadFailed(e) => (ItemState::DownloadFailed, "Download failed".into(), None, None, None, None, Some(e.clone()), None, false, None),
        Status::Analysing => (ItemState::Analysing, "Reading file".into(), None, None, None, None, None, None, false, None),
        Status::Unusable(e) => (ItemState::Unusable, "Can't be upscaled".into(), None, None, None, None, Some(e.clone()), None, false, None),
        Status::Ready => (ItemState::Ready, "Ready".into(), None, None, None, None, None, None, false, None),
        Status::Queued => (ItemState::Queued, "Queued".into(), None, None, None, None, None, None, false, None),
        Status::Working(w) => (ItemState::Working, w.progress.stage.clone(), w.progress.fraction, w.progress.fps, w.progress.speed, w.progress.eta.map(|d| d.as_secs()), None, None, false, None),
        Status::Done(d) => (
            ItemState::Done,
            "Finished".into(),
            Some(1.0),
            None,
            None,
            None,
            None,
            Some(d.bytes),
            d.output.is_file(),
            d.output.file_name().map(|n| n.to_string_lossy().into_owned()),
        ),
        Status::Failed(e) => (ItemState::Failed, "Failed".into(), None, None, None, None, Some(e.clone()), None, false, None),
    };
    ItemSnapshot {
        id: item.id,
        name: item.name(),
        kind: media.map(|m| m.kind),
        link: item.link.clone(),
        mode: item.remote_mode.unwrap_or(IngestMode::Queue),
        state,
        stage,
        fraction,
        fps,
        speed,
        eta_secs,
        width: media.map(|m| m.video.width),
        height: media.map(|m| m.video.height),
        out_width: out_size.map(|s| s.0),
        out_height: out_size.map(|s| s.1),
        file_bytes: media.map(|m| m.file_size),
        out_bytes,
        est_bytes: item.estimate.map(|e| e.bytes),
        est_secs: item.estimate.map(|e| e.time.as_secs()),
        summary: String::new(),
        error,
        has_thumbnail: item.thumb.is_some(),
        has_output,
        output_name,
        created_unix_ms: 0,
        key: item.from.as_ref().map(|f| f.key.clone()),
        phone: item.from.as_ref().map(Origin::tag),
        path: (!item.path.as_os_str().is_empty()).then(|| item.path.clone()),
    }
}

/// Companion UI & server state owned by the GUI `App`.
pub struct CompanionState {
    pub open: bool,
    pub bridge: Arc<GuiBridge>,
    pub server: Option<RunningServer>,
    pub external_daemon: bool,
    /// Whether `server` runs, and how to reach the background server, for `auto::watch_server`.
    own: Arc<AtomicBool>,
    client: Arc<Mutex<Client>>,
    pub token: String,
    pub host_ip: String,
    pub host_name: String,
    pub port: u16,
    pub qr: Option<egui::TextureHandle>,
    pub error: Option<String>,
    pub startup_note: Option<String>,
    /// The latest self-check a phone sent.
    pub report: Option<PhoneReport>,
}

impl CompanionState {
    pub fn new(config: &Config, enabled: bool, tx: Sender<Msg>, ctx: &egui::Context) -> Self {
        let bridge = GuiBridge::new(config.clone(), tx.clone(), ctx.clone());
        let token = server::resolve_token(&config.companion).unwrap_or_default();
        let client = Client { port: config.companion.port, token: token.clone() };
        let host_ip = server::local_lan_ip();
        let host_name = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "Upscaler PC".into());
        let port = config.companion.port;
        let mut st = Self {
            open: false,
            bridge,
            server: None,
            external_daemon: false,
            own: Arc::default(),
            client: Arc::new(Mutex::new(client)),
            token,
            host_ip,
            host_name,
            port,
            qr: None,
            error: None,
            startup_note: None,
            report: None,
        };
        if server::probe_local(port, &st.token).is_some() {
            st.external_daemon = true;
        } else if enabled || config.companion.enabled {
            st.start(config, ctx);
        }
        st.rebuild_qr(ctx);
        crate::auto::watch_server(st.client.clone(), st.own.clone(), tx, ctx.clone());
        st
    }

    /// Reads the latest report again, as the daemon may have received one.
    pub fn load_report(&mut self) {
        self.report = report::dir().and_then(|d| report::latest(&d));
    }

    pub fn active(&self) -> bool {
        self.server.is_some() || self.external_daemon
    }

    pub fn pairing_uri(&self) -> String {
        server::pairing_uri(&self.host_name, &self.host_ip, self.port, &self.token)
    }

    pub fn start(&mut self, config: &Config, ctx: &egui::Context) {
        self.error = None;
        if self.server.is_some() {
            return;
        }
        if server::probe_local(self.port, &self.token).is_some() {
            self.external_daemon = true;
            return;
        }
        self.external_daemon = false;
        let c = &config.companion;
        self.own.store(true, Ordering::Release);
        match server::start(self.bridge.clone(), &c.bind, self.port, self.token.clone(), c.default_mode, c.max_upload_bytes, c.advertise_mdns) {
            Ok(srv) => {
                self.host_ip = srv.host_ip.clone();
                self.port = srv.port;
                self.server = Some(srv);
                self.rebuild_qr(ctx);
            }
            Err(e) => {
                self.own.store(false, Ordering::Release);
                self.error = Some(format!("{e:#}"));
            }
        }
    }

    pub fn stop(&mut self) {
        self.server = None;
        self.own.store(false, Ordering::Release);
        self.error = None;
    }

    pub fn rotate(&mut self, config: &Config, ctx: &egui::Context) {
        match server::rotate_token() {
            Ok(tok) => {
                self.token = tok;
                if let Ok(mut c) = self.client.lock() {
                    c.token = self.token.clone();
                }
                let was_running = self.server.is_some();
                self.stop();
                if was_running {
                    self.start(config, ctx);
                }
                self.rebuild_qr(ctx);
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    pub fn rebuild_qr(&mut self, ctx: &egui::Context) {
        let uri = self.pairing_uri();
        if let Ok((size, rgba)) = server::qr_rgba(&uri, 6) {
            let img = egui::ColorImage::from_rgba_unmultiplied([size as usize, size as usize], &rgba);
            self.qr = Some(ctx.load_texture("companion-qr", img, egui::TextureOptions::NEAREST));
        }
    }
}
