//! Local Wi-Fi LAN HTTP/1.1 + SSE companion server for the Android companion app.
//!
//! Runs either embedded inside `upscaler-gui` or headless inside `upscaler serve` /
//! `upscaler-daemon`. All requests under `/api/v1/*` require a shared Bearer token paired
//! once via QR code (`upscaler://pair?...`). Uploads stream straight from the socket into
//! `<download_dir>/<name>.partial.<ext>` and rename atomically on completion, using constant
//! memory regardless of file size. Newer phones send files so that they can go on after a lost
//! connection (see [`crate::upload`]).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Limits, Method, Request, Response, Server as HttpServer, StatusCode};

use crate::config::Companion;
use crate::job::partial_path;
use crate::library::{self, Library, Origin, Record};
use crate::make::{self, Makes, Wanted};
use crate::media::Media;
use crate::options::Wish;
use crate::queue::{CompanionBackend, IngestMode, ItemSnapshot, ItemState, QueueEvent};
use crate::report::{self, PhoneReport};
use crate::share::{self, Copies};
use crate::upload::{self, Begun, Uploads};
use crate::wake::{self, KeepAwake};

/// mDNS service type advertised on the local Wi-Fi network.
pub const MDNS_SERVICE_TYPE: &str = "_upscaler._tcp.local.";

/// Persistent companion credentials shared between `upscaler-gui`, `upscaler serve`, and
/// `upscaler-daemon` so pairing once works across all of them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompanionStore {
    pub token: String,
    pub port: Option<u16>,
    pub default_mode: Option<IngestMode>,
}

fn store_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join("companion.toml"))
}

/// Loads or creates the shared Bearer token. If `config.token` is set in `upscaler.toml`,
/// that value always wins.
pub fn resolve_token(config: &Companion) -> Result<String> {
    if !config.token.trim().is_empty() {
        return Ok(config.token.trim().to_string());
    }
    if let Some(p) = store_path()
        && let Ok(text) = std::fs::read_to_string(&p)
        && let Ok(store) = toml::from_str::<CompanionStore>(&text)
        && store.token.len() >= 32
    {
        return Ok(store.token);
    }
    rotate_token()
}

/// Generates a fresh 32-byte cryptographically random hex token and saves it to
/// `%APPDATA%\Upscaler\companion.toml`.
pub fn rotate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("generating random token: {e}"))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(p) = store_path() {
        let mut store = std::fs::read_to_string(&p).ok().and_then(|t| toml::from_str::<CompanionStore>(&t).ok()).unwrap_or_default();
        store.token = token.clone();
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&p, toml::to_string_pretty(&store)?);
    }
    Ok(token)
}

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

/// Pairing URI encoded in the QR code scanned by the Android companion app.
pub fn pairing_uri(name: &str, host: &str, port: u16, token: &str) -> String {
    format!("upscaler://pair?v=1&name={}&host={}&port={port}&token={}", pct_encode(name), pct_encode(host), pct_encode(token))
}

/// Renders a QR code for `text` as a square RGBA pixel buffer (`size` × `size`) for egui.
pub fn qr_rgba(text: &str, scale: usize) -> Result<(u32, Vec<u8>)> {
    let code = qrcode::QrCode::new(text.as_bytes()).context("building QR code")?;
    let w = code.width();
    let quiet = 2usize;
    let total = (w + quiet * 2) * scale;
    let mut rgba = vec![255u8; total * total * 4];
    for y in 0..w {
        for x in 0..w {
            if code[(x, y)] == qrcode::Color::Dark {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = (x + quiet) * scale + dx;
                        let py = (y + quiet) * scale + dy;
                        let i = (py * total + px) * 4;
                        rgba[i] = 14;
                        rgba[i + 1] = 16;
                        rgba[i + 2] = 21;
                        rgba[i + 3] = 255;
                    }
                }
            }
        }
    }
    Ok((total as u32, rgba))
}

/// Renders a compact Unicode half-block QR code for terminal output (`upscaler serve --pair`).
pub fn qr_terminal(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes()).context("building QR code")?;
    let w = code.width();
    let dark = |x: isize, y: isize| {
        if x < 0 || y < 0 || x as usize >= w || y as usize >= w {
            false
        } else {
            code[(x as usize, y as usize)] == qrcode::Color::Dark
        }
    };
    let mut out = String::new();
    let mut y = -2isize;
    while y < w as isize + 2 {
        for x in -2isize..(w as isize + 2) {
            let ch = match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        out.push('\n');
        y += 2;
    }
    Ok(out)
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Constant-time comparison for Bearer tokens.
pub fn token_matches(header_value: &str, expected: &str) -> bool {
    let Some(given) = header_value.strip_prefix("Bearer ").or_else(|| header_value.strip_prefix("bearer ")) else {
        return false;
    };
    let (a, b) = (given.trim().as_bytes(), expected.as_bytes());
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Sanitizes an uploaded filename into a safe Windows single-segment name with an allowed
/// extension, avoiding path traversal and reserved characters.
pub fn sanitize_upload_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let cleaned: String = base
        .chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').chars().take(180).collect::<String>();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "upload.bin".into();
    }
    // Strip leading dots or Windows reserved device names.
    let stem = Path::new(&cleaned).file_stem().map(|s| s.to_string_lossy().to_ascii_uppercase()).unwrap_or_default();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "LPT1" | "LPT2" | "LPT3") {
        return format!("file_{cleaned}");
    }
    cleaned
}

/// Picks a file path in `dir` for `filename` that neither a finished file nor an upload still
/// in progress (its `.partial` file) has taken.
pub fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_upload_name(filename);
    let free = |p: &Path| !p.exists() && !partial_path(p).exists();
    let candidate = dir.join(&safe);
    if free(&candidate) {
        return candidate;
    }
    let p = Path::new(&safe);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "upload".into());
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 2.. {
        let next = dir.join(format!("{stem} ({n}){ext}"));
        if free(&next) {
            return next;
        }
    }
    candidate
}

/// Parses an HTTP `Range: bytes=start-end` header against a file of `total` bytes.
pub fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s, e) = first.split_once('-')?;
    if s.is_empty() {
        let suffix: u64 = e.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if e.is_empty() { total - 1 } else { e.parse::<u64>().ok()?.min(total - 1) };
    (start <= end).then_some((start, end))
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

/// What this PC answers to a phone's `nonce`: proof that it knows the pairing token, without
/// showing it. A phone that finds "its" PC at a new address asks for this before it sends the
/// token there, as any device can announce any name.
pub fn identity_proof(token: &str, nonce: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(format!("upscaler-pc-v1:{nonce}").as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// How often to look whether this PC's address has changed.
const ADDRESS_CHECK: Duration = Duration::from_secs(30);
/// How often to look for uploads that nobody came back for.
const SWEEP: Duration = Duration::from_secs(6 * 3600);

/// Whether to announce `now` after `announced`: a new address, and not just being offline.
fn address_moved(announced: &str, now: &str) -> bool {
    now != announced && now != "127.0.0.1" && now != "0.0.0.0"
}

/// A running companion HTTP/1.1 + SSE server. Dropping it stops the server and unregisters mDNS.
pub struct RunningServer {
    http: Arc<HttpServer>,
    stop: Arc<AtomicBool>,
    pub port: u16,
    pub host_ip: String,
    pub token: String,
    pub host_name: String,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    pub fn pairing_uri(&self) -> String {
        pairing_uri(&self.host_name, &self.host_ip, self.port, &self.token)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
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
    start_within(Limits::default(), backend, bind, port, token, default_mode, max_upload_bytes, advertise_mdns)
}

#[allow(clippy::too_many_arguments)]
fn start_within(limits: Limits, backend: Arc<dyn CompanionBackend>, bind: &str, port: u16, token: String, default_mode: IngestMode, max_upload_bytes: u64, advertise_mdns: bool) -> Result<RunningServer> {
    let addr = format!("{bind}:{port}");
    let http = Arc::new(HttpServer::http_within(&addr, limits).map_err(|e| anyhow::anyhow!("binding companion server on {addr}: {e}"))?);
    let actual_port = http.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    let host_ip = local_lan_ip();
    let host_name = backend.health().host_name;
    let mut mdns = if advertise_mdns { start_mdns(&host_name, &host_ip, actual_port) } else { None };
    let announced = mdns.is_some();
    let (mdns_name, mut mdns_ip) = (host_name.clone(), host_ip.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let makes = Makes::open(backend.makes_file());
    makes.kick(&backend);
    let ctx = Arc::new(ServerCtx {
        makes,
        backend,
        token: token.clone(),
        default_mode,
        max_upload_bytes,
        stop: Arc::clone(&stop),
        copies: Arc::default(),
        uploads: Uploads::default(),
        last_request: Mutex::new(None),
        wake: Mutex::new(None),
    });
    if advertise_mdns {
        ctx.look_up_wake(&host_ip);
    }
    let http_loop = Arc::clone(&http);
    let stop_loop = Arc::clone(&stop);
    let accept_thread = std::thread::Builder::new().name("upscaler-http-accept".into()).spawn(move || {
        let mut checked = Instant::now();
        let mut awake = KeepAwake::new();
        let mut swept: Option<Instant> = None;
        let mut looked = Instant::now();
        while !stop_loop.load(Ordering::Acquire) {
            // The router may hand out a new address, or the network come up after this started.
            if advertise_mdns && checked.elapsed() >= ADDRESS_CHECK {
                checked = Instant::now();
                let now = local_lan_ip();
                if address_moved(&mdns_ip, &now) {
                    tracing::info!(from = %mdns_ip, to = %now, "this PC's address changed; announcing it again");
                    if let Some(old) = mdns.take() {
                        let _ = old.shutdown();
                    }
                    mdns = start_mdns(&mdns_name, &now, actual_port);
                    ctx.look_up_wake(&now);
                    mdns_ip = now;
                }
            }
            if swept.is_none_or(|t| t.elapsed() >= SWEEP) {
                swept = Some(Instant::now());
                let dir = ctx.backend.download_dir();
                let _ = std::thread::Builder::new().name("upscaler-sweep".into()).spawn(move || upload::sweep(&dir));
            }
            let last = *ctx.last_request.lock().unwrap_or_else(|e| e.into_inner());
            awake.update(last, || ctx.copies.busy() || ctx.items().iter().any(|i| i.phone.is_some() && i.busy()));
            if looked.elapsed() >= ADDRESS_CHECK {
                looked = Instant::now();
                crate::comfy::stop_if_idle(make::IDLE);
            }
            match http_loop.recv_timeout(Duration::from_millis(500)) {
                Ok(Some(req)) => {
                    let c = Arc::clone(&ctx);
                    let _ = std::thread::Builder::new().name("upscaler-http-req".into()).spawn(move || {
                        handle_request(req, &c);
                    });
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if let Some(mdns) = mdns {
            let _ = mdns.shutdown();
        }
        ctx.makes.stop();
    })?;
    tracing::info!(bind, port = actual_port, lan_ip = %host_ip, mdns = announced, "companion server listening");
    Ok(RunningServer { http, stop, port: actual_port, host_ip, token, host_name, accept_thread: Some(accept_thread) })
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

struct ServerCtx {
    /// Pictures the phones asked for.
    makes: Arc<Makes>,
    backend: Arc<dyn CompanionBackend>,
    token: String,
    default_mode: IngestMode,
    max_upload_bytes: u64,
    stop: Arc<AtomicBool>,
    copies: Arc<Copies>,
    uploads: Uploads,
    /// When a paired phone last asked for something.
    last_request: Mutex<Option<Instant>>,
    wake: Mutex<Option<wake::Target>>,
}

impl ServerCtx {
    /// The queue, and what is made for the phones.
    fn items(&self) -> Vec<ItemSnapshot> {
        let mut all = self.backend.items();
        all.extend(self.makes.items());
        all
    }

    /// Finds out how to wake this PC at address `ip`, on a thread of its own as it is slow.
    fn look_up_wake(self: &Arc<Self>, ip: &str) {
        let (ctx, ip) = (Arc::clone(self), ip.to_string());
        let _ = std::thread::Builder::new().name("upscaler-wake".into()).spawn(move || {
            let found = wake::target(&ip);
            *ctx.wake.lock().unwrap_or_else(|e| e.into_inner()) = found;
        });
    }
}

/// Which phone asks, and for an item it sends, the item's name.
fn origin(req: &Request) -> Option<Origin> {
    Origin::parse(header_val(req, "X-Phone-Id")?, header_val(req, "X-Item-Key")?)
}

/// The item, if this phone sent it before and only missed the answer.
fn sent_before(ctx: &ServerCtx, from: Option<&Origin>) -> Option<ItemSnapshot> {
    let from = from?;
    if let Some(i) = ctx.items().into_iter().find(|i| i.key.as_deref() == Some(&from.key)) {
        return Some(i);
    }
    let r = ctx.backend.library()?.get(&from.phone, &from.key).ok()??;
    let mut i = ItemSnapshot::placeholder(0, r.name, IngestMode::Queue);
    i.state = ItemState::Done;
    i.key = Some(from.key.clone());
    i.phone = Some(from.tag());
    Some(i)
}

fn header_val<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

fn json_response(status: u16, value: &impl Serialize) -> Response<io::Cursor<Vec<u8>>> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(bytes).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp = resp.with_header(h);
    }
    resp
}

fn error_response(status: u16, message: impl Into<String>) -> Response<io::Cursor<Vec<u8>>> {
    json_response(status, &serde_json::json!({ "error": message.into() }))
}

#[derive(Deserialize)]
struct InfoReq {
    url: String,
}

/// The most videos listed from one playlist.
pub const MAX_LISTED: usize = 200;

#[derive(Deserialize)]
struct LinkReq {
    url: String,
    mode: Option<IngestMode>,
    style: Option<String>,
    size: Option<String>,
}

impl LinkReq {
    fn wish(&self) -> Wish {
        Wish::parse(self.style.as_deref(), self.size.as_deref())
    }
}

fn handle_request(mut req: Request, ctx: &ServerCtx) {
    let raw_url = req.url().to_string();
    let path = raw_url.split('?').next().unwrap_or(&raw_url);
    let method = req.method().clone();

    // Unauthenticated ping so the Android app can tell "server alive, wrong token" from "offline".
    if method == Method::Get && path == "/api/v1/ping" {
        let _ = req.respond(json_response(200, &serde_json::json!({ "app": crate::APP_NAME, "v": 1 })));
        return;
    }

    if method == Method::Get && path == "/api/v1/verify" {
        let nonce = raw_url.split_once("?nonce=").map_or("", |(_, n)| n);
        let _ = if (32..=128).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
            req.respond(json_response(200, &serde_json::json!({ "proof": identity_proof(&ctx.token, nonce) })))
        } else {
            req.respond(error_response(400, "Expected ?nonce= with 32 to 128 hex digits"))
        };
        return;
    }

    let authed = header_val(&req, "Authorization").is_some_and(|v| token_matches(v, &ctx.token));
    if !authed {
        let _ = req.respond(error_response(401, "Missing or invalid Bearer token"));
        return;
    }

    *ctx.last_request.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());

    match (method, path) {
        (Method::Get, "/api/v1/health") => {
            let mut health = serde_json::to_value(ctx.backend.health()).unwrap_or_default();
            health["wake"] = serde_json::to_value(ctx.wake.lock().unwrap_or_else(|e| e.into_inner()).clone()).unwrap_or_default();
            // What an app can count on here, as it may be newer than this program.
            let mut features = vec!["library", "copy", "playlist", "follow", "resume", "wishes", "make"];
            if ctx.backend.tools().is_some_and(|t| t.gallery_dl.is_some()) {
                features.push("gallery");
            }
            health["features"] = serde_json::json!(features);
            let _ = req.respond(json_response(200, &health));
        }
        (Method::Get, "/api/v1/items") => {
            let _ = req.respond(json_response(200, &serde_json::json!({ "items": ctx.items(), "receiving": receiving() })));
        }
        (Method::Post, "/api/v1/info") => {
            let mut body = String::new();
            if req.as_reader().take(64 * 1024).read_to_string(&mut body).is_err() {
                let _ = req.respond(error_response(400, "Could not read request body"));
                return;
            }
            let Ok(parsed) = serde_json::from_str::<InfoReq>(&body) else {
                let _ = req.respond(error_response(400, "Invalid JSON: expected { \"url\": \"...\" }"));
                return;
            };
            match ctx.backend.link_info(&parsed.url) {
                Ok(info) => {
                    let _ = req.respond(json_response(
                        200,
                        &serde_json::json!({
                            "site": info.site,
                            "title": info.title,
                            "seconds": info.seconds,
                            "width": info.width,
                            "height": info.height,
                            "fps": info.fps,
                            "video_codec": info.video_codec,
                            "audio_codec": info.audio_codec,
                            "size": info.size,
                        }),
                    ));
                }
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                }
            }
        }
        (Method::Post, "/api/v1/ingest/link") => {
            let mut body = String::new();
            if req.as_reader().take(64 * 1024).read_to_string(&mut body).is_err() {
                let _ = req.respond(error_response(400, "Could not read request body"));
                return;
            }
            let Ok(parsed) = serde_json::from_str::<LinkReq>(&body) else {
                let _ = req.respond(error_response(400, "Invalid JSON: expected { \"url\": \"...\" }"));
                return;
            };
            let mode = parsed.mode.unwrap_or(ctx.default_mode);
            let (from, wish) = (origin(&req), parsed.wish());
            let result = match sent_before(ctx, from.as_ref()) {
                Some(item) => Ok(item),
                None => ctx.backend.ingest_link(parsed.url, mode, wish, from),
            };
            match result {
                Ok(item) => {
                    let _ = req.respond(json_response(202, &item));
                }
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                }
            }
        }
        (Method::Post, "/api/v1/playlist") => {
            let Some(asked) = read_json::<InfoReq>(&mut req) else {
                let _ = req.respond(error_response(400, "Invalid JSON: expected { \"url\": \"...\" }"));
                return;
            };
            let _ = match ctx.backend.playlist(&asked.url, MAX_LISTED) {
                Ok(p) => req.respond(json_response(200, &p)),
                Err(e) => req.respond(error_response(422, format!("{e:#}"))),
            };
        }
        // Whether a link is a page with pictures to choose from; then `playlist` lists them.
        (Method::Post, "/api/v1/gallery") => {
            let _ = match read_json::<InfoReq>(&mut req) {
                Some(asked) => req.respond(json_response(200, &serde_json::json!({ "gallery": ctx.backend.is_gallery(&asked.url) }))),
                None => req.respond(error_response(400, "Invalid JSON: expected { \"url\": \"...\" }")),
            };
        }
        (method, path) if path == "/api/v1/follows" || path.starts_with("/api/v1/follows/") => {
            let rest = path["/api/v1/follows".len()..].trim_start_matches('/').to_string();
            handle_follows(req, method, &rest, ctx);
        }
        (Method::Post, "/api/v1/diagnostics") => handle_diagnostics(req, ctx),
        // A path of its own, as an older version would take a piece for the whole file.
        (Method::Get, "/api/v1/ingest/piece") => {
            let _ = match origin(&req) {
                Some(from) => req.respond(json_response(200, &serde_json::json!({ "offset": ctx.uploads.arrived(&ctx.backend.download_dir(), &from) }))),
                None => req.respond(error_response(400, "Expected X-Phone-Id and X-Item-Key")),
            };
        }
        (Method::Delete, "/api/v1/ingest/piece") => {
            let _ = match origin(&req) {
                Some(from) => {
                    ctx.uploads.forget(&ctx.backend.download_dir(), &from);
                    ctx.makes.forget_photo(&from);
                    req.respond(json_response(200, &serde_json::json!({ "ok": true })))
                }
                None => req.respond(error_response(400, "Expected X-Phone-Id and X-Item-Key")),
            };
        }
        (Method::Post, "/api/v1/ingest/piece") => handle_piece(req, ctx, false),
        // A photo to change, in pieces too. It waits here for its request.
        (Method::Post, "/api/v1/make/photo") => handle_piece(req, ctx, true),
        (Method::Post, "/api/v1/make") => {
            let (Some(from), Some(wanted)) = (origin(&req), read_json::<Wanted>(&mut req)) else {
                let _ = req.respond(error_response(400, "Expected X-Phone-Id, X-Item-Key and { \"prompt\": \"...\" }"));
                return;
            };
            let item = sent_before(ctx, Some(&from)).map_or_else(|| ctx.makes.ask(&ctx.backend, from, &wanted), Ok);
            let _ = match item {
                Ok(item) => req.respond(json_response(202, &item)),
                Err(e) => req.respond(error_response(422, format!("{e:#}"))),
            };
        }
        (Method::Post, "/api/v1/ingest/upload") => handle_upload(req, ctx),
        (Method::Get, "/api/v1/events") => handle_sse(req, ctx),
        (Method::Post, "/api/v1/items/start-all") => {
            let started = ctx.backend.start_all();
            let _ = req.respond(json_response(200, &serde_json::json!({ "started": started })));
        }
        (Method::Post, "/api/v1/ytdlp/update") => match ctx.backend.update_ytdlp() {
            Ok(msg) => {
                let _ = req.respond(json_response(200, &serde_json::json!({ "message": msg })));
            }
            Err(e) => {
                let _ = req.respond(error_response(500, format!("{e:#}")));
            }
        },
        (method, path) if path == "/api/v1/library" || path.starts_with("/api/v1/library/") => {
            let rest = path["/api/v1/library".len()..].trim_start_matches('/').to_string();
            handle_library(req, method, &rest, ctx);
        }
        (method, path) if path.starts_with("/api/v1/items/") => handle_item_route(req, method, &path["/api/v1/items/".len()..], ctx),
        _ => {
            let _ = req.respond(error_response(404, "Not found"));
        }
    }
}

/// Files being uploaded to this program right now.
static RECEIVING: AtomicUsize = AtomicUsize::new(0);

/// When the last piece of a file ended that isn't whole yet.
static MORE_TO_COME: Mutex<Option<Instant>> = Mutex::new(None);

pub fn receiving() -> usize {
    // The moment between two pieces of a file is no time to shut down.
    let between = MORE_TO_COME.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < Duration::from_secs(30));
    RECEIVING.load(Ordering::Acquire).max(usize::from(between))
}

/// Counts as an upload for as long as it lives.
pub(crate) struct Receiving;

impl Receiving {
    pub(crate) fn begin() -> Self {
        RECEIVING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Receiving {
    fn drop(&mut self) {
        RECEIVING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn read_json<T: serde::de::DeserializeOwned>(req: &mut Request) -> Option<T> {
    let mut body = String::new();
    req.as_reader().take(64 * 1024).read_to_string(&mut body).ok()?;
    serde_json::from_str(&body).ok()
}

/// The followed channels: list, follow (or change the mode), stop following, look now.
fn handle_follows(mut req: Request, method: Method, rest: &str, ctx: &ServerCtx) {
    let Some(follows) = ctx.backend.follows() else {
        let _ = req.respond(error_response(500, "This PC has no place to keep followed channels"));
        return;
    };
    let answer = match (method, rest) {
        (Method::Get, "") => follows.shown().map(|f| serde_json::json!({ "follows": f })),
        (Method::Post, "") => {
            let Some(asked) = read_json::<LinkReq>(&mut req) else {
                let _ = req.respond(error_response(400, "Invalid JSON: expected { \"url\": \"...\" }"));
                return;
            };
            follows.add(&*ctx.backend, &asked.url, asked.mode.unwrap_or(ctx.default_mode), asked.wish()).map(|f| serde_json::json!(f))
        }
        (Method::Post, "check") => follows.check(&*ctx.backend, true).map(|n| serde_json::json!({ "added": n })),
        (Method::Delete, id) if library::is_id(id) => follows.remove(id).map(|gone| serde_json::json!({ "ok": gone })),
        _ => {
            let _ = req.respond(error_response(404, "Not found"));
            return;
        }
    };
    let _ = match answer {
        Ok(v) => req.respond(json_response(200, &v)),
        Err(e) => req.respond(error_response(422, format!("{e:#}"))),
    };
}

/// Held while a finished upload gets its name, so that two with the same one never collide.
static NAMING: Mutex<()> = Mutex::new(());

/// What a phone says about a file it sends.
struct Sent {
    filename: String,
    mode: IngestMode,
    wish: Wish,
}

impl Sent {
    fn of(req: &Request, ctx: &ServerCtx) -> Self {
        Self {
            filename: header_val(req, "X-Filename").unwrap_or("upload.bin").to_string(),
            mode: header_val(req, "X-Mode").and_then(IngestMode::parse).unwrap_or(ctx.default_mode),
            wish: Wish::parse(header_val(req, "X-Style"), header_val(req, "X-Size")),
        }
    }
}

/// Takes a piece of a file: from `X-Offset`, which must be where the last one ended, of
/// `X-File-Size` bytes in all. Answers with the item once the file is whole, and until then
/// with the offset to go on at.
fn handle_piece(mut req: Request, ctx: &ServerCtx, photo: bool) {
    let number = |name| header_val(&req, name).and_then(|v| v.parse::<u64>().ok());
    let (Some(from), Some(offset), Some(size), Some(len)) = (origin(&req), number("X-Offset"), number("X-File-Size"), req.body_length()) else {
        let _ = req.respond(error_response(400, "Expected X-Phone-Id, X-Item-Key, X-Offset, X-File-Size and Content-Length"));
        return;
    };
    let len = len as u64;
    if size > ctx.max_upload_bytes {
        let _ = req.respond(error_response(413, format!("Upload exceeds limit of {} bytes", ctx.max_upload_bytes)));
        return;
    }
    if size == 0 || offset.checked_add(len).is_none_or(|end| end > size) {
        let _ = req.respond(error_response(400, if size == 0 { "upload failed: the file is empty" } else { "The piece doesn't fit in the file" }));
        return;
    }
    if let Some(item) = sent_before(ctx, Some(&from)).or_else(|| ctx.makes.photo_here(&from).filter(|_| photo)) {
        let _ = req.respond(json_response(202, &item));
        return;
    }
    let sent = Sent::of(&req, ctx);
    let dir = ctx.backend.download_dir();
    let begun = std::fs::create_dir_all(&dir).context("creating download dir").and_then(|()| ctx.uploads.begin(&dir, &from, offset));
    let piece = match begun {
        Ok(Begun::Piece(p)) => p,
        Ok(Begun::At(have)) => {
            let _ = req.respond(go_on_at(409, have));
            return;
        }
        Ok(Begun::Taken(item)) => {
            let _ = req.respond(json_response(202, &item));
            return;
        }
        Err(e) => {
            let _ = req.respond(error_response(500, format!("upload failed: {e:#}")));
            return;
        }
    };
    let written = (|| -> Result<Option<u64>> {
        let mut buf = [0u8; 64 * 1024];
        let reader = req.as_reader();
        loop {
            // A lost connection ends the body early, with an error or without. What came stays.
            let n = reader.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return piece.end();
            }
            if !piece.write(&buf[..n])? {
                return Ok(None);
            }
        }
    })();
    let taken_over = || error_response(409, "The phone went on with this file on another connection");
    let _ = match written {
        Err(e) => req.respond(error_response(500, format!("upload failed: {e:#}"))),
        Ok(None) => req.respond(taken_over()),
        Ok(Some(have)) if have < size => {
            *MORE_TO_COME.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            // Less than was announced: the connection is gone, and nobody hears this.
            req.respond(go_on_at(if have == offset + len { 200 } else { 500 }, have))
        }
        Ok(Some(_)) => {
            // The phone gives up on a 4xx, and tries a 5xx again.
            let mut named = false;
            let item = piece.finish(|part| {
                let target = {
                    let _guard = NAMING.lock().unwrap_or_else(|e| e.into_inner());
                    let target = unique_path(&dir, &sent.filename);
                    std::fs::rename(part, &target).context("finalizing upload")?;
                    target
                };
                named = true;
                *MORE_TO_COME.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if photo { Ok(ctx.makes.photo_arrived(from, target)) } else { ctx.backend.ingest_file(target, sent.mode, sent.wish, Some(from)) }
            });
            match item {
                Some(Ok(item)) => req.respond(json_response(202, &item)),
                Some(Err(e)) => req.respond(error_response(if named { 422 } else { 500 }, format!("{e:#}"))),
                None => req.respond(taken_over()),
            }
        }
    };
}

fn go_on_at(status: u16, offset: u64) -> Response<io::Cursor<Vec<u8>>> {
    json_response(status, &serde_json::json!({ "error": "The file isn't whole yet", "offset": offset }))
}

/// A whole file in one go, as phone apps before 0.6 send it.
fn handle_upload(mut req: Request, ctx: &ServerCtx) {
    let _receiving = Receiving::begin();
    let sent = Sent::of(&req, ctx);
    let expected = req.body_length().map(|len| len as u64);
    if expected.is_some_and(|len| len > ctx.max_upload_bytes)
    {
        let _ = req.respond(error_response(413, format!("Upload exceeds limit of {} bytes", ctx.max_upload_bytes)));
        return;
    }
    let from = origin(&req);
    if let Some(item) = sent_before(ctx, from.as_ref()) {
        let _ = req.respond(json_response(202, &item));
        return;
    }
    let dir = ctx.backend.download_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let _ = req.respond(error_response(500, format!("creating download dir: {e}")));
        return;
    }
    let (target, partial, mut file) = {
        let _guard = NAMING.lock().unwrap_or_else(|e| e.into_inner());
        let target = unique_path(&dir, &sent.filename);
        let partial = partial_path(&target);
        match File::create_new(&partial) {
            Ok(file) => (target, partial, file),
            Err(e) => {
                let _ = req.respond(error_response(500, format!("creating partial upload: {e}")));
                return;
            }
        }
    };

    // The phone gives up on a 4xx, as the same file would be refused again, and retries a 5xx.
    let mut refused = None;
    let write_res = (|| -> Result<u64> {
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        let reader = req.as_reader();
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > ctx.max_upload_bytes {
                refused = Some(413);
                bail!("it is larger than the limit of {} bytes", ctx.max_upload_bytes);
            }
            file.write_all(&buf[..n])?;
        }
        file.flush()?;
        if total == 0 {
            refused = Some(400);
            bail!("the file is empty");
        }
        // A dropped connection ends the body early without an error.
        if let Some(expected) = expected.filter(|&len| len != total) {
            bail!("the connection dropped after {total} of {expected} bytes");
        }
        Ok(total)
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&partial);
        let _ = req.respond(error_response(refused.unwrap_or(500), format!("upload failed: {e:#}")));
        return;
    }
    if let Err(e) = std::fs::rename(&partial, &target) {
        let _ = std::fs::remove_file(&partial);
        let _ = req.respond(error_response(500, format!("finalizing upload: {e}")));
        return;
    }
    match ctx.backend.ingest_file(target, sent.mode, sent.wish, from) {
        Ok(item) => {
            let _ = req.respond(json_response(202, &item));
        }
        Err(e) => {
            let _ = req.respond(error_response(422, format!("{e:#}")));
        }
    }
}

/// The same as for an item of the queue, for one that is made for a phone.
fn handle_make_route(req: Request, method: Method, id: u64, action: Option<&str>, ctx: &ServerCtx) {
    let done = |r: Result<()>| match r {
        Ok(()) => json_response(200, &serde_json::json!({ "ok": true })),
        Err(e) => error_response(404, format!("{e:#}")),
    };
    let _ = match (method, action) {
        (Method::Post, Some("start")) => match ctx.makes.retry(&ctx.backend, id) {
            Ok(item) => req.respond(json_response(200, &item)),
            Err(e) => req.respond(error_response(404, format!("{e:#}"))),
        },
        (Method::Post, Some("retry")) => req.respond(done(ctx.makes.retry(&ctx.backend, id).map(|_| ()))),
        (Method::Post, Some("cancel")) => req.respond(done(ctx.makes.cancel(id))),
        (Method::Delete, None) => req.respond(done(ctx.makes.remove(id))),
        (Method::Get, Some("path")) => {
            let here = req.remote_addr().is_some_and(|a| a.ip().is_loopback());
            match ctx.makes.file(id).filter(|_| here) {
                Some(p) => req.respond(json_response(200, &serde_json::json!({ "path": p }))),
                None => req.respond(error_response(404, "No finished file")),
            }
        }
        (Method::Get, Some("thumbnail")) => match ctx.makes.thumbnail(id) {
            Some(png) => {
                let mut resp = Response::from_data(png);
                if let Ok(h) = Header::from_bytes("Content-Type", "image/png") {
                    resp = resp.with_header(h);
                }
                req.respond(resp)
            }
            None => req.respond(error_response(404, "No thumbnail available")),
        },
        (Method::Get, Some("output")) => match ctx.makes.file(id) {
            Some(path) => {
                send_file(req, &path);
                return;
            }
            None => req.respond(error_response(404, "No finished file available")),
        },
        _ => req.respond(error_response(404, "Not found")),
    };
}

fn handle_item_route(req: Request, method: Method, rest: &str, ctx: &ServerCtx) {
    let (id_str, action) = match rest.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let Ok(id) = id_str.parse::<u64>() else {
        let _ = req.respond(error_response(400, "Invalid item id"));
        return;
    };
    if Makes::owns(id) {
        handle_make_route(req, method, id, action, ctx);
        return;
    }
    match (method, action) {
        (Method::Post, Some("start")) => match ctx.backend.start_item(id) {
            Ok(item) => {
                let _ = req.respond(json_response(200, &item));
            }
            Err(e) => {
                let _ = req.respond(error_response(404, format!("{e:#}")));
            }
        },
        // The window on this PC asks, to play it or show its folder; a phone has no use for it.
        (Method::Get, Some("path")) => {
            let here = req.remote_addr().is_some_and(|a| a.ip().is_loopback());
            let _ = match ctx.backend.output_file(id).filter(|_| here) {
                Some(p) => req.respond(json_response(200, &serde_json::json!({ "path": p }))),
                None => req.respond(error_response(404, "No finished file")),
            };
        }
        (Method::Post, Some("cancel")) => match ctx.backend.cancel_item(id) {
            Ok(()) => {
                let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
            }
            Err(e) => {
                let _ = req.respond(error_response(404, format!("{e:#}")));
            }
        },
        (Method::Post, Some("retry")) => match ctx.backend.retry_item(id) {
            Ok(()) => {
                let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
            }
            Err(e) => {
                let _ = req.respond(error_response(404, format!("{e:#}")));
            }
        },
        (Method::Delete, None) => match ctx.backend.remove_item(id) {
            Ok(()) => {
                let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
            }
            Err(e) => {
                let _ = req.respond(error_response(404, format!("{e:#}")));
            }
        },
        (Method::Get, Some("thumbnail")) => match ctx.backend.thumbnail_png(id) {
            Some(bytes) => {
                let mut resp = Response::from_data(bytes);
                if let Ok(h) = Header::from_bytes("Content-Type", "image/png") {
                    resp = resp.with_header(h);
                }
                let _ = req.respond(resp);
            }
            None => {
                let _ = req.respond(error_response(404, "No thumbnail available"));
            }
        },
        (Method::Get, Some("output")) => handle_output_download(req, id, ctx),
        _ => {
            let _ = req.respond(error_response(404, "Not found"));
        }
    }
}

/// Keeps a self-check report from the phone and hands it to the window, if there is one.
fn handle_diagnostics(mut req: Request, ctx: &ServerCtx) {
    let mut body = String::new();
    if req.as_reader().take(report::MAX_BYTES + 1).read_to_string(&mut body).is_err() {
        let _ = req.respond(error_response(400, "Could not read the report"));
        return;
    }
    if body.len() as u64 > report::MAX_BYTES {
        let _ = req.respond(error_response(413, "The report is too large"));
        return;
    }
    let parsed = match PhoneReport::parse(&body) {
        Ok(r) => r,
        Err(e) => {
            let _ = req.respond(error_response(400, format!("{e:#}")));
            return;
        }
    };
    let saved = ctx.backend.report_dir().context("APPDATA is not set").and_then(|dir| report::save(&dir, &parsed));
    match saved {
        Ok(path) => {
            tracing::info!(summary = %parsed.summary(), path = %path.display(), "phone check received");
            ctx.backend.phone_report(parsed);
            let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
        }
        Err(e) => {
            let _ = req.respond(error_response(500, format!("{e:#}")));
        }
    }
}

/// The finished items of the phone that asks, and small copies of them.
fn handle_library(mut req: Request, method: Method, rest: &str, ctx: &ServerCtx) {
    let phone = match header_val(&req, "X-Phone-Id") {
        Some(p) if library::is_id(p) => p.to_string(),
        _ => {
            let _ = req.respond(error_response(400, "Expected the phone's id in X-Phone-Id"));
            return;
        }
    };
    let Some(lib) = ctx.backend.library() else {
        let _ = req.respond(error_response(500, "APPDATA is not set"));
        return;
    };
    let (key, action) = rest.split_once('/').map_or((rest, None), |(k, a)| (k, Some(a)));
    if key.is_empty() {
        let _ = match lib.of(&phone) {
            Ok(items) if method == Method::Get => req.respond(json_response(200, &serde_json::json!({ "items": library_json(&items, &ctx.copies.of(&phone)) }))),
            Ok(_) => req.respond(error_response(404, "Not found")),
            Err(e) => req.respond(error_response(500, format!("{e:#}"))),
        };
        return;
    }
    if method == Method::Delete && action.is_none() {
        ctx.copies.remove(&phone, key);
        let _ = match lib.remove(&phone, key) {
            Ok(()) => req.respond(json_response(200, &serde_json::json!({ "ok": true }))),
            Err(e) => req.respond(error_response(500, format!("{e:#}"))),
        };
        return;
    }
    let record = match lib.get(&phone, key) {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = req.respond(error_response(404, "This file is no longer on the PC"));
            return;
        }
        Err(e) => {
            let _ = req.respond(error_response(500, format!("{e:#}")));
            return;
        }
    };
    match (method, action) {
        (Method::Get, Some("file")) => send_file(req, &record.file),
        (Method::Get, Some("thumbnail")) => {
            let _ = match library_thumbnail(ctx, &lib, &record) {
                Ok(png) => {
                    let mut resp = Response::from_data(png);
                    if let Ok(h) = Header::from_bytes("Content-Type", "image/png") {
                        resp = resp.with_header(h);
                    }
                    req.respond(resp)
                }
                Err(e) => req.respond(error_response(404, format!("{e:#}"))),
            };
        }
        (Method::Post, Some("copy")) => {
            #[derive(Deserialize)]
            struct CopyReq {
                preset: share::Preset,
            }
            let mut body = String::new();
            let read = req.as_reader().take(4096).read_to_string(&mut body);
            let Some(wanted) = read.ok().and_then(|_| serde_json::from_str::<CopyReq>(&body).ok()) else {
                let _ = req.respond(error_response(400, "Invalid JSON: expected { \"preset\": \"phone\" }"));
                return;
            };
            // Asked for before, and still there.
            let have = lib.of(&phone).ok().and_then(|all| all.into_iter().find(|r| r.copy_of.as_deref() == Some(key) && r.preset == Some(wanted.preset)));
            if let Some(r) = have {
                let _ = req.respond(json_response(200, &library_json(&[r], &[])[0]));
                return;
            }
            let Some(tools) = ctx.backend.tools() else {
                let _ = req.respond(error_response(503, "Upscaler is still starting up"));
                return;
            };
            let _ = match ctx.copies.start(tools, lib, &record, wanted.preset) {
                Ok(m) => req.respond(json_response(202, &library_json(&[], &[m])[0])),
                Err(e) => req.respond(error_response(422, format!("{e:#}"))),
            };
        }
        _ => {
            let _ = req.respond(error_response(404, "Not found"));
        }
    }
}

/// The list as phones get it: copies being made first. Where files are on this PC stays here.
fn library_json(items: &[Record], making: &[share::Making]) -> Vec<serde_json::Value> {
    let copies = making.iter().map(|m| {
        serde_json::json!({
            "key": m.key, "name": m.name, "state": if m.error.is_some() { "failed" } else { "making" },
            "fraction": m.fraction, "error": m.error, "width": m.width, "height": m.height,
            "copy_of": m.copy_of, "preset": m.preset,
        })
    });
    let done = items.iter().map(|r| {
        serde_json::json!({
            "key": r.key, "name": r.name, "state": "ready", "kind": r.kind, "width": r.width, "height": r.height,
            "seconds": r.seconds, "bytes": r.bytes, "finished_unix_ms": r.finished_unix_ms,
            "copy_of": r.copy_of, "preset": r.preset,
        })
    });
    copies.chain(done).collect()
}

/// Made the first time it is asked for, then kept.
fn library_thumbnail(ctx: &ServerCtx, lib: &Library, r: &Record) -> Result<Vec<u8>> {
    let path = lib.thumb_path(r);
    if let Ok(png) = std::fs::read(&path) {
        return Ok(png);
    }
    let tools = ctx.backend.tools().context("Upscaler is still starting up")?;
    let png = crate::queue::make_thumbnail_png(&tools, &Media::probe(&tools, &r.file)?)?;
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_ok()
    {
        let _ = std::fs::write(&path, &png);
    }
    Ok(png)
}

fn handle_output_download(req: Request, id: u64, ctx: &ServerCtx) {
    match ctx.backend.output_file(id) {
        Some(path) => send_file(req, &path),
        None => {
            let _ = req.respond(error_response(404, "No finished file available"));
        }
    }
}

/// Names this version of a file, so that a phone can tell whether what it has is part of it.
fn version_tag(meta: &std::fs::Metadata) -> Option<String> {
    let changed = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(format!("\"{:x}-{:x}\"", meta.len(), changed.as_nanos()))
}

/// Sends a file, or the part of it that a player asks for, or that a phone still misses.
fn send_file(req: Request, path: &Path) {
    let Ok(mut file) = File::open(path) else {
        let _ = req.respond(error_response(404, "File no longer exists"));
        return;
    };
    let Ok(meta) = file.metadata() else {
        let _ = req.respond(error_response(500, "Could not stat file"));
        return;
    };
    let total = meta.len();
    let filename = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "output.bin".into());
    let mime = mime_for(path);
    let version = version_tag(&meta);
    // Asked with If-Range, the rest is only of use if the file is still the same.
    let same = header_val(&req, "If-Range").is_none_or(|v| Some(v) == version.as_deref());
    let range = header_val(&req, "Range").filter(|_| same).map(str::to_string);

    let (status, start, len, content_range) = match range {
        Some(ref r) => match parse_range(r, total) {
            Some((s, e)) => (206, s, e - s + 1, Some(format!("bytes {s}-{e}/{total}"))),
            None => {
                let mut resp = error_response(416, "Invalid byte range");
                for (k, v) in [("Content-Range", Some(format!("bytes */{total}"))), ("ETag", version)] {
                    if let Some(h) = v.and_then(|v| Header::from_bytes(k, v).ok()) {
                        resp.add_header(h);
                    }
                }
                let _ = req.respond(resp);
                return;
            }
        },
        None => (200, 0, total, None),
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        let _ = req.respond(error_response(500, "Seek failed"));
        return;
    }
    let mut headers = Vec::new();
    for (k, v) in [
        ("Content-Type", mime.to_string()),
        ("Accept-Ranges", "bytes".to_string()),
        ("Content-Disposition", format!("attachment; filename=\"{}\"", filename.replace('"', "_"))),
    ] {
        if let Ok(h) = Header::from_bytes(k, v) {
            headers.push(h);
        }
    }
    if let Some(cr) = content_range
        && let Ok(h) = Header::from_bytes("Content-Range", cr)
    {
        headers.push(h);
    }
    if let Some(h) = version.and_then(|v| Header::from_bytes("ETag", v).ok()) {
        headers.push(h);
    }
    let body = file.take(len);
    // With its length told, or a phone couldn't show how far it is.
    let resp = Response::new(StatusCode(status), headers, body, Some(len as usize), None).with_chunked_threshold(usize::MAX);
    let _ = req.respond(resp);
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("png") => "image/png",
        Some("jpg" | "jpeg" | "jfif") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    }
}

fn handle_sse(req: Request, ctx: &ServerCtx) {
    let made = ctx.makes.subscribe();
    let rx = ctx.backend.subscribe();
    let mut writer = req.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Accel-Buffering: no\r\n\r\n";
    if writer.write_all(head.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    let mut told = Instant::now();
    while !ctx.stop.load(Ordering::Acquire) {
        let mut events = Vec::new();
        match rx.recv_timeout(Duration::from_millis(400)) {
            // The phone takes this for everything there is.
            Ok(QueueEvent::Snapshot { mut items }) => {
                items.extend(ctx.makes.items());
                events.push(QueueEvent::Snapshot { items });
            }
            Ok(ev) => events.push(ev),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        events.extend(made.try_iter());
        let mut text: String = events.iter().map(|ev| format!("data: {}\n\n", serde_json::to_string(ev).unwrap_or_else(|_| "{}".into()))).collect();
        if text.is_empty() {
            if told.elapsed() < Duration::from_secs(15) {
                continue;
            }
            text = ": keepalive\n\n".into();
        }
        told = Instant::now();
        if writer.write_all(text.as_bytes()).is_err() || writer.flush().is_err() {
            return;
        }
    }
}

/// Registers `upscaler-daemon.exe` to start silently on Windows login via the user's Startup
/// folder (`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\Upscaler Companion.vbs`),
/// so the low-energy background proxy is always ready on Wi-Fi without opening a window.
#[cfg(windows)]
pub fn install_startup(daemon_exe: &Path) -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    let startup = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
    std::fs::create_dir_all(&startup)?;
    let link = startup.join("Upscaler Companion.vbs");
    let exe = daemon_exe.display().to_string().replace('"', "\"\"");
    let script = format!("CreateObject(\"WScript.Shell\").Run \"\"\"{exe}\"\"\", 0, False\r\n");
    std::fs::write(&link, script).with_context(|| format!("writing {}", link.display()))?;
    Ok(link)
}

#[cfg(not(windows))]
pub fn install_startup(_daemon_exe: &Path) -> Result<PathBuf> {
    bail!("Windows Startup registration is only supported on Windows")
}

/// Removes the Windows Startup entry if present.
#[cfg(windows)]
pub fn uninstall_startup() -> Result<bool> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    let link = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup\Upscaler Companion.vbs");
    if link.exists() {
        std::fs::remove_file(&link)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(not(windows))]
pub fn uninstall_startup() -> Result<bool> {
    Ok(false)
}

/// Reports whether the Windows Startup launcher for `upscaler-daemon` is currently installed.
#[cfg(windows)]
pub fn is_startup_installed() -> bool {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .is_some_and(|a| a.join(r"Microsoft\Windows\Start Menu\Programs\Startup\Upscaler Companion.vbs").is_file())
}

#[cfg(not(windows))]
pub fn is_startup_installed() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{HealthSnapshot, ItemSnapshot, ItemState, QueueEvent};
    use std::net::TcpStream;
    use std::sync::mpsc::Receiver;

    struct DummyBackend {
        dir: PathBuf,
        items: Mutex<Vec<ItemSnapshot>>,
        uploaded: Mutex<Vec<PathBuf>>,
        wishes: Mutex<Vec<Wish>>,
        listeners: Mutex<Vec<std::sync::mpsc::Sender<QueueEvent>>>,
    }

    impl DummyBackend {
        fn new(dir: &Path) -> Arc<Self> {
            Arc::new(Self { dir: dir.into(), items: Mutex::default(), uploaded: Mutex::default(), wishes: Mutex::default(), listeners: Mutex::default() })
        }
    }

    impl CompanionBackend for DummyBackend {
        /// Writes down what was asked. "slow" goes on until it is cancelled, once.
        fn make_picture(&self, request: &crate::studio::Request, cancel: &crate::job::Cancel, report: &mut dyn FnMut(crate::job::Progress)) -> Result<PathBuf> {
            let (prompt, once) = (request.task.prompt(), self.dir.join("was-slow"));
            report(crate::job::Progress { stage: "Making the picture".into(), fraction: Some(0.5), ..Default::default() });
            if prompt.contains("slow") && !once.exists() {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::fs::write(once, "")?;
                return Err(crate::job::Cancelled.into());
            }
            let file = self.dir.join(format!("{prompt}.png"));
            let source = request.source.as_ref().map(|p| std::fs::read_to_string(p).unwrap()).unwrap_or_default();
            std::fs::write(&file, format!("{prompt}|{source}"))?;
            Ok(file)
        }
        fn why_no_pictures(&self) -> Option<String> {
            self.dir.join("no-comfyui").exists().then(|| "ComfyUI isn't there".into())
        }
        fn makes_file(&self) -> Option<PathBuf> {
            Some(self.dir.join("makes.json"))
        }
        fn health(&self) -> HealthSnapshot {
            HealthSnapshot {
                app: "Upscaler".into(),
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
        fn ingest_watched(&self, _: PathBuf, _: PathBuf) -> Result<()> {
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
            let _ = tx.send(QueueEvent::Snapshot { items: self.items() });
            self.listeners.lock().unwrap().push(tx);
            rx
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
        fn tools(&self) -> Option<crate::tools::Tools> {
            None
        }
    }

    fn raw_http(port: u16, req: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let text = String::from_utf8_lossy(&out).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        (status, body.to_string())
    }

    #[test]
    fn token_and_filename_and_range_validation() {
        assert!(token_matches("Bearer abc123", "abc123"));
        assert!(!token_matches("Bearer abc124", "abc123"));
        assert!(!token_matches("Basic abc123", "abc123"));
        assert_eq!(sanitize_upload_name("../../evil/photo:1*.jpg"), "photo_1_.jpg");
        assert_eq!(sanitize_upload_name("CON.png"), "file_CON.png");
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-110", 100), None);
        assert!(pairing_uri("My PC", "192.168.1.5", 7865, "tok").starts_with("upscaler://pair?v=1&name=My%20PC&host=192.168.1.5&port=7865&token=tok"));
        let (size, rgba) = qr_rgba("upscaler://pair?v=1", 4).unwrap();
        assert_eq!(rgba.len(), size as usize * size as usize * 4);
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
        head("POST /api/v1/ingest/piece", key, &format!("X-Filename: film.mp4\r\nX-Mode: upscale\r\nX-Style: natural\r\nX-Size: 4k\r\nX-Offset: {offset}\r\nX-File-Size: {size}\r\nContent-Length: {len}\r\n"))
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
        let srv = start_within(limits, backend.clone(), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false).unwrap();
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
        let srv = start_within(limits, DummyBackend::new(&dir), "127.0.0.1", 0, "secret-token-value".into(), IngestMode::Queue, 1_000_000, false).unwrap();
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
        assert_eq!(*backend.wishes.lock().unwrap(), [Wish::parse(Some("natural"), Some("4k"))]);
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
        assert!(backend.uploaded.lock().unwrap().is_empty() && item(srv.port, photo).is_null());
        assert_eq!(ask(srv.port, photo, r#"{"prompt": "add snow", "photo": true}"#).0, 202);
        until(srv.port, photo, "done");
        assert_eq!(std::fs::read_to_string(dir.join("add snow.png")).unwrap(), "add snow|abcdef");
        assert_eq!(std::fs::read_to_string(dir.join("me.jpg")).unwrap(), "abcdef", "the photo stays, and there is one");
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
}
