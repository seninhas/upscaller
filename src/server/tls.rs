//! SPKI-pinned TOFU ECDSA P-256 TLS 1.3 configuration for the Officina LAN companion server.
//!
//! Persists a single ECDSA P-256 private key in `%APPDATA%\Officina\companion-tls.key` (migrating
//! automatically from `%APPDATA%\Upscaler\companion-tls.key`). The companion Android app (Nuntius)
//! pins the SHA-256 hash of this key's DER-encoded `SubjectPublicKeyInfo` (`spki_b64url`), so an
//! ephemeral self-signed X.509 certificate can be regenerated in memory on every start with fresh
//! LAN / Tailscale SANs while keeping the cryptographic pin stable across restarts and IP changes.

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rcgen::{CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256, PublicKeyData};
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::prefs::atomic_write;

static CRYPTO_INIT: Once = Once::new();

/// Returns the process-wide `ring` crypto provider (`Cargo.toml` intentionally enables `ring`,
/// not `aws-lc-rs`, for pure-Rust builds without CMake/NASM).
#[allow(deprecated)]
pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Ensures rustls uses the `ring` crypto provider across the process. Safe to call repeatedly.
#[allow(deprecated)]
pub fn ensure_crypto_provider() {
    CRYPTO_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Persistent ECDSA P-256 TLS identity and its 43-character base64url SHA-256 SPKI pin.
#[derive(Clone)]
pub struct TlsIdentity {
    pub config: Arc<ServerConfig>,
    pub spki_b64url: String,
}

impl std::fmt::Debug for TlsIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsIdentity").field("spki_b64url", &self.spki_b64url).finish_non_exhaustive()
    }
}

/// Loads or generates `%APPDATA%\Officina\companion-tls.key` and builds an in-memory self-signed
/// TLS 1.3 + TLS 1.2 (`ECDHE_ECDSA`) [`ServerConfig`].
///
/// If `%APPDATA%` is unset or not writable (for example inside a sandboxed test environment),
/// falls back gracefully to an ephemeral in-memory P-256 keypair.
pub fn load_or_create() -> Result<TlsIdentity> {
    ensure_crypto_provider();
    let key_pair = match crate::app_data_file("companion-tls.key") {
        Some(path) => match load_existing_key(&path) {
            Some(kp) => kp,
            None => {
                let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).context("generating ECDSA P-256 TLS keypair")?;
                if let Err(e) = atomic_write(&path, kp.serialize_pem()) {
                    tracing::warn!(path = %path.display(), "could not persist companion TLS key (using ephemeral key): {e}");
                }
                kp
            }
        },
        None => KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).context("generating ephemeral ECDSA P-256 TLS keypair")?,
    };
    build_identity(&key_pair)
}

/// Loads or generates an ECDSA P-256 PKCS#8 PEM key at an explicit `path` (strictly persisting on
/// creation; intended for tests and custom storage paths).
pub fn load_or_create_at(path: &Path) -> Result<TlsIdentity> {
    ensure_crypto_provider();
    let key_pair = match load_existing_key(path) {
        Some(kp) => kp,
        None => {
            let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).context("generating ECDSA P-256 TLS keypair")?;
            atomic_write(path, kp.serialize_pem()).with_context(|| format!("saving companion TLS key to {}", path.display()))?;
            kp
        }
    };
    build_identity(&key_pair)
}

fn load_existing_key(path: &Path) -> Option<KeyPair> {
    let pem = std::fs::read_to_string(path).ok()?;
    match KeyPair::from_pem(&pem) {
        Ok(kp) => Some(kp),
        Err(e) => {
            tracing::warn!(path = %path.display(), "invalid companion TLS key; regenerating: {e}");
            None
        }
    }
}

fn build_identity(key_pair: &KeyPair) -> Result<TlsIdentity> {
    let spki_der = key_pair.subject_public_key_info();
    let spki_b64url = URL_SAFE_NO_PAD.encode(Sha256::digest(&spki_der));

    let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string(), "::1".to_string()];
    let lan = super::local_lan_ip();
    if !sans.iter().any(|s| s == &lan) {
        sans.push(lan);
    }
    if let Some(ts) = super::tailscale_ip()
        && !sans.iter().any(|s| s == &ts)
    {
        sans.push(ts);
    }

    let mut params = CertificateParams::new(sans).context("building self-signed TLS certificate parameters")?;
    params.distinguished_name.push(DnType::CommonName, "Officina Companion");
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let year = 1970 + (now_secs / 31_557_600) as i32;
    params.not_before = rcgen::date_time_ymd(year.saturating_sub(1).max(2024), 1, 1);
    params.not_after = rcgen::date_time_ymd(year.saturating_add(11).max(2036), 12, 31);

    let cert = params.self_signed(key_pair).context("signing self-signed companion TLS certificate")?;
    let cert_der = cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

    let mut config = ServerConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .context("initializing rustls ServerConfig protocol versions")?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .context("configuring companion TLS certificate")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(TlsIdentity { config: Arc::new(config), spki_b64url })
}

/// Extracts the DER-encoded `SubjectPublicKeyInfo` from a DER X.509 certificate and returns its
/// 43-character unpadded base64url SHA-256 digest.
pub fn spki_sha256_b64url_from_cert_der(cert_der: &[u8]) -> Result<String> {
    let spki_der = extract_spki_der(cert_der)?;
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(spki_der)))
}

struct DerTlv<'a> {
    tag: u8,
    full: &'a [u8],
    value: &'a [u8],
    rest: &'a [u8],
}

fn extract_spki_der(cert_der: &[u8]) -> Result<&[u8]> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    let cert = read_der_tlv(cert_der)?;
    if cert.tag != 0x30 {
        bail!("expected X.509 Certificate SEQUENCE");
    }
    let tbs = read_der_tlv(cert.value)?;
    if tbs.tag != 0x30 {
        bail!("expected X.509 TBSCertificate SEQUENCE");
    }
    let mut cur = tbs.value;
    // Optional explicit [0] version
    if cur.first() == Some(&0xA0) {
        cur = read_der_tlv(cur)?.rest;
    }
    // Skip serialNumber, signature, issuer, validity, subject (5 elements)
    for _ in 0..5 {
        cur = read_der_tlv(cur)?.rest;
    }
    // 6th element is SubjectPublicKeyInfo SEQUENCE
    let spki = read_der_tlv(cur)?;
    if spki.tag != 0x30 {
        bail!("expected SubjectPublicKeyInfo SEQUENCE");
    }
    Ok(spki.full)
}

/// Parses one ASN.1 DER TLV element.
fn read_der_tlv(input: &[u8]) -> Result<DerTlv<'_>> {
    if input.len() < 2 {
        bail!("truncated DER TLV");
    }
    let tag = input[0];
    let first_len = input[1];
    let (len, header_len) = if first_len & 0x80 == 0 {
        (usize::from(first_len), 2usize)
    } else {
        let count = usize::from(first_len & 0x7F);
        if count == 0 || count > 4 || input.len() < 2 + count {
            bail!("invalid DER length");
        }
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | usize::from(b);
        }
        (len, 2 + count)
    };
    let end = header_len.checked_add(len).context("DER length overflow")?;
    if end > input.len() {
        bail!("DER element extends past input");
    }
    Ok(DerTlv { tag, full: &input[..end], value: &input[header_len..end], rest: &input[end..] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_persists_with_stable_43_char_spki_matching_wire_cert() {
        let dir = std::env::temp_dir().join(format!("officina-tls-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key_path = dir.join("companion-tls.key");

        let first = load_or_create_at(&key_path).unwrap();
        assert_eq!(first.spki_b64url.len(), 43);
        assert!(key_path.is_file());
        let pem = std::fs::read_to_string(&key_path).unwrap();
        assert!(pem.contains("BEGIN PRIVATE KEY"));

        // Second load reuses the persisted key -> identical SPKI pin.
        let second = load_or_create_at(&key_path).unwrap();
        assert_eq!(first.spki_b64url, second.spki_b64url);

        // Verify the self-signed certificate's embedded SPKI hashes to the exact same pin.
        let kp = KeyPair::from_pem(&pem).unwrap();
        let params = CertificateParams::new(vec!["localhost".into()]).unwrap();
        let cert = params.self_signed(&kp).unwrap();
        assert_eq!(spki_sha256_b64url_from_cert_der(cert.der()).unwrap(), first.spki_b64url);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
