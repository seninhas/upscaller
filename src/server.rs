//! Local Wi-Fi LAN HTTP/1.1 + SSE companion server for the Android companion app.
//!
//! Runs either embedded inside `upscaler-gui` or headless inside `upscaler serve` /
//! `upscaler-daemon`. All requests under `/api/v1/*` require a shared Bearer token paired
//! once via QR code (`upscaler://pair?...`). Uploads stream straight from the socket into
//! `<download_dir>/<name>.partial.<ext>` and rename atomically on completion, using constant
//! memory regardless of file size.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, Server as HttpServer, StatusCode};

use crate::config::Companion;
use crate::job::partial_path;
use crate::library::{self, Library, Origin, Record};
use crate::media::Media;
use crate::queue::{CompanionBackend, IngestMode, ItemSnapshot, ItemState};
use crate::report::{self, PhoneReport};
use crate::share::{self, Copies};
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
    let addr = format!("{bind}:{port}");
    let http = Arc::new(HttpServer::http(&addr).map_err(|e| anyhow::anyhow!("binding companion server on {addr}: {e}"))?);
    let actual_port = http.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    let host_ip = local_lan_ip();
    let host_name = backend.health().host_name;
    let mut mdns = if advertise_mdns { start_mdns(&host_name, &host_ip, actual_port) } else { None };
    let announced = mdns.is_some();
    let (mdns_name, mut mdns_ip) = (host_name.clone(), host_ip.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let ctx = Arc::new(ServerCtx {
        backend,
        token: token.clone(),
        default_mode,
        max_upload_bytes,
        stop: Arc::clone(&stop),
        copies: Arc::default(),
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
            let last = *ctx.last_request.lock().unwrap_or_else(|e| e.into_inner());
            awake.update(last, || ctx.copies.busy() || ctx.backend.items().iter().any(|i| i.phone.is_some() && i.busy()));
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
    backend: Arc<dyn CompanionBackend>,
    token: String,
    default_mode: IngestMode,
    max_upload_bytes: u64,
    stop: Arc<AtomicBool>,
    copies: Arc<Copies>,
    /// When a paired phone last asked for something.
    last_request: Mutex<Option<Instant>>,
    wake: Mutex<Option<wake::Target>>,
}

impl ServerCtx {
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
    if let Some(i) = ctx.backend.items().into_iter().find(|i| i.key.as_deref() == Some(&from.key)) {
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
            health["features"] = serde_json::json!(["library", "copy", "playlist", "follow"]);
            let _ = req.respond(json_response(200, &health));
        }
        (Method::Get, "/api/v1/items") => {
            let _ = req.respond(json_response(200, &serde_json::json!({ "items": ctx.backend.items(), "receiving": receiving() })));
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
            let from = origin(&req);
            let result = match sent_before(ctx, from.as_ref()) {
                Some(item) => Ok(item),
                None => ctx.backend.ingest_link(parsed.url, mode, from),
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
        (method, path) if path == "/api/v1/follows" || path.starts_with("/api/v1/follows/") => {
            let rest = path["/api/v1/follows".len()..].trim_start_matches('/').to_string();
            handle_follows(req, method, &rest, ctx);
        }
        (Method::Post, "/api/v1/diagnostics") => handle_diagnostics(req, ctx),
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

pub fn receiving() -> usize {
    RECEIVING.load(Ordering::Acquire)
}

struct Receiving;

impl Receiving {
    fn begin() -> Self {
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
            follows.add(&*ctx.backend, &asked.url, asked.mode.unwrap_or(ctx.default_mode)).map(|f| serde_json::json!(f))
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

fn handle_upload(mut req: Request, ctx: &ServerCtx) {
    let _receiving = Receiving::begin();
    let filename = header_val(&req, "X-Filename").unwrap_or("upload.bin").to_string();
    let mode = header_val(&req, "X-Mode").and_then(IngestMode::parse).unwrap_or(ctx.default_mode);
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
    // Synchronize path allocation so two concurrent uploads with the same name never collide.
    static ALLOC_LOCK: Mutex<()> = Mutex::new(());
    let (target, partial, mut file) = {
        let _guard = ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = unique_path(&dir, &filename);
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
    match ctx.backend.ingest_file(target, mode, from) {
        Ok(item) => {
            let _ = req.respond(json_response(202, &item));
        }
        Err(e) => {
            let _ = req.respond(error_response(422, format!("{e:#}")));
        }
    }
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

/// Sends a file, or the part of it that a player asks for.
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
    let range = header_val(&req, "Range").map(str::to_string);

    let (status, start, len, content_range) = match range {
        Some(ref r) => match parse_range(r, total) {
            Some((s, e)) => (206, s, e - s + 1, Some(format!("bytes {s}-{e}/{total}"))),
            None => {
                let _ = req.respond(error_response(416, "Invalid byte range"));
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
    let body = file.take(len);
    let resp = Response::new(StatusCode(status), headers, body, Some(len as usize), None);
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
    let rx = ctx.backend.subscribe();
    let mut writer = req.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Accel-Buffering: no\r\n\r\n";
    if writer.write_all(head.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    while !ctx.stop.load(Ordering::Acquire) {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(ev) => {
                let json = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                if writer.write_all(format!("data: {json}\n\n").as_bytes()).is_err() || writer.flush().is_err() {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if ctx.stop.load(Ordering::Acquire) {
                    return;
                }
                if writer.write_all(b": keepalive\n\n").is_err() || writer.flush().is_err() {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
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
    }

    impl CompanionBackend for DummyBackend {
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
        fn ingest_link(&self, url: String, mode: IngestMode, _: Option<Origin>) -> Result<ItemSnapshot> {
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
        fn ingest_file(&self, path: PathBuf, mode: IngestMode, from: Option<Origin>) -> Result<ItemSnapshot> {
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
        let backend = Arc::new(DummyBackend { dir: dir.clone(), items: Mutex::default(), uploaded: Mutex::default() });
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
        backend.ingest_file(dir.join("a.png"), IngestMode::Queue, None).unwrap();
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
        let backend = Arc::new(DummyBackend { dir: dir.clone(), items: Mutex::new(Vec::new()), uploaded: Mutex::new(Vec::new()) });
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
}
