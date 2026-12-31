//! Authentication, token storage, filename sanitization, and HTTP Range parsing for the
//! companion server.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Companion;
use crate::fetch::is_windows_reserved;
use crate::job::partial_path;
use crate::prefs::atomic_write;

/// Minimum required length (in bytes/characters) for a companion Bearer token.
pub const MIN_TOKEN_LEN: usize = 32;

/// Persistent companion credentials shared between `officina-gui`, `officina serve`, and
/// `officina-daemon` so pairing once works across all of them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompanionStore {
    pub token: String,
    pub port: Option<u16>,
    pub default_mode: Option<crate::queue::IngestMode>,
}

fn store_path() -> Option<PathBuf> {
    crate::app_data_file("companion.toml")
}

/// Loads or creates the shared Bearer token. If `config.token` is set in `officina.toml`
/// (or legacy `upscaler.toml`), that value always wins — provided it meets the minimum length
/// of 32 characters.
pub fn resolve_token(config: &Companion) -> Result<String> {
    let configured = config.token.trim();
    if !configured.is_empty() {
        if configured.len() < MIN_TOKEN_LEN {
            bail!(
                "companion.token must be at least {MIN_TOKEN_LEN} characters long (got {}); leave it empty to auto-generate a strong token",
                configured.len()
            );
        }
        return Ok(configured.to_string());
    }
    if let Some(p) = store_path()
        && let Ok(text) = std::fs::read_to_string(&p)
        && let Ok(store) = toml::from_str::<CompanionStore>(&text)
        && store.token.len() >= MIN_TOKEN_LEN
    {
        return Ok(store.token);
    }
    rotate_token()
}

/// Generates a fresh 32-byte cryptographically random hex token and saves it atomically to
/// `%APPDATA%\Officina\companion.toml`.
pub fn rotate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("generating random token: {e}"))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(p) = store_path() {
        let mut store = std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| toml::from_str::<CompanionStore>(&t).ok())
            .unwrap_or_default();
        store.token = token.clone();
        let text = toml::to_string_pretty(&store)?;
        atomic_write(&p, text).with_context(|| format!("saving companion token to {}", p.display()))?;
    }
    // No phone from before gets in any more, so nothing is on its way to one either.
    if let Some(outbox) = crate::outbox::Outbox::open().filter(|o| o.changed().is_some()) {
        outbox.clear()?;
    }
    Ok(token)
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

/// What this PC answers to a phone's `nonce`: proof that it knows the pairing token, without
/// showing it. A phone that finds "its" PC at a new address asks for this before it sends the
/// token there, as any device can announce any name.
pub fn identity_proof(token: &str, nonce: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(format!("upscaler-pc-v1:{nonce}").as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Cryptographic identity proof v2 binding the pairing token, challenge `nonce`, and this PC's
/// 43-character base64url SHA-256 TLS SPKI pin so upgraded phones can pin SPKI without MITM.
pub fn identity_proof_v2(token: &str, nonce: &str, spki_b64url: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(format!("upscaler-pc-v2:{nonce}:{spki_b64url}").as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Sanitizes an uploaded filename into a safe Windows single-segment name with an allowed
/// extension, avoiding path traversal, reserved characters, and Windows device names.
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
    if is_windows_reserved(&cleaned) {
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
