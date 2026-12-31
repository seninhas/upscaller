//! Zero-GMS RFC 8291 (`aes128gcm`) + RFC 8292 (VAPID) UnifiedPush completion notifications.
//!
//! Persists a P-256 VAPID keypair in `%APPDATA%\Officina\vapid.key` and per-phone UnifiedPush /
//! Web Push subscriptions in `%APPDATA%\Officina\push-endpoints.json` (both auto-migrating from
//! `%APPDATA%\Upscaler\` when present). Payloads are end-to-end encrypted in pure safe Rust using
//! `ring` (ECDH P-256 + HKDF-SHA256 + AES-128-GCM) and signed with ES256 VAPID JWTs, then sent
//! asynchronously via `curl.exe` without ever blocking HTTP or queue worker threads.

use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use serde::{Deserialize, Serialize};

use crate::prefs::atomic_write;

/// Maximum encrypted Web Push body size (RFC 8291 / RFC 8188).
pub const MAX_PUSH_PAYLOAD_BYTES: usize = 4096;
/// RFC 8188 `aes128gcm` header length: `salt(16) || rs(4) || idlen(1) || keyid(65)`.
const AES128GCM_HEADER_LEN: usize = 86;
/// Default VAPID contact subject URI (RFC 8292).
const VAPID_SUBJECT: &str = "mailto:officina@localhost";
/// VAPID JWT lifetime (12 hours, well within RFC 8292's 24-hour maximum).
const VAPID_TTL_SECS: u64 = 12 * 3600;
/// Maximum concurrent detached `curl` delivery threads.
const MAX_CONCURRENT_PUSHES: usize = 8;

static IN_FLIGHT_PUSHES: AtomicUsize = AtomicUsize::new(0);

/// A phone's Web Push / UnifiedPush subscription parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSubscription {
    pub endpoint: String,
    /// Uncompressed 65-byte P-256 public key (`0x04 || X || Y`) encoded as base64url.
    pub p256dh: String,
    /// 16-byte authentication secret encoded as base64url.
    pub auth: String,
}

/// Ready-to-send encrypted Web Push HTTP POST payload and VAPID authorization header.
#[derive(Debug, Clone)]
pub struct PreparedPush {
    pub endpoint: String,
    pub authorization: String,
    pub body: Vec<u8>,
}

/// Manages the persistent P-256 VAPID keypair and per-phone push subscriptions.
pub struct PushStore {
    vapid_key: EcdsaKeyPair,
    vapid_pub_b64url: String,
    endpoints_path: Option<PathBuf>,
    subs: Mutex<HashMap<String, PushSubscription>>,
}

impl PushStore {
    /// Opens `%APPDATA%\Officina\vapid.key` and `%APPDATA%\Officina\push-endpoints.json`
    /// (migrating from `%APPDATA%\Upscaler\` when present). Falls back gracefully to an ephemeral
    /// in-memory VAPID key if `%APPDATA%` is unset or read-only.
    pub fn open() -> Arc<Self> {
        let rng = SystemRandom::new();
        let vapid_key = match crate::app_data_file("vapid.key") {
            Some(path) => load_vapid_key(&path, &rng).unwrap_or_else(|| {
                let (pkcs8, kp) = generate_vapid_key(&rng).expect("P-256 VAPID keygen");
                if let Err(e) = atomic_write(&path, encode_pkcs8_pem(&pkcs8)) {
                    tracing::warn!(path = %path.display(), "could not persist VAPID key (using ephemeral key): {e}");
                }
                kp
            }),
            None => generate_vapid_key(&rng).expect("P-256 VAPID keygen").1,
        };
        let endpoints_path = crate::app_data_file("push-endpoints.json");
        let subs = endpoints_path.as_deref().and_then(load_subs_file).unwrap_or_default();
        let vapid_pub_b64url = URL_SAFE_NO_PAD.encode(vapid_key.public_key().as_ref());
        Arc::new(Self { vapid_key, vapid_pub_b64url, endpoints_path, subs: Mutex::new(subs) })
    }

    /// Opens or creates a [`PushStore`] at explicit file paths (strict persistence, for tests).
    pub fn open_at(vapid_key_path: PathBuf, endpoints_path: PathBuf) -> Result<Arc<Self>> {
        let rng = SystemRandom::new();
        let vapid_key = match load_vapid_key(&vapid_key_path, &rng) {
            Some(kp) => kp,
            None => {
                let (pkcs8, kp) = generate_vapid_key(&rng)?;
                atomic_write(&vapid_key_path, encode_pkcs8_pem(&pkcs8))
                    .with_context(|| format!("saving VAPID key to {}", vapid_key_path.display()))?;
                kp
            }
        };
        let subs = load_subs_file(&endpoints_path).unwrap_or_default();
        let vapid_pub_b64url = URL_SAFE_NO_PAD.encode(vapid_key.public_key().as_ref());
        Ok(Arc::new(Self {
            vapid_key,
            vapid_pub_b64url,
            endpoints_path: Some(endpoints_path),
            subs: Mutex::new(subs),
        }))
    }

    /// Uncompressed 65-byte P-256 VAPID public key encoded as 87-character unpadded base64url.
    pub fn vapid_public_key(&self) -> &str {
        &self.vapid_pub_b64url
    }

    /// Alias of [`Self::vapid_public_key`].
    pub fn vapid_public_key_b64url(&self) -> &str {
        &self.vapid_pub_b64url
    }

    /// Validates and persists a phone's UnifiedPush / Web Push subscription.
    pub fn register(&self, phone_id: &str, sub: PushSubscription) -> Result<()> {
        self.register_inner(phone_id, sub, false)
    }

    fn register_inner(&self, phone_id: &str, sub: PushSubscription, allow_loopback_http: bool) -> Result<()> {
        if !crate::library::is_id(phone_id) {
            bail!("Invalid X-Phone-Id");
        }
        validate_endpoint(&sub.endpoint, allow_loopback_http)?;
        let ua_pub = decode_b64url(&sub.p256dh).context("invalid p256dh base64url")?;
        if ua_pub.len() != 65 || ua_pub[0] != 0x04 {
            bail!("p256dh must be a 65-byte uncompressed P-256 public key");
        }
        let auth = decode_b64url(&sub.auth).context("invalid auth base64url")?;
        if auth.len() != 16 {
            bail!("auth secret must be 16 bytes");
        }
        let mut guard = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(phone_id.to_string(), sub);
        if let Some(path) = &self.endpoints_path {
            let json = serde_json::to_vec_pretty(&*guard).context("serializing push endpoints")?;
            atomic_write(path, json).with_context(|| format!("saving push endpoints to {}", path.display()))?;
        }
        Ok(())
    }

    /// Removes a phone's push subscription if present.
    pub fn unregister(&self, phone_id: &str) -> Result<bool> {
        let mut guard = self.subs.lock().unwrap_or_else(|e| e.into_inner());
        let removed = guard.remove(phone_id).is_some();
        if removed && let Some(path) = &self.endpoints_path {
            let json = serde_json::to_vec_pretty(&*guard).context("serializing push endpoints")?;
            atomic_write(path, json).with_context(|| format!("saving push endpoints to {}", path.display()))?;
        }
        Ok(removed)
    }

    /// Looks up a phone's current push subscription.
    pub fn get(&self, phone_id: &str) -> Option<PushSubscription> {
        self.subs.lock().unwrap_or_else(|e| e.into_inner()).get(phone_id).cloned()
    }

    /// Returns all persisted phone IDs currently registered in this push store.
    pub fn phone_ids(&self) -> Vec<String> {
        self.subs.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect()
    }

    /// Encrypts `payload` with RFC 8291 (`aes128gcm`) and signs an RFC 8292 VAPID JWT for
    /// `phone_id`. Returns `Ok(None)` when `phone_id` has no registered subscription.
    pub fn prepare_request(&self, phone_id: &str, payload: &[u8]) -> Result<Option<PreparedPush>> {
        self.prepare_request_inner(phone_id, payload, false)
    }

    fn prepare_request_inner(&self, phone_id: &str, payload: &[u8], allow_loopback_http: bool) -> Result<Option<PreparedPush>> {
        let Some(sub) = self.get(phone_id) else {
            return Ok(None);
        };
        let aud = validate_endpoint(&sub.endpoint, allow_loopback_http)?;
        let ua_pub = decode_b64url(&sub.p256dh).context("decoding p256dh")?;
        let auth = decode_b64url(&sub.auth).context("decoding auth")?;
        let body = encrypt_aes128gcm(&ua_pub, &auth, payload)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let jwt = build_vapid_jwt(&self.vapid_key, &aud, VAPID_SUBJECT, now.saturating_add(VAPID_TTL_SECS))?;
        let authorization = format!("vapid t={jwt}, k={}", self.vapid_pub_b64url);
        Ok(Some(PreparedPush { endpoint: sub.endpoint, authorization, body }))
    }

    /// Fires a non-blocking RFC 8291 + VAPID completion notification for `(phone_id, key)`.
    /// Does nothing if `phone_id` has no registered push subscription or if delivery is already
    /// saturated.
    pub fn notify_done(&self, phone_id: &str, key: &str) {
        self.notify(phone_id, "done", key);
    }

    /// Tells the phone, the same way, that something waits for it.
    pub fn notify_outbox(&self, phone_id: &str, key: &str) {
        self.notify(phone_id, "outbox", key);
    }

    fn notify(&self, phone_id: &str, event: &str, key: &str) {
        let payload = serde_json::json!({ "event": event, "key": key }).to_string();
        let prepared = match self.prepare_request(phone_id, payload.as_bytes()) {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(phone_id, key, "could not prepare Web Push notification: {e:#}");
                return;
            }
        };
        if IN_FLIGHT_PUSHES.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_PUSHES {
            IN_FLIGHT_PUSHES.fetch_sub(1, Ordering::AcqRel);
            tracing::warn!(phone_id, key, "skipping Web Push notification: delivery queue full");
            return;
        }
        let phone = phone_id.to_string();
        let item_key = key.to_string();
        let spawned = std::thread::Builder::new().name("officina-push".into()).spawn(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    IN_FLIGHT_PUSHES.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let _guard = Guard;
            if let Err(e) = send_via_curl(&prepared) {
                tracing::warn!(phone_id = %phone, key = %item_key, "Web Push delivery failed: {e:#}");
            }
        });
        if spawned.is_err() {
            IN_FLIGHT_PUSHES.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn send_via_curl(push: &PreparedPush) -> Result<()> {
    send_via_curl_inner(push, false)
}

fn send_via_curl_inner(push: &PreparedPush, allow_loopback_http: bool) -> Result<()> {
    let parsed = parse_endpoint(&push.endpoint, allow_loopback_http)?;
    let resolved_ips = resolve_and_validate_parsed(&parsed, allow_loopback_http)?;
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = crate::tools::command(Path::new(curl));
    if !allow_loopback_http && !parsed.is_ip_literal {
        // Pin curl to the validated resolved IP to eliminate DNS rebinding TOCTOU between
        // ToSocketAddrs validation and curl's connection attempt.
        let pinned = resolved_ips
            .iter()
            .copied()
            .find(|ip| ip.is_ipv4())
            .or_else(|| resolved_ips.first().copied())
            .context("no validated IP addresses resolved for push endpoint")?;
        let ip_fmt = match pinned {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        cmd.args(["--resolve", &format!("{}:{}:{ip_fmt}", parsed.host, parsed.port)]);
    }
    let mut child = cmd
        .args([
            "--silent",
            "--show-error",
            "--fail-with-body",
            "--max-time",
            "15",
            "--request",
            "POST",
            "--data-binary",
            "@-",
            "-H",
            &format!("Authorization: {}", push.authorization),
            "-H",
            "Content-Encoding: aes128gcm",
            "-H",
            "Content-Type: application/octet-stream",
            "-H",
            "TTL: 300",
            "-H",
            "X-UnifiedPush: 1",
            "--",
            &push.endpoint,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning curl for Web Push")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&push.body).context("writing encrypted push body to curl stdin")?;
    }
    let out = child.wait_with_output().context("waiting for curl Web Push")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("curl exited with {}: {}", out.status, stderr.trim());
    }
    Ok(())
}

struct ParsedEndpoint {
    host: String,
    port: u16,
    aud: String,
    is_ip_literal: bool,
}

fn parse_endpoint(raw: &str, allow_loopback_http: bool) -> Result<ParsedEndpoint> {
    let url = raw.trim();
    if url.is_empty() || url.len() > 2048 || url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        bail!("Invalid push endpoint URL");
    }
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if allow_loopback_http && let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        bail!("Push endpoint must use https://");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        bail!("Invalid push endpoint authority");
    }
    let (host_raw, port_opt) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, after) = inner.split_once(']').context("unclosed IPv6 bracket in push endpoint")?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':').context("invalid port after IPv6 host")?.parse::<u16>().context("invalid port")?),
        };
        (h, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, Some(p.parse::<u16>().context("invalid port in push endpoint")?))
    } else {
        (authority, None)
    };
    let host = host_raw.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        bail!("Empty host in push endpoint");
    }
    let parsed_ip = host.parse::<IpAddr>().ok();
    let numeric_v4 = if parsed_ip.is_none() { parse_numeric_ipv4(&host) } else { None };
    let is_ip_literal = parsed_ip.is_some() || numeric_v4.is_some();
    let is_loopback_host = host == "localhost"
        || host.ends_with(".localhost")
        || parsed_ip.is_some_and(|ip| match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        })
        || numeric_v4.is_some_and(|v4| v4.is_loopback());
    if scheme == "http" && !is_loopback_host {
        bail!("Plaintext HTTP push endpoints are only permitted for loopback tests");
    }
    if !allow_loopback_http {
        if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
            bail!("Local push endpoints are not allowed");
        }
        if let Some(ip) = parsed_ip {
            if is_disallowed_push_ip(ip) {
                bail!("Private, loopback, or link-local IP addresses are not allowed for push endpoints");
            }
        } else if let Some(v4) = numeric_v4
            && is_disallowed_push_ip(IpAddr::V4(v4))
        {
            bail!("Private, loopback, or link-local IP addresses are not allowed for push endpoints");
        }
    }

    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = port_opt.unwrap_or(default_port);
    let host_fmt = if host.contains(':') { format!("[{host}]") } else { host.clone() };
    let aud = match port_opt {
        Some(p) if p != default_port => format!("{scheme}://{host_fmt}:{p}"),
        _ => format!("{scheme}://{host_fmt}"),
    };
    Ok(ParsedEndpoint { host, port, aud, is_ip_literal })
}

fn validate_resolved_ips(ips: &[IpAddr], allow_loopback_http: bool) -> Result<()> {
    if ips.is_empty() {
        bail!("Push endpoint hostname resolved to no IP addresses");
    }
    if !allow_loopback_http && ips.iter().any(|&ip| is_disallowed_push_ip(ip)) {
        bail!("Push endpoint hostname resolved to a disallowed private, loopback, CGNAT, link-local, or ULA IP address");
    }
    Ok(())
}

fn resolve_and_validate_parsed(parsed: &ParsedEndpoint, allow_loopback_http: bool) -> Result<Vec<IpAddr>> {
    if parsed.is_ip_literal {
        let ip = parsed
            .host
            .parse::<IpAddr>()
            .ok()
            .or_else(|| parse_numeric_ipv4(&parsed.host).map(IpAddr::V4))
            .context("invalid IP literal in push endpoint")?;
        let ips = vec![ip];
        validate_resolved_ips(&ips, allow_loopback_http)?;
        return Ok(ips);
    }
    let addrs = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .with_context(|| format!("resolving push endpoint host {}", parsed.host))?;
    let ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
    validate_resolved_ips(&ips, allow_loopback_http)?;
    Ok(ips)
}

/// Validates a push endpoint URL (HTTPS required, blocks SSRF private/loopback/link-local hosts)
/// and returns its RFC 8292 `aud` origin (`scheme://host[:port]`).
pub fn validate_endpoint(raw: &str, allow_loopback_http: bool) -> Result<String> {
    Ok(parse_endpoint(raw, allow_loopback_http)?.aud)
}

/// Validates a push endpoint URL and resolves non-IP hostnames via `ToSocketAddrs`, rejecting
/// any DNS response containing loopback, RFC 1918, CGNAT `100.64.0.0/10`, link-local
/// `169.254.0.0/16`, or ULA IPv6 addresses (blocking DNS rebinding SSRF).
pub fn resolve_and_validate_endpoint(raw: &str, allow_loopback_http: bool) -> Result<Vec<IpAddr>> {
    let parsed = parse_endpoint(raw, allow_loopback_http)?;
    resolve_and_validate_parsed(&parsed, allow_loopback_http)
}

fn is_disallowed_push_ip(ip: IpAddr) -> bool {
    let blocked_v4 = |v4: Ipv4Addr| {
        let o = v4.octets();
        v4.is_loopback()
            || v4.is_unspecified()
            || v4.is_private()
            || v4.is_link_local()
            || v4.is_broadcast()
            || v4.is_multicast()
            || (o[0] == 100 && (o[1] & 0xC0) == 64)
    };
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(blocked_v4)
        }
    }
}

fn parse_numeric_ipv4(host: &str) -> Option<Ipv4Addr> {
    let parse_part = |s: &str| -> Option<u32> {
        if let Some(hex) = s.strip_prefix("0x") {
            u32::from_str_radix(hex, 16).ok()
        } else if s.starts_with('0') && s.len() > 1 {
            u32::from_str_radix(s, 8).ok()
        } else {
            s.parse().ok()
        }
    };
    let parts: Vec<u32> = host.split('.').map(parse_part).collect::<Option<_>>()?;
    let ip = match parts.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0xff_ffff => (a << 24) | b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (a << 24) | (b << 16) | c,
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => (a << 24) | (b << 16) | (c << 8) | d,
        _ => return None,
    };
    Some(Ipv4Addr::from(ip))
}

struct HkdfLen(usize);

impl KeyType for HkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// Encrypts `plaintext` according to RFC 8291 (`aes128gcm`) using a freshly generated ephemeral
/// P-256 ECDH keypair and 16-byte random salt.
pub fn encrypt_aes128gcm(ua_pub: &[u8], auth_secret: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|_| anyhow::anyhow!("generating random salt"))?;
    let as_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).map_err(|_| anyhow::anyhow!("generating ephemeral P-256 key"))?;
    encrypt_aes128gcm_with_ephemeral(ua_pub, auth_secret, plaintext, &salt, as_priv)
}

fn encrypt_aes128gcm_with_ephemeral(
    ua_pub: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
    salt: &[u8; 16],
    as_priv: EphemeralPrivateKey,
) -> Result<Vec<u8>> {
    if ua_pub.len() != 65 || ua_pub[0] != 0x04 {
        bail!("invalid UA P-256 public key (expected 65-byte uncompressed SEC 1 point)");
    }
    if auth_secret.len() != 16 {
        bail!("invalid auth secret (expected 16 bytes)");
    }
    // 86-byte aes128gcm header + plaintext + 1-byte 0x02 delimiter + 16-byte GCM tag <= 4096.
    if AES128GCM_HEADER_LEN + plaintext.len() + 1 + 16 > MAX_PUSH_PAYLOAD_BYTES {
        bail!("push payload exceeds maximum {} bytes", MAX_PUSH_PAYLOAD_BYTES);
    }

    let as_pub = as_priv.compute_public_key().map_err(|_| anyhow::anyhow!("computing ephemeral P-256 public key"))?;
    let as_pub_bytes = as_pub.as_ref();
    if as_pub_bytes.len() != 65 {
        bail!("unexpected ephemeral P-256 public key length");
    }

    let peer = UnparsedPublicKey::new(&ECDH_P256, ua_pub);
    let ecdh_secret = agree_ephemeral(as_priv, &peer, |shared| shared.to_vec())
        .map_err(|_| anyhow::anyhow!("ECDH P-256 key agreement failed"))?;

    let (cek, nonce_bytes) = derive_aes128gcm_keys(&ecdh_secret, auth_secret, ua_pub, as_pub_bytes, salt)?;

    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).map_err(|_| anyhow::anyhow!("initializing AES-128-GCM key"))?);
    let mut record = Vec::with_capacity(plaintext.len() + 1 + 16);
    record.extend_from_slice(plaintext);
    record.push(0x02); // RFC 8188 final record padding delimiter
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce_bytes), Aad::empty(), &mut record)
        .map_err(|_| anyhow::anyhow!("AES-128-GCM encryption failed"))?;

    let mut out = Vec::with_capacity(AES128GCM_HEADER_LEN + record.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&(MAX_PUSH_PAYLOAD_BYTES as u32).to_be_bytes());
    out.push(65u8);
    out.extend_from_slice(as_pub_bytes);
    out.extend_from_slice(&record);
    debug_assert!(out.len() <= MAX_PUSH_PAYLOAD_BYTES);
    Ok(out)
}

fn derive_aes128gcm_keys(
    ecdh_secret: &[u8],
    auth_secret: &[u8],
    ua_pub: &[u8],
    as_pub: &[u8],
    salt: &[u8; 16],
) -> Result<([u8; 16], [u8; 12])> {
    // RFC 8291 Section 3.3:
    // PRK_key = HKDF-Extract(salt=auth_secret, IKM=ecdh_secret)
    // IKM = HKDF-Expand(PRK_key, "WebPush: info\0" || ua_public || as_public, 32)
    let prk_key = Salt::new(HKDF_SHA256, auth_secret).extract(ecdh_secret);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(&[b"WebPush: info\0", ua_pub, as_pub], HkdfLen(32))
        .map_err(|_| anyhow::anyhow!("HKDF expand IKM failed"))?
        .fill(&mut ikm)
        .map_err(|_| anyhow::anyhow!("HKDF fill IKM failed"))?;

    // RFC 8291 Section 3.4 / RFC 8188:
    // PRK = HKDF-Extract(salt=salt, IKM=IKM)
    // CEK = HKDF-Expand(PRK, "Content-Encoding: aes128gcm\0", 16)
    // NONCE = HKDF-Expand(PRK, "Content-Encoding: nonce\0", 12)
    let prk = Salt::new(HKDF_SHA256, salt).extract(&ikm);
    let mut cek = [0u8; 16];
    prk.expand(&[b"Content-Encoding: aes128gcm\0"], HkdfLen(16))
        .map_err(|_| anyhow::anyhow!("HKDF expand CEK failed"))?
        .fill(&mut cek)
        .map_err(|_| anyhow::anyhow!("HKDF fill CEK failed"))?;
    let mut nonce = [0u8; 12];
    prk.expand(&[b"Content-Encoding: nonce\0"], HkdfLen(12))
        .map_err(|_| anyhow::anyhow!("HKDF expand nonce failed"))?
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("HKDF fill nonce failed"))?;
    Ok((cek, nonce))
}

/// Builds an RFC 8292 VAPID ES256 JWT (`header.claims.signature`).
pub fn build_vapid_jwt(key_pair: &EcdsaKeyPair, aud: &str, sub: &str, exp_unix: u64) -> Result<String> {
    let header_b64 = URL_SAFE_NO_PAD.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
    let claims_json = serde_json::json!({ "aud": aud, "exp": exp_unix, "sub": sub }).to_string();
    let claims_b64 = URL_SAFE_NO_PAD.encode(claims_json.as_bytes());
    let signing_input = format!("{header_b64}.{claims_b64}");
    let rng = SystemRandom::new();
    let sig = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| anyhow::anyhow!("signing VAPID ES256 JWT"))?;
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
    Ok(format!("{signing_input}.{sig_b64}"))
}

fn generate_vapid_key(rng: &SystemRandom) -> Result<(Vec<u8>, EcdsaKeyPair)> {
    let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, rng)
        .map_err(|_| anyhow::anyhow!("generating P-256 VAPID keypair"))?;
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, doc.as_ref(), rng)
        .map_err(|_| anyhow::anyhow!("loading generated P-256 VAPID keypair"))?;
    Ok((doc.as_ref().to_vec(), kp))
}

fn load_vapid_key(path: &Path, rng: &SystemRandom) -> Option<EcdsaKeyPair> {
    let text = std::fs::read_to_string(path).ok()?;
    let der = decode_pkcs8_pem(&text)?;
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, rng).ok()
}

fn encode_pkcs8_pem(der: &[u8]) -> String {
    let b64 = STANDARD.encode(der);
    let mut out = String::from("-----BEGIN PRIVATE KEY-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        out.push('\n');
    }
    out.push_str("-----END PRIVATE KEY-----\n");
    out
}

fn decode_pkcs8_pem(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    STANDARD.decode(body).ok()
}

fn decode_b64url(s: &str) -> Result<Vec<u8>> {
    let trimmed = s.trim().trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed).or_else(|_| URL_SAFE.decode(s.trim())).context("decoding base64url")
}

fn load_subs_file(path: &Path) -> Option<HashMap<String, PushSubscription>> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey as VerifyKey};

    /// Pure safe-Rust RFC 8291 (`aes128gcm`) receiver-side decryption helper for round-trip tests.
    fn decrypt_aes128gcm(ua_priv: EphemeralPrivateKey, ua_pub: &[u8], auth_secret: &[u8], body: &[u8]) -> Result<Vec<u8>> {
        if body.len() <= AES128GCM_HEADER_LEN + 16 {
            bail!("truncated aes128gcm body");
        }
        let salt: [u8; 16] = body[0..16].try_into().unwrap();
        let rs = u32::from_be_bytes(body[16..20].try_into().unwrap());
        assert_eq!(rs, MAX_PUSH_PAYLOAD_BYTES as u32);
        let idlen = body[20] as usize;
        assert_eq!(idlen, 65);
        let as_pub = &body[21..86];
        let peer = UnparsedPublicKey::new(&ECDH_P256, as_pub);
        let ecdh_secret = agree_ephemeral(ua_priv, &peer, |shared| shared.to_vec())
            .map_err(|_| anyhow::anyhow!("receiver ECDH failed"))?;
        let (cek, nonce_bytes) = derive_aes128gcm_keys(&ecdh_secret, auth_secret, ua_pub, as_pub, &salt)?;
        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).unwrap());
        let mut buf = body[AES128GCM_HEADER_LEN..].to_vec();
        let plain_padded = key
            .open_in_place(Nonce::assume_unique_for_key(nonce_bytes), Aad::empty(), &mut buf)
            .map_err(|_| anyhow::anyhow!("AES-128-GCM tag verification failed"))?;
        // Strip trailing 0x00 padding bytes and verify final 0x02 delimiter.
        let mut end = plain_padded.len();
        while end > 0 && plain_padded[end - 1] == 0x00 {
            end -= 1;
        }
        if end == 0 || plain_padded[end - 1] != 0x02 {
            bail!("missing RFC 8188 0x02 delimiter");
        }
        Ok(plain_padded[..end - 1].to_vec())
    }

    #[test]
    fn rfc8291_aes128gcm_encrypt_decrypt_round_trip() {
        let rng = SystemRandom::new();
        let ua_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let ua_pub = ua_priv.compute_public_key().unwrap();
        let mut auth = [0u8; 16];
        rng.fill(&mut auth).unwrap();

        let msg = br#"{"event":"done","key":"item-1234567890abcdef"}"#;
        let encrypted = encrypt_aes128gcm(ua_pub.as_ref(), &auth, msg).unwrap();
        assert_eq!(encrypted.len(), AES128GCM_HEADER_LEN + msg.len() + 1 + 16);
        assert!(encrypted.len() <= MAX_PUSH_PAYLOAD_BYTES);

        let decrypted = decrypt_aes128gcm(ua_priv, ua_pub.as_ref(), &auth, &encrypted).unwrap();
        assert_eq!(decrypted, msg);

        // Oversized payload > 4096 B total must be rejected.
        let huge = vec![b'x'; 4000];
        assert!(encrypt_aes128gcm(ua_pub.as_ref(), &auth, &huge).is_err());
    }

    #[test]
    fn vapid_jwt_signature_and_store_persistence_and_ssrf_validation() {
        let dir = std::env::temp_dir().join(format!("officina-push-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vapid_path = dir.join("vapid.key");
        let subs_path = dir.join("push-endpoints.json");

        let store = PushStore::open_at(vapid_path.clone(), subs_path.clone()).unwrap();
        assert_eq!(store.vapid_public_key().len(), 87);

        // Re-opening preserves the exact same VAPID public key.
        let store2 = PushStore::open_at(vapid_path, subs_path).unwrap();
        assert_eq!(store.vapid_public_key(), store2.vapid_public_key());

        // Endpoint validation rejects non-HTTPS and SSRF targets.
        for bad in [
            "http://ntfy.sh/up123",
            "https://127.0.0.1/up",
            "https://localhost/up",
            "https://192.168.1.10/up",
            "https://10.0.0.5/up",
            "https://100.64.1.2/up",
            "https://169.254.169.254/latest",
            "https://[::1]/up",
            "https://user:pass@ntfy.sh/up",
        ] {
            assert!(validate_endpoint(bad, false).is_err(), "should reject {bad}");
        }
        assert_eq!(validate_endpoint("https://ntfy.sh/up_topic", false).unwrap(), "https://ntfy.sh");
        assert_eq!(validate_endpoint("https://push.example.com:8443/p/1", false).unwrap(), "https://push.example.com:8443");

        // Register a mock receiver subscription, prepare request, verify ES256 VAPID JWT + RFC 8291 body.
        let rng = SystemRandom::new();
        let ua_priv = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let ua_pub = ua_priv.compute_public_key().unwrap();
        let auth = [7u8; 16];
        let sub = PushSubscription {
            endpoint: "https://ntfy.sh/officina-test-topic".into(),
            p256dh: URL_SAFE_NO_PAD.encode(ua_pub.as_ref()),
            auth: URL_SAFE_NO_PAD.encode(auth),
        };
        store.register("phone-aaaaaaaaaaaa", sub.clone()).unwrap();

        // Reload from disk verifies persistence.
        let reloaded = PushStore::open_at(dir.join("vapid.key"), dir.join("push-endpoints.json")).unwrap();
        assert_eq!(reloaded.get("phone-aaaaaaaaaaaa"), Some(sub));

        let payload = br#"{"event":"done","key":"key-9999999999999999"}"#;
        let prepared = reloaded.prepare_request("phone-aaaaaaaaaaaa", payload).unwrap().unwrap();
        assert_eq!(prepared.endpoint, "https://ntfy.sh/officina-test-topic");
        assert!(prepared.authorization.starts_with("vapid t="));
        assert!(prepared.authorization.ends_with(&format!(", k={}", reloaded.vapid_public_key())));

        // Verify the ES256 JWT signature with the published VAPID public key.
        let jwt = prepared
            .authorization
            .strip_prefix("vapid t=")
            .unwrap()
            .split(',')
            .next()
            .unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 64);
        let pub_bytes = URL_SAFE_NO_PAD.decode(reloaded.vapid_public_key()).unwrap();
        VerifyKey::new(&ECDSA_P256_SHA256_FIXED, &pub_bytes)
            .verify(signing_input.as_bytes(), &sig_bytes)
            .unwrap();

        // Verify the claims JSON has exact aud/sub/exp.
        let claims: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://ntfy.sh");
        assert_eq!(claims["sub"], VAPID_SUBJECT);
        assert!(claims["exp"].as_u64().unwrap() > 0);

        // Receiver decrypts the exact prepared body back to the JSON payload!
        let plain = decrypt_aes128gcm(ua_priv, ua_pub.as_ref(), &auth, &prepared.body).unwrap();
        assert_eq!(plain, payload);
        assert_eq!(reloaded.phone_ids(), vec!["phone-aaaaaaaaaaaa".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dns_rebinding_ssrf_rejects_disallowed_resolved_ips_and_allows_loopback_helper() {
        let disallowed = [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.10",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.169.254",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
        ];
        for raw in disallowed {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(validate_resolved_ips(&[ip], false).is_err(), "must reject {raw}");
            // Mixed public + private DNS response must also be rejected!
            let pub_ip: IpAddr = "93.184.216.34".parse().unwrap();
            assert!(validate_resolved_ips(&[pub_ip, ip], false).is_err(), "must reject mixed [public, {raw}]");
        }
        assert!(validate_resolved_ips(&[], false).is_err());
        assert!(validate_resolved_ips(&["93.184.216.34".parse().unwrap()], false).is_ok());
        assert!(validate_resolved_ips(&["2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()], false).is_ok());

        // Loopback test helper remains cleanly testable when allow_loopback_http=true.
        assert!(resolve_and_validate_endpoint("https://127.0.0.1/up", false).is_err());
        assert!(resolve_and_validate_endpoint("http://127.0.0.1:9999/up", true).is_ok());
    }
}
