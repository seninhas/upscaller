//! HTTP/1.1 route handlers and event-driven SSE stream for the LAN companion server.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, StatusCode};

use super::ServerCtx;
use super::auth::{identity_proof, parse_range, token_matches, unique_path};
use crate::fetch;
use crate::job::partial_path;
use crate::library::{self, Library, Origin, Record};
use crate::make::{Makes, Wanted};
use crate::media::Media;
use crate::options::Wish;
use crate::queue::{IngestMode, ItemSnapshot, ItemState, QueueEvent};
use crate::report::{self, PhoneReport};
use crate::share;
use crate::upload::Begun;

/// The most videos listed from one playlist.
pub const MAX_LISTED: usize = 200;
/// Maximum upload size for an inpainting mask PNG (20 MB).
const MAX_MASK_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum upload size for a reference photo (25 MiB).
const MAX_REF_BYTES: u64 = 25 * 1024 * 1024;
/// Standard 8-byte PNG magic header.
const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
/// Image magic extensions accepted by `POST /api/v1/make/ref`.
const REF_IMAGE_EXTS: &[&str] = &["png", "jpg", "webp", "gif", "jxr", "tiff", "bmp", "avif", "heic"];

/// Files being uploaded to this program right now.
static RECEIVING: AtomicUsize = AtomicUsize::new(0);

/// When the last piece of a file ended that isn't whole yet.
static MORE_TO_COME: Mutex<Option<Instant>> = Mutex::new(None);

/// Held while a finished upload gets its name, so that two with the same one never collide.
static NAMING: Mutex<()> = Mutex::new(());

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

pub(crate) fn header_val<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

pub(crate) fn is_authorized(req: &Request, expected_token: &str) -> bool {
    header_val(req, "Authorization").is_some_and(|v| token_matches(v, expected_token))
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

pub(crate) fn json_response(status: u16, value: &impl Serialize) -> Response<io::Cursor<Vec<u8>>> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(bytes).with_status_code(StatusCode(status));
    if let Ok(h) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp = resp.with_header(h);
    }
    resp
}

pub(crate) fn error_response(status: u16, message: impl Into<String>) -> Response<io::Cursor<Vec<u8>>> {
    let mut resp = json_response(status, &serde_json::json!({ "error": message.into() }));
    if matches!(status, 400 | 401 | 413 | 503)
        && let Ok(h) = Header::from_bytes("Connection", "close")
    {
        resp = resp.with_header(h);
    }
    resp
}

/// Strips untrusted `#upscaler-name=` fragments and blocks loopback / link-local SSRF targets
/// on external URLs submitted through the LAN companion API.
fn sanitize_companion_url(raw: &str) -> Result<String> {
    let stripped = fetch::plain_link(raw.trim()).to_string();
    fetch::check_companion_url(&stripped)?;
    Ok(stripped)
}

#[derive(Deserialize)]
struct InfoReq {
    url: String,
}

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

pub(crate) fn handle_request(mut req: Request, ctx: &ServerCtx) {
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

    if !is_authorized(&req, &ctx.token) {
        let _ = req.respond(error_response(401, "Missing or invalid Bearer token"));
        return;
    }

    *ctx.last_request.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());

    match (method, path) {
        (Method::Get, "/api/v1/health") => {
            let mut snap = ctx.backend.health();
            let makes = ctx.makes.items();
            if makes.iter().any(|i| i.state == ItemState::Working) {
                snap.active_upscale = true;
            }
            snap.queued_count += makes.iter().filter(|i| i.state == ItemState::Queued).count();
            let mut health = serde_json::to_value(snap).unwrap_or_default();
            health["wake"] = serde_json::to_value(ctx.wake.lock().unwrap_or_else(|e| e.into_inner()).clone()).unwrap_or_default();
            // What an app can count on here, as it may be newer than this program.
            let mut features = vec![
                "library",
                "copy",
                "playlist",
                "follow",
                "resume",
                "wishes",
                "make",
                "make_clip",
                "make_mask",
                "make_refs",
                "make_url",
                "finish",
                "cubiculum_gallery",
                "cubiculum_models",
            ];
            if let Some(tools) = ctx.backend.tools() {
                if tools.gallery_dl.is_some() {
                    features.push("gallery");
                }
                if tools.face.is_some() {
                    features.push("faces");
                }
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
            let url = match sanitize_companion_url(&parsed.url) {
                Ok(u) => u,
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                    return;
                }
            };
            match ctx.backend.link_info(&url) {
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
            let url = match fetch::companion_link(&parsed.url) {
                Ok(u) => u,
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                    return;
                }
            };
            let mode = parsed.mode.unwrap_or(ctx.default_mode);
            let (from, wish) = (origin(&req), parsed.wish());
            let result = match sent_before(ctx, from.as_ref()) {
                Some(item) => Ok(item),
                None => ctx.backend.ingest_link(url, mode, wish, from),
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
            let url = match sanitize_companion_url(&asked.url) {
                Ok(u) => u,
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                    return;
                }
            };
            let _ = match ctx.backend.playlist(&url, MAX_LISTED) {
                Ok(p) => req.respond(json_response(200, &p)),
                Err(e) => req.respond(error_response(422, format!("{e:#}"))),
            };
        }
        // Whether a link is a page with pictures to choose from; then `playlist` lists them.
        (Method::Post, "/api/v1/gallery") => {
            let Some(asked) = read_json::<InfoReq>(&mut req) else {
                let _ = req.respond(error_response(400, "Invalid JSON: expected { \"url\": \"...\" }"));
                return;
            };
            let url = match sanitize_companion_url(&asked.url) {
                Ok(u) => u,
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                    return;
                }
            };
            let _ = req.respond(json_response(200, &serde_json::json!({ "gallery": ctx.backend.is_gallery(&url) })));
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
                    ctx.makes.cancel_staged(&from);
                    req.respond(json_response(200, &serde_json::json!({ "ok": true })))
                }
                None => req.respond(error_response(400, "Expected X-Phone-Id and X-Item-Key")),
            };
        }
        (Method::Post, "/api/v1/ingest/piece") => handle_piece(req, ctx, false),
        // A photo to change or animate, in pieces too. It waits here for its request.
        (Method::Post, "/api/v1/make/photo") => handle_piece(req, ctx, true),
        // Optional grayscale PNG mask for a photo edit.
        (Method::Post, "/api/v1/make/mask") => handle_make_mask(req, ctx),
        // Optional multi-reference image (`X-Ref-Index: 0..=3`) for picture or photo edit.
        (Method::Post, "/api/v1/make/ref") => handle_make_ref(req, ctx),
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
        (Method::Get, "/api/v1/cubiculum/models") => handle_cubiculum_models(req, ctx),
        (method, path) if path == "/api/v1/cubiculum/works" || path.starts_with("/api/v1/cubiculum/works/") => {
            let rest = path["/api/v1/cubiculum/works".len()..].trim_start_matches('/').to_string();
            handle_cubiculum_works(req, method, &rest, ctx);
        }
        (method, path) if path.starts_with("/api/v1/items/") => handle_item_route(req, method, &path["/api/v1/items/".len()..], ctx),
        _ => {
            let _ = req.respond(error_response(404, "Not found"));
        }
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
            let url = match sanitize_companion_url(&asked.url) {
                Ok(u) => u,
                Err(e) => {
                    let _ = req.respond(error_response(422, format!("{e:#}")));
                    return;
                }
            };
            follows.add(&*ctx.backend, &url, asked.mode.unwrap_or(ctx.default_mode), asked.wish()).map(|f| serde_json::json!(f))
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
        req.skip_body_drain();
        let _ = req.respond(json_response(202, &item));
        return;
    }
    let sent = Sent::of(&req, ctx);
    let dir = ctx.backend.download_dir();
    let begun = std::fs::create_dir_all(&dir).context("creating download dir").and_then(|()| ctx.uploads.begin(&dir, &from, offset));
    let piece = match begun {
        Ok(Begun::Piece(p)) => p,
        Ok(Begun::At(have)) => {
            req.skip_body_drain();
            let _ = req.respond(go_on_at(409, have));
            return;
        }
        Ok(Begun::Taken(item)) => {
            req.skip_body_drain();
            let _ = req.respond(json_response(202, &item));
            return;
        }
        Err(e) => {
            req.skip_body_drain();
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
        Err(e) => {
            req.skip_body_drain();
            req.respond(error_response(500, format!("upload failed: {e:#}")))
        }
        Ok(None) => {
            req.skip_body_drain();
            req.respond(taken_over())
        }
        Ok(Some(have)) if have < size => {
            *MORE_TO_COME.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            // Less than was announced: the connection is gone, and nobody hears this.
            if have != offset + len {
                req.skip_body_drain();
            }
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
    if expected.is_some_and(|len| len > ctx.max_upload_bytes) {
        let _ = req.respond(error_response(413, format!("Upload exceeds limit of {} bytes", ctx.max_upload_bytes)));
        return;
    }
    let from = origin(&req);
    if let Some(item) = sent_before(ctx, from.as_ref()) {
        req.skip_body_drain();
        let _ = req.respond(json_response(202, &item));
        return;
    }
    let dir = ctx.backend.download_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        req.skip_body_drain();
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
                req.skip_body_drain();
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
        req.skip_body_drain();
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

/// Receives a single-shot grayscale PNG mask for a pending `/api/v1/make` edit request.
fn handle_make_mask(mut req: Request, ctx: &ServerCtx) {
    let _receiving = Receiving::begin();
    let Some(from) = origin(&req) else {
        let _ = req.respond(error_response(400, "Expected X-Phone-Id and X-Item-Key"));
        return;
    };
    if sent_before(ctx, Some(&from)).is_some() {
        req.skip_body_drain();
        let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
        return;
    }
    let limit = ctx.max_upload_bytes.min(MAX_MASK_BYTES);
    let expected = req.body_length().map(|len| len as u64);
    if expected.is_some_and(|len| len > limit) {
        let _ = req.respond(error_response(413, format!("Mask upload exceeds limit of {limit} bytes")));
        return;
    }
    let mut bytes = Vec::new();
    if let Err(e) = req.as_reader().take(limit + 1).read_to_end(&mut bytes) {
        req.skip_body_drain();
        let _ = req.respond(error_response(500, format!("mask upload failed: {e}")));
        return;
    }
    if bytes.is_empty() {
        let _ = req.respond(error_response(400, "upload failed: the mask is empty"));
        return;
    }
    if bytes.len() as u64 > limit {
        req.skip_body_drain();
        let _ = req.respond(error_response(413, format!("Mask upload exceeds limit of {limit} bytes")));
        return;
    }
    if let Some(expected) = expected.filter(|&len| len != bytes.len() as u64) {
        let _ = req.respond(error_response(500, format!("upload failed: the connection dropped after {} of {expected} bytes", bytes.len())));
        return;
    }
    if !bytes.starts_with(&PNG_SIG) {
        let _ = req.respond(error_response(400, "Invalid mask: expected a PNG image"));
        return;
    }
    let raw_name = header_val(&req, "X-File-Name").or_else(|| header_val(&req, "X-Filename")).unwrap_or("mask.png");
    let dir = ctx.backend.download_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let _ = req.respond(error_response(500, format!("creating download dir: {e}")));
        return;
    }
    let (target, partial, mut file) = {
        let _guard = NAMING.lock().unwrap_or_else(|e| e.into_inner());
        let target = unique_path(&dir, raw_name);
        let partial = partial_path(&target);
        match File::create_new(&partial) {
            Ok(file) => (target, partial, file),
            Err(e) => {
                let _ = req.respond(error_response(500, format!("creating partial mask: {e}")));
                return;
            }
        }
    };
    let written = file.write_all(&bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&partial);
        let _ = req.respond(error_response(500, format!("writing mask: {e}")));
        return;
    }
    if let Err(e) = std::fs::rename(&partial, &target) {
        let _ = std::fs::remove_file(&partial);
        let _ = req.respond(error_response(500, format!("finalizing mask: {e}")));
        return;
    }
    ctx.makes.stage_mask(from, target);
    let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true })));
}

/// Receives a single-shot reference photo (`X-Ref-Index: 0..=3`) for a pending `/api/v1/make` request.
fn handle_make_ref(mut req: Request, ctx: &ServerCtx) {
    let _receiving = Receiving::begin();
    let Some(from) = origin(&req) else {
        let _ = req.respond(error_response(400, "Expected X-Phone-Id and X-Item-Key"));
        return;
    };
    let Some(idx) = header_val(&req, "X-Ref-Index").and_then(|v| v.trim().parse::<u8>().ok()).filter(|&i| usize::from(i) < crate::make::MAX_PHONE_REFS) else {
        let _ = req.respond(error_response(400, "Expected X-Ref-Index between 0 and 3"));
        return;
    };
    if sent_before(ctx, Some(&from)).is_some() {
        req.skip_body_drain();
        let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true, "index": idx })));
        return;
    }
    let limit = ctx.max_upload_bytes.min(MAX_REF_BYTES);
    let expected = req.body_length().map(|len| len as u64);
    if expected.is_some_and(|len| len > limit) {
        let _ = req.respond(error_response(413, format!("Reference upload exceeds limit of {limit} bytes")));
        return;
    }
    let mut bytes = Vec::new();
    if let Err(e) = req.as_reader().take(limit + 1).read_to_end(&mut bytes) {
        req.skip_body_drain();
        let _ = req.respond(error_response(500, format!("reference upload failed: {e}")));
        return;
    }
    if bytes.is_empty() {
        let _ = req.respond(error_response(400, "upload failed: the reference photo is empty"));
        return;
    }
    if bytes.len() as u64 > limit {
        req.skip_body_drain();
        let _ = req.respond(error_response(413, format!("Reference upload exceeds limit of {limit} bytes")));
        return;
    }
    if let Some(expected) = expected.filter(|&len| len != bytes.len() as u64) {
        let _ = req.respond(error_response(500, format!("upload failed: the connection dropped after {} of {expected} bytes", bytes.len())));
        return;
    }
    let Some(sniffed) = fetch::sniff_media_magic(&bytes).filter(|ext| REF_IMAGE_EXTS.contains(ext)) else {
        let _ = req.respond(error_response(400, "Invalid reference photo: expected an image file"));
        return;
    };
    let default_name = format!("ref_{idx}.{sniffed}");
    let raw_name = header_val(&req, "X-File-Name").or_else(|| header_val(&req, "X-Filename")).unwrap_or(&default_name);
    let dir = ctx.backend.download_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let _ = req.respond(error_response(500, format!("creating download dir: {e}")));
        return;
    }
    let (target, partial, mut file) = {
        let _guard = NAMING.lock().unwrap_or_else(|e| e.into_inner());
        let target = unique_path(&dir, raw_name);
        let partial = partial_path(&target);
        match File::create_new(&partial) {
            Ok(file) => (target, partial, file),
            Err(e) => {
                let _ = req.respond(error_response(500, format!("creating partial reference: {e}")));
                return;
            }
        }
    };
    let written = file.write_all(&bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&partial);
        let _ = req.respond(error_response(500, format!("writing reference: {e}")));
        return;
    }
    if let Err(e) = std::fs::rename(&partial, &target) {
        let _ = std::fs::remove_file(&partial);
        let _ = req.respond(error_response(500, format!("finalizing reference: {e}")));
        return;
    }
    ctx.makes.stage_ref(from, idx, target);
    let _ = req.respond(json_response(200, &serde_json::json!({ "ok": true, "index": idx })));
}

/// Returns installed and RAM-eligible Cubiculum models grouped by phone-relevant slots.
fn handle_cubiculum_models(req: Request, ctx: &ServerCtx) {
    let config = crate::config::Config::load(None).unwrap_or_default();
    let tools = ctx.backend.tools();
    let models = crate::make::phone_models(&config, tools.as_ref());
    let _ = req.respond(json_response(200, &models));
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
                send_file(req, &path, false);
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
        (Method::Get, Some("file")) => send_file(req, &record.file, false),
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

fn cubiculum_dir(ctx: &ServerCtx) -> Option<PathBuf> {
    ctx.cubiculum_dir.clone().or_else(crate::studio::data_dir)
}

fn cubiculum_adult_enabled(ctx: &ServerCtx) -> bool {
    match &ctx.cubiculum_dir {
        Some(dir) => crate::studio::store::Store::at(dir.join("settings.json"))
            .read::<crate::studio::settings::Settings>()
            .map(|s| s.adult)
            .unwrap_or(false),
        None => crate::studio::settings::Settings::load().map(|s| s.adult).unwrap_or(false),
    }
}

/// Browses the PC's Cubiculum gallery over LAN with strict `Private/` vault gating and
/// exact `Work.id` validation (never joining untrusted route params into filesystem paths).
fn handle_cubiculum_works(req: Request, method: Method, rest: &str, ctx: &ServerCtx) {
    let pc_adult_on = cubiculum_adult_enabled(ctx);
    let unlock_hdr = header_val(&req, "X-Cubiculum-Private").is_some_and(|v| v.trim() == "1");
    let allow_private = pc_adult_on && unlock_hdr;

    let Some(data_dir) = cubiculum_dir(ctx) else {
        if rest.is_empty() && method == Method::Get {
            let _ = req.respond(json_response(200, &serde_json::json!({ "items": [], "private_locked_count": 0 })));
        } else {
            let _ = req.respond(error_response(404, "Cubiculum gallery not available"));
        }
        return;
    };
    let gallery = crate::studio::gallery::Gallery::at(data_dir.join("gallery.json"));

    if rest.is_empty() {
        if method != Method::Get {
            let _ = req.respond(error_response(404, "Not found"));
            return;
        }
        let mut works = match gallery.all() {
            Ok(w) => w,
            Err(e) => {
                let _ = req.respond(error_response(500, format!("{e:#}")));
                return;
            }
        };
        // Gallery is stored oldest-first; reverse so ties keep newest-added first, then sort by timestamp desc.
        works.reverse();
        works.sort_by_key(|w| std::cmp::Reverse(w.made_unix));

        let mut items = Vec::new();
        let mut private_locked_count: usize = 0;
        for w in works {
            if !w.file.is_file() {
                continue;
            }
            if w.adult && !allow_private {
                if pc_adult_on {
                    private_locked_count += 1;
                }
                continue;
            }
            let name = w.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| w.id.clone());
            let bytes = if w.bytes > 0 { w.bytes } else { std::fs::metadata(&w.file).map_or(0, |m| m.len()) };
            items.push(serde_json::json!({
                "key": format!("cub:{}", w.id),
                "name": name,
                "prompt": w.task.all_prompts(),
                "task": w.task.label(),
                "state": "ready",
                "kind": if w.is_clip() { "video" } else { "image" },
                "width": w.width,
                "height": w.height,
                "seconds": w.seconds,
                "bytes": bytes,
                "finished_unix_ms": w.made_unix.saturating_mul(1000),
                "favourite": w.favourite,
                "adult": w.adult,
                "model": w.model,
            }));
        }
        let _ = req.respond(json_response(200, &serde_json::json!({ "items": items, "private_locked_count": private_locked_count })));
        return;
    }

    let Some((id, action)) = rest.split_once('/') else {
        let _ = req.respond(error_response(404, "Not found"));
        return;
    };
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        let _ = req.respond(error_response(404, "Not found"));
        return;
    }
    let valid_route = matches!((&method, action), (Method::Get, "thumbnail" | "file") | (Method::Post, "favourite"));
    if !valid_route {
        let _ = req.respond(error_response(404, "Not found"));
        return;
    }

    let works = match gallery.all() {
        Ok(w) => w,
        Err(e) => {
            let _ = req.respond(error_response(500, format!("{e:#}")));
            return;
        }
    };
    let Some(work) = works.into_iter().find(|w| w.id == id) else {
        let _ = req.respond(error_response(404, "Work not found"));
        return;
    };
    if work.adult && !allow_private {
        let _ = req.respond(error_response(403, "Private Cubiculum works are locked"));
        return;
    }

    match (method, action) {
        (Method::Get, "thumbnail") => {
            if !work.file.is_file() {
                let _ = req.respond(error_response(404, "File no longer exists"));
                return;
            }
            let thumbs_dir = data_dir.join("thumbs");
            let _ = match cubiculum_thumbnail(ctx, &thumbs_dir, &work) {
                Ok(png) => {
                    let mut resp = Response::from_data(png);
                    if let Ok(h) = Header::from_bytes("Content-Type", "image/png") {
                        resp = resp.with_header(h);
                    }
                    // A phone keeps no copy of a private one.
                    if let Ok(h) = Header::from_bytes("Cache-Control", if work.adult { "no-store" } else { "private, max-age=300" }) {
                        resp = resp.with_header(h);
                    }
                    req.respond(resp)
                }
                Err(e) => req.respond(error_response(404, format!("{e:#}"))),
            };
        }
        (Method::Get, "file") => send_file(req, &work.file, work.adult),
        (Method::Post, "favourite") => {
            let mut next_fav = None;
            let res = gallery.update(&work.id, |w| {
                w.favourite = !w.favourite;
                next_fav = Some(w.favourite);
            });
            let _ = match (res, next_fav) {
                (Ok(()), Some(favourite)) => req.respond(json_response(200, &serde_json::json!({ "favourite": favourite }))),
                (Ok(()), None) => req.respond(error_response(404, "Work not found")),
                (Err(e), _) => req.respond(error_response(500, format!("{e:#}"))),
            };
        }
        _ => {
            let _ = req.respond(error_response(404, "Not found"));
        }
    }
}

/// Returns a cached 320×180 PNG thumbnail for a Cubiculum work, generating it if missing or stale.
fn cubiculum_thumbnail(ctx: &ServerCtx, thumbs_dir: &Path, work: &crate::studio::gallery::Work) -> Result<Vec<u8>> {
    let cache_path = library::is_id(&work.id).then(|| thumbs_dir.join(format!("{}.png", work.id)));
    let src_mtime = std::fs::metadata(&work.file).and_then(|m| m.modified()).ok();
    if let Some(path) = &cache_path
        && let Ok(meta) = std::fs::metadata(path)
        && src_mtime.is_none_or(|src_t| meta.modified().is_ok_and(|t| t >= src_t))
        && let Ok(png) = std::fs::read(path)
    {
        return Ok(png);
    }
    let png = if let Some(tools) = ctx.backend.tools() {
        crate::queue::make_thumbnail_png(&tools, &Media::probe(&tools, &work.file)?)?
    } else if !work.is_clip()
        && let Ok(raw) = std::fs::read(&work.file)
        && raw.len() <= 512 * 1024
        && raw.starts_with(&PNG_SIG)
    {
        raw
    } else {
        bail!("Upscaler is still starting up");
    };
    if let Some(path) = &cache_path
        && let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_ok()
    {
        let _ = std::fs::write(path, &png);
    }
    Ok(png)
}

fn handle_output_download(req: Request, id: u64, ctx: &ServerCtx) {
    match ctx.backend.output_file(id) {
        Some(path) => send_file(req, &path, false),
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
/// When `no_store` is true, adds `Cache-Control: no-store` so clients/proxies do not cache private files.
fn send_file(req: Request, path: &Path, no_store: bool) {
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
    if no_store && let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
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

/// Event-driven Server-Sent Events stream: wakes only on real queue/make events, server stop,
/// or 15-second keepalive ticks (zero idle polling).
pub(crate) fn handle_sse(req: Request, ctx: &ServerCtx) {
    struct WakerGuard<'a> {
        ctx: &'a ServerCtx,
        id: u64,
    }
    impl Drop for WakerGuard<'_> {
        fn drop(&mut self) {
            self.ctx.unregister_sse_waker(self.id);
        }
    }
    let (tx, rx) = mpsc::channel();
    let _waker = WakerGuard { ctx, id: ctx.register_sse_waker(tx.clone()) };
    ctx.makes.subscribe_into(tx.clone());
    ctx.backend.subscribe_into(tx);
    req.skip_body_drain();
    let mut writer = req.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Accel-Buffering: no\r\n\r\n";
    if writer.write_all(head.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    while !ctx.stop.load(Ordering::Acquire) {
        let mut events = Vec::new();
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(ev) => {
                if ctx.stop.load(Ordering::Acquire) {
                    return;
                }
                events.push(ev);
                events.extend(rx.try_iter());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if ctx.stop.load(Ordering::Acquire) {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let mut text = String::new();
        for ev in events {
            let ev = match ev {
                // The phone takes this for everything there is.
                QueueEvent::Snapshot { mut items } => {
                    items.extend(ctx.makes.items());
                    QueueEvent::Snapshot { items }
                }
                other => other,
            };
            text.push_str(&format!("data: {}\n\n", serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into())));
        }
        if text.is_empty() {
            text.push_str(": keepalive\n\n");
        }
        if writer.write_all(text.as_bytes()).is_err() || writer.flush().is_err() {
            return;
        }
    }
}
