//! Signed Ed25519 + Zstandard delta atomic self-updater for the Windows programs.
//!
//! Security and integrity invariants:
//! - Detached 64-byte Ed25519 signature (`manifest.json.sig`) verified with `ed25519-compact`
//!   before parsing or downloading any artifact.
//! - Strict semver monotonicity (`new > current`) and timestamp monotonicity
//!   (`published_unix > last_published_unix`) to prevent downgrade and replay attacks.
//! - Pure safe-Rust Zstandard decompression (`yolowzstd`) with output-size cap and exact
//!   SHA-256 verification before any live binary is touched.
//! - Strict multi-process lock ordering: `update.lock` -> `Cubiculum window.lock` (only when
//!   `cubiculum.exe` is installed) -> Archivum's `window.lock` and `index.lock` (only when
//!   `archivum.exe` is installed) -> `Officina window.lock` -> `graphics-card.next` ->
//!   `graphics-card.lock`.
//! - Partial-install aware: swaps only the subset of the suite's binaries present in `exe_dir`.
//! - Transactional `.exe -> .exe.prev` swap with full rollback on any failure.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::job::{Cancel, Cancelled, Progress};
use crate::prefs::atomic_write;

/// The Windows suite executables managed by the atomic self-updater.
pub const SUITE_BINARIES: &[&str] = &[
    "officina-gui.exe",
    "officina.exe",
    "officina-daemon.exe",
    "cubiculum.exe",
    "cubiculum-cli.exe",
    "archivum.exe",
    "archivum-cli.exe",
];

/// Default release manifest URL checked by `officina update`.
pub const DEFAULT_MANIFEST_URL: &str = "https://github.com/seninhas/upscaller/releases/latest/download/manifest.json";

/// Upper bound on any single decompressed executable (256 MiB) to guard against zip/zstd bombs.
pub const MAX_BINARY_BYTES: usize = 256 * 1024 * 1024;

/// Magic header for pure-Rust Zstd-wrapped binary delta patches (`OFFD1\0`).
const DELTA_MAGIC: &[u8; 6] = b"OFFD1\0";
/// Standard RFC 8878 Zstandard frame magic bytes (`0xFD2FB528` little-endian).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Public RFC 8032 Test Vector #1 Ed25519 public key — explicitly denylisted so production builds
/// can never accept signatures forged with the well-known public test key.
pub const RFC8032_TEST_VECTOR_PUBKEY: [u8; 32] = [
    0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
    0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
];

/// Message reported when no trusted Ed25519 release verification key is configured.
pub const UNSIGNED_BUILD_NOTICE: &str =
    "Unsigned build: no release verification key configured; pass --public-key <HEX> or download from GitHub Releases";

/// Signed release manifest (`manifest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub published_unix: u64,
    pub binaries: Vec<BinaryArtifact>,
    /// Programs that came after 1.1.0. That version refuses a manifest with names in `binaries`
    /// that it doesn't know; names here that this one doesn't know are passed over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub later: Vec<BinaryArtifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_archive: Option<ArchiveArtifact>,
}

/// One executable artifact entry inside [`UpdateManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryArtifact {
    pub name: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_from_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_sha256: Option<String>,
    pub full_url: String,
    pub size: u64,
}

/// Full fallback archive (`.zip` / `.tar.*`) unpacked via `C:\Windows\System32\tar.exe -xf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveArtifact {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

/// Summary of an atomic binary swap performed by [`apply_staged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapReport {
    pub swapped: Vec<String>,
    pub skipped: Vec<String>,
    pub previous_backups: Vec<PathBuf>,
}

/// Monotonicity checkpoint persisted in `%LOCALAPPDATA%\Officina\updates\state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateState {
    pub last_published_unix: u64,
    pub last_version: String,
}

/// Parsed semantic version (`major.minor.patch[-prerelease]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: String,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                // Stable release > pre-release with the same numeric version.
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a semantic version string such as `"1.0.0"`, `"v1.2.3"`, or `"1.1.0-rc.1"`.
pub fn parse_semver(raw: &str) -> Result<SemVer> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix('v').or_else(|| trimmed.strip_prefix('V')).unwrap_or(trimmed);
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, p.split('+').next().unwrap_or(p).to_string()),
        None => (trimmed.split('+').next().unwrap_or(trimmed), String::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next().context("missing major version")?.parse::<u64>().context("invalid major version")?;
    let minor = parts.next().context("missing minor version")?.parse::<u64>().context("invalid minor version")?;
    let patch = parts.next().context("missing patch version")?.parse::<u64>().context("invalid patch version")?;
    if parts.next().is_some() {
        bail!("unexpected extra semver component in {raw:?}");
    }
    Ok(SemVer { major, minor, patch, pre })
}

/// Lowercase hex SHA-256 of an in-memory buffer.
pub fn sha256_bytes(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// Lowercase hex SHA-256 of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("opening {} for SHA-256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).with_context(|| format!("reading {} for SHA-256", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn decode_32_byte_key(raw: &str) -> Result<[u8; 32]> {
    let s = raw.trim();
    let bytes = if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        (0..32)
            .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16))
            .collect::<std::result::Result<Vec<u8>, _>>()
            .context("invalid hex Ed25519 key")?
    } else {
        STANDARD
            .decode(s)
            .or_else(|_| URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')))
            .context("invalid base64 Ed25519 key")?
    };
    let arr: [u8; 32] = bytes.try_into().map_err(|_| anyhow::anyhow!("Ed25519 key must be exactly 32 bytes"))?;
    Ok(arr)
}

/// Makes a key pair for signing releases: the private half goes to a new file at `path`, for the
/// `ED25519_UPDATE_KEY` secret, and the public half is returned. Never replaces a file.
pub fn new_key_file(path: &Path) -> Result<String> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("generating a key: {e}"))?;
    let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mut file = std::fs::File::create_new(path).with_context(|| format!("creating {}", path.display()))?;
    std::io::Write::write_all(&mut file, hex(&seed).as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    Ok(hex(KeyPair::from_seed(Seed::new(seed)).pk.as_ref()))
}

/// Signs `manifest_bytes` deterministically with a 32-byte Ed25519 seed, returning the 64-byte signature.
pub fn sign_manifest(manifest_bytes: &[u8], seed: &[u8; 32]) -> [u8; 64] {
    let kp = KeyPair::from_seed(Seed::new(*seed));
    let sig = kp.sk.sign(manifest_bytes, None);
    let mut out = [0u8; 64];
    out.copy_from_slice(sig.as_ref());
    out
}

/// Signs a `manifest.json` file on disk using a hex or base64 32-byte Ed25519 seed and writes
/// the detached 64-byte `manifest.json.sig` right beside it.
pub fn sign_manifest_file(manifest_path: &Path, key_raw: &str) -> Result<PathBuf> {
    let seed = decode_32_byte_key(key_raw)?;
    let bytes = std::fs::read(manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    // Ensure it parses as a valid UpdateManifest before signing.
    let _: UpdateManifest = serde_json::from_slice(&bytes).context("manifest.json is not a valid UpdateManifest")?;
    let sig = sign_manifest(&bytes, &seed);
    let sig_path = manifest_path.with_file_name(format!(
        "{}.sig",
        manifest_path.file_name().context("manifest filename")?.to_string_lossy()
    ));
    atomic_write(&sig_path, sig).with_context(|| format!("writing {}", sig_path.display()))?;
    Ok(sig_path)
}

/// Verifies a detached 64-byte Ed25519 signature over `manifest_bytes`, parses [`UpdateManifest`],
/// validates artifact names/hashes, and enforces strict semver and timestamp monotonicity.
pub fn verify_manifest_with_key(
    manifest_bytes: &[u8],
    sig_bytes: &[u8],
    public_key: &[u8; 32],
    current_version: &str,
    last_published_unix: u64,
) -> Result<UpdateManifest> {
    if *public_key == RFC8032_TEST_VECTOR_PUBKEY {
        bail!("refusing RFC 8032 test vector public key; configure a real release Ed25519 key");
    }
    let pk = PublicKey::new(*public_key);
    pk.validate().map_err(|e| anyhow::anyhow!("invalid Ed25519 update public key: {e}"))?;
    let sig = Signature::from_slice(sig_bytes).map_err(|_| anyhow::anyhow!("manifest signature must be 64 bytes"))?;
    pk.verify(manifest_bytes, &sig)
        .map_err(|_| anyhow::anyhow!("manifest Ed25519 signature verification failed"))?;

    let mut manifest: UpdateManifest = serde_json::from_slice(manifest_bytes).context("parsing verified manifest.json")?;
    let new_ver = parse_semver(&manifest.version).context("parsing manifest version")?;
    let cur_ver = parse_semver(current_version).context("parsing current version")?;
    if new_ver <= cur_ver {
        bail!(
            "refusing update to version {} (must be strictly newer than installed {})",
            manifest.version,
            current_version
        );
    }
    if manifest.published_unix == 0 || manifest.published_unix <= last_published_unix {
        bail!(
            "refusing manifest with timestamp {} (must be strictly newer than last accepted {})",
            manifest.published_unix,
            last_published_unix
        );
    }
    if manifest.binaries.is_empty() {
        bail!("manifest lists no binaries");
    }
    let later = std::mem::take(&mut manifest.later);
    manifest.binaries.extend(later.into_iter().filter(|b| SUITE_BINARIES.contains(&b.name.as_str())));
    let mut seen = HashSet::new();
    for bin in &manifest.binaries {
        if !SUITE_BINARIES.contains(&bin.name.as_str()) {
            bail!("manifest contains unrecognized or unsafe binary name {:?}", bin.name);
        }
        if !seen.insert(bin.name.as_str()) {
            bail!("manifest contains duplicate binary entry {:?}", bin.name);
        }
        if !is_valid_sha256(&bin.sha256) {
            bail!("invalid SHA-256 for binary {:?}", bin.name);
        }
        if let Some(from_sha) = &bin.delta_from_sha256
            && !is_valid_sha256(from_sha)
        {
            bail!("invalid delta_from_sha256 for binary {:?}", bin.name);
        }
        if let Some(arch_url) = &bin.archive_url {
            if arch_url.trim().is_empty() {
                bail!("empty archive_url for binary {:?}", bin.name);
            }
            let arch_sha = bin
                .archive_sha256
                .as_deref()
                .with_context(|| format!("missing archive_sha256 for binary {:?}", bin.name))?;
            if !is_valid_sha256(arch_sha) {
                bail!("invalid archive_sha256 for binary {:?}", bin.name);
            }
        } else if let Some(arch_sha) = &bin.archive_sha256
            && !is_valid_sha256(arch_sha)
        {
            bail!("invalid archive_sha256 for binary {:?}", bin.name);
        }
        if bin.full_url.trim().is_empty() && bin.archive_url.is_none() {
            bail!("missing full_url and archive_url for binary {:?}", bin.name);
        }
    }
    if let Some(arch) = &manifest.fallback_archive {
        if !is_valid_sha256(&arch.sha256) {
            bail!("invalid SHA-256 for fallback_archive");
        }
        if arch.url.trim().is_empty() {
            bail!("missing URL for fallback_archive");
        }
    }
    Ok(manifest)
}

fn resolve_trusted_public_key_from(
    cli_public_key: Option<&str>,
    runtime_env: Option<&str>,
    compile_env: Option<&str>,
) -> Result<Option<[u8; 32]>> {
    let chosen = cli_public_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| runtime_env.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| compile_env.map(str::trim).filter(|s| !s.is_empty()));
    let Some(raw) = chosen else {
        return Ok(None);
    };
    let key = decode_32_byte_key(raw)?;
    if key == RFC8032_TEST_VECTOR_PUBKEY {
        bail!("refusing RFC 8032 test vector public key; configure a real release Ed25519 key");
    }
    Ok(Some(key))
}

/// Resolves the trusted Ed25519 release verification key in strict priority order:
/// `--public-key <HEX>` -> `OFFICINA_UPDATE_PUBKEY` runtime env -> compile-time `OFFICINA_UPDATE_PUBKEY`.
/// Rejects the public RFC 8032 Test Vector #1 key. Returns `Ok(None)` for unsigned local builds.
pub fn resolve_trusted_public_key(cli_public_key: Option<&str>) -> Result<Option<[u8; 32]>> {
    let runtime = std::env::var("OFFICINA_UPDATE_PUBKEY").ok();
    resolve_trusted_public_key_from(cli_public_key, runtime.as_deref(), option_env!("OFFICINA_UPDATE_PUBKEY"))
}

/// Resolves the active Ed25519 public key from runtime/compile-time configuration.
pub fn active_public_key() -> Result<Option<[u8; 32]>> {
    resolve_trusted_public_key(None)
}

/// Compresses `raw` into a standard RFC 8878 Zstandard frame using pure safe-Rust `yolowzstd`.
pub fn compress_zstd(raw: &[u8], level: i32) -> Vec<u8> {
    yolowzstd::compress(raw, level)
}

/// Decompresses a standard RFC 8878 Zstandard frame with an explicit output-size cap.
pub fn decompress_zstd(compressed: &[u8], max_out: usize) -> Result<Vec<u8>> {
    yolowzstd::decompress(compressed, max_out).map_err(|e| anyhow::anyhow!("Zstandard decompression failed: {e}"))
}

/// Builds a compact, Zstd-compressed pure-Rust binary delta patch transforming `base` -> `target`.
pub fn encode_delta_zstd(base: &[u8], target: &[u8]) -> Vec<u8> {
    const CHUNK: usize = 64;
    let mut ops = Vec::with_capacity(14 + target.len());
    ops.extend_from_slice(DELTA_MAGIC);
    ops.extend_from_slice(&(target.len() as u64).to_le_bytes());

    let mut index: HashMap<&[u8], usize> = HashMap::new();
    if base.len() >= CHUNK {
        let mut off = 0usize;
        while off + CHUNK <= base.len() {
            index.entry(&base[off..off + CHUNK]).or_insert(off);
            off += CHUNK;
        }
    }

    let mut pos = 0usize;
    let mut lit_start = 0usize;
    let flush_lit = |ops: &mut Vec<u8>, slice: &[u8]| {
        if !slice.is_empty() {
            ops.push(1u8);
            ops.extend_from_slice(&(slice.len() as u32).to_le_bytes());
            ops.extend_from_slice(slice);
        }
    };
    while pos + CHUNK <= target.len() {
        if let Some(&base_off) = index.get(&target[pos..pos + CHUNK]) {
            let mut match_len = CHUNK;
            while pos + match_len < target.len()
                && base_off + match_len < base.len()
                && target[pos + match_len] == base[base_off + match_len]
                && match_len < (u32::MAX as usize)
            {
                match_len += 1;
            }
            flush_lit(&mut ops, &target[lit_start..pos]);
            ops.push(0u8);
            ops.extend_from_slice(&(base_off as u32).to_le_bytes());
            ops.extend_from_slice(&(match_len as u32).to_le_bytes());
            pos += match_len;
            lit_start = pos;
        } else {
            pos += 1;
        }
    }
    flush_lit(&mut ops, &target[lit_start..]);
    compress_zstd(&ops, 3)
}

/// Reconstructs the target binary from `base` and a Zstd-compressed delta patch (`OFFD1\0`).
pub fn apply_delta_zstd(base: &[u8], delta_zst: &[u8], max_out: usize) -> Result<Vec<u8>> {
    let ops = decompress_zstd(delta_zst, max_out.saturating_add(1024 * 1024))?;
    if ops.len() < 14 || &ops[..6] != DELTA_MAGIC {
        bail!("delta payload does not carry OFFD1 patch header");
    }
    let target_len = u64::from_le_bytes(ops[6..14].try_into().unwrap()) as usize;
    if target_len > max_out {
        bail!("delta target size {target_len} exceeds limit {max_out}");
    }
    let mut out = Vec::with_capacity(target_len);
    let mut i = 14usize;
    while i < ops.len() {
        let tag = ops[i];
        i += 1;
        match tag {
            0 => {
                if i + 8 > ops.len() {
                    bail!("truncated copy op in delta patch");
                }
                let base_off = u32::from_le_bytes(ops[i..i + 4].try_into().unwrap()) as usize;
                let len = u32::from_le_bytes(ops[i + 4..i + 8].try_into().unwrap()) as usize;
                i += 8;
                let end = base_off.checked_add(len).filter(|&e| e <= base.len()).context("delta copy out of base bounds")?;
                if out.len().saturating_add(len) > target_len {
                    bail!("delta copy exceeds declared target size");
                }
                out.extend_from_slice(&base[base_off..end]);
            }
            1 => {
                if i + 4 > ops.len() {
                    bail!("truncated literal op in delta patch");
                }
                let len = u32::from_le_bytes(ops[i..i + 4].try_into().unwrap()) as usize;
                i += 4;
                let end = i.checked_add(len).filter(|&e| e <= ops.len()).context("delta literal truncated")?;
                if out.len().saturating_add(len) > target_len {
                    bail!("delta literal exceeds declared target size");
                }
                out.extend_from_slice(&ops[i..end]);
                i = end;
            }
            other => bail!("unknown delta opcode {other}"),
        }
    }
    if out.len() != target_len {
        bail!("delta reconstructed {} bytes, expected {target_len}", out.len());
    }
    Ok(out)
}

/// Multi-process lock file paths acquired strictly in order during [`apply_staged`].
#[derive(Debug, Clone)]
pub struct LockPaths {
    pub update_lock: PathBuf,
    pub cubiculum_window_lock: PathBuf,
    pub archivum_window_lock: PathBuf,
    pub archivum_index_lock: PathBuf,
    pub officina_window_lock: PathBuf,
    pub gpu_next_lock: PathBuf,
    pub gpu_card_lock: PathBuf,
}

impl LockPaths {
    /// Standard Windows `%LOCALAPPDATA%\Officina` and `%APPDATA%\Officina|Cubiculum` lock paths.
    pub fn default_paths() -> Self {
        let local_officina = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(crate::APP_NAME);
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self {
            update_lock: local_officina.join("updates").join("update.lock"),
            cubiculum_window_lock: appdata.join(crate::studio::APP_NAME).join("window.lock"),
            archivum_window_lock: appdata.join(crate::archive::APP_NAME).join("window.lock"),
            archivum_index_lock: local_officina.with_file_name(crate::archive::APP_NAME).join("index.lock"),
            officina_window_lock: appdata.join(crate::APP_NAME).join("window.lock"),
            gpu_next_lock: local_officina.join("graphics-card.next"),
            gpu_card_lock: local_officina.join("graphics-card.lock"),
        }
    }
}

struct UpdateLocks {
    _held: Vec<File>,
}

fn try_lock_path(path: &Path, busy_message: &str) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    if f.try_lock().is_err() {
        bail!("{busy_message}");
    }
    Ok(f)
}

/// Acquires locks strictly in order:
/// 1. `update.lock`
/// 2. `Cubiculum window.lock` (only if `has_cubiculum` is true)
/// 3. `Officina window.lock`
/// 4. `graphics-card.next`
/// 5. `graphics-card.lock`
fn acquire_update_locks(paths: &LockPaths, has_cubiculum: bool, has_archivum: bool) -> Result<UpdateLocks> {
    let mut held = Vec::with_capacity(7);
    held.push(try_lock_path(&paths.update_lock, "Another Officina update is already in progress.")?);
    if has_cubiculum {
        held.push(try_lock_path(&paths.cubiculum_window_lock, "Close Cubiculum before applying the update.")?);
    }
    if has_archivum {
        held.push(try_lock_path(&paths.archivum_window_lock, "Close Archivum before applying the update.")?);
        held.push(try_lock_path(&paths.archivum_index_lock, "Archivum is still looking through your folders; try again when it has stopped.")?);
    }
    held.push(try_lock_path(&paths.officina_window_lock, "Close Officina before applying the update.")?);
    held.push(try_lock_path(&paths.gpu_next_lock, "Wait for queued GPU work to finish before updating.")?);
    held.push(try_lock_path(&paths.gpu_card_lock, "A GPU job is currently running; wait for it to finish before updating.")?);
    Ok(UpdateLocks { _held: held })
}

/// Removes leftover `*.exe.prev` files in `exe_dir` on startup.
pub fn sweep_previous(exe_dir: &Path) {
    for bin in SUITE_BINARIES {
        let prev = exe_dir.join(format!("{bin}.prev"));
        if prev.is_file()
            && let Err(e) = std::fs::remove_file(&prev)
        {
            tracing::debug!(path = %prev.display(), "could not remove previous binary backup: {e}");
        }
    }
}

/// Atomically swaps only the installed subset of [`SUITE_BINARIES`] in `exe_dir` from `staged_dir`,
/// verifying exact `expected_hashes`, acquiring all suite locks in strict order, and rolling back
/// every previously renamed `.exe.prev -> .exe` if any step fails.
pub fn apply_staged(exe_dir: &Path, staged_dir: &Path, expected_hashes: &HashMap<String, String>) -> Result<SwapReport> {
    apply_staged_in(exe_dir, staged_dir, expected_hashes, &LockPaths::default_paths())
}

/// Same as [`apply_staged`], using explicit [`LockPaths`].
pub fn apply_staged_in(
    exe_dir: &Path,
    staged_dir: &Path,
    expected_hashes: &HashMap<String, String>,
    locks: &LockPaths,
) -> Result<SwapReport> {
    apply_staged_with_mover(exe_dir, staged_dir, expected_hashes, locks, move_file_cross_device)
}

fn move_file_cross_device(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Across volumes (e.g., %LOCALAPPDATA% on C: and exe_dir on D:), copy then remove.
            if std::fs::copy(from, to).is_ok() {
                let _ = std::fs::remove_file(from);
                Ok(())
            } else {
                Err(rename_err)
            }
        }
    }
}

fn apply_staged_with_mover<F>(
    exe_dir: &Path,
    staged_dir: &Path,
    expected_hashes: &HashMap<String, String>,
    locks: &LockPaths,
    mut move_fn: F,
) -> Result<SwapReport>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let mut installed = Vec::new();
    let mut skipped = Vec::new();
    for &bin in SUITE_BINARIES {
        if exe_dir.join(bin).is_file() {
            installed.push(bin.to_string());
        } else {
            skipped.push(bin.to_string());
        }
    }
    if installed.is_empty() {
        bail!("no programs to update found in {}", exe_dir.display());
    }

    // Verify every staged binary for the installed subset BEFORE acquiring locks or touching live files.
    for bin in &installed {
        let expected = expected_hashes
            .get(bin)
            .with_context(|| format!("missing expected SHA-256 for installed binary {bin}"))?
            .to_ascii_lowercase();
        let staged = staged_dir.join(bin);
        if !staged.is_file() {
            bail!("staged binary {} is missing", staged.display());
        }
        let actual = sha256_file(&staged)?;
        if actual != expected {
            bail!("staged binary {bin} SHA-256 mismatch (expected {expected}, got {actual})");
        }
    }

    let has_cubiculum = installed.iter().any(|b| b == "cubiculum.exe");
    let has_archivum = installed.iter().any(|b| b.starts_with("archivum"));
    let _locks = acquire_update_locks(locks, has_cubiculum, has_archivum)?;

    let mut moved_to_prev: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut placed_new: Vec<PathBuf> = Vec::new();

    for bin in &installed {
        let live = exe_dir.join(bin);
        let prev = exe_dir.join(format!("{bin}.prev"));
        let staged = staged_dir.join(bin);
        if prev.is_file() {
            let _ = std::fs::remove_file(&prev);
        }
        if let Err(e) = move_fn(&live, &prev) {
            rollback_swap(&placed_new, &moved_to_prev);
            bail!("failed moving {} to {}: {e}; rolled back all changes", live.display(), prev.display());
        }
        moved_to_prev.push((live.clone(), prev.clone()));
        if let Err(e) = move_fn(&staged, &live) {
            rollback_swap(&placed_new, &moved_to_prev);
            bail!("failed installing staged {} to {}: {e}; rolled back all changes", staged.display(), live.display());
        }
        placed_new.push(live);
    }

    let previous_backups = moved_to_prev.into_iter().map(|(_, prev)| prev).collect();
    Ok(SwapReport { swapped: installed, skipped, previous_backups })
}

fn rollback_swap(placed_new: &[PathBuf], moved_to_prev: &[(PathBuf, PathBuf)]) {
    for live in placed_new.iter().rev() {
        let _ = std::fs::remove_file(live);
    }
    for (live, prev) in moved_to_prev.iter().rev() {
        if prev.is_file()
            && let Err(e) = std::fs::rename(prev, live)
        {
            tracing::error!(from = %prev.display(), to = %live.display(), "rollback rename failed: {e}");
        }
    }
}

/// Directory storing staging folders, `update.lock`, and `state.json`.
pub fn updates_dir() -> PathBuf {
    crate::local_cache_dir("updates")
}

fn load_state(path: &Path) -> UpdateState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(path: &Path, state: &UpdateState) -> Result<()> {
    let json = serde_json::to_vec_pretty(state)?;
    atomic_write(path, json).with_context(|| format!("saving {}", path.display()))
}

fn fetch_bytes(source: &str, cancel: &Cancel) -> Result<Vec<u8>> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    if source.starts_with("https://") {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let curl_bin = Path::new(&root).join("System32").join("curl.exe");
        let mut cmd = crate::tools::command(if curl_bin.is_file() { &curl_bin } else { Path::new("curl") });
        cmd.args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto-redir",
            "=https",
            "--ssl-revoke-best-effort",
            "--retry",
            "3",
            "--connect-timeout",
            "20",
            source,
        ]);
        let out = cmd.output().with_context(|| format!("downloading {source}"))?;
        if !out.status.success() {
            bail!("download failed for {source}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    } else if source.starts_with("http://") {
        bail!("refusing insecure http:// update URL {source}");
    } else {
        std::fs::read(source).with_context(|| format!("reading local update file {source}"))
    }
}

fn sibling_sig_source(manifest_source: &str) -> String {
    format!("{manifest_source}.sig")
}

struct UnpackCleanup(Vec<PathBuf>);

impl Drop for UnpackCleanup {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Downloads, SHA-256 verifies, and unpacks a release `.zip` archive at most once per run,
/// caching the unpacked directory by `(url, expected_sha256)` so multiple suite binaries inside
/// the same archive (e.g. the 3 Officina exes in `officina-*.zip`) only fetch and extract once.
fn ensure_archive_unpacked(
    cache: &mut HashMap<(String, String), PathBuf>,
    cleanup: &mut UnpackCleanup,
    staged_dir: &Path,
    url: &str,
    expected_sha256: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<PathBuf> {
    let key = (url.to_string(), expected_sha256.to_ascii_lowercase());
    if let Some(dir) = cache.get(&key) {
        return Ok(dir.clone());
    }
    report(Progress { stage: "Downloading release archive".into(), fraction: Some(0.5), ..Default::default() });
    let arch_bytes = fetch_bytes(url, cancel)?;
    let got_arch = sha256_bytes(&arch_bytes);
    if !got_arch.eq_ignore_ascii_case(expected_sha256) {
        bail!("release archive SHA-256 mismatch for {url} (expected {expected_sha256}, got {got_arch})");
    }
    let unpack = staged_dir.join(format!("archive-unpack-{}", cache.len()));
    let _ = std::fs::remove_dir_all(&unpack);
    std::fs::create_dir_all(&unpack)?;
    cleanup.0.push(unpack.clone());
    let arch_file = unpack.join("release-archive.zip");
    std::fs::write(&arch_file, &arch_bytes)?;
    let mut tar = if cfg!(windows) {
        crate::ffmpeg::windows_tool("tar.exe", &unpack)
    } else {
        let mut c = crate::tools::command(Path::new("tar"));
        c.current_dir(&unpack);
        c
    };
    tar.args(["-xf", "release-archive.zip"]);
    crate::ffmpeg::run(tar, cancel, &mut || {}).context("extracting release archive with tar -xf")?;
    cache.insert(key, unpack.clone());
    Ok(unpack)
}

/// Stages all installed suite binaries for `manifest` into `staged_dir`, preferring delta
/// reconstruction when `delta_from_sha256` matches the installed binary, else extracting from
/// `archive_url` (caching each verified `.zip` once per run), else `full_url` (`.zst` or raw),
/// and finally `fallback_archive`.
pub fn stage_manifest(
    manifest: &UpdateManifest,
    exe_dir: &Path,
    staged_dir: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<HashMap<String, String>> {
    std::fs::create_dir_all(staged_dir).with_context(|| format!("creating {}", staged_dir.display()))?;
    let mut expected_hashes = HashMap::new();
    let installed: Vec<&BinaryArtifact> = manifest
        .binaries
        .iter()
        .filter(|b| exe_dir.join(&b.name).is_file())
        .collect();
    if installed.is_empty() {
        bail!("no installed suite binaries in {} match manifest {}", exe_dir.display(), manifest.version);
    }

    let mut archive_cache: HashMap<(String, String), PathBuf> = HashMap::new();
    let mut unpack_cleanup = UnpackCleanup(Vec::new());
    let mut fallback_needed = Vec::new();
    for (idx, bin) in installed.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let frac = idx as f32 / installed.len().max(1) as f32;
        report(Progress { stage: format!("Staging {}", bin.name), fraction: Some(frac), ..Default::default() });
        let target_sha = bin.sha256.to_ascii_lowercase();
        let dest = staged_dir.join(&bin.name);
        let mut staged_ok = false;

        // 1) Try delta reconstruction when installed binary matches delta_from_sha256.
        if let (Some(delta_url), Some(from_sha)) = (&bin.delta_url, &bin.delta_from_sha256)
            && let Ok(cur_sha) = sha256_file(&exe_dir.join(&bin.name))
            && cur_sha.eq_ignore_ascii_case(from_sha)
            && let Ok(delta_bytes) = fetch_bytes(delta_url, cancel)
            && let Ok(base_bytes) = std::fs::read(exe_dir.join(&bin.name))
            && let Ok(rebuilt) = apply_delta_zstd(&base_bytes, &delta_bytes, MAX_BINARY_BYTES)
            && sha256_bytes(&rebuilt) == target_sha
        {
            atomic_write(&dest, &rebuilt)?;
            staged_ok = true;
        }

        // 2) Extract from per-binary `archive_url` (cached once per unique verified zip).
        if !staged_ok
            && let (Some(arch_url), Some(arch_sha)) = (&bin.archive_url, &bin.archive_sha256)
        {
            let unpack = ensure_archive_unpacked(&mut archive_cache, &mut unpack_cleanup, staged_dir, arch_url, arch_sha, cancel, report)?;
            let extracted = find_file_recursive(&unpack, &bin.name)
                .with_context(|| format!("release archive {arch_url} did not contain {}", bin.name))?;
            let got = sha256_file(&extracted)?;
            if !got.eq_ignore_ascii_case(&target_sha) {
                bail!("extracted {} SHA-256 mismatch (expected {target_sha}, got {got})", bin.name);
            }
            move_file_cross_device(&extracted, &dest)?;
            staged_ok = true;
        }

        // 3) Fall back to `full_url` (Zstd-compressed or raw binary).
        if !staged_ok {
            if bin.full_url.trim().is_empty() {
                if manifest.fallback_archive.is_some() {
                    fallback_needed.push(*bin);
                } else {
                    bail!("no download source available for {}", bin.name);
                }
            } else {
                match fetch_bytes(&bin.full_url, cancel) {
                    Ok(raw) => {
                        let payload = if raw.starts_with(&ZSTD_MAGIC) || bin.full_url.to_ascii_lowercase().ends_with(".zst") {
                            decompress_zstd(&raw, MAX_BINARY_BYTES)?
                        } else {
                            raw
                        };
                        let got = sha256_bytes(&payload);
                        if got != target_sha {
                            bail!("SHA-256 mismatch for {} (expected {target_sha}, got {got})", bin.name);
                        }
                        atomic_write(&dest, &payload)?;
                    }
                    Err(e) if manifest.fallback_archive.is_some() => {
                        tracing::warn!(binary = %bin.name, "direct download failed ({e:#}); will try fallback archive");
                        fallback_needed.push(*bin);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        expected_hashes.insert(bin.name.clone(), target_sha);
    }

    // 4) Legacy fallback archive extraction via Windows System32 tar.exe -xf.
    if !fallback_needed.is_empty() {
        let arch = manifest.fallback_archive.as_ref().context("missing fallback_archive")?;
        let unpack = ensure_archive_unpacked(&mut archive_cache, &mut unpack_cleanup, staged_dir, &arch.url, &arch.sha256, cancel, report)?;
        for bin in fallback_needed {
            let extracted = find_file_recursive(&unpack, &bin.name)
                .with_context(|| format!("fallback archive did not contain {}", bin.name))?;
            let got = sha256_file(&extracted)?;
            if !got.eq_ignore_ascii_case(&bin.sha256) {
                bail!("extracted {} SHA-256 mismatch (expected {}, got {got})", bin.name, bin.sha256);
            }
            move_file_cross_device(&extracted, &staged_dir.join(&bin.name))?;
        }
    }
    Ok(expected_hashes)
}

fn find_file_recursive(dir: &Path, wanted_name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if entry.file_type().ok()?.is_dir() {
            if let Some(found) = find_file_recursive(&path, wanted_name) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case(wanted_name)) {
            return Some(path);
        }
    }
    None
}

/// Sends a loopback-only `POST /api/v1/admin/prepare-update` request to a running local daemon
/// so it flushes `server-queue.toml`, releases `daemon.lock`, and exits cleanly before swap.
pub fn prepare_daemon_for_update(port: u16, token: &str) -> Result<bool> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)) else {
        return Ok(false);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    write!(
        stream,
        "POST /api/v1/admin/prepare-update HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let head = String::from_utf8_lossy(&raw);
    let ok = head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200");
    if !ok {
        bail!("local daemon refused prepare-update: {}", head.lines().next().unwrap_or("no response"));
    }
    // Wait up to 5 s for daemon.lock to become free.
    let daemon_lock = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(crate::APP_NAME)
        .join("daemon.lock");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !daemon_lock.exists() {
            break;
        }
        if let Ok(f) = OpenOptions::new().read(true).write(true).open(&daemon_lock)
            && f.try_lock().is_ok()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(true)
}

/// High-level entry point for `officina update [--manifest <url_or_path>] [--public-key <hex>] [--check-only]`.
pub fn run_cli_update(
    manifest_source: Option<&str>,
    public_key: Option<&str>,
    check_only: bool,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<String> {
    let source = manifest_source.unwrap_or(DEFAULT_MANIFEST_URL);
    let trusted_pk = resolve_trusted_public_key(public_key)?;
    let current = env!("CARGO_PKG_VERSION");

    if trusted_pk.is_none() && !check_only {
        bail!("{UNSIGNED_BUILD_NOTICE}");
    }

    report(Progress { stage: "Fetching update manifest".into(), ..Default::default() });
    let manifest_bytes = fetch_bytes(source, cancel)?;

    let Some(pk) = trusted_pk else {
        // Check-only on an unsigned build: still check version availability and report unsigned status.
        let manifest: UpdateManifest = serde_json::from_slice(&manifest_bytes).context("parsing manifest.json")?;
        let new_ver = parse_semver(&manifest.version).context("parsing manifest version")?;
        let cur_ver = parse_semver(current).context("parsing current version")?;
        return if new_ver > cur_ver {
            Ok(format!(
                "Update available: {} -> {} ({} binaries). {UNSIGNED_BUILD_NOTICE}",
                current,
                manifest.version,
                manifest.binaries.len()
            ))
        } else {
            Ok(format!("Already up to date ({current}). {UNSIGNED_BUILD_NOTICE}"))
        };
    };

    let sig_bytes = fetch_bytes(&sibling_sig_source(source), cancel)
        .with_context(|| format!("fetching detached Ed25519 signature for {source}"))?;
    let state_path = updates_dir().join("state.json");
    let state = load_state(&state_path);

    report(Progress { stage: "Verifying Ed25519 manifest signature".into(), ..Default::default() });
    let manifest = verify_manifest_with_key(&manifest_bytes, &sig_bytes, &pk, current, state.last_published_unix)?;
    if check_only {
        return Ok(format!("Update available: {} -> {} ({} binaries)", current, manifest.version, manifest.binaries.len()));
    }

    let exe_dir = std::env::current_exe()?
        .parent()
        .context("resolving executable directory")?
        .to_path_buf();
    let staged_dir = updates_dir().join(format!("staging-{}", manifest.version));
    let hashes = stage_manifest(&manifest, &exe_dir, &staged_dir, cancel, report)?;

    // Drain any running local background daemon cleanly before acquiring locks and swapping.
    if let Ok(cfg) = crate::config::Config::load(None)
        && let Ok(token) = crate::server::resolve_token(&cfg.companion)
    {
        let _ = prepare_daemon_for_update(cfg.companion.port, &token);
    }

    report(Progress { stage: "Applying atomic binary update".into(), fraction: Some(0.95), ..Default::default() });
    let swapped = apply_staged(&exe_dir, &staged_dir, &hashes)?;
    let _ = std::fs::remove_dir_all(&staged_dir);
    save_state(
        &state_path,
        &UpdateState { last_published_unix: manifest.published_unix, last_version: manifest.version.clone() },
    )?;
    Ok(format!(
        "Updated to {} (swapped: {}; skipped: {})",
        manifest.version,
        swapped.swapped.join(", "),
        if swapped.skipped.is_empty() { "none".into() } else { swapped.skipped.join(", ") }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("officina-update-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_locks(root: &Path) -> LockPaths {
        LockPaths {
            update_lock: root.join("locks").join("update.lock"),
            cubiculum_window_lock: root.join("locks").join("cubiculum-window.lock"),
            archivum_window_lock: root.join("locks").join("archivum-window.lock"),
            archivum_index_lock: root.join("locks").join("archivum-index.lock"),
            officina_window_lock: root.join("locks").join("officina-window.lock"),
            gpu_next_lock: root.join("locks").join("graphics-card.next"),
            gpu_card_lock: root.join("locks").join("graphics-card.lock"),
        }
    }

    fn sample_manifest(version: &str, published_unix: u64, name: &str) -> UpdateManifest {
        UpdateManifest {
            version: version.into(),
            published_unix,
            binaries: vec![BinaryArtifact {
                name: name.into(),
                sha256: "a".repeat(64),
                delta_url: None,
                delta_from_sha256: None,
                archive_url: None,
                archive_sha256: None,
                full_url: format!("https://example.com/{name}.zst"),
                size: 1234,
            }],
            later: Vec::new(),
            fallback_archive: None,
        }
    }

    fn fresh_test_keypair() -> ([u8; 32], [u8; 32]) {
        use ring::rand::{SecureRandom, SystemRandom};
        let rng = SystemRandom::new();
        let mut seed = [0u8; 32];
        rng.fill(&mut seed).unwrap();
        let kp = KeyPair::from_seed(Seed::new(seed));
        let pk: [u8; 32] = kp.pk.as_ref().try_into().unwrap();
        (seed, pk)
    }

    #[test]
    fn a_new_key_signs_what_its_public_half_verifies() {
        let path = std::env::temp_dir().join(format!("officina-new-key-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let public = decode_32_byte_key(&new_key_file(&path).unwrap()).unwrap();
        let private = std::fs::read_to_string(&path).unwrap();
        assert!(new_key_file(&path).is_err(), "must not replace a key");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), private);
        std::fs::remove_file(&path).unwrap();

        let sig = sign_manifest(b"a release", &decode_32_byte_key(&private).unwrap());
        let sig = Signature::from_slice(&sig).unwrap();
        assert!(PublicKey::new(public).verify(b"a release", &sig).is_ok());
        assert!(PublicKey::new(public).verify(b"another", &sig).is_err());
    }

    #[test]
    fn ed25519_sign_verify_tampered_rejection_and_rollback_protection() {
        let (seed_arr, pk_bytes) = fresh_test_keypair();
        assert_ne!(pk_bytes, RFC8032_TEST_VECTOR_PUBKEY);

        let m = sample_manifest("1.1.0", 1_750_000_000, "officina.exe");
        let bytes = serde_json::to_vec(&m).unwrap();
        let sig = sign_manifest(&bytes, &seed_arr);

        // Valid signature + strictly newer semver + strictly newer timestamp succeeds.
        let verified = verify_manifest_with_key(&bytes, &sig, &pk_bytes, "1.0.0", 1_740_000_000).unwrap();
        assert_eq!(verified, m);

        // Tampered manifest is rejected.
        let mut tampered = bytes.clone();
        tampered[5] ^= 0x01;
        assert!(verify_manifest_with_key(&tampered, &sig, &pk_bytes, "1.0.0", 1_740_000_000).is_err());

        // Tampered signature is rejected.
        let mut bad_sig = sig;
        bad_sig[0] ^= 0x80;
        assert!(verify_manifest_with_key(&bytes, &bad_sig, &pk_bytes, "1.0.0", 1_740_000_000).is_err());

        // Wrong public key is rejected.
        let (_, wrong_pk) = fresh_test_keypair();
        assert!(verify_manifest_with_key(&bytes, &sig, &wrong_pk, "1.0.0", 1_740_000_000).is_err());

        // RFC 8032 Test Vector #1 public key MUST ALWAYS be rejected (both key resolver & verifier)!
        let rfc8032_hex = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        let rfc8032_seed = decode_32_byte_key("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").unwrap();
        let rfc8032_sig = sign_manifest(&bytes, &rfc8032_seed);
        assert!(verify_manifest_with_key(&bytes, &rfc8032_sig, &RFC8032_TEST_VECTOR_PUBKEY, "1.0.0", 1_740_000_000).is_err());
        assert!(resolve_trusted_public_key_from(Some(rfc8032_hex), None, None).is_err());
        assert!(resolve_trusted_public_key_from(None, Some(rfc8032_hex), None).is_err());
        assert!(resolve_trusted_public_key_from(None, None, Some(rfc8032_hex)).is_err());

        // Key resolution priority: CLI -> runtime env -> compile env -> None.
        let pk_hex: String = pk_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let wrong_hex: String = wrong_pk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(resolve_trusted_public_key_from(Some(&pk_hex), Some(&wrong_hex), None).unwrap(), Some(pk_bytes));
        assert_eq!(resolve_trusted_public_key_from(None, Some(&pk_hex), Some(&wrong_hex)).unwrap(), Some(pk_bytes));
        assert_eq!(resolve_trusted_public_key_from(None, None, Some(&pk_hex)).unwrap(), Some(pk_bytes));
        assert_eq!(resolve_trusted_public_key_from(None, None, None).unwrap(), None);

        // Downgrade and equal-version updates are rejected.
        assert!(verify_manifest_with_key(&bytes, &sig, &pk_bytes, "1.1.0", 1_740_000_000).is_err());
        assert!(verify_manifest_with_key(&bytes, &sig, &pk_bytes, "1.2.0", 1_740_000_000).is_err());

        // Timestamp rollback / replay is rejected.
        assert!(verify_manifest_with_key(&bytes, &sig, &pk_bytes, "1.0.0", 1_750_000_000).is_err());
        assert!(verify_manifest_with_key(&bytes, &sig, &pk_bytes, "1.0.0", 1_760_000_000).is_err());

        // Path traversal / unrecognized binary name is rejected even with valid signature.
        let evil = sample_manifest("1.1.0", 1_750_000_001, "../evil.exe");
        let evil_bytes = serde_json::to_vec(&evil).unwrap();
        let evil_sig = sign_manifest(&evil_bytes, &seed_arr);
        assert!(verify_manifest_with_key(&evil_bytes, &evil_sig, &pk_bytes, "1.0.0", 1_740_000_000).is_err());

        // Programs that came later are in a list of their own, which 1.1.0 doesn't look at. One
        // that even this version doesn't know is passed over.
        let mut newer = sample_manifest("1.1.0", 1_750_000_001, "officina.exe");
        newer.later = ["archivum.exe", "not-yet.exe"].map(|n| sample_manifest("1.1.0", 1, n).binaries.remove(0)).to_vec();
        let newer_bytes = serde_json::to_vec(&newer).unwrap();
        let newer_sig = sign_manifest(&newer_bytes, &seed_arr);
        let got = verify_manifest_with_key(&newer_bytes, &newer_sig, &pk_bytes, "1.0.0", 1_740_000_000).unwrap();
        assert_eq!(got.binaries.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["officina.exe", "archivum.exe"]);

        // Pre-release ordering: 1.1.0 > 1.1.0-rc.1 > 1.0.0.
        assert!(parse_semver("1.1.0").unwrap() > parse_semver("1.1.0-rc.1").unwrap());
        assert!(parse_semver("1.1.0-rc.1").unwrap() > parse_semver("1.0.0").unwrap());
        assert_eq!(DEFAULT_MANIFEST_URL, "https://github.com/seninhas/upscaller/releases/latest/download/manifest.json");
    }

    #[test]
    fn unsigned_build_check_only_reports_notice_and_apply_refuses() {
        let root = temp_dir("unsigned");
        let m = sample_manifest("99.0.0", 1_900_000_000, "officina.exe");
        let manifest_path = root.join("manifest.json");
        std::fs::write(&manifest_path, serde_json::to_vec(&m).unwrap()).unwrap();
        let src = manifest_path.display().to_string();

        if std::env::var_os("OFFICINA_UPDATE_PUBKEY").is_none() && option_env!("OFFICINA_UPDATE_PUBKEY").is_none() {
            let msg = run_cli_update(Some(&src), None, true, &Cancel::default(), &mut |_| {}).unwrap();
            assert!(msg.contains("99.0.0"), "{msg}");
            assert!(msg.contains(UNSIGNED_BUILD_NOTICE), "{msg}");
            let err = run_cli_update(Some(&src), None, false, &Cancel::default(), &mut |_| {}).unwrap_err();
            assert!(err.to_string().contains(UNSIGNED_BUILD_NOTICE), "{err:#}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Minimal pure-Rust uncompressed ZIP writer for offline dual-zip staging tests.
    fn write_store_zip(path: &Path, entries: &[(&str, &[u8])]) {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let len = data.len() as u32;
            let name_bytes = name.as_bytes();
            let name_len = name_bytes.len() as u16;
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // store
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&central);
        // End of central directory record
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn dual_zip_staging_supports_officina_only_and_full_five_exe_installs_with_archive_caching() {
        let root = temp_dir("dual-zip");
        let off_zip = root.join("officina-v1.1.0-win64.zip");
        let cub_zip = root.join("cubiculum-v1.1.0-win64.zip");

        let payloads: [(&str, &[u8]); 5] = [
            ("officina-gui.exe", b"NEW-OFFICINA-GUI-PAYLOAD"),
            ("officina.exe", b"NEW-OFFICINA-CLI-PAYLOAD"),
            ("officina-daemon.exe", b"NEW-OFFICINA-DAEMON-PAYLOAD"),
            ("cubiculum.exe", b"NEW-CUBICULUM-GUI-PAYLOAD"),
            ("cubiculum-cli.exe", b"NEW-CUBICULUM-CLI-PAYLOAD"),
        ];
        write_store_zip(&off_zip, &payloads[..3]);
        write_store_zip(&cub_zip, &payloads[3..]);
        let off_zip_sha = sha256_file(&off_zip).unwrap();
        let cub_zip_sha = sha256_file(&cub_zip).unwrap();

        let binaries: Vec<BinaryArtifact> = payloads
            .iter()
            .enumerate()
            .map(|(i, &(name, data))| {
                let (arch_path, arch_sha) = if i < 3 { (&off_zip, &off_zip_sha) } else { (&cub_zip, &cub_zip_sha) };
                BinaryArtifact {
                    name: name.into(),
                    sha256: sha256_bytes(data),
                    delta_url: None,
                    delta_from_sha256: None,
                    archive_url: Some(arch_path.display().to_string()),
                    archive_sha256: Some(arch_sha.clone()),
                    full_url: root.join(format!("missing-{name}")).display().to_string(),
                    size: data.len() as u64,
                }
            })
            .collect();
        let manifest = UpdateManifest {
            version: "1.1.0".into(),
            published_unix: 1_750_000_200,
            binaries,
            later: Vec::new(),
            fallback_archive: None,
        };

        // Case 1: Officina-only (3-exe) install downloads/unpacks officina.zip ONLY ONCE and ignores cubiculum.zip.
        let off_exe_dir = root.join("exe-officina");
        let off_staged = root.join("staged-officina");
        std::fs::create_dir_all(&off_exe_dir).unwrap();
        for &(name, _) in &payloads[..3] {
            std::fs::write(off_exe_dir.join(name), format!("old-{name}")).unwrap();
        }
        let mut dl_count = 0usize;
        let hashes = stage_manifest(&manifest, &off_exe_dir, &off_staged, &Cancel::default(), &mut |p| {
            if p.stage == "Downloading release archive" {
                dl_count += 1;
            }
        })
        .unwrap();
        assert_eq!(dl_count, 1, "officina.zip must be downloaded and unpacked only once for 3 exes");
        assert_eq!(hashes.len(), 3);
        for &(name, data) in &payloads[..3] {
            assert_eq!(std::fs::read(off_staged.join(name)).unwrap(), data);
        }
        assert!(!off_staged.join("cubiculum.exe").exists());

        // Case 2: Full 5-exe install downloads/unpacks each zip once (total 2) and stages all 5 exes!
        let full_exe_dir = root.join("exe-full");
        let full_staged = root.join("staged-full");
        std::fs::create_dir_all(&full_exe_dir).unwrap();
        for &(name, _) in &payloads {
            std::fs::write(full_exe_dir.join(name), format!("old-{name}")).unwrap();
        }
        let mut full_dl_count = 0usize;
        let full_hashes = stage_manifest(&manifest, &full_exe_dir, &full_staged, &Cancel::default(), &mut |p| {
            if p.stage == "Downloading release archive" {
                full_dl_count += 1;
            }
        })
        .unwrap();
        assert_eq!(full_dl_count, 2, "officina.zip + cubiculum.zip must each unpack once");
        assert_eq!(full_hashes.len(), 5);
        for &(name, data) in &payloads {
            assert_eq!(std::fs::read(full_staged.join(name)).unwrap(), data);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn yolowzstd_round_trip_and_delta_reconstruction_verify_sha256() {
        let mut base = Vec::with_capacity(64 * 1024);
        for i in 0u32..(16 * 1024) {
            base.extend_from_slice(&i.to_le_bytes());
        }
        let mut target = base.clone();
        // Mutate a slice in the middle and append new bytes.
        for b in &mut target[8192..9000] {
            *b ^= 0x5A;
        }
        target.extend_from_slice(b"OFFICINA_V1_1_0_PAYLOAD_TAIL");

        // Full Zstd round trip + SHA-256 verification.
        let zst = compress_zstd(&target, 3);
        assert!(zst.starts_with(&ZSTD_MAGIC));
        let unpacked = decompress_zstd(&zst, MAX_BINARY_BYTES).unwrap();
        assert_eq!(unpacked, target);
        assert_eq!(sha256_bytes(&unpacked), sha256_bytes(&target));
        assert!(decompress_zstd(&zst, 100).is_err(), "max_out cap must be enforced");

        // Delta round trip is much smaller than target and reconstructs byte-for-byte.
        let delta = encode_delta_zstd(&base, &target);
        assert!(delta.len() < target.len() / 2, "delta should be compact ({} vs {})", delta.len(), target.len());
        let rebuilt = apply_delta_zstd(&base, &delta, MAX_BINARY_BYTES).unwrap();
        assert_eq!(rebuilt, target);
        assert_eq!(sha256_bytes(&rebuilt), sha256_bytes(&target));

        // Corrupt delta fails cleanly.
        let mut corrupt = delta.clone();
        *corrupt.last_mut().unwrap() ^= 0xFF;
        assert!(apply_delta_zstd(&base, &corrupt, MAX_BINARY_BYTES).is_err());

        // Stage_manifest exercises real local delta reconstruction end-to-end.
        let root = temp_dir("delta-stage");
        let exe_dir = root.join("exe");
        let staged_dir = root.join("staged");
        let delta_path = root.join("officina.exe.delta.zst");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::write(exe_dir.join("officina.exe"), &base).unwrap();
        std::fs::write(&delta_path, &delta).unwrap();
        let manifest = UpdateManifest {
            version: "1.1.0".into(),
            published_unix: 1_750_000_100,
            binaries: vec![BinaryArtifact {
                name: "officina.exe".into(),
                sha256: sha256_bytes(&target),
                delta_url: Some(delta_path.display().to_string()),
                delta_from_sha256: Some(sha256_bytes(&base)),
                archive_url: None,
                archive_sha256: None,
                full_url: root.join("missing-full.zst").display().to_string(),
                size: target.len() as u64,
            }],
            later: Vec::new(),
            fallback_archive: None,
        };
        let hashes = stage_manifest(&manifest, &exe_dir, &staged_dir, &Cancel::default(), &mut |_| {}).unwrap();
        assert_eq!(std::fs::read(staged_dir.join("officina.exe")).unwrap(), target);
        assert_eq!(hashes["officina.exe"], sha256_bytes(&target));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_install_swaps_only_officina_subset_and_ignores_the_other_locks() {
        let root = temp_dir("partial");
        let exe_dir = root.join("exe");
        let staged_dir = root.join("staged");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&staged_dir).unwrap();
        let locks = temp_locks(&root);

        // Hold Cubiculum's window lock to prove an Officina-only install does NOT require it!
        let cub_lock = try_lock_path(&locks.cubiculum_window_lock, "cub").unwrap();
        let arc_lock = try_lock_path(&locks.archivum_window_lock, "arc").unwrap();

        let officina_only = ["officina-gui.exe", "officina.exe", "officina-daemon.exe"];
        let mut hashes = HashMap::new();
        for name in officina_only {
            std::fs::write(exe_dir.join(name), format!("old-{name}")).unwrap();
            let new_bytes = format!("new-{name}");
            std::fs::write(staged_dir.join(name), &new_bytes).unwrap();
            hashes.insert(name.to_string(), sha256_bytes(new_bytes.as_bytes()));
        }

        let report = apply_staged_in(&exe_dir, &staged_dir, &hashes, &locks).unwrap();
        assert_eq!(report.swapped, officina_only);
        assert_eq!(report.skipped, SUITE_BINARIES[3..]);
        for name in officina_only {
            assert_eq!(std::fs::read_to_string(exe_dir.join(name)).unwrap(), format!("new-{name}"));
            assert_eq!(std::fs::read_to_string(exe_dir.join(format!("{name}.prev"))).unwrap(), format!("old-{name}"));
        }
        assert!(!exe_dir.join("cubiculum.exe").exists());

        sweep_previous(&exe_dir);
        for name in officina_only {
            assert!(!exe_dir.join(format!("{name}.prev")).exists());
        }

        drop((cub_lock, arc_lock));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn full_atomic_swap_and_injected_failure_rollback() {
        let root = temp_dir("rollback");
        let exe_dir = root.join("exe");
        let staged_dir = root.join("staged");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&staged_dir).unwrap();
        let locks = temp_locks(&root);

        let mut hashes = HashMap::new();
        for &name in SUITE_BINARIES {
            std::fs::write(exe_dir.join(name), format!("orig-{name}")).unwrap();
            let new_bytes = format!("v1.1-{name}");
            std::fs::write(staged_dir.join(name), &new_bytes).unwrap();
            hashes.insert(name.to_string(), sha256_bytes(new_bytes.as_bytes()));
        }

        // Inject a failure on the 8th move (while installing binary #4) and verify 100% rollback!
        let mut call_count = 0usize;
        let err = apply_staged_with_mover(&exe_dir, &staged_dir, &hashes, &locks, |from, to| {
            call_count += 1;
            if call_count == 8 {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated AV lock"));
            }
            move_file_cross_device(from, to)
        })
        .unwrap_err();
        assert!(err.to_string().contains("rolled back"), "{err:#}");
        for &name in SUITE_BINARIES {
            assert_eq!(
                std::fs::read_to_string(exe_dir.join(name)).unwrap(),
                format!("orig-{name}"),
                "{name} must be restored intact after rollback"
            );
            assert!(!exe_dir.join(format!("{name}.prev")).exists(), "no stale .prev after rollback");
        }

        // Re-populate staged binaries (the first 3 had been moved into exe_dir before rollback removed them).
        for &name in SUITE_BINARIES {
            std::fs::write(staged_dir.join(name), format!("v1.1-{name}")).unwrap();
        }

        // Holding Cubiculum's window.lock MUST block the swap when its program is installed! So with Archivum's two.
        for lock in [&locks.cubiculum_window_lock, &locks.archivum_window_lock, &locks.archivum_index_lock] {
            let _held = try_lock_path(lock, "held").unwrap();
            assert!(apply_staged_in(&exe_dir, &staged_dir, &hashes, &locks).is_err());
        }

        // Clean atomic swap succeeds!
        let report = apply_staged_in(&exe_dir, &staged_dir, &hashes, &locks).unwrap();
        assert_eq!(report.swapped, SUITE_BINARIES);
        assert!(report.skipped.is_empty());
        for &name in SUITE_BINARIES {
            assert_eq!(std::fs::read_to_string(exe_dir.join(name)).unwrap(), format!("v1.1-{name}"));
            assert_eq!(std::fs::read_to_string(exe_dir.join(format!("{name}.prev"))).unwrap(), format!("orig-{name}"));
        }

        sweep_previous(&exe_dir);
        for &name in SUITE_BINARIES {
            assert!(!exe_dir.join(format!("{name}.prev")).exists());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
