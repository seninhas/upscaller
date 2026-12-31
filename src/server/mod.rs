//! Local Wi-Fi LAN HTTP/1.1 + SSE companion server for the Nuntius Android companion app.
//!
//! Runs either embedded inside `officina-gui` or headless inside `officina serve` /
//! `officina-daemon`. All requests under `/api/v1/*` require a shared Bearer token paired
//! once via QR code (`upscaler://pair?...`). Uploads stream straight from the socket into
//! `<download_dir>/<name>.partial.<ext>` and rename atomically on completion, using constant
//! memory regardless of file size. Newer phones send files so that they can go on after a lost
//! connection (see [`crate::upload`]).

mod auth;
pub mod push;
mod qr;
mod routes;
mod startup;
pub mod tls;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use tiny_http::{Limits, Method, Request, Server as HttpServer};

use crate::make::{self, Makes};
use crate::queue::{CompanionBackend, IngestMode, ItemSnapshot, QueueEvent};
use crate::share::Copies;
use crate::upload::{self, Uploads};
use crate::wake::{self, KeepAwake};

pub use auth::{CompanionStore, MIN_TOKEN_LEN, identity_proof, identity_proof_v2, parse_range, resolve_token, rotate_token, sanitize_upload_name, token_matches, unique_path};
pub use qr::{pairing_uri, pairing_uri_v2, qr_rgba, qr_terminal};
pub(crate) use routes::Receiving;
pub use routes::{MAX_LISTED, receiving};
pub use startup::{install_startup, is_startup_installed, uninstall_startup};

/// mDNS service type advertised on the local Wi-Fi network.
pub const MDNS_SERVICE_TYPE: &str = "_upscaler._tcp.local.";

/// Maximum concurrent request worker threads (non-SSE).
const MAX_HTTP_WORKERS: usize = 16;
/// Maximum pending requests waiting for a worker before returning 503.
const MAX_PENDING_REQUESTS: usize = 64;
/// Idle HTTP worker threads exit after this long so the daemon stays near zero threads when idle.
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum concurrent authenticated SSE streams.
const MAX_SSE_CLIENTS: usize = 32;

/// Best-effort local Wi-Fi/LAN IPv4 address via UDP route lookup (sends no packets).
pub fn local_lan_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

/// Discovers an active Tailscale CGNAT IPv4 address (`100.64.0.0/10`) across local network
/// interfaces, preferring an interface whose name mentions `"tailscale"`.
pub fn tailscale_ip() -> Option<String> {
    let ifaces = if_addrs::get_if_addrs().ok()?;
    let pairs: Vec<(&str, std::net::IpAddr)> = ifaces.iter().map(|i| (i.name.as_str(), i.ip())).collect();
    pick_tailscale_ip(&pairs)
}

fn is_cgnat_v4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64
}

fn pick_tailscale_ip(ifaces: &[(&str, std::net::IpAddr)]) -> Option<String> {
    let mut fallback = None;
    for &(name, ip) in ifaces {
        if let std::net::IpAddr::V4(v4) = ip
            && is_cgnat_v4(v4)
        {
            if name.to_ascii_lowercase().contains("tailscale") {
                return Some(v4.to_string());
            }
            if fallback.is_none() {
                fallback = Some(v4.to_string());
            }
        }
    }
    fallback
}

/// Checks whether a local Upscaler companion server is already listening on `127.0.0.1:port`.
pub fn probe_local(port: u16, token: &str) -> Option<crate::queue::HealthSnapshot> {
    let mut stream = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    write!(stream, "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text.split_once("\r\n\r\n")?;
    serde_json::from_str(body).ok()
}

/// How often to look whether this PC's address has changed.
const ADDRESS_CHECK: Duration = Duration::from_secs(30);
/// How often to look for uploads that nobody came back for.
const SWEEP: Duration = Duration::from_secs(6 * 3600);

/// Whether to announce `now` after `announced`: a new address, and not just being offline.
fn address_moved(announced: &str, now: &str) -> bool {
    now != announced && now != "127.0.0.1" && now != "0.0.0.0"
}

/// Bounded, lazily spawned HTTP request worker pool. Idle workers retire automatically so the
/// daemon holds zero extra threads while idle.
struct WorkerPool {
    queue: Mutex<VecDeque<Request>>,
    cond: Condvar,
    active_workers: AtomicUsize,
    idle_workers: AtomicUsize,
    stop: Arc<AtomicBool>,
    ctx: Arc<ServerCtx>,
}

impl WorkerPool {
    fn new(ctx: Arc<ServerCtx>, stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            cond: Condvar::new(),
            active_workers: AtomicUsize::new(0),
            idle_workers: AtomicUsize::new(0),
            stop,
            ctx,
        })
    }

    fn dispatch(self: &Arc<Self>, req: Request) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= MAX_PENDING_REQUESTS {
            drop(q);
            let _ = req.respond(routes::error_response(503, "Server busy"));
            return;
        }
        q.push_back(req);
        // A worker that was just woken still counts as idle, so compare with all that wait.
        let need_spawn = self.idle_workers.load(Ordering::Acquire) < q.len() && self.active_workers.load(Ordering::Acquire) < MAX_HTTP_WORKERS;
        if need_spawn {
            self.active_workers.fetch_add(1, Ordering::AcqRel);
            let pool = Arc::clone(self);
            let spawned = std::thread::Builder::new().name("upscaler-http-worker".into()).spawn(move || pool.run_worker());
            if spawned.is_err() {
                self.active_workers.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.cond.notify_one();
    }

    fn run_worker(&self) {
        struct Guard<'a>(&'a AtomicUsize);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _guard = Guard(&self.active_workers);
        loop {
            let req = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(req) = q.pop_front() {
                        break Some(req);
                    }
                    if self.stop.load(Ordering::Acquire) {
                        break None;
                    }
                    self.idle_workers.fetch_add(1, Ordering::AcqRel);
                    let (next_q, wait) = self.cond.wait_timeout(q, WORKER_IDLE_TIMEOUT).unwrap_or_else(|e| e.into_inner());
                    self.idle_workers.fetch_sub(1, Ordering::AcqRel);
                    q = next_q;
                    if wait.timed_out() && q.is_empty() {
                        break None;
                    }
                }
            };
            let Some(req) = req else { return };
            routes::handle_request(req, &self.ctx);
        }
    }

    fn shutdown(&self) {
        self.cond.notify_all();
    }
}

/// A running companion HTTP/1.1 + TLS 1.3 + SSE server. Dropping it stops the server and unregisters mDNS.
pub struct RunningServer {
    http: Arc<HttpServer>,
    stop: Arc<AtomicBool>,
    ctx: Arc<ServerCtx>,
    pool: Arc<WorkerPool>,
    pub port: u16,
    pub host_ip: String,
    pub tailscale_ip: Option<String>,
    pub spki_b64url: String,
    pub token: String,
    pub host_name: String,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    pub fn pairing_uri(&self) -> String {
        if self.spki_b64url.is_empty() {
            pairing_uri(&self.host_name, &self.host_ip, self.port, &self.token)
        } else {
            let lan = self.ctx.lan_ip.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let ts = self.ctx.tailscale_ip.lock().unwrap_or_else(|e| e.into_inner()).clone();
            pairing_uri_v2(&self.host_name, &lan, ts.as_deref(), self.port, &self.token, &self.spki_b64url)
        }
    }

    /// Persistent RFC 8291 + VAPID push subscription store for this server.
    pub fn push_store(&self) -> Arc<push::PushStore> {
        Arc::clone(&self.ctx.push)
    }

    /// Flag flipped to `true` when loopback `POST /api/v1/admin/prepare-update` requests a clean drain.
    pub fn update_shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ctx.update_shutdown)
    }

    /// Registers a wakeup callback invoked after `POST /api/v1/admin/prepare-update` responds `200`.
    pub fn on_update_shutdown(&self, cb: impl Fn() + Send + Sync + 'static) {
        *self.ctx.on_update_shutdown.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(cb));
    }

    /// All items currently tracked by the companion server (queue + phone AI creation jobs).
    pub fn items(&self) -> Vec<ItemSnapshot> {
        self.ctx.items()
    }

    /// Subscribes to live events from both the queue and phone AI creation jobs.
    pub fn subscribe(&self) -> std::sync::mpsc::Receiver<QueueEvent> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.ctx.makes.subscribe_into(tx.clone());
        self.ctx.backend.subscribe_into(tx);
        rx
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.ctx.wake_sse();
        self.pool.shutdown();
        self.http.unblock();
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts the companion server bound to `bind:port` (pass `port = 0` for an ephemeral port in tests).
pub fn start(backend: Arc<dyn CompanionBackend>, bind: &str, port: u16, token: String, default_mode: IngestMode, max_upload_bytes: u64, advertise_mdns: bool) -> Result<RunningServer> {
    let require_tls = crate::config::Config::load(None).map_or(true, |c| c.companion.require_tls);
    start_with_tls(backend, bind, port, token, default_mode, max_upload_bytes, advertise_mdns, require_tls)
}

/// Starts the companion server with an explicit `require_tls` policy for non-loopback interfaces.
#[allow(clippy::too_many_arguments)]
pub fn start_with_tls(
    backend: Arc<dyn CompanionBackend>,
    bind: &str,
    port: u16,
    token: String,
    default_mode: IngestMode,
    max_upload_bytes: u64,
    advertise_mdns: bool,
    require_tls: bool,
) -> Result<RunningServer> {
    let tls_identity = tls::load_or_create()?;
    start_within(Limits::default(), backend, bind, port, token, default_mode, max_upload_bytes, advertise_mdns, None, Some(tls_identity), require_tls, None)
}

#[allow(clippy::too_many_arguments)]
fn start_within(
    limits: Limits,
    backend: Arc<dyn CompanionBackend>,
    bind: &str,
    port: u16,
    token: String,
    default_mode: IngestMode,
    max_upload_bytes: u64,
    advertise_mdns: bool,
    cubiculum_dir: Option<PathBuf>,
    tls_identity: Option<tls::TlsIdentity>,
    require_tls: bool,
    push_store: Option<Arc<push::PushStore>>,
) -> Result<RunningServer> {
    let addr = format!("{bind}:{port}");
    let tls_cfg = tls_identity.as_ref().map(|t| Arc::clone(&t.config));
    let spki_b64url = tls_identity.as_ref().map(|t| t.spki_b64url.clone()).unwrap_or_default();
    let http = Arc::new(
        HttpServer::https_or_loopback_within(&addr, limits, tls_cfg, require_tls)
            .map_err(|e| anyhow::anyhow!("binding companion server on {addr}: {e}"))?,
    );
    let actual_port = http.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    let host_ip = local_lan_ip();
    let ts_ip = tailscale_ip();
    let host_name = backend.health().host_name;
    let mut mdns = if advertise_mdns { start_mdns(&host_name, &host_ip, actual_port) } else { None };
    let announced = mdns.is_some();
    let (mdns_name, mut mdns_ip) = (host_name.clone(), host_ip.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let makes = Makes::open(backend.makes_file(), Some(backend.download_dir()));
    let push = push_store.unwrap_or_else(push::PushStore::open);
    let initial_phone_tags: HashMap<String, String> = push
        .phone_ids()
        .into_iter()
        .map(|pid| (crate::library::phone_tag(&pid), pid))
        .collect();
    makes.set_push(Arc::clone(&push));
    makes.set_cubiculum_dir(cubiculum_dir.clone());
    makes.kick(&backend);
    let update_shutdown = Arc::new(AtomicBool::new(false));
    let ctx = Arc::new(ServerCtx {
        makes,
        backend,
        token: token.clone(),
        spki_b64url: spki_b64url.clone(),
        push,
        only_here: http.server_addr().to_ip().is_some_and(|a| a.ip().is_loopback()),
        lan_ip: Mutex::new(host_ip.clone()),
        tailscale_ip: Mutex::new(ts_ip.clone()),
        default_mode,
        max_upload_bytes,
        stop: Arc::clone(&stop),
        update_shutdown,
        on_update_shutdown: Mutex::new(None),
        copies: Arc::default(),
        uploads: Uploads::default(),
        cubiculum_dir,
        presets_path: Mutex::new(None),
        comfy_override: Mutex::new(None),
        phone_tags: Mutex::new(initial_phone_tags),
        last_request: Mutex::new(None),
        wake: Mutex::new(wake::WakeDiag::unknown()),
        sse_wakers: Mutex::new(Vec::new()),
        sse_next_id: std::sync::atomic::AtomicU64::new(1),
        sse_active: Arc::new(AtomicUsize::new(0)),
    });
    spawn_push_completion_watcher(&ctx);
    spawn_outbox_watcher(&ctx);
    if advertise_mdns {
        ctx.look_up_wake(&host_ip);
    }
    let pool = WorkerPool::new(Arc::clone(&ctx), Arc::clone(&stop));
    let http_loop = Arc::clone(&http);
    let stop_loop = Arc::clone(&stop);
    let ctx_loop = Arc::clone(&ctx);
    let pool_loop = Arc::clone(&pool);
    let accept_thread = std::thread::Builder::new().name("upscaler-http-accept".into()).spawn(move || {
        let mut checked = Instant::now();
        let mut awake = KeepAwake::new();
        let mut swept: Option<Instant> = None;
        let mut looked = Instant::now();
        while !stop_loop.load(Ordering::Acquire) {
            // The router or Tailscale daemon may assign a new address, or the network come up after start.
            if checked.elapsed() >= ADDRESS_CHECK {
                checked = Instant::now();
                let now = local_lan_ip();
                *ctx_loop.lan_ip.lock().unwrap_or_else(|e| e.into_inner()) = now.clone();
                *ctx_loop.tailscale_ip.lock().unwrap_or_else(|e| e.into_inner()) = tailscale_ip();
                if advertise_mdns && address_moved(&mdns_ip, &now) {
                    tracing::info!(from = %mdns_ip, to = %now, "this PC's address changed; announcing it again");
                    if let Some(old) = mdns.take() {
                        let _ = old.shutdown();
                    }
                    mdns = start_mdns(&mdns_name, &now, actual_port);
                    ctx_loop.look_up_wake(&now);
                    mdns_ip = now;
                }
            }
            if swept.is_none_or(|t| t.elapsed() >= SWEEP) {
                swept = Some(Instant::now());
                let dir = ctx_loop.backend.download_dir();
                let backup = ctx_loop.backend.backup();
                let makes = Arc::clone(&ctx_loop.makes);
                let _ = std::thread::Builder::new().name("upscaler-sweep".into()).spawn(move || {
                    upload::sweep(&dir);
                    if let Some(b) = backup {
                        upload::sweep(b.folder());
                    }
                    makes.sweep_stale(upload::KEPT);
                });
            }
            let last = *ctx_loop.last_request.lock().unwrap_or_else(|e| e.into_inner());
            awake.update(last, || ctx_loop.copies.busy() || ctx_loop.items().iter().any(|i| i.phone.is_some() && i.busy()));
            if looked.elapsed() >= ADDRESS_CHECK {
                looked = Instant::now();
                crate::comfy::stop_if_idle(make::IDLE);
            }
            match http_loop.recv_timeout(Duration::from_millis(500)) {
                Ok(Some(req)) => {
                    let is_sse = req.method() == &Method::Get && req.url().split('?').next() == Some("/api/v1/events");
                    if is_sse && routes::is_authorized(&req, &ctx_loop.token) {
                        // Dedicated bounded threads for long-lived SSE streams so they never starve short requests.
                        let cur = ctx_loop.sse_active.load(Ordering::Acquire);
                        if cur < MAX_SSE_CLIENTS {
                            ctx_loop.sse_active.fetch_add(1, Ordering::AcqRel);
                            let c = Arc::clone(&ctx_loop);
                            let spawned = std::thread::Builder::new().name("upscaler-http-sse".into()).spawn(move || {
                                struct SseGuard(Arc<AtomicUsize>);
                                impl Drop for SseGuard {
                                    fn drop(&mut self) {
                                        self.0.fetch_sub(1, Ordering::AcqRel);
                                    }
                                }
                                let _guard = SseGuard(Arc::clone(&c.sse_active));
                                *c.last_request.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                                routes::handle_sse(req, &c);
                            });
                            if spawned.is_err() {
                                ctx_loop.sse_active.fetch_sub(1, Ordering::AcqRel);
                            }
                        } else {
                            let _ = req.respond(routes::error_response(503, "Too many active event streams"));
                        }
                    } else {
                        pool_loop.dispatch(req);
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if let Some(mdns) = mdns {
            let _ = mdns.shutdown();
        }
        ctx_loop.wake_sse();
        pool_loop.shutdown();
        ctx_loop.makes.stop();
    })?;
    tracing::info!(bind, port = actual_port, lan_ip = %host_ip, tailscale_ip = ?ts_ip, tls = !spki_b64url.is_empty(), require_tls, mdns = announced, "companion server listening");
    Ok(RunningServer { http, stop, ctx, pool, port: actual_port, host_ip, tailscale_ip: ts_ip, spki_b64url, token, host_name, accept_thread: Some(accept_thread) })
}

fn start_mdns(host_name: &str, ip: &str, port: u16) -> Option<mdns_sd::ServiceDaemon> {
    let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| tracing::warn!("mDNS init failed: {e}")).ok()?;
    let safe_host: String = host_name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    let host_fqdn = format!("{}.local.", if safe_host.is_empty() { "upscaler" } else { &safe_host });
    let props = [("v", "1"), ("app", crate::APP_NAME)];
    let info = mdns_sd::ServiceInfo::new(MDNS_SERVICE_TYPE, host_name, &host_fqdn, ip, port, &props[..])
        .map_err(|e| tracing::warn!("mDNS service info failed: {e}"))
        .ok()?;
    if let Err(e) = daemon.register(info) {
        tracing::warn!("mDNS register failed: {e}");
        let _ = daemon.shutdown();
        return None;
    }
    Some(daemon)
}

pub(crate) struct ServerCtx {
    /// Pictures the phones asked for.
    pub(crate) makes: Arc<Makes>,
    pub(crate) backend: Arc<dyn CompanionBackend>,
    pub(crate) token: String,
    pub(crate) spki_b64url: String,
    pub(crate) push: Arc<push::PushStore>,
    /// Whether it listens on this PC only.
    pub(crate) only_here: bool,
    pub(crate) lan_ip: Mutex<String>,
    pub(crate) tailscale_ip: Mutex<Option<String>>,
    pub(crate) default_mode: IngestMode,
    pub(crate) max_upload_bytes: u64,
    pub(crate) stop: Arc<AtomicBool>,
    /// Set by loopback `POST /api/v1/admin/prepare-update` to signal graceful daemon drain + exit.
    pub(crate) update_shutdown: Arc<AtomicBool>,
    pub(crate) on_update_shutdown: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub(crate) copies: Arc<Copies>,
    pub(crate) uploads: Uploads,
    /// Optional override for Cubiculum's data directory in tests; `None` uses `studio::data_dir()`.
    pub(crate) cubiculum_dir: Option<PathBuf>,
    /// Optional override for Officina's `presets.json` in tests; `None` uses `preset::Presets::open()`.
    pub(crate) presets_path: Mutex<Option<PathBuf>>,
    /// Optional override for ComfyUI discovery in tests; `None` uses `Comfy::find`.
    pub(crate) comfy_override: Mutex<Option<crate::comfy::Comfy>>,
    /// Maps public `phone_tag(phone_id) -> raw phone_id` so queue completions can fire Web Push.
    pub(crate) phone_tags: Mutex<HashMap<String, String>>,
    /// When a paired phone last asked for something.
    pub(crate) last_request: Mutex<Option<Instant>>,
    pub(crate) wake: Mutex<wake::WakeDiag>,
    sse_wakers: Mutex<Vec<(u64, Sender<QueueEvent>)>>,
    sse_next_id: std::sync::atomic::AtomicU64,
    sse_active: Arc<AtomicUsize>,
}

impl ServerCtx {
    /// The queue, and what is made for the phones.
    pub(crate) fn items(&self) -> Vec<ItemSnapshot> {
        let mut all = self.backend.items();
        all.extend(self.makes.items());
        all
    }

    pub(crate) fn remember_phone(&self, phone_id: &str) {
        let tag = crate::library::phone_tag(phone_id);
        self.phone_tags.lock().unwrap_or_else(|e| e.into_inner()).insert(tag, phone_id.to_string());
    }

    pub(crate) fn trigger_update_shutdown(&self) {
        self.update_shutdown.store(true, Ordering::Release);
        let cb = self.on_update_shutdown.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    pub(crate) fn register_sse_waker(&self, tx: Sender<QueueEvent>) -> u64 {
        let id = self.sse_next_id.fetch_add(1, Ordering::Relaxed);
        self.sse_wakers.lock().unwrap_or_else(|e| e.into_inner()).push((id, tx));
        id
    }

    pub(crate) fn unregister_sse_waker(&self, id: u64) {
        self.sse_wakers.lock().unwrap_or_else(|e| e.into_inner()).retain(|(k, _)| *k != id);
    }

    pub(crate) fn tell_sse(&self, ev: &QueueEvent) {
        self.sse_wakers.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, tx)| tx.send(ev.clone()).is_ok());
    }

    /// Wakes all sleeping SSE streams immediately when the server stops.
    pub(crate) fn wake_sse(&self) {
        let wakers = std::mem::take(&mut *self.sse_wakers.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, tx) in wakers {
            let _ = tx.send(QueueEvent::Removed { id: 0 });
        }
    }

    /// Finds out how to wake this PC at address `ip`, on a thread of its own as it is slow.
    fn look_up_wake(self: &Arc<Self>, ip: &str) {
        let (ctx, ip) = (Arc::clone(self), ip.to_string());
        let _ = std::thread::Builder::new().name("upscaler-wake".into()).spawn(move || {
            let diag = wake::diagnose(&ip);
            *ctx.wake.lock().unwrap_or_else(|e| e.into_inner()) = diag;
        });
    }
}

/// Detects `(phone_tag, item_key)` pairs for items newly transitioning into `ItemState::Done`.
/// The first `QueueEvent::Snapshot` establishes the startup baseline without firing notifications;
/// subsequent `QueueEvent::Snapshot` (emitted by `GuiBridge` in `officina-gui`) and
/// `QueueEvent::Updated` events fire for every item that newly reaches `Done`.
fn detect_newly_done(
    ev: QueueEvent,
    initialized: &mut bool,
    seen_done: &mut HashSet<u64>,
) -> Vec<(String, String)> {
    let mut newly_done = Vec::new();
    match ev {
        QueueEvent::Snapshot { items } => {
            let mut present_done = HashSet::new();
            for it in items {
                if it.state == crate::queue::ItemState::Done {
                    present_done.insert(it.id);
                    if seen_done.insert(it.id) && *initialized
                        && let (Some(tag), Some(key)) = (it.phone, it.key)
                    {
                        newly_done.push((tag, key));
                    }
                }
            }
            seen_done.retain(|id| present_done.contains(id));
            *initialized = true;
        }
        QueueEvent::Updated { item } => {
            *initialized = true;
            if item.state == crate::queue::ItemState::Done {
                if seen_done.insert(item.id)
                    && let (Some(tag), Some(key)) = (item.phone, item.key)
                {
                    newly_done.push((tag, key));
                }
            } else {
                seen_done.remove(&item.id);
            }
        }
        QueueEvent::Removed { id } => {
            seen_done.remove(&id);
        }
        QueueEvent::Outbox { .. } => {}
    }
    newly_done
}

/// Tells phones what waits for them. The window, the command line and Explorer all write to the
/// same small file, so looking at when it changed finds everything, also what was put there while
/// no server ran.
fn spawn_outbox_watcher(ctx: &Arc<ServerCtx>) {
    let Some(outbox) = ctx.backend.outbox() else { return };
    let c = Arc::clone(ctx);
    let _ = std::thread::Builder::new().name("officina-outbox".into()).spawn(move || {
        let mut told: HashSet<String> = HashSet::new();
        let mut looked = None;
        while !c.stop.load(Ordering::Acquire) {
            let changed = outbox.changed();
            if changed != looked {
                match outbox.waiting() {
                    Ok(waiting) => {
                        looked = changed;
                        let mut phones = HashSet::new();
                        for p in waiting.iter().filter(|p| !told.contains(&p.key)) {
                            // One message for each phone, however much there is.
                            if phones.insert(p.phone.clone()) {
                                c.tell_sse(&QueueEvent::Outbox { phone: crate::library::phone_tag(&p.phone) });
                                c.push.notify_outbox(&p.phone, &p.key);
                            }
                        }
                        told = waiting.into_iter().map(|p| p.key).collect();
                    }
                    Err(e) => tracing::warn!("{e:#}"),
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Watches queue item completion events (event-driven, zero polling) and fires RFC 8291 + VAPID
/// Web Push wakeups for items submitted by phones with a registered UnifiedPush endpoint.
fn spawn_push_completion_watcher(ctx: &Arc<ServerCtx>) {
    let c = Arc::clone(ctx);
    let (tx, rx) = std::sync::mpsc::channel();
    let waker_id = c.register_sse_waker(tx.clone());
    c.backend.subscribe_into(tx);
    let _ = std::thread::Builder::new().name("officina-push-watch".into()).spawn(move || {
        let mut seen_done: HashSet<u64> = HashSet::new();
        let mut initialized = false;
        while !c.stop.load(Ordering::Acquire) {
            let Ok(ev) = rx.recv() else { break };
            if c.stop.load(Ordering::Acquire) {
                break;
            }
            for (tag, key) in detect_newly_done(ev, &mut initialized, &mut seen_done) {
                let phone_id = c.phone_tags.lock().unwrap_or_else(|e| e.into_inner()).get(&tag).cloned();
                if let Some(pid) = phone_id {
                    c.push.notify_done(&pid, &key);
                }
            }
        }
        c.unregister_sse_waker(waker_id);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Companion;
    use crate::library::{Library, Origin, Record};
    use crate::options::Wish;
    use crate::queue::{HealthSnapshot, ItemSnapshot, ItemState, QueueEvent};
    use crate::report;
    use anyhow::Context;
    use std::fs::File;
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::Receiver;

    struct DummyBackend {
        dir: PathBuf,
        items: Mutex<Vec<ItemSnapshot>>,
        uploaded: Mutex<Vec<PathBuf>>,
        wishes: Mutex<Vec<Wish>>,
        trims: Mutex<Vec<crate::queue::IngestTrim>>,
        requests: Mutex<Vec<crate::studio::Request>>,
        tools: Mutex<Option<crate::tools::Tools>>,
        listeners: Mutex<Vec<std::sync::mpsc::Sender<QueueEvent>>>,
    }

    impl DummyBackend {
        fn new(dir: &Path) -> Arc<Self> {
            Arc::new(Self {
                dir: dir.into(),
                items: Mutex::default(),
                uploaded: Mutex::default(),
                wishes: Mutex::default(),
                trims: Mutex::default(),
                requests: Mutex::default(),
                tools: Mutex::default(),
                listeners: Mutex::default(),
            })
        }
    }

    impl CompanionBackend for DummyBackend {
        /// Writes down what was asked. "slow" goes on until it is cancelled, once.
        fn make_picture(&self, request: &crate::studio::Request, cancel: &crate::job::Cancel, report: &mut dyn FnMut(crate::job::Progress)) -> Result<PathBuf> {
            self.requests.lock().unwrap().push(request.clone());
            let (prompt, once) = (request.task.prompt(), self.dir.join("was-slow"));
            report(crate::job::Progress { stage: "Making the picture".into(), fraction: Some(0.5), ..Default::default() });
            if prompt.contains("slow") && !once.exists() {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::fs::write(once, "")?;
                return Err(crate::job::Cancelled.into());
            }
            let ext = if matches!(request.task, crate::studio::Task::Animate(_) | crate::studio::Task::Clip(_) | crate::studio::Task::Storyboard(_)) {
                "mp4"
            } else {
                "png"
            };
            let file = self.dir.join(format!("{prompt}.{ext}"));
            let source = request.source.as_ref().map(|p| std::fs::read_to_string(p).unwrap()).unwrap_or_default();
            let mask_len = request.task.mask().map(|p| std::fs::metadata(p).unwrap().len());
            let payload = match mask_len {
                Some(len) => format!("{prompt}|{source}|mask={len}"),
                None => format!("{prompt}|{source}"),
            };
            std::fs::write(&file, payload)?;
            Ok(file)
        }
        fn backup(&self) -> Option<crate::backup::Backup> {
            let full = self.dir.join("full").exists();
            Some(crate::backup::Backup::at(self.dir.join("From phone"), self.dir.join("library-backup.db")).leaving(if full { u64::MAX / 2 } else { 0 }))
        }
        fn why_no_pictures(&self) -> Option<String> {
            self.dir.join("no-comfyui").exists().then(|| "ComfyUI isn't there".into())
        }
        fn makes_file(&self) -> Option<PathBuf> {
            Some(self.dir.join("makes.json"))
        }
        fn health(&self) -> HealthSnapshot {
            HealthSnapshot {
                app: crate::APP_NAME.into(),
                host_name: "TestPC".into(),
                gpu: "RTX 5070 Ti".into(),
                has_nvenc: true,
                ai_engine: Some("SPAN on TensorRT-RTX".into()),
                ytdlp_ready: true,
                deno_ready: true,
                comfy_ready: true,
                free_download_bytes: Some(100_000_000_000),
                active_downloads: 0,
                active_upscale: false,
                queued_count: 0,
                default_mode: IngestMode::Queue,
            }
        }
        fn link_info(&self, url: &str) -> Result<crate::fetch::LinkInfo> {
            Ok(crate::fetch::LinkInfo { site: "Test".into(), title: format!("Video for {url}"), ..Default::default() })
        }
        fn items(&self) -> Vec<ItemSnapshot> {
            self.items.lock().unwrap().clone()
        }
        fn ingest_link(&self, url: String, mode: IngestMode, wish: Wish, _: Option<Origin>) -> Result<ItemSnapshot> {
            self.wishes.lock().unwrap().push(wish);
            let mut items = self.items.lock().unwrap();
            let id = items.len() as u64 + 1;
            let snap = ItemSnapshot {
                id,
                name: url.clone(),
                kind: None,
                link: Some(url),
                mode,
                state: ItemState::DownloadWaiting,
                stage: "Waiting".into(),
                fraction: None,
                fps: None,
                speed: None,
                eta_secs: None,
                width: None,
                height: None,
                out_width: None,
                out_height: None,
                file_bytes: None,
                out_bytes: None,
                est_bytes: None,
                est_secs: None,
                summary: String::new(),
                error: None,
                has_thumbnail: false,
                has_output: false,
                output_name: None,
                created_unix_ms: 1,
                key: None,
                phone: None,
                path: None,
            };
            items.push(snap.clone());
            Ok(snap)
        }
        fn ingest_file(&self, path: PathBuf, mode: IngestMode, wish: Wish, from: Option<Origin>) -> Result<ItemSnapshot> {
            self.wishes.lock().unwrap().push(wish);
            self.uploaded.lock().unwrap().push(path.clone());
            let mut items = self.items.lock().unwrap();
            let id = items.len() as u64 + 1;
            let snap = ItemSnapshot {
                id,
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                kind: Some(crate::media::Kind::Image),
                link: None,
                mode,
                state: ItemState::Done,
                stage: "Done".into(),
                fraction: Some(1.0),
                fps: None,
                speed: None,
                eta_secs: None,
                width: Some(100),
                height: Some(100),
                out_width: Some(100),
                out_height: Some(100),
                file_bytes: Some(11),
                out_bytes: Some(11),
                est_bytes: None,
                est_secs: None,
                summary: "Downloaded".into(),
                error: None,
                has_thumbnail: false,
                has_output: true,
                output_name: Some(path.file_name().unwrap().to_string_lossy().into_owned()),
                created_unix_ms: 1,
                key: from.as_ref().map(|f| f.key.clone()),
                phone: from.as_ref().map(Origin::tag),
                path: None,
            };
            if let Some(f) = &from {
                self.library().unwrap().add(Record { phone: f.phone.clone(), key: f.key.clone(), name: snap.name.clone(), file: path.clone(), ..Record::default() })?;
            }
            items.push(snap.clone());
            Ok(snap)
        }
        fn ingest_link_trimmed(&self, url: String, mode: IngestMode, wish: Wish, trim: crate::queue::IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
            self.trims.lock().unwrap().push(trim);
            self.ingest_link(url, mode, wish, from)
        }
        fn ingest_file_trimmed(&self, path: PathBuf, mode: IngestMode, wish: Wish, trim: crate::queue::IngestTrim, from: Option<Origin>) -> Result<ItemSnapshot> {
            self.trims.lock().unwrap().push(trim);
            self.ingest_file(path, mode, wish, from)
        }
        fn ingest_watched(&self, _: PathBuf, _: PathBuf, _: Wish) -> Result<()> {
            Ok(())
        }
        fn playlist(&self, url: &str, max: usize) -> Result<crate::fetch::Playlist> {
            assert_eq!(max, if url.contains("/@") { 30 } else { MAX_LISTED });
            let one = crate::fetch::PlaylistEntry { id: "a".into(), url: "https://e.com/a".into(), title: "A".into(), seconds: Some(3.0), live: false };
            Ok(crate::fetch::Playlist { title: "Mine".into(), entries: vec![one] })
        }
        fn follows(&self) -> Option<crate::follow::Follows> {
            Some(crate::follow::Follows::at(&self.dir.join("follows.toml")))
        }
        fn start_item(&self, id: u64) -> Result<ItemSnapshot> {
            self.items.lock().unwrap().iter().find(|i| i.id == id).cloned().context("not found")
        }
        fn start_all(&self) -> usize {
            0
        }
        fn cancel_item(&self, _: u64) -> Result<()> {
            Ok(())
        }
        fn retry_item(&self, _: u64) -> Result<()> {
            Ok(())
        }
        fn remove_item(&self, _: u64) -> Result<()> {
            Ok(())
        }
        fn thumbnail_png(&self, _: u64) -> Option<Vec<u8>> {
            None
        }
        fn output_file(&self, id: u64) -> Option<PathBuf> {
            self.uploaded.lock().unwrap().get((id - 1) as usize).cloned()
        }
        fn update_ytdlp(&self) -> Result<String> {
            Ok("up to date".into())
        }
        fn subscribe(&self) -> Receiver<QueueEvent> {
            let (tx, rx) = std::sync::mpsc::channel();
            self.subscribe_into(tx);
            rx
        }
        fn subscribe_into(&self, tx: Sender<QueueEvent>) {
            let _ = tx.send(QueueEvent::Snapshot { items: self.items() });
            self.listeners.lock().unwrap().push(tx);
        }
        fn download_dir(&self) -> PathBuf {
            self.dir.clone()
        }
        fn report_dir(&self) -> Option<PathBuf> {
            Some(self.dir.join("reports"))
        }
        fn library(&self) -> Option<Library> {
            Some(Library::at(self.dir.join("library.toml")))
        }
        fn outbox(&self) -> Option<crate::outbox::Outbox> {
            Some(crate::outbox::Outbox::at(self.dir.join("outbox.json")))
        }
        fn tools(&self) -> Option<crate::tools::Tools> {
            self.tools.lock().unwrap().clone()
        }
    }

    fn raw_http_bytes(port: u16, req: &[u8]) -> (u16, String, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(req).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let split = out.windows(4).position(|w| w == b"\r\n\r\n");
        let (head_bytes, body) = match split {
            Some(i) => (&out[..i], out[i + 4..].to_vec()),
            None => (&out[..], Vec::new()),
        };
        let head = String::from_utf8_lossy(head_bytes).into_owned();
        let status = head.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        (status, head, body)
    }

    fn raw_http_full(port: u16, req: &str) -> (u16, String, String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let text = String::from_utf8_lossy(&out).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        (status, head.to_string(), body.to_string())
    }

    fn raw_http(port: u16, req: &str) -> (u16, String) {
        let (status, _, body) = raw_http_full(port, req);
        (status, body)
    }

    #[test]
    fn token_and_filename_and_range_validation() {
        assert!(token_matches("Bearer abc123", "abc123"));
        assert!(!token_matches("Bearer abc124", "abc123"));
        assert!(!token_matches("Basic abc123", "abc123"));
        assert_eq!(sanitize_upload_name("../../evil/photo:1*.jpg"), "photo_1_.jpg");
        assert_eq!(sanitize_upload_name("CON.png"), "file_CON.png");
        assert_eq!(sanitize_upload_name("COM9"), "file_COM9");
        assert_eq!(sanitize_upload_name("LPT9.mp4"), "file_LPT9.mp4");
        assert_eq!(sanitize_upload_name("NUL.tar.gz"), "file_NUL.tar.gz");
        assert_eq!(sanitize_upload_name("CONIN$.txt"), "file_CONIN$.txt");
        assert_eq!(sanitize_upload_name("CONOUT$.bin"), "file_CONOUT$.bin");
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-110", 100), None);
        assert!(pairing_uri("My PC", "192.168.1.5", 7865, "tok").starts_with("upscaler://pair?v=1&name=My%20PC&host=192.168.1.5&port=7865&token=tok"));
        let (size, rgba) = qr_rgba("upscaler://pair?v=1", 4).unwrap();
        assert_eq!(rgba.len(), size as usize * size as usize * 4);
    }

    #[test]
    fn weak_configured_tokens_are_rejected() {
        let weak = Companion { token: "too-short-token".into(), ..Companion::default() };
        assert!(resolve_token(&weak).is_err());
        let strong_tok = "0123456789abcdef0123456789abcdef";
        let strong = Companion { token: strong_tok.into(), ..Companion::default() };
        assert_eq!(resolve_token(&strong).unwrap(), strong_tok);
    }

    #[test]
    fn early_401_and_413_emit_connection_close_and_do_not_drain_huge_bodies() {
        let dir = std::env::temp_dir().join(format!("upscaler-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let srv = start(DummyBackend::new(&dir), "127.0.0.1", 0, "0123456789abcdef0123456789abcdef".into(), IngestMode::Queue, 1024, false).unwrap();

        // Keep-alive POST announcing 1 TB without sending the body and without Connection: close.
        let started = Instant::now();
        let (code, head, _) = raw_http_full(
            srv.port,
            "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1099511627776\r\n\r\n",
        );
        assert_eq!(code, 401);
        assert!(head.to_ascii_lowercase().contains("connection: close"), "missing Connection: close in:\n{head}");
        assert!(started.elapsed() < Duration::from_secs(2), "401 hung trying to drain huge body: {:?}", started.elapsed());

        // Authenticated keep-alive POST exceeding max_upload_bytes announcing 1 TB without sending body.
        let started = Instant::now();
        let (code, head, _) = raw_http_full(
            srv.port,
            "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer 0123456789abcdef0123456789abcdef\r\nX-Filename: huge.mp4\r\nContent-Length: 1099511627776\r\n\r\n",
        );
        assert_eq!(code, 413);
        assert!(head.to_ascii_lowercase().contains("connection: close"), "missing Connection: close in:\n{head}");
        assert!(started.elapsed() < Duration::from_secs(2), "413 hung trying to drain huge body: {:?}", started.elapsed());

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn companion_api_rejects_ssrf_and_strips_untrusted_named_fragments() {
        let dir = std::env::temp_dir().join(format!("upscaler-ssrf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "0123456789abcdef0123456789abcdef".into(), IngestMode::Queue, 1024, false).unwrap();
        let post = |path: &str, url: &str| {
            let body = serde_json::json!({ "url": url }).to_string();
            raw_http(
                srv.port,
                &format!(
                    "POST /api/v1/{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer 0123456789abcdef0123456789abcdef\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            )
        };
        for bad in [
            "http://127.0.0.1:7865/api/v1/health",
            "http://[::1]:7865/video.mp4",
            "http://localhost/video.mp4",
            "http://0.0.0.0/video.mp4",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            assert_eq!(post("ingest/link", bad).0, 422, "ingest/link should reject {bad}");
            assert_eq!(post("info", bad).0, 422, "info should reject {bad}");
        }
        // A gallery page's link keeps the picture's name, but not a page on this PC.
        let (code, body) = post("ingest/link", "https://example.com/pic.jpg#upscaler-name=evil.png&on=http%3A%2F%2F127.0.0.1");
        assert_eq!(code, 202, "{body}");
        assert_eq!(backend.items.lock().unwrap()[0].link.as_deref(), Some("https://example.com/pic.jpg#upscaler-name=evil.png&on="));

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playlists_and_follows_over_http_and_the_windows_client() {
        let dir = std::env::temp_dir().join(format!("upscaler-follows-http-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1000, false).unwrap();
        let call = |method: &str, path: &str, body: &str| {
            raw_http(srv.port, &format!("{method} /api/v1/{path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
        };
        let (status, body) = call("POST", "playlist", r#"{"url":"https://e.com/playlist?list=x"}"#);
        assert!(status == 200 && body.contains(r#""title":"Mine""#) && body.contains(r#""url":"https://e.com/a""#), "{body}");
        let (status, body) = call("POST", "follows", r#"{"url":"https://www.youtube.com/@name","mode":"upscale"}"#);
        assert_eq!(status, 200, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_str().unwrap().to_string();
        let (_, body) = call("GET", "follows", "");
        assert!(body.contains(&id) && body.contains(r#""mode":"upscale""#) && !body.contains("seen"), "{body}");
        assert_eq!(call("POST", "follows", r#"{"url":"https://www.youtube.com/watch?v=1"}"#).0, 422);
        assert_eq!(call("DELETE", &format!("follows/{id}"), "").0, 200);
        assert_eq!(call("GET", "follows", "").1, r#"{"follows":[]}"#);

        // The window sees the same items, and where their files are.
        let client = crate::client::Client { port: srv.port, token: "secret-token-value".into() };
        assert!(client.items().unwrap().items.is_empty());
        backend.ingest_file(dir.join("a.png"), IngestMode::Queue, Wish::default(), None).unwrap();
        let seen = client.items().unwrap();
        // Not `receiving`: another test may be uploading just now.
        assert_eq!(seen.items.len(), 1);
        assert_eq!(client.output(1).unwrap(), dir.join("a.png"));
        client.act(1, crate::client::Do::Start).unwrap();
        assert_eq!(client.act(7, crate::client::Do::Start).unwrap_err().to_string(), "not found");
        assert!(client.thumbnail(1).is_err());
        drop(srv);
        assert!(client.items().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn identity_proof_matches_the_phones() {
        // The same values are in the Android app's tests.
        assert_eq!(identity_proof("0123456789abcdef0123456789abcdef", "00112233445566778899aabbccddeeff"), "420999b51038ccb6c53445278e2dce2ecd28d8fd3880b00670c2ae6ecd8163cd");
    }

    #[test]
    fn a_new_address_is_announced_but_going_offline_is_not() {
        assert!(address_moved("192.168.1.5", "192.168.1.9"));
        assert!(address_moved("127.0.0.1", "192.168.1.9"));
        assert!(!address_moved("192.168.1.5", "192.168.1.5"));
        assert!(!address_moved("192.168.1.5", "127.0.0.1"));
    }

    #[test]
    fn server_auth_upload_and_range_download_work_over_loopback() {
        let dir = std::env::temp_dir().join(format!("upscaler-srv-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = DummyBackend::new(&dir);
        let mut srv = start(backend, "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1024 * 1024, false).unwrap();

        // Ping works without auth; health requires Bearer token.
        let (code, _) = raw_http(srv.port, "GET /api/v1/ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 200);
        let (code, _) = raw_http(srv.port, "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 401);
        let (code, body) = raw_http(srv.port, "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 200);
        assert!(body.contains("RTX 5070 Ti"), "{body}");

        // Streaming upload + atomic rename + Range download.
        let payload = "hello world";
        let upload_req = format!(
            "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Filename: photo.jpg\r\nX-Mode: download_only\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let (code, body) = raw_http(srv.port, &upload_req);
        assert_eq!(code, 202, "{body}");
        assert!(dir.join("photo.jpg").is_file());
        assert!(!dir.join("photo.partial.jpg").exists());

        let (code, body) = raw_http(
            srv.port,
            "GET /api/v1/items/1/output HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nRange: bytes=0-4\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(code, 206);
        assert_eq!(body, "hello");

        // An upload whose connection drops leaves nothing behind. (tiny_http reads bodies up
        // to 1 KB whole before handing them over, so these are bigger.)
        let half = "a".repeat(4000);
        let head = |name: &str, len: usize| format!("POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Filename: {name}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let start = std::time::Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(5), "timed out: {what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let mut cut = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        cut.write_all((head("cut.mp4", 8000) + &half).as_bytes()).unwrap();
        wait_for("the upload to start", &|| dir.join("cut.partial.mp4").exists());
        drop(cut);
        wait_for("the partial file to go", &|| !dir.join("cut.partial.mp4").exists());
        assert!(!dir.join("cut.mp4").exists());

        // Two uploads of one name at the same time become two files.
        let mut first = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        first.write_all((head("same.mp4", 8000) + &half).as_bytes()).unwrap();
        wait_for("the first upload to start", &|| dir.join("same.partial.mp4").exists());
        let (code, _) = raw_http(srv.port, &(head("same.mp4", 8000) + &"b".repeat(8000)));
        assert_eq!(code, 202);
        first.write_all(half.as_bytes()).unwrap();
        wait_for("the first upload to finish", &|| dir.join("same.mp4").exists());
        assert_eq!(std::fs::read(dir.join("same.mp4")).unwrap(), half.repeat(2).as_bytes());
        assert_eq!(std::fs::read(dir.join("same (2).mp4")).unwrap(), "b".repeat(8000).as_bytes());
        // An upload the server refuses, and one it couldn't take, are told apart.
        let (code, _) = raw_http(srv.port, "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Filename: a.mp4\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 400);
        // Refused by its size alone: the phone waits for the go-ahead before sending a body.
        let (code, _) = raw_http(srv.port, "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Filename: a.mp4\r\nExpect: 100-continue\r\nContent-Length: 9000000\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 413);

        // Anyone may ask for proof that this is the paired PC; it doesn't give the token away.
        let nonce = "00112233445566778899aabbccddeeff";
        let (code, body) = raw_http(srv.port, &format!("GET /api/v1/verify?nonce={nonce} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"));
        assert_eq!(code, 200);
        assert!(body.contains(&identity_proof("secret-token-value", nonce)) && !body.contains("secret-token-value"), "{body}");
        let (code, _) = raw_http(srv.port, "GET /api/v1/verify?nonce=short HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 400);

        // Phone reports need the token, must parse, and are kept.
        let post = |auth: &str, body: &str| {
            let len = body.len();
            raw_http(srv.port, &format!("POST /api/v1/diagnostics HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {auth}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}")).0
        };
        let good = r#"{"device":"Phone","android":"16","app_version":"1","made_at":"now","checks":[{"title":"Wi-Fi","status":"ok"}]}"#;
        assert_eq!(post("wrong", good), 401);
        assert_eq!(post("secret-token-value", "{}"), 400);
        assert_eq!(report::latest(&dir.join("reports")), None);
        assert_eq!(post("secret-token-value", good), 200);
        assert_eq!(report::latest(&dir.join("reports")).unwrap().device, "Phone");

        // A phone's library: its own items only, and sending one twice keeps one.
        let (me, other, key) = ("phone-aaaaaaaaaaaa", "phone-bbbbbbbbbbbb", "key-1234567890abcdef");
        let ask = |phone: &str, line: &str, extra: &str| {
            raw_http(srv.port, &format!("{line} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Phone-Id: {phone}\r\n{extra}Connection: close\r\n\r\n"))
        };
        let send = || ask(me, "POST /api/v1/ingest/upload", &format!("X-Item-Key: {key}\r\nX-Filename: mine.jpg\r\nContent-Length: 0\r\n"));
        assert_eq!(send().0, 400, "empty, and not sent before");
        let upload = format!("POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Phone-Id: {me}\r\nX-Item-Key: {key}\r\nX-Filename: mine.jpg\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{payload}");
        assert_eq!(raw_http(srv.port, &upload).0, 202);
        let (code, body) = send();
        assert!(code == 202 && body.contains(key), "answered from what is there: {code} {body}");
        let (code, body) = ask(me, "GET /api/v1/library", "");
        assert!(code == 200 && body.contains("mine.jpg") && !body.contains("library.toml") && !body.contains(me), "{body}");
        assert_eq!(ask(other, "GET /api/v1/library", "").1, r#"{"items":[]}"#);
        assert_eq!(ask(me, &format!("GET /api/v1/library/{key}/file"), "Range: bytes=6-\r\n"), (206, "world".into()));
        assert_eq!(ask(other, &format!("GET /api/v1/library/{key}/file"), "").0, 404);
        assert_eq!(ask("bad id", "GET /api/v1/library", "").0, 400);
        assert_eq!(ask(other, &format!("DELETE /api/v1/library/{key}"), "").0, 200);
        assert_eq!(ask(me, &format!("GET /api/v1/library/{key}/file"), "").0, 200, "another phone can't remove it");
        assert_eq!(ask(me, &format!("DELETE /api/v1/library/{key}"), "").0, 200);
        assert_eq!(ask(me, &format!("GET /api/v1/library/{key}/file"), "").0, 404);
        assert!(dir.join("mine.jpg").is_file(), "the file stays");

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    const PHONE: &str = "phone-aaaaaaaaaaaa";

    /// The start of a request about the item `key` of [`PHONE`].
    fn head(line: &str, key: &str, extra: &str) -> String {
        format!("{line} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\nX-Phone-Id: {PHONE}\r\nX-Item-Key: {key}\r\n{extra}Connection: close\r\n\r\n")
    }

    fn piece_head(key: &str, offset: usize, size: usize, len: usize) -> String {
        head("POST /api/v1/ingest/piece", key, &format!("X-Filename: film.mp4\r\nX-Mode: upscale\r\nX-Style: natural\r\nX-Size: 4k\r\nX-Old-Photo: 1\r\nX-Faces: 1\r\nX-Offset: {offset}\r\nX-File-Size: {size}\r\nContent-Length: {len}\r\n"))
    }

    fn offset_of(body: &str) -> usize {
        serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| v["offset"].as_u64()).unwrap_or_else(|| panic!("no offset in {body}")) as usize
    }

    /// Waits until `n` bytes of a single unfinished upload are in `dir`.
    fn wait_for_part(dir: &Path, n: u64) {
        let start = Instant::now();
        while !std::fs::read_dir(dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("phone-upload-") && std::fs::metadata(e.path()).is_ok_and(|m| m.len() == n)) {
            assert!(start.elapsed() < Duration::from_secs(5), "never got {n} bytes");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut all: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with("library")).collect();
        all.sort();
        all
    }

    /// Text, as `raw_http` sends it, that is different everywhere.
    fn film(len: usize) -> String {
        (0..).flat_map(|n: u32| format!("{n},").into_bytes()).take(len).map(char::from).collect()
    }

    /// A phone that leaves the network says nothing more, and doesn't close its connection either.
    #[test]
    fn a_silent_upload_ends_and_live_updates_go_on() {
        let dir = std::env::temp_dir().join(format!("upscaler-silent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let limits = Limits { silence: Duration::from_millis(300), ..Limits::default() };
        let srv = start_within(limits, backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false, None, None, false, None).unwrap();
        let connect = |request: &str| {
            let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(request.as_bytes()).unwrap();
            s
        };
        let read_until = |s: &mut TcpStream, word: &str| {
            let (mut all, mut buf) = (String::new(), [0u8; 1024]);
            while !all.contains(word) {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "closed before {word}: {all}");
                all.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        };

        let mut live = connect("GET /api/v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\n\r\n");
        read_until(&mut live, "snapshot");

        // In one go, and in pieces: both are answered though more was announced, and what came stays.
        let started = Instant::now();
        let whole = "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\nX-Filename: a.jpg\r\nContent-Length: 5000\r\n\r\nabc";
        read_until(&mut connect(whole), "dropped after 3 of 5000");
        read_until(&mut connect(&(piece_head("key-1234567890abcdef", 0, 5000, 5000) + "abc")), "\"offset\":3");
        // One that never even asks is closed without a word: the phone could take an answer for the next one's.
        let mut nothing = Vec::new();
        connect("").read_to_end(&mut nothing).unwrap();
        assert_eq!(String::from_utf8(nothing).unwrap(), "");
        assert!(started.elapsed() >= Duration::from_millis(900) && started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

        // Live updates only go one way, and outlast that silence.
        for l in backend.listeners.lock().unwrap().iter() {
            let _ = l.send(QueueEvent::Removed { id: 77 });
        }
        read_until(&mut live, "77");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_device_cant_take_all_connections() {
        let dir = std::env::temp_dir().join(format!("upscaler-many-{}", std::process::id()));
        let limits = Limits { silence: Duration::from_secs(20), per_address: 5, in_all: 100 };
        let srv = start_within(limits, DummyBackend::new(&dir), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false, None, None, false, None).unwrap();
        let ping = || raw_http(srv.port, "GET /api/v1/ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").0;
        let idle: Vec<TcpStream> = (0..5).map(|_| TcpStream::connect(("127.0.0.1", srv.port)).unwrap()).collect();
        assert!((0..50).any(|_| { std::thread::sleep(Duration::from_millis(20)); ping() == 0 }), "a sixth was let in");
        // As soon as they are gone, there is room again.
        drop(idle);
        assert!((0..50).any(|_| { std::thread::sleep(Duration::from_millis(20)); ping() == 200 }), "their places stayed taken");
    }

    /// Whoever reaches the port can send these, without a token.
    #[test]
    fn huge_announcements_and_endless_headers_do_no_harm() {
        let dir = std::env::temp_dir().join(format!("upscaler-huge-{}", std::process::id()));
        let srv = start(DummyBackend::new(&dir), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false).unwrap();
        let alive = || raw_http(srv.port, "GET /api/v1/ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").0 == 200;

        // A terabyte announced, and hardly anything sent.
        for size in ["1000000000000", "9223372036854775807", "18446744073709551615"] {
            let req = format!("POST /api/v1/ingest/file HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {size}\r\n\r\nhello");
            assert_eq!(raw_http(srv.port, &req).0, 401, "{size}");
            assert!(alive(), "{size}");
        }

        // A header that never ends: the server hangs up instead of keeping all of it.
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"GET /api/v1/ping HTTP/1.1\r\nX-Long: ").unwrap();
        let hung_up = (0..64).any(|_| s.write_all(&[b'a'; 1 << 20]).is_err());
        assert!(hung_up, "64 MB of header were taken");
        assert!(alive());
    }

    #[test]
    fn a_phones_pictures_are_backed_up_once_and_whole() {
        let dir = std::env::temp_dir().join(format!("upscaler-phone-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("From phone")).unwrap();
        let backend = DummyBackend::new(&dir);
        let mut srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Upscale, 1_000_000, false).unwrap();
        let film = film(300_000);
        let size = film.len();
        let sum_of = |t: &str| <sha2::Sha256 as sha2::Digest>::digest(t.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let sum = sum_of(&film);
        let about = |sum: &str, extra: &str| format!("Host: x\r\nAuthorization: Bearer secret-token-value\r\nX-Phone-Id: {PHONE}\r\nX-Checksum: {sum}\r\n{extra}Connection: close\r\n\r\n");
        let ask = |sum: &str| raw_http(srv.port, &format!("GET /api/v1/backup/piece HTTP/1.1\r\n{}", about(sum, "")));
        let head = |sum: &str, at: usize, size: usize, len: usize| format!("POST /api/v1/backup/piece HTTP/1.1\r\n{}", about(sum, &format!("X-Name: S%C3%A6son%201%.mp4\r\nX-Month: 2025-07\r\nX-Taken-Ms: 1752000000000\r\nX-Offset: {at}\r\nX-File-Size: {size}\r\nContent-Length: {len}\r\n")));
        let post = |sum: &str, at: usize, size: usize, body: &str| raw_http(srv.port, &(head(sum, at, size, body.len()) + body));
        assert!(raw_http(srv.port, &format!("GET /api/v1/health HTTP/1.1\r\n{}", about(&sum, ""))).1.contains(r#""backup""#));

        // Cut in the middle, it goes on there.
        assert_eq!(offset_of(&ask(&sum).1), 0);
        let mut cut = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        cut.write_all((head(&sum, 0, size, size) + &film[..100_000]).as_bytes()).unwrap();
        wait_for_part(&dir.join("From phone"), 100_000);
        drop(cut);
        assert_eq!(offset_of(&ask(&sum).1), 100_000);
        assert_eq!(offset_of(&post(&sum, 100_000, size, &film[100_000..200_000]).1), 200_000);
        assert_eq!(post(&sum, 5, size, "abc").0, 409);
        assert_eq!(post(&sum, 200_000, size, &film[200_000..]).0, 202);
        let there = dir.join("From phone").join("2025-07").join("Sæson 1%.mp4");
        assert_eq!(std::fs::read_to_string(&there).unwrap(), film);
        // Known by now, whoever asks, and it is no job.
        assert!(ask(&sum).1.contains(r#""done":true"#));
        assert_eq!(post(&sum, 0, size, "").0, 202);
        assert!(backend.items().is_empty());

        // Damaged on the way: thrown away, to start over.
        let other = sum_of("other");
        assert_eq!(post(&other, 0, 5, "othex").0, 500);
        assert_eq!(offset_of(&ask(&other).1), 0);
        assert_eq!(files(&there.with_file_name("")), ["Sæson 1%.mp4"]);

        // Not enough room, and nonsense.
        std::fs::write(dir.join("full"), "").unwrap();
        let (code, why) = post(&other, 0, 5, "other");
        assert!(code == 507 && why.contains("free"), "{code} {why}");
        std::fs::remove_file(dir.join("full")).unwrap();
        assert_eq!(post(&other, 0, 5, "other").0, 202);
        assert_eq!(files(&there.with_file_name("")), ["Sæson 1% (2).mp4", "Sæson 1%.mp4"]);
        assert_eq!(ask("../../x").0, 400);
        let all: serde_json::Value = serde_json::from_str(&raw_http(srv.port, &format!("GET /api/v1/backup HTTP/1.1\r\n{}", about(&sum, ""))).1).unwrap();
        assert_eq!((all["files"].as_u64(), all["bytes"].as_u64()), (Some(2), Some(size as u64 + 5)));
        assert_eq!(raw_http(srv.port, "GET /api/v1/backup HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").0, 401);
        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cut_upload_goes_on_where_it_stopped() {
        let dir = std::env::temp_dir().join(format!("upscaler-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false).unwrap();
        let ask = |key: &str| offset_of(&raw_http(srv.port, &head("GET /api/v1/ingest/piece", key, "")).1);
        let post = |key: &str, offset: usize, size: usize, body: &str| raw_http(srv.port, &(piece_head(key, offset, size, body.len()) + body));
        let film = film(300_000);
        let size = film.len();
        let (_, health) = raw_http(srv.port, &head("GET /api/v1/health", "k", ""));
        assert!(health.contains(r#""resume""#) && health.contains(r#""wishes""#), "{health}");

        // Cut in the middle: what arrived stays, under a name that says nothing.
        let key = "key-1234567890abcdef";
        assert_eq!(ask(key), 0);
        let mut cut = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        cut.write_all((piece_head(key, 0, size, size) + &film[..100_000]).as_bytes()).unwrap();
        wait_for_part(&dir, 100_000);
        drop(cut);
        let there = files(&dir);
        assert!(there.len() == 1 && there[0].starts_with("phone-upload-") && there[0].ends_with(".partial.bin"), "{there:?}");
        assert!(!there[0].contains("film") && !there[0].contains(key) && !there[0].contains(PHONE));
        assert_eq!(ask(key), 100_000);

        // Any other offset is refused, with the right one, and nothing is written.
        for wrong in [99_999, 100_001, 250_000] {
            let (code, body) = post(key, wrong, size, &film[wrong..wrong + 10]);
            assert_eq!((code, offset_of(&body)), (409, 100_000));
        }
        // A piece past the announced end, too.
        assert_eq!(post(key, 100_000, size, &(film[100_000..].to_string() + "x")).0, 400);
        assert_eq!(ask(key), 100_000);

        // A piece that isn't the last one is answered with where to go on.
        let (code, body) = post(key, 100_000, size, &film[100_000..180_000]);
        assert_eq!((code, offset_of(&body)), (200, 180_000));
        assert!(receiving() > 0, "between two pieces the PC isn't idle");
        let (code, body) = post(key, 180_000, size, &film[180_000..]);
        assert!(code == 202 && body.contains(key), "{code} {body}");
        assert_eq!(files(&dir), ["film.mp4"]);
        assert_eq!(std::fs::read_to_string(dir.join("film.mp4")).unwrap(), film);
        assert_eq!(*backend.wishes.lock().unwrap(), [Wish { old_photo: true, faces: true, ..Wish::parse(Some("natural"), Some("4k")) }]);
        // The phone missed that answer: it gets it again, and nothing is made twice.
        assert_eq!(post(key, 0, size, "").0, 202);
        assert_eq!(files(&dir), ["film.mp4"]);

        // Everything had arrived, but not the end of it: an empty piece finishes it.
        let key = "key-2222222222222222";
        assert_eq!(post(key, 0, 5000, &film[..4999]).0, 200);
        let mut cut = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        cut.write_all((piece_head(key, 4999, 6000, 1001) + &film[4999..5000]).as_bytes()).unwrap();
        // (Bodies up to 1 KB are read whole before they are handed over, so this one is lost.)
        drop(cut);
        assert_eq!(ask(key), 4999);
        assert_eq!(post(key, 4999, 5000, &film[4999..5000]).0, 202);
        assert_eq!(std::fs::read_to_string(dir.join("film (2).mp4")).unwrap(), film[..5000]);

        // Cancelled on the phone while it was being sent: nothing of it stays, or comes after that.
        let key = "key-4444444444444444";
        let mut open = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        open.write_all((piece_head(key, 0, size, size) + &film[..100_000]).as_bytes()).unwrap();
        wait_for_part(&dir, 100_000);
        assert_eq!(raw_http(srv.port, &head("DELETE /api/v1/ingest/piece", key, "")).0, 200);
        let _ = open.write_all(&film.as_bytes()[100_000..]);
        assert_eq!(files(&dir), ["film (2).mp4", "film.mp4"]);
        assert_eq!(ask(key), 0);

        // The limit counts for the whole file, whatever a piece says; and 0 starts over.
        let key = "key-3333333333333333";
        assert_eq!(post(key, 0, 1_000_001, "abc").0, 413);
        assert_eq!(post(key, 0, 0, "").0, 400);
        assert_eq!(post(key, 0, 100, "old").0, 200);
        assert_eq!(post(key, 0, 100, "newer").0, 200);
        assert_eq!(ask(key), 5);
        // Without a phone and a key there is nothing to know it by.
        let (code, _) = raw_http(srv.port, "GET /api/v1/ingest/piece HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 400);
        assert_eq!(raw_http(srv.port, &head("POST /api/v1/ingest/piece", "../../evil", "X-Offset: 0\r\nX-File-Size: 3\r\nContent-Length: 0\r\n")).0, 400);
        drop(srv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_phone_gets_pictures_made() {
        let dir = std::env::temp_dir().join(format!("upscaler-make-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let serve = || start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1 << 20, false).unwrap();
        let mut srv = serve();
        let ask = |port: u16, key: &str, body: &str| {
            let (code, text) = raw_http(port, &(head("POST /api/v1/make", key, &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len())) + body));
            (code, serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default())
        };
        let item = |port: u16, key: &str| {
            let all: serde_json::Value = serde_json::from_str(&raw_http(port, &head("GET /api/v1/items", key, "")).1).unwrap();
            all["items"].as_array().unwrap().iter().find(|i| i["key"] == key).cloned().unwrap_or_default()
        };
        let until = |port: u16, key: &str, state: &str| {
            let since = Instant::now();
            loop {
                let i = item(port, key);
                if i["state"] == state {
                    return i;
                }
                assert!(since.elapsed() < Duration::from_secs(5), "{key} is {i}, not {state}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // From a description. Asked again after a lost answer, it is still one picture.
        let first = "make-1111111111111111";
        let (code, made) = ask(srv.port, first, r#"{"prompt": "a lighthouse", "shape": "tall"}"#);
        assert_eq!((code, &made["key"]), (202, &serde_json::json!(first)), "{made}");
        let id = made["id"].as_u64().unwrap();
        let done = until(srv.port, first, "done");
        assert_eq!((done["output_name"].as_str(), done["has_output"].as_bool(), done["path"].is_null()), (Some("a lighthouse.png"), Some(true), true));
        assert_eq!(ask(srv.port, first, r#"{"prompt": "a lighthouse"}"#).1["id"], id);
        assert_eq!(raw_http(srv.port, &head(&format!("GET /api/v1/items/{id}/output"), first, "")), (200, "a lighthouse|".into()));

        // A photo comes first, in pieces, and isn't an item of the queue.
        let photo = "make-2222222222222222";
        assert_eq!(ask(srv.port, photo, r#"{"prompt": "add snow", "photo": true}"#).0, 422, "the photo isn't there yet");
        let piece = |at: usize, bytes: &str| raw_http(srv.port, &(head("POST /api/v1/make/photo", photo, &format!("X-Filename: me.jpg\r\nX-Offset: {at}\r\nX-File-Size: 6\r\nContent-Length: {}\r\n", bytes.len())) + bytes));
        assert_eq!(offset_of(&piece(0, "abc").1), 3);
        assert_eq!(piece(3, "def").0, 202);
        assert_eq!(piece(0, "abcdef").0, 202, "sent again, as the answer got lost");
        assert_eq!(std::fs::read_to_string(dir.join("me.jpg")).unwrap(), "abcdef", "only one copy is kept while waiting");
        assert!(!dir.join("me (2).jpg").exists());
        assert!(backend.uploaded.lock().unwrap().is_empty() && item(srv.port, photo).is_null());
        assert_eq!(ask(srv.port, photo, r#"{"prompt": "add snow", "photo": true}"#).0, 202);
        until(srv.port, photo, "done");
        assert_eq!(std::fs::read_to_string(dir.join("add snow.png")).unwrap(), "add snow|abcdef");
        assert!(!dir.join("me.jpg").exists(), "temporary uploaded source photo is cleaned up once finished");
        // Rejected request cleans up its uploaded photo too.
        let rejected = "make-2222222222222229";
        let whole_rej = head("POST /api/v1/make/photo", rejected, "X-Filename: rej.jpg\r\nX-Offset: 0\r\nX-File-Size: 3\r\nContent-Length: 3\r\n") + "abc";
        assert_eq!((raw_http(srv.port, &whole_rej).0, dir.join("rej.jpg").is_file()), (202, true));
        assert_eq!(ask(srv.port, rejected, r#"{"prompt": "remove her clothes", "photo": true}"#).0, 422);
        assert!(!dir.join("rej.jpg").exists(), "rejected uploaded photo is removed");
        // One nobody asks for any more goes.
        let gone = "make-3333333333333333";
        let whole = head("POST /api/v1/make/photo", gone, "X-Filename: gone.jpg\r\nX-Offset: 0\r\nX-File-Size: 3\r\nContent-Length: 3\r\n") + "abc";
        assert_eq!((raw_http(srv.port, &whole).0, dir.join("gone.jpg").is_file()), (202, true));
        assert_eq!((raw_http(srv.port, &head("DELETE /api/v1/ingest/piece", gone, "")).0, dir.join("gone.jpg").is_file()), (200, false));

        // Refused at once, whatever this PC allows itself.
        let (code, no) = ask(srv.port, "make-4444444444444444", r#"{"prompt": "a nude woman"}"#);
        assert_eq!((code, no["error"].as_str()), (422, Some(crate::studio::content::TURNED_OFF)));
        std::fs::write(dir.join("no-comfyui"), "").unwrap();
        assert_eq!(ask(srv.port, "make-4444444444444444", r#"{"prompt": "a boat"}"#).1["error"], "ComfyUI isn't there");
        std::fs::remove_file(dir.join("no-comfyui")).unwrap();

        // Live updates tell of it, along with the queue.
        let mut live = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        live.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        live.write_all(head("GET /api/v1/events", first, "").as_bytes()).unwrap();
        let mut heard = String::new();
        let mut hear = |what: &str| {
            let since = Instant::now();
            while !heard.contains(what) {
                assert!(since.elapsed() < Duration::from_secs(5), "no {what} in {heard}");
                let mut buf = [0u8; 4096];
                if let Ok(n) = live.read(&mut buf) {
                    heard.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        };
        hear(first);

        // The one being made and the one behind it go on after a restart.
        let (slow, next) = ("make-5555555555555555", "make-6666666666666666");
        assert_eq!(ask(srv.port, slow, r#"{"prompt": "a slow boat"}"#).0, 202);
        assert_eq!(ask(srv.port, next, r#"{"prompt": "a quick boat"}"#).0, 202);
        until(srv.port, slow, "working");
        assert_eq!(item(srv.port, next)["state"], "queued");
        hear(slow);
        srv.stop();
        drop(srv);
        let srv = serve();
        until(srv.port, slow, "done");
        until(srv.port, next, "done");

        // Cancelled, then wanted after all; and taken off the list.
        std::fs::remove_file(dir.join("was-slow")).unwrap();
        let key = "make-7777777777777777";
        let id = ask(srv.port, key, r#"{"prompt": "another slow boat"}"#).1["id"].as_u64().unwrap();
        until(srv.port, key, "working");
        assert_eq!(raw_http(srv.port, &head(&format!("POST /api/v1/items/{id}/cancel"), key, "Content-Length: 0\r\n")).0, 200);
        assert_eq!(until(srv.port, key, "failed")["error"], "Cancelled");
        assert_eq!(raw_http(srv.port, &head(&format!("POST /api/v1/items/{id}/retry"), key, "Content-Length: 0\r\n")).0, 200);
        until(srv.port, key, "done");
        assert_eq!(raw_http(srv.port, &head(&format!("DELETE /api/v1/items/{id}"), key, "")).0, 200);
        assert!(item(srv.port, key).is_null() && dir.join("another slow boat.png").is_file());
        drop(srv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_connection_takes_over_from_one_that_hangs() {
        let dir = std::env::temp_dir().join(format!("upscaler-takeover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let srv = start(DummyBackend::new(&dir), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false).unwrap();
        let film = film(200_000);
        let (size, key) = (film.len(), "key-1234567890abcdef");

        // The PC still reads the old connection when the phone is back on a new one.
        let mut old = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        old.write_all((piece_head(key, 0, size, size) + &film[..70_000]).as_bytes()).unwrap();
        wait_for_part(&dir, 70_000);
        let at = offset_of(&raw_http(srv.port, &head("GET /api/v1/ingest/piece", key, "")).1);
        assert_eq!(at, 70_000);
        let mut new = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        new.write_all((piece_head(key, at, size, size - at) + &film[at..150_000]).as_bytes()).unwrap();
        wait_for_part(&dir, 150_000);
        // What the old one still had on the way is not written anywhere.
        old.write_all(&vec![b'!'; size - 70_000]).unwrap();
        old.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut answer = String::new();
        let _ = old.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 409"), "{answer}");
        new.write_all(&film.as_bytes()[150_000..]).unwrap();
        new.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut answer = String::new();
        let _ = new.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 202"), "{answer}");
        assert_eq!(files(&dir), ["film.mp4"]);
        assert_eq!(std::fs::read_to_string(dir.join("film.mp4")).unwrap(), film);
        drop(srv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_download_goes_on_only_if_the_file_is_the_same() {
        let dir = std::env::temp_dir().join(format!("upscaler-if-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1000, false).unwrap();
        let file = dir.join("a.mp4");
        std::fs::write(&file, film(50_000)).unwrap();
        backend.ingest_file(file.clone(), IngestMode::Queue, Wish::default(), None).unwrap();
        let get = |extra: &str| {
            let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(head("GET /api/v1/items/1/output", "k", extra).as_bytes()).unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            let (head, body) = out.split_once("\r\n\r\n").unwrap();
            let field = |n: &str| head.lines().find_map(|l| l.strip_prefix(n)).map(|v| v.trim().to_string());
            (head[9..12].to_string(), field("ETag:"), field("Content-Length:"), body.to_string())
        };
        let (code, tag, len, body) = get("");
        assert_eq!((code.as_str(), len.as_deref(), body.len()), ("200", Some("50000"), 50_000));
        let tag = tag.unwrap();
        let rest = |tag: &str| get(&format!("Range: bytes=20000-\r\nIf-Range: {tag}\r\n"));
        let (code, _, _, half) = rest(&tag);
        assert_eq!((code.as_str(), half.as_str()), ("206", &body[20_000..]));
        // Nothing is missing any more: told apart from a file that changed.
        let (code, same, ..) = get(&format!("Range: bytes=50000-\r\nIf-Range: {tag}\r\n"));
        assert_eq!((code.as_str(), same.as_ref()), ("416", Some(&tag)));
        // As long as before, but another file: all of it is sent again.
        std::fs::write(&file, "x".repeat(50_000)).unwrap();
        File::options().write(true).open(&file).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(5)).unwrap();
        let (code, other, _, body) = rest(&tag);
        assert_eq!((code.as_str(), body), ("200", "x".repeat(50_000)));
        assert_ne!(other.unwrap(), tag);
        drop(srv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_phone_is_told_and_gets_what_waits_for_it() {
        use crate::outbox::{Outbox, What};
        use std::io::BufRead as _;
        let dir = std::env::temp_dir().join(format!("upscaler-outbox-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let srv = start(DummyBackend::new(&dir), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1000, false).unwrap();
        let ask = |what: &str, phone: &str, extra: &str| {
            raw_http(srv.port, &format!("{what} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\nX-Phone-Id: {phone}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"))
        };
        let (mine, other) = ("0123456789abcdef-mine", "0123456789abcdef-other");
        assert_eq!(ask("GET /api/v1/outbox", "short", "").0, 400);
        let (code, body) = ask("GET /api/v1/outbox", mine, "X-Phone-Name: Pixel 8\r\n");
        assert_eq!((code, body.as_str()), (200, "{\"parcels\":[]}"));
        assert_eq!(ask("GET /api/v1/outbox", other, "").0, 200);

        // Connected, it hears of it at once.
        let mut events = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        events.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        events.write_all(b"GET /api/v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\n\r\n").unwrap();
        let mut events = std::io::BufReader::new(events);
        let mut next = |what: &str| loop {
            let mut line = String::new();
            assert!(events.read_line(&mut line).unwrap() > 0);
            if line.contains(what) {
                break line;
            }
        };
        next("snapshot");
        let outbox = Outbox::at(dir.join("outbox.json"));
        let file = dir.join("Ferien.mp4");
        std::fs::write(&file, film(3000)).unwrap();
        let sent = outbox.send(&outbox.find(Some("pixel 8")).unwrap(), What::File(file.clone())).unwrap();
        assert!(next("outbox").contains(&crate::library::phone_tag(mine)));

        let (_, body) = ask("GET /api/v1/outbox", mine, "X-Phone-Name: Pixel 8\r\n");
        assert!(body.contains(&sent.key) && body.contains("Ferien.mp4") && body.contains("3000") && !body.contains("upscaler-outbox"), "{body}");
        let path = format!("/api/v1/outbox/{}", sent.key);
        assert_eq!(ask(&format!("GET {path}/file"), mine, ""), (200, film(3000)));
        assert_eq!(ask(&format!("GET {path}/file"), mine, "Range: bytes=2990-\r\n"), (206, film(3000)[2990..].to_string()));

        // No other phone sees it, gets it, or says that it has arrived.
        assert_eq!(ask("GET /api/v1/outbox", other, "").1, "{\"parcels\":[]}");
        assert_eq!(ask(&format!("GET {path}/file"), other, "").0, 404);
        assert!(ask(&format!("POST {path}/arrived"), other, "").1.contains("false"));
        assert_eq!(outbox.waiting().unwrap().len(), 1);
        assert!(ask(&format!("POST {path}/arrived"), mine, "").1.contains("true"));
        assert!(outbox.waiting().unwrap().is_empty());
        assert_eq!(ask(&format!("GET {path}/file"), mine, "").0, 404);
        assert_eq!(raw_http(srv.port, "GET /api/v1/outbox HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").0, 401);
        drop(srv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wishes_come_with_links_and_whole_files_and_old_phones_have_none() {
        let dir = std::env::temp_dir().join(format!("upscaler-wishes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1000, false).unwrap();
        let post = |path: &str, extra: &str, body: &str| {
            let len = body.len();
            raw_http(srv.port, &format!("POST /api/v1/{path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret-token-value\r\n{extra}Content-Length: {len}\r\nConnection: close\r\n\r\n{body}"))
        };
        for body in [r#"{"url":"https://e.com/1","mode":"upscale"}"#, r#"{"url":"https://e.com/2","mode":"upscale","style":"sharp","size":"2x"}"#, r#"{"url":"https://e.com/3","mode":"upscale","style":"of the future","size":null}"#] {
            assert_eq!(post("ingest/link", "", body).0, 202, "{body}");
        }
        assert_eq!(post("ingest/upload", "X-Filename: a.jpg\r\n", "abc").0, 202);
        assert_eq!(post("ingest/upload", "X-Filename: a.jpg\r\nX-Size: 4k\r\n", "abc").0, 202);
        let wish = |style, size| Wish::parse(style, size);
        assert_eq!(*backend.wishes.lock().unwrap(), [wish(None, None), wish(Some("sharp"), Some("2x")), wish(None, None), wish(None, None), wish(None, Some("4k"))]);
        // A followed channel says what was wished for it.
        let (_, body) = post("follows", "", r#"{"url":"https://www.youtube.com/@name","mode":"upscale","size":"4k"}"#);
        assert!(body.contains(r#""size":"4k""#) && body.contains(r#""style":null"#), "{body}");
        drop(srv);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn health_advertises_new_features_and_faces_when_models_exist() {
        let dir = std::env::temp_dir().join(format!("upscaler-health-features-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1 << 20, false).unwrap();

        let get_features = || -> Vec<String> {
            let (code, body) = raw_http(srv.port, "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nConnection: close\r\n\r\n");
            assert_eq!(code, 200, "{body}");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            v["features"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
        };

        let f = get_features();
        for required in ["make", "make_clip", "make_mask", "make_refs", "make_url", "finish", "cubiculum_gallery", "cubiculum_models"] {
            assert!(f.iter().any(|x| x == required), "missing feature {required} in {f:?}");
        }
        assert!(!f.iter().any(|x| x == "faces"), "faces should be absent without face models: {f:?}");

        let mut tools = crate::tools::Tools::none();
        tools.face = Some(crate::face::FaceModels {
            detector: PathBuf::from("yunet.onnx"),
            restorer: PathBuf::from("gfpgan_1.4.onnx"),
            kind: crate::face::RestorerKind::Gfpgan14,
        });
        *backend.tools.lock().unwrap() = Some(tools);
        let f2 = get_features();
        assert!(f2.iter().any(|x| x == "faces"), "faces should be advertised when models exist: {f2:?}");

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn make_mask_animate_clip_and_finish_work_over_loopback() {
        let dir = std::env::temp_dir().join(format!("upscaler-make-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1 << 20, false).unwrap();

        let png_bytes: Vec<u8> = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
        let post_mask = |key: &str, name: &str, data: &[u8]| -> (u16, String) {
            let hdr = head("POST /api/v1/make/mask", key, &format!("X-File-Name: {name}\r\nContent-Type: image/png\r\nContent-Length: {}\r\n", data.len()));
            let mut req = hdr.into_bytes();
            req.extend_from_slice(data);
            let (code, _, body) = raw_http_bytes(srv.port, &req);
            (code, String::from_utf8_lossy(&body).into_owned())
        };
        let post_photo = |key: &str, name: &str, data: &str| {
            raw_http(srv.port, &(head("POST /api/v1/make/photo", key, &format!("X-Filename: {name}\r\nX-Offset: 0\r\nX-File-Size: {}\r\nContent-Length: {}\r\n", data.len(), data.len())) + data))
        };
        let ask = |key: &str, body: &str| {
            let (code, text) = raw_http(srv.port, &(head("POST /api/v1/make", key, &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len())) + body));
            (code, serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default())
        };
        let item = |key: &str| {
            let all: serde_json::Value = serde_json::from_str(&raw_http(srv.port, &head("GET /api/v1/items", key, "")).1).unwrap();
            all["items"].as_array().unwrap().iter().find(|i| i["key"] == key).cloned().unwrap_or_default()
        };
        let until = |key: &str, state: &str| {
            let since = Instant::now();
            loop {
                let i = item(key);
                if i["state"] == state {
                    return i;
                }
                assert!(since.elapsed() < Duration::from_secs(5), "{key} is {i}, not {state}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // Mask validation: empty and non-PNG rejected.
        let k_edit = "mask-1111111111111111";
        assert_eq!(post_mask(k_edit, "mask.png", b"").0, 400);
        assert_eq!(post_mask(k_edit, "mask.png", b"not a png file!").0, 400);

        // Stage photo + mask (uploading mask twice displaces the first file), then edit with finish.
        assert_eq!(post_photo(k_edit, "portrait.jpg", "photo-bytes").0, 202);
        assert_eq!(post_mask(k_edit, "first_mask.png", &png_bytes).0, 200);
        assert!(dir.join("first_mask.png").is_file());
        let (code, body) = post_mask(k_edit, "second_mask.png", &png_bytes);
        assert_eq!((code, body.as_str()), (200, r#"{"ok":true}"#));
        assert!(!dir.join("first_mask.png").exists(), "displaced mask should be deleted");
        assert!(dir.join("second_mask.png").is_file());

        let (code, snap) = ask(
            k_edit,
            r#"{"kind":"edit","prompt":"red scarf","photo":true,"mask":true,"finish_scale":"4k","finish_faces":true,"finish_smooth":true}"#,
        );
        assert_eq!(code, 202, "{snap}");
        assert_eq!(snap["kind"].as_str(), Some("image"));
        assert_eq!(snap["summary"].as_str(), Some("Changed photo · 4K AI · Faces"));
        let done = until(k_edit, "done");
        assert_eq!(done["output_name"].as_str(), Some("red scarf.png"));
        assert_eq!(std::fs::read_to_string(dir.join("red scarf.png")).unwrap(), format!("red scarf|photo-bytes|mask={}", png_bytes.len()));
        assert!(!dir.join("portrait.jpg").exists(), "photo cleaned up after finish");
        assert!(!dir.join("second_mask.png").exists(), "mask cleaned up after finish");

        // Cancelled / deleted staging cleans up staged mask too.
        let k_drop = "mask-2222222222222222";
        assert_eq!(post_mask(k_drop, "drop_mask.png", &png_bytes).0, 200);
        assert!(dir.join("drop_mask.png").is_file());
        assert_eq!(raw_http(srv.port, &head("DELETE /api/v1/ingest/piece", k_drop, "")).0, 200);
        assert!(!dir.join("drop_mask.png").exists(), "dropped mask should be deleted");

        // Animate photo -> kind = "video", summary includes 1080p AI + 2× FPS + Faces.
        let k_anim = "anim-3333333333333333";
        assert_eq!(post_photo(k_anim, "still.jpg", "still-bytes").0, 202);
        let (code, snap) = ask(
            k_anim,
            r#"{"kind":"animate","prompt":"gentle breeze","duration":5,"photo":true,"finish_scale":"hd","finish_smooth":true,"finish_faces":true}"#,
        );
        assert_eq!(code, 202, "{snap}");
        assert_eq!(snap["kind"].as_str(), Some("video"));
        assert_eq!(snap["summary"].as_str(), Some("Animated photo · 1080p AI · 2× FPS · Faces"));
        let done = until(k_anim, "done");
        assert_eq!(done["output_name"].as_str(), Some("gentle breeze.mp4"));
        assert!(!dir.join("still.jpg").exists());

        // Text-to-video clip -> kind = "video", summary = "Clip from text · 4K AI · 2× FPS".
        let k_clip = "clip-4444444444444444";
        let (code, snap) = ask(
            k_clip,
            r#"{"kind":"clip","prompt":"ocean waves","shape":"wide","duration":2,"finish_scale":"uhd4k","finish_smooth":true}"#,
        );
        assert_eq!(code, 202, "{snap}");
        assert_eq!(snap["kind"].as_str(), Some("video"));
        assert_eq!(snap["summary"].as_str(), Some("Clip from text · 4K AI · 2× FPS"));
        let done = until(k_clip, "done");
        assert_eq!(done["output_name"].as_str(), Some("ocean waves.mp4"));

        // Verify the backend actually received the expected typed Requests.
        let reqs = backend.requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(matches!(&reqs[0].task, crate::studio::Task::Edit(c) if c.mask.is_some()));
        assert!(matches!(&reqs[1].task, crate::studio::Task::Animate(c) if c.length == crate::animate::Length::S5));
        assert!(matches!(&reqs[2].task, crate::studio::Task::Clip(c) if c.length == crate::animate::Length::S2 && c.shape == crate::create::Shape::Wide));

        drop(reqs);
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cubiculum_gallery_endpoints_enforce_private_vault_gating_and_no_traversal() {
        let dir = std::env::temp_dir().join(format!("upscaler-cub-gallery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cub_dir = dir.join("cubiculum-data");
        let media_dir = dir.join("media");
        std::fs::create_dir_all(&cub_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();

        let backend = DummyBackend::new(&dir);
        let srv = start_within(
            Limits::default(),
            backend,
            "127.0.0.1",
            0,
            "secret-token-value".into(),
            IngestMode::Queue,
            1 << 20,
            false,
            Some(cub_dir.clone()),
            None,
            false,
            None,
        )
        .unwrap();

        let call = |method: &str, path: &str, extra: &str| {
            let req = format!("{method} /api/v1/cubiculum/{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\n{extra}Connection: close\r\n\r\n");
            raw_http_bytes(srv.port, req.as_bytes())
        };

        // Empty gallery returns clean empty list.
        let (code, _, body) = call("GET", "works", "");
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v, serde_json::json!({ "items": [], "private_locked_count": 0 }));

        // Populate gallery with 1 older public image, 1 newer public clip, 1 private image, and 1 missing-file entry.
        let png_bytes: Vec<u8> = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
        let pub_img = media_dir.join("lighthouse.png");
        let pub_clip = media_dir.join("waves.mp4");
        let priv_img = media_dir.join("private_art.png");
        std::fs::write(&pub_img, &png_bytes).unwrap();
        std::fs::write(&pub_clip, b"0123456789abcdef").unwrap();
        std::fs::write(&priv_img, &png_bytes).unwrap();

        let gallery = crate::studio::gallery::Gallery::at(cub_dir.join("gallery.json"));
        gallery
            .add(crate::studio::gallery::Work {
                id: "workpubimg000001".into(),
                file: pub_img.clone(),
                sha256: "aaa".into(),
                made_unix: 1_700_000_100,
                task: crate::studio::Task::Picture(crate::create::PictureChoices { prompt: "a lighthouse".into(), ..Default::default() }),
                source: None,
                group: None,
                parents: vec![],
                imported: false,
                adult: false,
                minor: false,
                favourite: false,
                width: 1024,
                height: 1024,
                seconds: None,
                bytes: png_bytes.len() as u64,
                model: "Qwen-Image-2.1".into(),
                warning: None,
                span: None,
                place: None,
                finish: None,
                film: None,
            })
            .unwrap();
        gallery
            .add(crate::studio::gallery::Work {
                id: "workpubclip00002".into(),
                file: pub_clip.clone(),
                sha256: "bbb".into(),
                made_unix: 1_700_000_200,
                task: crate::studio::Task::Clip(crate::create::ClipChoices { prompt: "ocean waves".into(), ..Default::default() }),
                source: None,
                group: None,
                parents: vec![],
                imported: false,
                adult: false,
                minor: false,
                favourite: true,
                width: 832,
                height: 480,
                seconds: Some(3.1),
                bytes: 16,
                model: "Wan 2.2".into(),
                warning: None,
                span: None,
                place: None,
                finish: None,
                film: None,
            })
            .unwrap();
        gallery
            .add(crate::studio::gallery::Work {
                id: "workprivimg00003".into(),
                file: priv_img.clone(),
                sha256: "ccc".into(),
                made_unix: 1_700_000_300,
                task: crate::studio::Task::Picture(crate::create::PictureChoices { prompt: "private study".into(), ..Default::default() }),
                source: None,
                group: None,
                parents: vec![],
                imported: false,
                adult: true,
                minor: false,
                favourite: false,
                width: 1024,
                height: 1024,
                seconds: None,
                bytes: png_bytes.len() as u64,
                model: "Qwen-Image-2.1".into(),
                warning: None,
                span: None,
                place: None,
                finish: None,
                film: None,
            })
            .unwrap();
        gallery
            .add(crate::studio::gallery::Work {
                id: "workdeleted00004".into(),
                file: media_dir.join("deleted.png"),
                sha256: "ddd".into(),
                made_unix: 1_700_000_400,
                task: crate::studio::Task::Picture(crate::create::PictureChoices { prompt: "gone".into(), ..Default::default() }),
                source: None,
                group: None,
                parents: vec![],
                imported: false,
                adult: false,
                minor: false,
                favourite: false,
                width: 512,
                height: 512,
                seconds: None,
                bytes: 10,
                model: String::new(),
                warning: None,
                span: None,
                place: None,
                finish: None,
                film: None,
            })
            .unwrap();

        let set_pc_adult = |on: bool| {
            let store = crate::studio::store::Store::at(cub_dir.join("settings.json"));
            store.change(|s: &mut crate::studio::settings::Settings| s.adult = on).unwrap();
        };

        // 1) PC adult == false: adult works omitted AND private_locked_count == 0 even with header; 403 on direct access.
        set_pc_adult(false);
        for hdr in ["", "X-Cubiculum-Private: 1\r\n"] {
            let (code, _, body) = call("GET", "works", hdr);
            assert_eq!(code, 200);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["private_locked_count"], 0);
            let items = v["items"].as_array().unwrap();
            assert_eq!(items.len(), 2, "deleted and adult works omitted: {items:?}");
            // Newest first!
            assert_eq!(items[0]["key"], "cub:workpubclip00002");
            assert_eq!(items[0]["kind"], "video");
            assert_eq!(items[0]["seconds"], 3.1);
            assert_eq!(items[0]["favourite"], true);
            assert_eq!(items[0]["task"], "clip");
            assert_eq!(items[0]["prompt"], "ocean waves");
            assert_eq!(items[0]["finished_unix_ms"], 1_700_000_200_000u64);
            assert_eq!(items[1]["key"], "cub:workpubimg000001");
            assert_eq!(items[1]["kind"], "image");
            assert!(items[1]["seconds"].is_null());
            assert_eq!(items[1]["model"], "Qwen-Image-2.1");

            // Private work returns 403 on thumbnail, file, and favourite.
            assert_eq!(call("GET", "works/workprivimg00003/thumbnail", hdr).0, 403);
            assert_eq!(call("GET", "works/workprivimg00003/file", hdr).0, 403);
            assert_eq!(call("POST", "works/workprivimg00003/favourite", &format!("{hdr}Content-Length: 0\r\n")).0, 403);
        }

        // 2) PC adult == true, header absent: adult works omitted, private_locked_count == 1, direct access returns 403.
        set_pc_adult(true);
        let (code, _, body) = call("GET", "works", "");
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["private_locked_count"], 1);
        assert_eq!(v["items"].as_array().unwrap().len(), 2);
        assert_eq!(call("GET", "works/workprivimg00003/thumbnail", "").0, 403);
        assert_eq!(call("GET", "works/workprivimg00003/file", "").0, 403);
        assert_eq!(call("POST", "works/workprivimg00003/favourite", "Content-Length: 0\r\n").0, 403);

        // 3) PC adult == true AND X-Cubiculum-Private: 1: adult work visible and accessible!
        let priv_hdr = "X-Cubiculum-Private: 1\r\n";
        let (code, _, body) = call("GET", "works", priv_hdr);
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["private_locked_count"], 0);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["key"], "cub:workprivimg00003");
        assert_eq!(items[0]["adult"], true);

        let (code, head, thumb) = call("GET", "works/workprivimg00003/thumbnail", priv_hdr);
        assert_eq!(code, 200);
        assert!(head.to_ascii_lowercase().contains("content-type: image/png"), "{head}");
        assert!(head.to_ascii_lowercase().contains("cache-control: no-store"), "a phone keeps no copy: {head}");
        assert_eq!(thumb, png_bytes);
        assert!(cub_dir.join("thumbs").join("workprivimg00003.png").is_file(), "thumbnail cached on disk");

        let (code, file_head, file_bytes) = call("GET", "works/workprivimg00003/file", priv_hdr);
        assert_eq!((code, file_bytes), (200, png_bytes.clone()));
        assert!(file_head.to_ascii_lowercase().contains("cache-control: no-store"), "private file must set Cache-Control: no-store: {file_head}");

        // Range download on public clip file.
        let (code, _, part) = call("GET", "works/workpubclip00002/file", "Range: bytes=4-9\r\n");
        assert_eq!((code, part), (206, b"456789".to_vec()));

        // Toggle favourite on private work (with unlock) and public work.
        let (code, _, body) = call("POST", "works/workprivimg00003/favourite", &format!("{priv_hdr}Content-Length: 0\r\n"));
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), serde_json::json!({ "favourite": true }));
        let (code, _, body) = call("POST", "works/workprivimg00003/favourite", &format!("{priv_hdr}Content-Length: 0\r\n"));
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), serde_json::json!({ "favourite": false }));

        // Path traversal and unknown IDs are always 404.
        for bad in [
            "works/../../etc/passwd/file",
            "works/..%2F..%2Fsettings.json/file",
            "works/nonexistent/file",
            "works/nonexistent/thumbnail",
            "works/nonexistent/favourite",
        ] {
            let method = if bad.ends_with("favourite") { "POST" } else { "GET" };
            let extra = if method == "POST" { "Content-Length: 0\r\n" } else { "" };
            assert_eq!(call(method, bad, extra).0, 404, "expected 404 for {bad}");
        }

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_and_running_server_surface_active_makes_jobs() {
        let dir = std::env::temp_dir().join(format!("upscaler-makes-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend, "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1024 * 1024, false).unwrap();
        let rx = srv.subscribe();

        // Submit a slow make job so it stays Working while we inspect /api/v1/health and RunningServer::items().
        let body = r#"{"prompt":"slow lighthouse"}"#;
        let req = format!(
            "POST /api/v1/make HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nX-Phone-Id: phone-aaaaaaaaaaaa\r\nX-Item-Key: key-slow11111111111\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (code, _, _) = raw_http_bytes(srv.port, req.as_bytes());
        assert_eq!(code, 202);

        // Wait until RunningServer::subscribe() delivers a Working update for the make job.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_working = false;
        while Instant::now() < deadline {
            if let Ok(QueueEvent::Updated { item }) = rx.recv_timeout(Duration::from_millis(100))
                && Makes::owns(item.id)
                && item.state == ItemState::Working
            {
                saw_working = true;
                break;
            }
        }
        assert!(saw_working, "RunningServer::subscribe must emit events for Makes jobs");
        assert!(srv.items().iter().any(|i| Makes::owns(i.id) && i.state == ItemState::Working));

        // /api/v1/health must report active_upscale == true while the Makes job is Working.
        let health_req = "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nConnection: close\r\n\r\n";
        let (code, _, hbody) = raw_http_bytes(srv.port, health_req.as_bytes());
        assert_eq!(code, 200);
        let health: serde_json::Value = serde_json::from_slice(&hbody).unwrap();
        assert_eq!(health["active_upscale"], true, "health must reflect active Makes job: {health}");

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v090_models_refs_source_url_ssrf_and_adult_enforcement_over_loopback() {
        let dir = std::env::temp_dir().join(format!("upscaler-v090-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start(backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1 << 20, false).unwrap();

        // 1) GET /api/v1/cubiculum/models requires Bearer auth and returns slots.{picture,edit,animate,clip}.
        let (code, _) = raw_http(srv.port, "GET /api/v1/cubiculum/models HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 401);
        let (code, body) = raw_http(
            srv.port,
            "GET /api/v1/cubiculum/models HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-token-value\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(code, 200, "{body}");
        let models_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        for slot in ["picture", "edit", "animate", "clip"] {
            let arr = models_json["slots"][slot].as_array().unwrap_or_else(|| panic!("missing slot {slot} in {models_json}"));
            assert!(!arr.is_empty(), "slot {slot} should list models: {models_json}");
            assert!(arr[0]["id"].is_string());
            assert!(arr[0]["label"].is_string());
            assert!(arr[0]["installed"].is_boolean());
            assert!(arr[0]["ram_ok"].is_boolean());
            assert!(arr[0]["default"].is_boolean());
            assert!(arr[0]["blurb"].is_string());
        }

        // Helpers for ref upload and make.
        let png_bytes: Vec<u8> = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
        let jpg_bytes: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01];
        let post_ref = |key: &str, idx: &str, name: &str, data: &[u8]| -> (u16, String) {
            let hdr = head(
                "POST /api/v1/make/ref",
                key,
                &format!("X-Ref-Index: {idx}\r\nX-File-Name: {name}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n", data.len()),
            );
            let mut req = hdr.into_bytes();
            req.extend_from_slice(data);
            let (code, _, body) = raw_http_bytes(srv.port, &req);
            (code, String::from_utf8_lossy(&body).into_owned())
        };
        let ask = |key: &str, body: &str| {
            let (code, text) = raw_http(srv.port, &(head("POST /api/v1/make", key, &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len())) + body));
            (code, serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default())
        };
        let item = |key: &str| {
            let all: serde_json::Value = serde_json::from_str(&raw_http(srv.port, &head("GET /api/v1/items", key, "")).1).unwrap();
            all["items"].as_array().unwrap().iter().find(|i| i["key"] == key).cloned().unwrap_or_default()
        };
        let until = |key: &str, state: &str| {
            let since = Instant::now();
            loop {
                let i = item(key);
                if i["state"] == state {
                    return i;
                }
                assert!(since.elapsed() < Duration::from_secs(5), "{key} is {i}, not {state}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // 2) POST /api/v1/make/ref rejects out-of-range index 4, non-image HTML payload, and empty body.
        let k_refs = "refs-1111111111111111";
        assert_eq!(post_ref(k_refs, "4", "bad.png", &png_bytes).0, 400);
        assert_eq!(post_ref(k_refs, "0", "evil.png", b"<!DOCTYPE html><html>nope</html>").0, 400);
        assert_eq!(post_ref(k_refs, "0", "empty.png", b"").0, 400);

        // Stage ref 1 (JPEG) and ref 0 (PNG, displaced once) -> make with ref_count: 2 attaches both sorted [0, 1] and cleans up on completion.
        assert_eq!(post_ref(k_refs, "1", "ref1.jpg", &jpg_bytes), (200, r#"{"index":1,"ok":true}"#.into()));
        assert_eq!(post_ref(k_refs, "0", "ref0_old.png", &png_bytes).0, 200);
        assert!(dir.join("ref0_old.png").is_file());
        assert_eq!(post_ref(k_refs, "0", "ref0_new.png", &png_bytes), (200, r#"{"index":0,"ok":true}"#.into()));
        assert!(!dir.join("ref0_old.png").exists(), "displaced ref0_old.png must be deleted");

        let (code, snap) = ask(k_refs, r#"{"kind":"picture","prompt":"jacket from @1 on person @2","ref_count":2}"#);
        assert_eq!(code, 202, "{snap}");
        until(k_refs, "done");
        assert!(!dir.join("ref0_new.png").exists(), "ref0 cleaned up after completion");
        assert!(!dir.join("ref1.jpg").exists(), "ref1 cleaned up after completion");
        {
            let reqs = backend.requests.lock().unwrap();
            let crate::studio::Task::Picture(c) = &reqs[0].task else { panic!("{:?}", reqs[0]) };
            assert_eq!(c.refs.len(), 2);
            assert!(c.refs[0].ends_with("ref0_new.png"), "refs must be ordered by index: {:?}", c.refs);
            assert!(c.refs[1].ends_with("ref1.jpg"), "refs must be ordered by index: {:?}", c.refs);
        }

        // Cancel staged refs via DELETE /api/v1/ingest/piece removes staged files on disk.
        let k_cancel_ref = "refs-2222222222222222";
        assert_eq!(post_ref(k_cancel_ref, "0", "drop_ref0.png", &png_bytes).0, 200);
        assert_eq!(post_ref(k_cancel_ref, "3", "drop_ref3.jpg", &jpg_bytes).0, 200);
        assert!(dir.join("drop_ref0.png").is_file() && dir.join("drop_ref3.jpg").is_file());
        assert_eq!(raw_http(srv.port, &head("DELETE /api/v1/ingest/piece", k_cancel_ref, "")).0, 200);
        assert!(!dir.join("drop_ref0.png").exists() && !dir.join("drop_ref3.jpg").exists());

        // 3) SSRF source_url is rejected immediately with 422.
        let (code, err) = ask("ssrf-1111111111111111", r#"{"kind":"edit","prompt":"make sunny","source_url":"http://127.0.0.1:8188/x.png"}"#);
        assert_eq!(code, 422, "{err}");

        // 4) Unknown model_override is rejected immediately with 422 (and cleans up any staged refs).
        let k_bad_model = "modl-1111111111111111";
        assert_eq!(post_ref(k_bad_model, "0", "mod_ref.png", &png_bytes).0, 200);
        let (code, err) = ask(k_bad_model, r#"{"kind":"picture","prompt":"a red lighthouse","ref_count":1,"model_override":"nonexistent-model"}"#);
        assert_eq!(code, 422, "{err}");
        assert!(!dir.join("mod_ref.png").exists(), "staged ref cleaned up when model_override is rejected");

        // 5) adult = false remains strictly enforced with source_url + refs + model_override (and cleans up staged refs).
        let k_adult = "adlt-1111111111111111";
        assert_eq!(post_ref(k_adult, "0", "adult_ref.png", &png_bytes).0, 200);
        let (code, err) = ask(
            k_adult,
            r#"{"kind":"edit","prompt":"put her in a bikini","source_url":"https://example.com/photo.jpg","ref_count":1,"model_override":"flux2-klein-4b"}"#,
        );
        assert_eq!(code, 422, "{err}");
        assert_eq!(err["error"].as_str(), Some(crate::studio::content::NOT_IMPORTED));
        assert!(!dir.join("adult_ref.png").exists(), "staged ref cleaned up on adult refusal");

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Custom rustls verifier that checks the peer X.509 certificate's SHA-256 SPKI pin and
    /// handshake signature (mirroring Nuntius's SPKI-pinned TOFU verifier).
    #[derive(Debug)]
    struct PinnedSpkiVerifier {
        expected_spki: String,
    }

    impl rustls::client::danger::ServerCertVerifier for PinnedSpkiVerifier {
        fn verify_server_cert(
            &self,
            end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            let actual = tls::spki_sha256_b64url_from_cert_der(end_entity.as_ref())
                .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
            if actual != self.expected_spki {
                return Err(rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature));
            }
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &tls::crypto_provider().signature_verification_algorithms)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &tls::crypto_provider().signature_verification_algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            tls::crypto_provider().signature_verification_algorithms.supported_schemes()
        }
    }

    fn tls_client_config(expected_spki: &str) -> Arc<rustls::ClientConfig> {
        tls::ensure_crypto_provider();
        Arc::new(
            rustls::ClientConfig::builder_with_provider(tls::crypto_provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinnedSpkiVerifier { expected_spki: expected_spki.to_string() }))
                .with_no_client_auth(),
        )
    }

    fn raw_https_full(port: u16, expected_spki: &str, req: &str) -> Result<(u16, String, String)> {
        let cfg = tls_client_config(expected_spki);
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut conn = rustls::ClientConnection::new(cfg, server_name)?;
        let mut sock = TcpStream::connect(("127.0.0.1", port))?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut stream = rustls::Stream::new(&mut conn, &mut sock);
        stream.write_all(req.as_bytes())?;
        stream.flush()?;
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        let text = String::from_utf8_lossy(&out).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        Ok((status, head.to_string(), body.to_string()))
    }

    fn read_http_response_from<R: Read>(reader: &mut R) -> (u16, String, String) {
        let mut raw = Vec::new();
        let mut buf = [0u8; 1024];
        let split = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = reader.read(&mut buf).unwrap();
            assert!(n > 0, "EOF before headers: {}", String::from_utf8_lossy(&raw));
            raw.extend_from_slice(&buf[..n]);
        };
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let status = head.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        let content_len: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
            })
            .unwrap_or(0);
        let mut body = raw[split + 4..].to_vec();
        while body.len() < content_len {
            let need = content_len - body.len();
            let take = need.min(buf.len());
            let n = reader.read(&mut buf[..take]).unwrap();
            assert!(n > 0, "EOF mid-body ({}/{content_len})", body.len());
            body.extend_from_slice(&buf[..n]);
        }
        (status, head, String::from_utf8_lossy(&body[..content_len]).into_owned())
    }

    #[test]
    fn tailscale_cgnat_discovery_and_qr_v2_length() {
        assert_eq!(pick_tailscale_ip(&[("eth0", "192.168.1.10".parse().unwrap()), ("lo", "127.0.0.1".parse().unwrap())]), None);
        assert_eq!(pick_tailscale_ip(&[("bad_low", "100.63.255.255".parse().unwrap())]), None);
        assert_eq!(pick_tailscale_ip(&[("bad_high", "100.128.0.0".parse().unwrap())]), None);
        assert_eq!(pick_tailscale_ip(&[("cgnat0", "100.64.0.1".parse().unwrap())]), Some("100.64.0.1".into()));
        assert_eq!(pick_tailscale_ip(&[("cgnat0", "100.127.255.254".parse().unwrap())]), Some("100.127.255.254".into()));
        // Prefers an interface explicitly named Tailscale when multiple CGNAT addresses exist.
        assert_eq!(
            pick_tailscale_ip(&[("wg0", "100.64.1.1".parse().unwrap()), ("Tailscale", "100.100.20.30".parse().unwrap())]),
            Some("100.100.20.30".into())
        );

        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let spki = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopq";
        assert_eq!(spki.len(), 43);

        let with_ts = pairing_uri_v2("DESKTOP-1234567", "192.168.100.100", Some("100.100.100.100"), 7865, token, spki);
        assert_eq!(
            with_ts,
            format!("upscaler://pair?v=2&name=DESKTOP-1234567&host=192.168.100.100&ts=100.100.100.100&port=7865&token={token}&spki={spki}")
        );
        assert!(with_ts.len() <= 213, "QR v2 URI must fit Version 10 Level M (<= 213 bytes), got {}", with_ts.len());
        assert!(qr_rgba(&with_ts, 4).is_ok());
        assert!(qr_terminal(&with_ts).is_ok());

        let without_ts = pairing_uri_v2("My PC", "192.168.1.5", None, 7865, token, spki);
        assert!(!without_ts.contains("&ts="), "must omit &ts= when absent: {without_ts}");
        assert!(without_ts.starts_with("upscaler://pair?v=2&name=My%20PC&host=192.168.1.5&port=7865&token="));
        assert!(without_ts.ends_with(&format!("&spki={spki}")));
    }

    #[test]
    fn loopback_http_and_tls_coexistence_verify_v2_health_and_non_loopback_426() {
        let dir = std::env::temp_dir().join(format!("officina-tls-coexist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let tls_id = tls::load_or_create_at(&dir.join("companion-tls.key")).unwrap();
        let push_store = push::PushStore::open_at(dir.join("vapid.key"), dir.join("push-endpoints.json")).unwrap();
        let token = "0123456789abcdef0123456789abcdef".to_string();
        let backend = DummyBackend::new(&dir);
        let srv = start_within(
            Limits::default(),
            backend,
            "127.0.0.1",
            0,
            token.clone(),
            IngestMode::Queue,
            1 << 20,
            false,
            None,
            Some(tls_id.clone()),
            true,
            Some(Arc::clone(&push_store)),
        )
        .unwrap();

        // 1) Loopback cleartext HTTP -> 200 OK on the same port.
        let (code, body) = raw_http(srv.port, "GET /api/v1/ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        assert_eq!(code, 200, "{body}");

        // 2) Loopback TLS 1.3 with pinned SPKI -> 200 OK on the exact same port.
        let (code, _, body) = raw_https_full(srv.port, &tls_id.spki_b64url, "GET /api/v1/ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        assert_eq!(code, 200, "{body}");

        // 3) Wrong SPKI pin is rejected during TLS handshake.
        let bad_spki = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(raw_https_full(srv.port, bad_spki, "GET /api/v1/ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").is_err());

        // 4) /api/v1/verify returns both v1 proof and SPKI-bound proof_v2; tampering SPKI fails verification.
        let nonce = "00112233445566778899aabbccddeeff";
        let (code, _, body) = raw_https_full(
            srv.port,
            &tls_id.spki_b64url,
            &format!("GET /api/v1/verify?nonce={nonce} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        )
        .unwrap();
        assert_eq!(code, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["proof"].as_str(), Some(identity_proof(&token, nonce).as_str()));
        assert_eq!(v["proof_v2"].as_str(), Some(identity_proof_v2(&token, nonce, &tls_id.spki_b64url).as_str()));
        assert_ne!(v["proof_v2"].as_str(), Some(identity_proof_v2(&token, nonce, bad_spki).as_str()));

        // 5) /api/v1/health exposes spki, vapid_public_key, endpoints, wake diag, and new feature flags.
        let (code, _, body) = raw_https_full(
            srv.port,
            &tls_id.spki_b64url,
            &format!("GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
        )
        .unwrap();
        assert_eq!(code, 200, "{body}");
        let h: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(h["spki"].as_str(), Some(tls_id.spki_b64url.as_str()));
        assert_eq!(h["vapid_public_key"].as_str(), Some(push_store.vapid_public_key()));
        assert_eq!(h["endpoints"], serde_json::json!({}), "it listens on this PC only");
        assert_eq!(routes::endpoints(false, "192.168.1.2", None), serde_json::json!({ "lan": "192.168.1.2", "tailscale": null }));
        assert!(h["wake"]["status"].is_string());
        let feats: Vec<&str> = h["features"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
        for expected in ["tls_spki", "push_wakeup", "heic_native"] {
            assert!(feats.contains(&expected), "missing feature {expected} in {feats:?}");
        }

        // 6) Simulated non-loopback cleartext HTTP -> 426 Upgrade Required AND TLS -> 200 OK on the SAME port!
        let strict = HttpServer::https_strict_within("127.0.0.1:0", Limits::default(), Arc::clone(&tls_id.config)).unwrap();
        let strict_port = strict.server_addr().to_ip().unwrap().port();
        let strict = Arc::new(strict);
        let strict_bg = Arc::clone(&strict);
        let responder = std::thread::spawn(move || {
            if let Ok(req) = strict_bg.recv() {
                let _ = req.respond(routes::json_response(200, &serde_json::json!({ "ok": true })));
            }
        });

        // Cleartext POST announcing 1 TB gets immediate 426 without draining.
        let started = Instant::now();
        let (code, head, body) = raw_http_full(
            strict_port,
            "POST /api/v1/ingest/upload HTTP/1.1\r\nHost: 192.168.1.5\r\nContent-Length: 1099511627776\r\n\r\n",
        );
        assert_eq!(code, 426, "expected 426 Upgrade Required: {head}\n{body}");
        assert!(head.to_ascii_lowercase().contains("connection: close"), "{head}");
        assert_eq!(body, r#"{"error":"This PC only takes encrypted connections. Update the phone app.","code":"tls_required"}"#);
        assert!(started.elapsed() < Duration::from_secs(2), "426 hung: {:?}", started.elapsed());

        // TLS on the exact same strict port succeeds with 200 OK!
        let (code, _, body) = raw_https_full(strict_port, &tls_id.spki_b64url, "GET /api/v1/ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        assert_eq!(code, 200, "{body}");
        assert_eq!(body, r#"{"ok":true}"#);
        strict.unblock();
        let _ = responder.join();

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_keep_alive_and_sse_over_tls_never_deadlock() {
        let dir = std::env::temp_dir().join(format!("officina-tls-sse-ka-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let tls_id = tls::load_or_create_at(&dir.join("companion-tls.key")).unwrap();
        let push_store = push::PushStore::open_at(dir.join("vapid.key"), dir.join("push-endpoints.json")).unwrap();
        let token = "0123456789abcdef0123456789abcdef".to_string();
        let backend = DummyBackend::new(&dir);
        let srv = start_within(
            Limits::default(),
            backend.clone(),
            "127.0.0.1",
            0,
            token.clone(),
            IngestMode::Queue,
            1 << 20,
            false,
            None,
            Some(tls_id.clone()),
            true,
            Some(push_store),
        )
        .unwrap();

        // 1) Open an authenticated SSE stream over TLS and read the initial snapshot.
        let sse_cfg = tls_client_config(&tls_id.spki_b64url);
        let mut sse_conn = rustls::ClientConnection::new(sse_cfg, rustls::pki_types::ServerName::try_from("localhost").unwrap()).unwrap();
        let mut sse_sock = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        sse_sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        sse_sock.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        {
            let mut s = rustls::Stream::new(&mut sse_conn, &mut sse_sock);
            s.write_all(format!("GET /api/v1/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\r\n").as_bytes()).unwrap();
            s.flush().unwrap();
            let mut heard = String::new();
            let mut buf = [0u8; 2048];
            while !heard.contains("snapshot") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "SSE closed before snapshot: {heard}");
                heard.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }

        // 2) While SSE stays open over TLS, reuse a single TLS keep-alive socket for 3 sequential requests
        //    AND push live SSE events concurrently — proving zero split-stream mutex deadlock!
        let ka_cfg = tls_client_config(&tls_id.spki_b64url);
        let mut ka_conn = rustls::ClientConnection::new(ka_cfg, rustls::pki_types::ServerName::try_from("localhost").unwrap()).unwrap();
        let mut ka_sock = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        ka_sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        ka_sock.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        {
            let mut ka = rustls::Stream::new(&mut ka_conn, &mut ka_sock);
            for (idx, req_line) in [
                "GET /api/v1/ping HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n".to_string(),
                "GET /api/v1/verify?nonce=00112233445566778899aabbccddeeff HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n".to_string(),
                format!("GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"),
            ]
            .into_iter()
            .enumerate()
            {
                ka.write_all(req_line.as_bytes()).unwrap();
                ka.flush().unwrap();
                let (status, _, body) = read_http_response_from(&mut ka);
                assert_eq!(status, 200, "keep-alive request {idx} failed: {body}");
                // Interleave an SSE event while keep-alive requests are flowing!
                for l in backend.listeners.lock().unwrap().iter() {
                    let _ = l.send(QueueEvent::Removed { id: 900 + idx as u64 });
                }
            }
        }

        // 3) Read all 3 pushed SSE events from the TLS SSE stream!
        {
            let mut s = rustls::Stream::new(&mut sse_conn, &mut sse_sock);
            let mut heard = String::new();
            let mut buf = [0u8; 2048];
            let deadline = Instant::now() + Duration::from_secs(5);
            while !(heard.contains("900") && heard.contains("901") && heard.contains("902")) {
                assert!(Instant::now() < deadline, "SSE missed events over TLS: {heard}");
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "SSE closed early: {heard}");
                heard.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_presets_trim_source_push_automask_films_and_prepare_update_routes() {
        let dir = std::env::temp_dir().join(format!("officina-v1-routes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cub_dir = dir.join("cubiculum");
        let media_dir = dir.join("media");
        let comfy_dir = dir.join("comfy");
        std::fs::create_dir_all(&cub_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();
        std::fs::create_dir_all(comfy_dir.join("models").join("checkpoints")).unwrap();

        // Populate named presets.
        let presets_file = dir.join("presets.json");
        let pstore = crate::preset::Presets::at(presets_file.clone());
        pstore
            .save(crate::preset::Preset {
                name: "Cinema 4K".into(),
                video: Some(crate::options::Saved {
                    preferred: crate::options::Preferred {
                        resolution: Some(2160),
                        codec: Some(crate::options::Codec::Hevc),
                        ..Default::default()
                    },
                    method: Some(crate::options::Method::Ai),
                    ..Default::default()
                }),
                picture: None,
            })
            .unwrap();
        pstore
            .save(crate::preset::Preset {
                name: "Legacy H264".into(),
                video: Some(crate::options::Saved {
                    preferred: crate::options::Preferred { codec: Some(crate::options::Codec::H264), ..Default::default() },
                    ..Default::default()
                }),
                picture: Some(crate::picture::Saved::default()),
            })
            .unwrap();

        // Populate Cubiculum settings (adult = true), gallery works (public + private), and films (public + private).
        crate::studio::store::Store::at(cub_dir.join("settings.json"))
            .change(|s: &mut crate::studio::settings::Settings| s.adult = true)
            .unwrap();
        let gallery = crate::studio::gallery::Gallery::at(cub_dir.join("gallery.json"));
        let orig_src = media_dir.join("before.png");
        let pub_still = media_dir.join("pub_still.png");
        let priv_src = media_dir.join("priv_before.png");
        let priv_still = media_dir.join("priv_still.png");
        std::fs::write(&orig_src, b"BEFORE-PUBLIC-BYTES").unwrap();
        std::fs::write(&pub_still, b"AFTER-PUBLIC-BYTES").unwrap();
        std::fs::write(&priv_src, b"BEFORE-PRIVATE-BYTES").unwrap();
        std::fs::write(&priv_still, b"AFTER-PRIVATE-BYTES").unwrap();

        let films_store = crate::studio::film::Films::at(cub_dir.join("films"));
        let mut pub_film = crate::studio::film::Film::new("Harbor Cut");
        pub_film.shots[0].picture = "a quiet harbor at sunrise".into();
        pub_film.shots[0].motion = "gentle waves".into();
        let pub_film_id = pub_film.id.clone();
        let pub_shot_id = pub_film.shots[0].id.clone();
        films_store.save(&pub_film).unwrap();

        let mut priv_film = crate::studio::film::Film::new("Private Cut");
        priv_film.shots[0].picture = "a nude statue in marble".into();
        priv_film.shots[0].motion = "slow pan".into();
        priv_film.private = true;
        let priv_film_id = priv_film.id.clone();
        let priv_shot_id = priv_film.shots[0].id.clone();
        films_store.save(&priv_film).unwrap();

        let mk_work = |id: &str, file: &Path, src: Option<&Path>, adult: bool, spot: Option<crate::studio::film::Spot>| crate::studio::gallery::Work {
            id: id.into(),
            file: file.to_path_buf(),
            sha256: crate::studio::gallery::fingerprint(file).unwrap(),
            made_unix: 200,
            task: crate::studio::Task::Picture(crate::create::PictureChoices { prompt: "harbor".into(), ..Default::default() }),
            source: src.map(Path::to_path_buf),
            group: None,
            parents: vec![],
            imported: false,
            adult,
            minor: false,
            favourite: false,
            width: 512,
            height: 512,
            seconds: None,
            bytes: std::fs::metadata(file).unwrap().len(),
            model: "Qwen".into(),
            warning: None,
            span: None,
            place: None,
            finish: None,
            film: spot,
        };
        gallery.add(mk_work("pubwork0000000001", &pub_still, Some(&orig_src), false, Some(pub_film.spot(0)))).unwrap();
        gallery.add(mk_work("privwrk0000000002", &priv_still, Some(&priv_src), true, Some(priv_film.spot(0)))).unwrap();

        let backend = DummyBackend::new(&dir);
        let push_store = push::PushStore::open_at(dir.join("vapid.key"), dir.join("push-endpoints.json")).unwrap();
        let token = "0123456789abcdef0123456789abcdef".to_string();
        let srv = start_within(
            Limits::default(),
            backend.clone(),
            "127.0.0.1",
            0,
            token.clone(),
            IngestMode::Queue,
            1 << 20,
            false,
            Some(cub_dir.clone()),
            None,
            false,
            Some(Arc::clone(&push_store)),
        )
        .unwrap();

        // Inject test presets_path and SAM 3.1 checkpoint via a second server helper? No: test presets & sam_mask directly!
        // Wait: `ctx` is inside `srv`; let's test default health first, then set up a second server with presets_path & comfy_override.
        drop(srv);

        // Start a test server with presets_path + comfy_override (SAM 3.1 checkpoint present).
        let sam_ckpt = comfy_dir.join("models").join("checkpoints").join(crate::track::MODEL);
        std::fs::write(&sam_ckpt, b"fake-sam3.1").unwrap();
        let test_comfy = crate::comfy::Comfy {
            root: comfy_dir.clone(),
            python: comfy_dir.join("python.exe"),
            models: comfy_dir.join("models"),
        };
        let mut srv = start_within(
            Limits::default(),
            backend.clone(),
            "127.0.0.1",
            0,
            token.clone(),
            IngestMode::Queue,
            1 << 20,
            false,
            Some(cub_dir.clone()),
            None,
            false,
            Some(Arc::clone(&push_store)),
        )
        .unwrap();
        *srv.ctx.presets_path.lock().unwrap() = Some(presets_file.clone());
        *srv.ctx.comfy_override.lock().unwrap() = Some(test_comfy);

        let req_get = |path: &str, extra: &str| {
            raw_http_full(
                srv.port,
                &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{extra}Connection: close\r\n\r\n"),
            )
        };
        let req_post = |path: &str, extra: &str, body: &str| {
            raw_http_full(
                srv.port,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            )
        };

        // 1) Health advertises all v1.0 feature tokens including dynamic sam_mask.
        let (code, _, body) = req_get("/api/v1/health", "");
        assert_eq!(code, 200, "{body}");
        let h: serde_json::Value = serde_json::from_str(&body).unwrap();
        let feats: Vec<&str> = h["features"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
        for f in ["tls_spki", "presets", "trim", "cubiculum_films", "ultrahdr", "heic_native", "push_wakeup", "sam_mask"] {
            assert!(feats.contains(&f), "missing feature {f} in {feats:?}");
        }

        // 2) GET /api/v1/presets returns exact named presets with media, blurb, and hdr_compatible!
        let (code, _, body) = req_get("/api/v1/presets", "");
        assert_eq!(code, 200, "{body}");
        let pv: serde_json::Value = serde_json::from_str(&body).unwrap();
        let presets = pv["presets"].as_array().unwrap();
        assert_eq!(presets.len(), 2, "{pv}");
        assert_eq!(presets[0]["id"].as_str(), Some("Cinema 4K"));
        assert_eq!(presets[0]["media"].as_str(), Some("video"));
        assert_eq!(presets[0]["hdr_compatible"], true);
        assert_eq!(presets[1]["id"].as_str(), Some("Legacy H264"));
        assert_eq!(presets[1]["media"].as_str(), Some("both"));
        assert_eq!(presets[1]["hdr_compatible"], false);

        // 3) X-Preset + X-Trim-Start-Ms / X-Trim-End-Ms forwarded on /ingest/piece and /ingest/link!
        let phone_a = "phone-aaaaaaaaaaaa";
        let phone_b = "phone-bbbbbbbbbbbb";
        let (code, _, body) = req_post(
            "/api/v1/ingest/link",
            "X-Trim-Start-Ms: 1500\r\nX-Trim-End-Ms: 9250\r\n",
            r#"{"url":"https://example.com/clip.mp4","mode":"upscale","preset":"Cinema 4K"}"#,
        );
        assert_eq!(code, 202, "{body}");
        let (code, _, body) = req_post(
            "/api/v1/ingest/piece",
            &format!(
                "X-Phone-Id: {phone_a}\r\nX-Item-Key: key-trim0000000001\r\nX-Filename: clip.mp4\r\nX-Offset: 0\r\nX-File-Size: 4\r\nX-Preset: Legacy H264\r\nX-Trim-Start-Ms: 2000\r\nX-Trim-End-Ms: 5000\r\n"
            ),
            "DATA",
        );
        assert_eq!(code, 202, "{body}");
        {
            let wishes = backend.wishes.lock().unwrap();
            assert_eq!(wishes[0].preset.as_deref(), Some("Cinema 4K"));
            assert_eq!(wishes[1].preset.as_deref(), Some("Legacy H264"));
            let trims = backend.trims.lock().unwrap();
            assert_eq!(trims[0], crate::queue::IngestTrim { trim_start_ms: Some(1500), trim_end_ms: Some(9250) });
            assert_eq!(trims[1], crate::queue::IngestTrim { trim_start_ms: Some(2000), trim_end_ms: Some(5000) });
        }

        // 4) GET /api/v1/library/{key}/source: phone-library sibling source with Range + X-Phone-Id isolation + cub: Dual-Vault 403!
        let lib = backend.library().unwrap();
        let src_pic = dir.join("holiday.jpg");
        let up_pic = dir.join("holiday (upscaled 3840x2160).png");
        std::fs::write(&src_pic, b"ORIGINAL-JPG-DATA").unwrap();
        std::fs::write(&up_pic, b"UPSCALED-PNG-DATA").unwrap();
        lib.add(Record { phone: phone_a.into(), key: "key-src00000000001".into(), name: "holiday.png".into(), file: up_pic, ..Record::default() }).unwrap();

        let (code, _, body) = req_get("/api/v1/library/key-src00000000001/source", &format!("X-Phone-Id: {phone_a}\r\n"));
        assert_eq!((code, body.as_str()), (200, "ORIGINAL-JPG-DATA"));
        let (code, _, body) = req_get("/api/v1/library/key-src00000000001/source", &format!("X-Phone-Id: {phone_a}\r\nRange: bytes=0-7\r\n"));
        assert_eq!((code, body.as_str()), (206, "ORIGINAL"));
        // Phone B cannot read Phone A's source!
        let (code, _, _) = req_get("/api/v1/library/key-src00000000001/source", &format!("X-Phone-Id: {phone_b}\r\n"));
        assert_eq!(code, 404);
        // Cubiculum gallery source: public works, private locked -> 403, private unlocked -> 200 + Cache-Control: no-store!
        let (code, _, body) = req_get("/api/v1/library/cub:pubwork0000000001/source", &format!("X-Phone-Id: {phone_a}\r\n"));
        assert_eq!((code, body.as_str()), (200, "BEFORE-PUBLIC-BYTES"));
        let (code, _, _) = req_get("/api/v1/library/cub:privwrk0000000002/source", &format!("X-Phone-Id: {phone_a}\r\n"));
        assert_eq!(code, 403);
        let (code, hdrs, body) = req_get(
            "/api/v1/library/cub:privwrk0000000002/source",
            &format!("X-Phone-Id: {phone_a}\r\nX-Cubiculum-Private: 1\r\n"),
        );
        assert_eq!((code, body.as_str()), (200, "BEFORE-PRIVATE-BYTES"));
        assert!(hdrs.to_ascii_lowercase().contains("cache-control: no-store"), "{hdrs}");

        // 5) POST /api/v1/push/register: valid HTTPS succeeds, SSRF / HTTP rejected with 422!
        let rng = ring::rand::SystemRandom::new();
        let ua_priv = ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &rng).unwrap();
        let ua_pub = ua_priv.compute_public_key().unwrap();
        use base64::Engine as _;
        let p256dh = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ua_pub.as_ref());
        let auth_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([9u8; 16]);
        let good_push = serde_json::json!({ "endpoint": "https://ntfy.sh/officina-test", "p256dh": p256dh, "auth": auth_b64 }).to_string();
        let (code, _, body) = req_post("/api/v1/push/register", &format!("X-Phone-Id: {phone_a}\r\n"), &good_push);
        assert_eq!((code, body.as_str()), (200, r#"{"ok":true}"#));
        assert!(push_store.get(phone_a).is_some());
        let ssrf_push = serde_json::json!({ "endpoint": "https://127.0.0.1/ssrf", "p256dh": p256dh, "auth": auth_b64 }).to_string();
        let (code, _, _) = req_post("/api/v1/push/register", &format!("X-Phone-Id: {phone_a}\r\n"), &ssrf_push);
        assert_eq!(code, 422);

        // 6) POST /api/v1/make/auto-mask: Dual-Vault 403 on private work + immediate 409 {"error":"gpu_busy"} when GPU is busy!
        let (code, _, _) = req_post(
            "/api/v1/make/auto-mask",
            "",
            r#"{"source_work_id":"privwrk0000000002","point":[0.5,0.5]}"#,
        );
        assert_eq!(code, 403);
        {
            let _vram_guard = crate::vram::TEST_VRAM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _lease = crate::vram::claim_video_upscale();
            let (code, _, body) = req_post(
                "/api/v1/make/auto-mask",
                "",
                r#"{"source_work_id":"pubwork0000000001","point":[0.5,0.5]}"#,
            );
            assert_eq!(code, 409, "{body}");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["error"].as_str(), Some("gpu_busy"));
        }

        // 7) Cubiculum Film Supervision Deck routes (/api/v1/cubiculum/films/*):
        // List filters private film unless Dual-Vault unlocked!
        let (code, _, body) = req_get("/api/v1/cubiculum/films", "");
        assert_eq!(code, 200, "{body}");
        let lv: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(lv["films"].as_array().unwrap().len(), 1);
        assert_eq!(lv["private_locked_count"].as_u64(), Some(1));

        // Private film detail -> 403 locked, 200 + Cache-Control: no-store unlocked!
        let (code, _, _) = req_get(&format!("/api/v1/cubiculum/films/{priv_film_id}"), "");
        assert_eq!(code, 403);
        let (code, hdrs, body) = req_get(&format!("/api/v1/cubiculum/films/{priv_film_id}"), "X-Cubiculum-Private: 1\r\n");
        assert_eq!(code, 200, "{body}");
        assert!(hdrs.to_ascii_lowercase().contains("cache-control: no-store"), "{hdrs}");

        // Adult generation on private film (even with Dual-Vault unlocked!) MUST return 422 (adult = false hardcoded)!
        let (code, _, _) = req_post(
            &format!("/api/v1/cubiculum/films/{priv_film_id}/shots/{priv_shot_id}/reroll-still"),
            "X-Cubiculum-Private: 1\r\n",
            "",
        );
        assert_eq!(code, 422);

        // Public film detail, approve still, reroll-still (202, id >= 2^40), render-clip (202), draft (202 -> Range 206)!
        let (code, _, body) = req_get(&format!("/api/v1/cubiculum/films/{pub_film_id}"), "");
        assert_eq!(code, 200, "{body}");
        let fv: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(fv["shots"][0]["still_approved"], false);
        assert_eq!(fv["shots"][0]["still_work_id"].as_str(), Some("pubwork0000000001"));

        let (code, _, body) = req_post(&format!("/api/v1/cubiculum/films/{pub_film_id}/shots/{pub_shot_id}/approve"), "", "");
        assert_eq!(code, 200, "{body}");
        let reloaded_film = films_store.load(&pub_film_id).unwrap();
        assert_eq!(reloaded_film.shots[0].approved.as_deref(), Some("pubwork0000000001"));

        let (code, _, body) = req_post(&format!("/api/v1/cubiculum/films/{pub_film_id}/shots/{pub_shot_id}/reroll-still"), "", "");
        assert_eq!(code, 202, "{body}");
        let snap: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(crate::make::Makes::owns(snap["id"].as_u64().unwrap()));

        let (code, _, body) = req_post(&format!("/api/v1/cubiculum/films/{pub_film_id}/draft"), "", "");
        assert_eq!(code, 202, "{body}");
        let draft_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_u64().unwrap();
        assert!(crate::make::Makes::owns(draft_id));
        // Wait briefly for DummyBackend to write draft MP4, then verify Range GET!
        for _ in 0..100 {
            if cub_dir.join("drafts").join(format!("{pub_film_id}.mp4")).is_file() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (code, _, body) = req_get(&format!("/api/v1/cubiculum/films/{pub_film_id}/draft"), "Range: bytes=0-5\r\n");
        assert_eq!(code, 206, "{body}");
        assert_eq!(body.len(), 6);

        // 8) POST /api/v1/admin/prepare-update: requires Bearer (401 without) and flips update_shutdown_flag + fires callback!
        let (unauth_code, _) = raw_http(
            srv.port,
            "POST /api/v1/admin/prepare-update HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(unauth_code, 401);

        let cb_fired = Arc::new(AtomicBool::new(false));
        let cb_clone = Arc::clone(&cb_fired);
        srv.on_update_shutdown(move || cb_clone.store(true, Ordering::Release));
        assert!(!srv.update_shutdown_flag().load(Ordering::Acquire));

        let (code, _, body) = req_post("/api/v1/admin/prepare-update", "", "");
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("draining"));
        assert!(srv.update_shutdown_flag().load(Ordering::Acquire));
        assert!(cb_fired.load(Ordering::Acquire));

        // 9) Wire-parity assertions:
        //    - DELETE /api/v1/push/register unregisters cleanly
        let (code, _, body) = raw_http_full(
            srv.port,
            &format!("DELETE /api/v1/push/register HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nX-Phone-Id: {phone_a}\r\nConnection: close\r\n\r\n"),
        );
        assert_eq!((code, body.as_str()), (200, r#"{"ok":true}"#));
        assert!(push_store.get(phone_a).is_none());

        //    - GET /api/v1/cubiculum/works/{id}/source parity + Dual-Vault 403 + Cache-Control: no-store
        let (code, _, body) = req_get("/api/v1/cubiculum/works/pubwork0000000001/source", "");
        assert_eq!((code, body.as_str()), (200, "BEFORE-PUBLIC-BYTES"));
        let (code, _, _) = req_get("/api/v1/cubiculum/works/privwrk0000000002/source", "");
        assert_eq!(code, 403);
        let (code, hdrs, body) = req_get("/api/v1/cubiculum/works/privwrk0000000002/source", "X-Cubiculum-Private: 1\r\n");
        assert_eq!((code, body.as_str()), (200, "BEFORE-PRIVATE-BYTES"));
        assert!(hdrs.to_ascii_lowercase().contains("cache-control: no-store"), "{hdrs}");

        //    - has_source on GET /api/v1/library AND GET /api/v1/cubiculum/works + no-store on private works & favourite
        let (code, _, body) = req_get("/api/v1/library", &format!("X-Phone-Id: {phone_a}\r\n"));
        assert_eq!(code, 200, "{body}");
        let lib_v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let src_entry = lib_v["items"].as_array().unwrap().iter().find(|i| i["key"] == "key-src00000000001").unwrap();
        assert_eq!(src_entry["has_source"], true);

        let (code, hdrs, body) = req_get("/api/v1/cubiculum/works", "X-Cubiculum-Private: 1\r\n");
        assert_eq!(code, 200, "{body}");
        assert!(hdrs.to_ascii_lowercase().contains("cache-control: no-store"), "{hdrs}");
        let cw_v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(cw_v["items"].as_array().unwrap().iter().all(|i| i["has_source"] == true));

        let (code, hdrs, body) = req_post("/api/v1/cubiculum/works/privwrk0000000002/favourite", "X-Cubiculum-Private: 1\r\n", "");
        assert_eq!(code, 200, "{body}");
        assert!(hdrs.to_ascii_lowercase().contains("cache-control: no-store"), "{hdrs}");

        //    - auto-mask accepts fallback x/y JSON fields, X-Mask-X/X-Mask-Y headers, and ?x=&y= query params
        {
            let _vram_guard = crate::vram::TEST_VRAM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _lease = crate::vram::claim_video_upscale();
            let (code, _, _) = req_post(
                "/api/v1/make/auto-mask",
                "",
                r#"{"source_work_id":"pubwork0000000001","x":0.25,"y":0.75}"#,
            );
            assert_eq!(code, 409, "x/y JSON fallback must reach GPU busy check, not 400");
            let (code, _, _) = req_post(
                "/api/v1/make/auto-mask?x=0.3&y=0.4",
                "Content-Type: image/jpeg\r\nX-Mask-X: 0.3\r\nX-Mask-Y: 0.4\r\n",
                "FAKEJPEG",
            );
            assert_eq!(code, 409, "X-Mask-X/Y + ?x=&y= fallback must reach GPU busy check, not 400");
        }

        //    - films list & detail include shape, style, has_draft; remake-outdated includes queued count
        let (code, _, body) = req_get("/api/v1/cubiculum/films", "");
        assert_eq!(code, 200, "{body}");
        let fl: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(fl["films"][0]["shape"].as_str(), Some("wide"));
        assert!(fl["films"][0]["style"].is_string());
        assert_eq!(fl["films"][0]["has_draft"], true);
        let (code, _, body) = req_get(&format!("/api/v1/cubiculum/films/{pub_film_id}"), "");
        assert_eq!(code, 200, "{body}");
        let fd: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(fd["shape"].as_str(), Some("wide"));
        assert!(fd["style"].is_string());
        assert_eq!(fd["has_draft"], true);
        assert_eq!(fd["shots"][0]["shot_id"].as_str(), Some(pub_shot_id.as_str()));
        assert_eq!(fd["shots"][0]["still_approved"], true);

        let (code, _, body) = req_post(&format!("/api/v1/cubiculum/films/{pub_film_id}/remake-outdated"), "", "");
        assert_eq!(code, 202, "{body}");
        let ro: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(ro["queued"].as_u64(), Some(ro["items"].as_array().unwrap().len() as u64));

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_ipv4_mapped_and_push_startup_seeding_and_snapshot_done_detection() {
        // 1) IPv4-mapped IPv6 loopback detection.
        assert!(routes::is_loopback_ip("127.0.0.1".parse().unwrap()));
        assert!(routes::is_loopback_ip("::1".parse().unwrap()));
        assert!(routes::is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!routes::is_loopback_ip("192.168.1.10".parse().unwrap()));
        assert!(!routes::is_loopback_ip("::ffff:192.168.1.10".parse().unwrap()));

        // 2) Startup seeding of ctx.phone_tags from persisted PushStore subscriptions.
        let dir = std::env::temp_dir().join(format!("officina-push-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let push_store = push::PushStore::open_at(dir.join("vapid.key"), dir.join("push-endpoints.json")).unwrap();
        let rng = ring::rand::SystemRandom::new();
        let ua_priv = ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &rng).unwrap();
        let ua_pub = ua_priv.compute_public_key().unwrap();
        use base64::Engine as _;
        let phone_id = "phone-seed12345678";
        push_store
            .register(
                phone_id,
                push::PushSubscription {
                    endpoint: "https://ntfy.sh/seeded-topic".into(),
                    p256dh: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ua_pub.as_ref()),
                    auth: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([5u8; 16]),
                },
            )
            .unwrap();
        let reloaded = push::PushStore::open_at(dir.join("vapid.key"), dir.join("push-endpoints.json")).unwrap();
        let backend = DummyBackend::new(&dir);
        let srv = start_within(
            Limits::default(),
            backend,
            "127.0.0.1",
            0,
            "0123456789abcdef0123456789abcdef".into(),
            IngestMode::Queue,
            1 << 20,
            false,
            None,
            None,
            false,
            Some(reloaded),
        )
        .unwrap();
        let expected_tag = crate::library::phone_tag(phone_id);
        assert_eq!(srv.ctx.phone_tags.lock().unwrap().get(&expected_tag).map(String::as_str), Some(phone_id));
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);

        // 3) detect_newly_done ignores initial Snapshot baseline, then fires on post-baseline Snapshot & Updated transitions.
        let mk_item = |id: u64, state: ItemState, key: &str| {
            let mut it = ItemSnapshot::placeholder(id, format!("item-{id}"), IngestMode::Queue);
            it.state = state;
            it.phone = Some(expected_tag.clone());
            it.key = Some(key.to_string());
            it
        };
        let mut init = false;
        let mut seen = HashSet::new();
        // Initial baseline snapshot: item 1 already Done -> must NOT notify.
        let r0 = detect_newly_done(
            QueueEvent::Snapshot { items: vec![mk_item(1, ItemState::Done, "k1"), mk_item(2, ItemState::Working, "k2")] },
            &mut init,
            &mut seen,
        );
        assert!(r0.is_empty());
        assert!(init);
        // Subsequent Snapshot (GuiBridge): item 2 transitions to Done -> MUST notify for k2 only!
        let r1 = detect_newly_done(
            QueueEvent::Snapshot { items: vec![mk_item(1, ItemState::Done, "k1"), mk_item(2, ItemState::Done, "k2")] },
            &mut init,
            &mut seen,
        );
        assert_eq!(r1, vec![(expected_tag.clone(), "k2".to_string())]);
        // Duplicate Snapshot: no duplicate notifications.
        let r2 = detect_newly_done(
            QueueEvent::Snapshot { items: vec![mk_item(1, ItemState::Done, "k1"), mk_item(2, ItemState::Done, "k2")] },
            &mut init,
            &mut seen,
        );
        assert!(r2.is_empty());
        // Updated transition to Done for item 3 -> notifies once.
        let r3 = detect_newly_done(QueueEvent::Updated { item: Box::new(mk_item(3, ItemState::Done, "k3")) }, &mut init, &mut seen);
        assert_eq!(r3, vec![(expected_tag, "k3".to_string())]);
    }
}
