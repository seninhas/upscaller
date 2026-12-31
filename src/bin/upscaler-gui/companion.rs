//! Bridges the LAN companion HTTP/TLS server (`upscaler::server`) to the live `officina-gui` queue
//! and renders the `v=2` SPKI-pinned pairing QR texture + Tailscale/WoL telemetry for Nuntius.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use upscaler::options::Wish;
use upscaler::queue::{CompanionBackend, HealthSnapshot, IngestMode, IngestTrim, ItemSnapshot, ItemState, QueueEvent};
use upscaler::report::{self, PhoneReport};
use upscaler::server::{self, RunningServer};
use upscaler::tools::Tools;
use upscaler::wake::WakeDiag;

use crate::{Item, Msg, Status};

/// Commands arriving from the Android companion app into the live GUI queue.
pub enum RemoteCmd {
    IngestLink(u64, String, IngestMode, Wish, IngestTrim, Option<Origin>),
    IngestFile(u64, PathBuf, IngestMode, Wish, IngestTrim, Option<Origin>),
    /// From the watched folder, and where the result goes.
    IngestWatched(PathBuf, PathBuf, Wish),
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
    free_checked: Instant,
}

/// Implements [`CompanionBackend`] backed by snapshots synced from the GUI's `App`.
pub struct GuiBridge {
    config: Config,
    dl_dir: PathBuf,
    next_id: Arc<AtomicU64>,
    tx: Sender<Msg>,
    ctx: egui::Context,
    shared: Mutex<SharedState>,
}

impl GuiBridge {
    pub fn new(config: Config, next_id: Arc<AtomicU64>, tx: Sender<Msg>, ctx: egui::Context) -> Arc<Self> {
        let host = upscaler::queue::host_name();
        let dl_dir = fetch::download_dir(&config);
        Arc::new(Self {
            config: config.clone(),
            dl_dir: dl_dir.clone(),
            next_id,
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
                free_checked: Instant::now(),
            }),
        })
    }

    pub fn sync_from_app(&self, items: &[Item], tools: Option<&Tools>, gpu_summary: Option<(String, bool)>, comfy_ready: bool, sign_in: Option<SignIn>) {
        let snaps: Vec<ItemSnapshot> = items.iter().map(snapshot_of).collect();
        let mut outputs = HashMap::new();
        for item in items {
            if let Status::Done(d) = &item.status
                && d.output_is_file
            {
                outputs.insert(item.id, d.output.clone());
            } else if item.path_exists {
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
        let refresh_free = changed || st.free_checked.elapsed() >= Duration::from_secs(10);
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
        st.health.comfy_ready = comfy_ready || st.health.comfy_ready;
        st.health.active_downloads = snaps.iter().filter(|i| i.state == ItemState::Downloading).count();
        st.health.active_upscale = snaps.iter().any(|i| i.state == ItemState::Working);
        st.health.queued_count = snaps.iter().filter(|i| matches!(i.state, ItemState::Queued | ItemState::Ready | ItemState::DownloadWaiting)).count();
        st.outputs = outputs;
        st.thumbs.retain(|id, _| items.iter().any(|i| i.id == *id));
        if changed {
            st.items = snaps.clone();
            let ev = QueueEvent::Snapshot { items: snaps };
            st.listeners.retain(|tx| tx.send(ev.clone()).is_ok());
        }
        drop(st);
        if refresh_free {
            let free = upscaler::job::free_space(&self.dl_dir);
            let any_comfy = comfy_ready || upscaler::make::any_ready(&self.config);
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.health.free_download_bytes = free;
            st.health.comfy_ready = any_comfy;
            st.free_checked = Instant::now();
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
                None if since.elapsed() > Duration::from_secs(60) => bail!("Officina hasn't found FFmpeg yet. Open it on the PC to see what is missing."),
                None => std::thread::sleep(Duration::from_millis(200)),
            }
        };
        upscaler::make::produce(&self.config, &tools, request, cancel, report)
    }

    fn why_no_pictures(&self) -> Option<String> {
        upscaler::make::why_not(&self.config)
    }

    fn why_not_for_task(&self, task: &upscaler::studio::Task) -> Option<String> {
        upscaler::make::why_not_task(&self.config, task)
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
            bail!("Officina is still starting up");
        };
        upscaler::queue::link_info(&tools, url, sign_in.as_ref())
    }

    fn items(&self) -> Vec<ItemSnapshot> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).items.clone()
    }

    fn ingest_link(&self, url: String, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
        self.ingest_link_trimmed(url, mode, wish, IngestTrim::default(), from)
    }

    fn ingest_link_trimmed(&self, url: String, mode: IngestMode, wish: Wish, trim: IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
        let url = url.trim().to_string();
        if !fetch::is_link(&url) {
            bail!("That is not a web link.");
        }
        // In the queue already, perhaps from another phone: then it keeps the id and name it has.
        if let Some(there) = self.items().into_iter().find(|i| i.link.as_deref() == Some(&url) && i.state != ItemState::Done) {
            self.send_cmd(RemoteCmd::IngestLink(there.id, url, mode, wish, trim, from));
            return Ok(there);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let snap = placeholder(id, url.clone(), mode, from.as_ref());
        self.send_cmd(RemoteCmd::IngestLink(id, url, mode, wish, trim, from));
        Ok(snap)
    }

    fn ingest_file(&self, path: PathBuf, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
        self.ingest_file_trimmed(path, mode, wish, IngestTrim::default(), from)
    }

    fn ingest_file_trimmed(&self, path: PathBuf, mode: IngestMode, wish: Wish, trim: IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let snap = placeholder(id, name, mode, from.as_ref());
        self.send_cmd(RemoteCmd::IngestFile(id, path, mode, wish, trim, from));
        Ok(snap)
    }

    fn ingest_watched(&self, path: PathBuf, out_dir: PathBuf, wish: Wish) -> Result<()> {
        self.send_cmd(RemoteCmd::IngestWatched(path, out_dir, wish));
        Ok(())
    }

    fn playlist(&self, url: &str, max: usize) -> Result<fetch::Playlist> {
        let (tools, sign_in) = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (st.tools.clone(), st.sign_in.clone())
        };
        fetch::playlist(&tools.context("Officina is still starting up")?, url, sign_in.as_ref(), max)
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
            bail!("Officina is still starting up");
        };
        fetch::update_ytdlp(&tools)
    }

    fn subscribe(&self) -> Receiver<QueueEvent> {
        let (tx, rx) = mpsc::channel();
        self.subscribe_into(tx);
        rx
    }

    fn subscribe_into(&self, tx: Sender<QueueEvent>) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let _ = tx.send(QueueEvent::Snapshot { items: st.items.clone() });
        st.listeners.push(tx);
    }

    fn download_dir(&self) -> PathBuf {
        fetch::download_dir(&self.config)
    }
    fn backup(&self) -> Option<upscaler::backup::Backup> {
        upscaler::backup::Backup::open(&self.config.phone_folder)
    }

    fn tools(&self) -> Option<Tools> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).tools.clone()
    }

    fn phone_report(&self, report: PhoneReport) {
        self.send_cmd(RemoteCmd::PhoneReport(report));
    }
}

/// The answer for an item the window hasn't taken up yet, using its real pre-reserved ID.
fn placeholder(id: u64, name: String, mode: IngestMode, from: Option<&Origin>) -> ItemSnapshot {
    ItemSnapshot { key: from.map(|f| f.key.clone()), phone: from.map(Origin::tag), ..ItemSnapshot::placeholder(id, name, mode) }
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
            d.output_is_file,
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

/// Extended telemetry extracted from loopback `GET /api/v1/health` (works for both embedded
/// server and external `officina-daemon`).
#[derive(Debug, Clone, Default)]
pub struct LocalHealthTelemetry {
    pub spki: Option<String>,
    pub lan_ip: Option<String>,
    pub tailscale_ip: Option<String>,
    pub wake: Option<WakeDiag>,
}

/// Reads extended companion telemetry (`spki`, `endpoints`, `wake`) from loopback `/api/v1/health`.
pub fn probe_local_telemetry(port: u16, token: &str) -> Option<LocalHealthTelemetry> {
    let mut stream = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    write!(stream, "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text.split_once("\r\n\r\n")?;
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let spki = val.get("spki").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
    let lan_ip = val.pointer("/endpoints/lan").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
    let tailscale_ip = val.pointer("/endpoints/tailscale").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
    let wake = val.get("wake").and_then(|v| serde_json::from_value::<WakeDiag>(v.clone()).ok());
    Some(LocalHealthTelemetry { spki, lan_ip, tailscale_ip, wake })
}

/// Formats a 43-char base64url SPKI fingerprint into a compact pill form (`Ab3X…9zQ1`).
pub fn short_spki(spki: &str) -> String {
    let chars: Vec<char> = spki.chars().collect();
    if chars.len() <= 10 {
        return spki.to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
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
    pub require_tls: bool,
    pub spki_b64url: String,
    pub tailscale_ip: Option<String>,
    pub wake: Option<WakeDiag>,
    pub wake_checking: bool,
    /// Set by `POST /api/v1/admin/prepare-update` on the embedded server to trigger clean GUI exit.
    update_shutdown: Option<Arc<AtomicBool>>,
    pub qr: Option<egui::TextureHandle>,
    pub error: Option<String>,
    pub startup_note: Option<String>,
    /// The latest self-check a phone sent.
    pub report: Option<PhoneReport>,
}

impl CompanionState {
    pub fn new(config: &Config, enabled: bool, next_id: Arc<AtomicU64>, tx: Sender<Msg>, ctx: &egui::Context) -> Self {
        let bridge = GuiBridge::new(config.clone(), next_id, tx.clone(), ctx.clone());
        let (token, token_err) = match server::resolve_token(&config.companion) {
            Ok(t) => (t, None),
            Err(e) => (String::new(), Some(format!("{e:#}"))),
        };
        let client = Client { port: config.companion.port, token: token.clone() };
        let host_ip = server::local_lan_ip();
        let host_name = upscaler::queue::host_name();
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
            require_tls: config.companion.require_tls,
            spki_b64url: String::new(),
            tailscale_ip: server::tailscale_ip(),
            wake: None,
            wake_checking: false,
            update_shutdown: None,
            qr: None,
            error: token_err,
            startup_note: None,
            report: None,
        };
        if !st.token.is_empty() && server::probe_local(port, &st.token).is_some() {
            st.external_daemon = true;
            st.sync_local_telemetry();
        } else if st.error.is_none() && (enabled || config.companion.enabled) {
            st.start(config, ctx);
        }
        if st.spki_b64url.is_empty()
            && let Ok(id) = server::tls::load_or_create()
        {
            st.spki_b64url = id.spki_b64url;
        }
        if !st.token.is_empty() {
            st.rebuild_qr(ctx);
        }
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

    pub fn update_shutdown_requested(&self) -> bool {
        self.update_shutdown.as_ref().is_some_and(|f| f.load(Ordering::Acquire))
    }

    pub fn scheme(&self) -> &'static str {
        if self.require_tls && !self.spki_b64url.is_empty() { "https" } else { "http" }
    }

    pub fn lan_url(&self) -> String {
        format!("{}://{}:{}", self.scheme(), self.host_ip, self.port)
    }

    pub fn tailscale_url(&self) -> Option<String> {
        self.tailscale_ip.as_deref().map(|ts| format!("{}://{}:{}", self.scheme(), ts, self.port))
    }

    pub fn pairing_uri(&self) -> String {
        if let Some(srv) = &self.server {
            return srv.pairing_uri();
        }
        if !self.spki_b64url.is_empty() {
            server::pairing_uri_v2(
                &self.host_name,
                &self.host_ip,
                self.tailscale_ip.as_deref(),
                self.port,
                &self.token,
                &self.spki_b64url,
            )
        } else {
            server::pairing_uri(&self.host_name, &self.host_ip, self.port, &self.token)
        }
    }

    /// Synchronizes `spki_b64url`, `tailscale_ip`, `host_ip`, and cached `wake` from either the
    /// embedded server or loopback `/api/v1/health` (with local TLS/interface fallbacks).
    pub fn sync_local_telemetry(&mut self) {
        if let Some(srv) = &self.server {
            if !srv.spki_b64url.is_empty() {
                self.spki_b64url = srv.spki_b64url.clone();
            }
            self.tailscale_ip = srv.tailscale_ip.clone().or_else(server::tailscale_ip);
        }
        if self.active()
            && !self.token.is_empty()
            && let Some(t) = probe_local_telemetry(self.port, &self.token)
        {
            if let Some(spki) = t.spki {
                self.spki_b64url = spki;
            }
            if let Some(lan) = t.lan_ip {
                self.host_ip = lan;
            }
            if t.tailscale_ip.is_some() {
                self.tailscale_ip = t.tailscale_ip;
            }
            if let Some(w) = t.wake
                && (self.wake.is_none() || w.status != "unknown")
            {
                self.wake = Some(w);
            }
        }
        if self.tailscale_ip.is_none() {
            self.tailscale_ip = server::tailscale_ip();
        }
        if self.spki_b64url.is_empty()
            && let Ok(id) = server::tls::load_or_create()
        {
            self.spki_b64url = id.spki_b64url;
        }
    }

    /// Refreshes LAN/Tailscale/TLS/QR telemetry and kicks off background WoL diagnostics if needed.
    pub fn refresh_for_modal(&mut self, tx: &Sender<Msg>, ctx: &egui::Context) {
        self.load_report();
        self.host_ip = server::local_lan_ip();
        self.sync_local_telemetry();
        self.rebuild_qr(ctx);
        let need_wake = self.wake.as_ref().is_none_or(|w| w.status == "unknown");
        if need_wake && !self.wake_checking {
            self.wake_checking = true;
            let ip = self.host_ip.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new().name("officina-wake-diag".into()).spawn(move || {
                let diag = upscaler::wake::diagnose(&ip);
                let _ = tx.send(Msg::WakeDiag(diag));
                ctx.request_repaint();
            });
        }
    }

    pub fn start(&mut self, config: &Config, ctx: &egui::Context) {
        self.error = None;
        self.require_tls = config.companion.require_tls;
        if self.server.is_some() {
            return;
        }
        if self.token.len() < server::MIN_TOKEN_LEN {
            match server::resolve_token(&config.companion) {
                Ok(t) => {
                    self.token = t;
                    if let Ok(mut c) = self.client.lock() {
                        c.token = self.token.clone();
                    }
                }
                Err(e) => {
                    self.error = Some(format!("{e:#}"));
                    return;
                }
            }
        }
        if server::probe_local(self.port, &self.token).is_some() {
            self.external_daemon = true;
            self.sync_local_telemetry();
            self.rebuild_qr(ctx);
            return;
        }
        self.external_daemon = false;
        let c = &config.companion;
        self.own.store(true, Ordering::Release);
        match server::start_with_tls(
            self.bridge.clone(),
            &c.bind,
            self.port,
            self.token.clone(),
            c.default_mode,
            c.max_upload_bytes,
            c.advertise_mdns,
            c.require_tls,
        ) {
            Ok(srv) => {
                self.host_ip = srv.host_ip.clone();
                self.port = srv.port;
                self.spki_b64url = srv.spki_b64url.clone();
                self.tailscale_ip = srv.tailscale_ip.clone().or_else(server::tailscale_ip);
                let flag = srv.update_shutdown_flag();
                let wake_ctx = ctx.clone();
                srv.on_update_shutdown(move || {
                    wake_ctx.request_repaint();
                });
                self.update_shutdown = Some(flag);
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
        self.update_shutdown = None;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_bridge_reserves_real_ids_preserves_trim_and_serves_thumbnails() {
        let (tx, rx) = mpsc::channel();
        let next_id = Arc::new(AtomicU64::new(1));
        let bridge = GuiBridge::new(Config::default(), next_id, tx, egui::Context::default());

        let trim_a = IngestTrim { trim_start_ms: Some(1500), trim_end_ms: Some(9000) };
        let trim_b = IngestTrim { trim_start_ms: Some(250), trim_end_ms: None };
        let snap1 = bridge
            .ingest_link_trimmed("https://example.com/clip.mp4".into(), IngestMode::Queue, Wish::default(), trim_a, None)
            .unwrap();
        let snap2 = bridge
            .ingest_file_trimmed(PathBuf::from("photo.png"), IngestMode::Upscale, Wish::default(), trim_b, None)
            .unwrap();
        assert_eq!(snap1.id, 1);
        assert_eq!(snap2.id, 2);

        match rx.try_recv().unwrap() {
            Msg::Remote(RemoteCmd::IngestLink(id, url, mode, _, trim, _)) => {
                assert_eq!(id, 1);
                assert_eq!(url, "https://example.com/clip.mp4");
                assert_eq!(mode, IngestMode::Queue);
                assert_eq!(trim, trim_a);
            }
            _ => panic!("expected RemoteCmd::IngestLink"),
        }
        match rx.try_recv().unwrap() {
            Msg::Remote(RemoteCmd::IngestFile(id, path, mode, _, trim, _)) => {
                assert_eq!(id, 2);
                assert_eq!(path, PathBuf::from("photo.png"));
                assert_eq!(mode, IngestMode::Upscale);
                assert_eq!(trim, trim_b);
            }
            _ => panic!("expected RemoteCmd::IngestFile"),
        }

        let png = upscaler::ui::encode_png_rgba(2, 2, &[255; 16]).unwrap();
        bridge.set_thumb_png(1, png.clone());
        assert_eq!(bridge.thumbnail_png(1), Some(png));
        assert_eq!(bridge.thumbnail_png(2), None);

        // Pruning drops thumbnails for items no longer present.
        bridge.sync_from_app(&[], None, None, false, None);
        assert_eq!(bridge.thumbnail_png(1), None);
    }

    #[test]
    fn short_spki_truncates_fingerprint_cleanly() {
        assert_eq!(short_spki("Ab3X9999999999999999999999999999999999999zQ1"), "Ab3X…9zQ1");
        assert_eq!(short_spki("short"), "short");
    }
}
