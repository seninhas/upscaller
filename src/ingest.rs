//! Universal media ingest: local drops, clipboard bitmaps, HEIC/HEIF, JXR HDR captures,
//! HDR videos, and web URLs.
//!
//! Every ingest source resolves to a [`PreparedMedia`] path ready for Upscaler or Cubiculum:
//! - Standard SDR local images and videos pass through zero-copy (`normalized: false`).
//! - Clipboard bitmaps, `.heic`/`.heif`, `.jxr` HDR captures, HDR videos, and web URLs are
//!   normalized deterministically into the ingest scratch directory and tracked in
//!   `ingest-manifest.json` with a 48-hour / 10 GB LRU budget.
//! - [`is_ingested_path`] / [`is_ingested_in`] report whether any path originates from the
//!   ingest cache so studio lineage always marks ingested artifacts as imported.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fetch::{self, SignIn};
use crate::job::{Cancel, Cancelled};
use crate::media::{Dynamic, Media};
use crate::studio::store::Store;
use crate::tools::Tools;
use crate::ui::encode_png_rgba;

/// Manifest file persisted inside the ingest scratch directory.
pub const MANIFEST_FILE: &str = "ingest-manifest.json";
/// Maximum age (seconds) for unreferenced cached ingest artifacts (48 hours).
pub const MAX_AGE_SECS: u64 = 48 * 3600;
/// Maximum total size (bytes) for cached ingest artifacts (10 GB).
pub const MAX_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Primary GPU-accelerated FFmpeg HDR→SDR tone-mapping filter (`libplacebo` BT.2390).
pub const HDR_FILTER_PLACEBO: &str =
    "libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:gamut_mode=perceptual";
/// Primary GPU-accelerated FFmpeg Dolby Vision Profile 5 (`IPTPQc2`) → SDR BT.709 filter.
/// Profile 5 MUST NOT fall back to CPU `zscale` (which crashes FFmpeg with error code 3074).
pub const HDR_FILTER_PLACEBO_DV5: &str =
    "libplacebo=apply_dolbyvision=true:tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:format=yuv420p";
/// Fallback CPU FFmpeg HDR→SDR tone-mapping filter (`zscale` + Hable) when `libplacebo`/Vulkan is unavailable.
pub const HDR_FILTER_ZSCALE: &str =
    "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

const STANDARD_SDR_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "jfif", "webp", "avif", "bmp", "tif", "tiff", "gif"];
const HEIF_EXTS: &[&str] = &["heic", "heif"];
const JXR_EXTS: &[&str] = &["jxr", "wdp", "hdp"];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "webm", "avi", "m4v", "ts", "m2ts", "mts", "wmv", "flv", "mpg", "mpeg", "vob", "3gp"];

static PARTIAL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Input source accepted by the universal ingest pipeline.
#[derive(Debug, Clone)]
pub enum IngestSource {
    File(PathBuf),
    Url(String),
    ClipboardImage { width: u32, height: u32, rgba: Vec<u8> },
}

/// Result of preparing an [`IngestSource`] for downstream upscaling or editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedMedia {
    pub path: PathBuf,
    pub origin_note: Option<String>,
    pub normalized: bool,
}

/// Persistent manifest stored in `ingest-manifest.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IngestManifest {
    #[serde(default)]
    pub entries: Vec<IngestEntry>,
}

/// One cached artifact tracked in `ingest-manifest.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IngestEntry {
    pub file: PathBuf,
    pub source_kind: String,
    pub created_unix: u64,
    pub last_used_unix: u64,
    pub bytes: u64,
}

/// Default scratch directory for ingested and normalized media:
/// `%LOCALAPPDATA%\Cubiculum\scratch\ingest` (falling back to the system temp folder).
pub fn ingest_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Cubiculum").join("scratch").join("ingest")
}

/// Prepares `input` using the default [`ingest_dir`].
pub fn prepare(
    tools: &Tools,
    sign_in: Option<&SignIn>,
    input: IngestSource,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    prepare_in(tools, sign_in, input, &ingest_dir(), cancel, report)
}

/// Prepares `input` into a caller-specified scratch `dir`.
pub fn prepare_in(
    tools: &Tools,
    sign_in: Option<&SignIn>,
    input: IngestSource,
    dir: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    cancel.check()?;
    match input {
        IngestSource::ClipboardImage { width, height, rgba } => {
            prepare_clipboard_image(width, height, &rgba, dir, report)
        }
        IngestSource::File(path) => prepare_local_file(tools, &path, dir, "file", cancel, report),
        IngestSource::Url(url) => {
            let trimmed = url.trim();
            // Always enforce SSRF protection before touching disk or spawning subprocesses.
            fetch::check_companion_url(fetch::plain_link(trimmed))?;
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            let downloaded = fetch::fetch_for_ingest(tools, trimmed, dir, sign_in, cancel, report)?;
            let mut prepared = prepare_local_file(tools, &downloaded, dir, "url", cancel, report)?;
            if prepared.path != downloaded {
                let _ = std::fs::remove_file(&downloaded);
            } else {
                record_manifest_entry(dir, &prepared.path, "url")?;
            }
            if prepared.origin_note.is_none() {
                prepared.origin_note = Some(url_origin_note(trimmed));
            }
            Ok(prepared)
        }
    }
}

fn url_origin_note(url: &str) -> String {
    let host = fetch::plain_link(url)
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_start_matches("www.");
    if host.is_empty() {
        "Downloaded from web link".into()
    } else {
        format!("Downloaded from {host}")
    }
}

fn prepare_clipboard_image(
    width: u32,
    height: u32,
    rgba: &[u8],
    dir: &Path,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    if width == 0 || height == 0 {
        bail!("Clipboard image has zero dimensions ({width}x{height}).");
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .context("clipboard image dimensions overflow")?;
    if rgba.len() < expected {
        bail!("Clipboard image buffer is truncated (expected {expected} bytes, got {}).", rgba.len());
    }
    let pixels = &rgba[..expected];
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;

    let mut hasher = Sha256::new();
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    hasher.update(pixels);
    let hash16 = hex_prefix_16(&hasher.finalize());
    let target = dir.join(format!("{hash16}.png"));

    if !target.is_file() {
        report("Saving clipboard image".into());
        let png = encode_png_rgba(width, height, pixels).context("encoding clipboard image as PNG")?;
        write_atomic(&target, &png)?;
    }
    record_manifest_entry(dir, &target, "clipboard")?;
    Ok(PreparedMedia {
        path: target,
        origin_note: Some("Clipboard image".into()),
        normalized: true,
    })
}

fn prepare_local_file(
    tools: &Tools,
    path: &Path,
    dir: &Path,
    source_kind: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    cancel.check()?;
    if !path.is_file() {
        bail!("File not found: {}", path.display());
    }

    let ext = lowercase_ext(path);
    let detected_ext = if ext.is_empty() || !known_ext(&ext) {
        sniff_file_magic(path).unwrap_or_default()
    } else {
        String::new()
    };
    let effective = if !detected_ext.is_empty() { detected_ext.as_str() } else { ext.as_str() };

    // 1. HEIC / HEIF -> decode to sRGB 8-bit PNG.
    if HEIF_EXTS.contains(&effective) {
        let kind = if source_kind == "url" { "url" } else { "heif" };
        return normalize_heif(path, dir, kind, cancel, report);
    }

    // 2. JXR (Windows HDR capture) -> tone-map to sRGB 8-bit PNG.
    if JXR_EXTS.contains(&effective) {
        let kind = if source_kind == "url" { "url" } else { "jxr" };
        return normalize_jxr(path, dir, kind, cancel, report);
    }

    // 3. Standard SDR local images -> inspect JPEGs for UltraHDR gain maps (`DRJanus` safety gate)
    //    before allowing zero-copy passthrough.
    if STANDARD_SDR_IMAGE_EXTS.contains(&effective) {
        if matches!(effective, "jpg" | "jpeg" | "jfif") {
            let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            if is_ultrahdr_jpeg(&bytes) {
                let kind = if source_kind == "url" { "url" } else { "ultrahdr" };
                return normalize_ultrahdr_jpeg(tools, path, &bytes, dir, kind, cancel, report);
            }
        }
        return Ok(PreparedMedia {
            path: path.to_path_buf(),
            origin_note: None,
            normalized: false,
        });
    }

    // 4. Video files (or unknown extensions that FFprobe can read): inspect for HDR.
    if VIDEO_EXTS.contains(&effective) || !effective.is_empty() {
        let media = Media::probe(tools, path)?;
        if !media.is_image() && media.dynamic() != Dynamic::Sdr {
            let kind = if source_kind == "url" { "url" } else { "hdr_video" };
            return normalize_hdr_video(tools, path, &media, dir, kind, cancel, report);
        }
        return Ok(PreparedMedia {
            path: path.to_path_buf(),
            origin_note: None,
            normalized: false,
        });
    }

    // Extensionless file with unrecognized magic: fall back to FFprobe.
    let media = Media::probe(tools, path)?;
    if !media.is_image() && media.dynamic() != Dynamic::Sdr {
        let kind = if source_kind == "url" { "url" } else { "hdr_video" };
        return normalize_hdr_video(tools, path, &media, dir, kind, cancel, report);
    }
    Ok(PreparedMedia {
        path: path.to_path_buf(),
        origin_note: None,
        normalized: false,
    })
}

fn known_ext(ext: &str) -> bool {
    STANDARD_SDR_IMAGE_EXTS.contains(&ext)
        || HEIF_EXTS.contains(&ext)
        || JXR_EXTS.contains(&ext)
        || VIDEO_EXTS.contains(&ext)
}

fn lowercase_ext(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default()
}

fn sniff_file_magic(path: &Path) -> Option<String> {
    let mut head = [0u8; 64];
    let n = File::open(path).and_then(|mut f| f.read(&mut head)).ok()?;
    fetch::sniff_media_magic(&head[..n]).map(str::to_string)
}

// ---------------------------------------------------------------------------------------------
// HEIC / HEIF normalization

fn normalize_heif(
    path: &Path,
    dir: &Path,
    source_kind: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    cancel.check()?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let hash16 = hex_prefix_16(&Sha256::digest(&bytes));
    let target = dir.join(format!("{hash16}.png"));

    if !target.is_file() {
        report("Decoding HEIC/HEIF image".into());
        cancel.check()?;
        let decoded = heif_oxide::decode_bytes(&bytes)
            .with_context(|| format!("decoding HEIF image {}", path.display()))?;
        cancel.check()?;

        let (mut width, mut height) = (decoded.width, decoded.height);
        let mut rgba = heif_to_srgb_rgba8(&decoded);

        // `heif-oxide` applies container `irot`/`imir`/`clap` transforms automatically.
        // Only apply embedded EXIF orientation when the container carries neither `irot` nor `imir`
        // so Apple/ISO-compliant HEIC files are never double-rotated.
        if !bytes.windows(4).any(|w| w == b"irot" || w == b"imir")
            && let Some(orientation) = extract_exif_orientation(&bytes)
            && (2..=8).contains(&orientation)
        {
            let (oriented, ow, oh) = apply_exif_orientation(&rgba, width, height, orientation);
            rgba = oriented;
            width = ow;
            height = oh;
        }

        let png = encode_png_rgba(width, height, &rgba).context("encoding HEIF image as PNG")?;
        write_atomic(&target, &png)?;
    }

    let had_gainmap_aux = bytes.windows(4).any(|w| w == b"tmap")
        || bytes.windows(6).any(|w| w == b"hdrgm:")
        || bytes.windows(16).any(|w| w == b"hdrgainmap\0\0\0\0\0\0");

    record_manifest_entry(dir, &target, source_kind)?;
    Ok(PreparedMedia {
        path: target,
        origin_note: Some(
            if had_gainmap_aux {
                "Converted from HEIC/HEIF (auxiliary HDR gain map stripped)"
            } else {
                "Converted from HEIC/HEIF"
            }
            .into(),
        ),
        normalized: true,
    })
}

// ---------------------------------------------------------------------------------------------
// DRJanus UltraHDR safety gate (flatten / strip auxiliary gain maps to single-plane sRGB PNG)

const ISO_21496_1_URN: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";

/// Returns `true` if `bytes` is a JPEG carrying an UltraHDR auxiliary gain map (MPF secondary
/// image, ISO 21496-1 APP2, or Adobe `hdrgm:` XMP), which could present divergent SDR/HDR
/// renditions (`DRJanus`, arXiv:2611.25469).
pub fn is_ultrahdr_jpeg(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return false;
    }
    if let Ok(decoder) = ultrahdr_rs::Decoder::new(bytes)
        && (decoder.is_ultrahdr() || decoder.gainmap_jpeg().is_some())
    {
        return true;
    }
    let segments = ultrahdr_rs::container::scan_segments(bytes);
    segments.iter().any(|s| {
        (s.marker_num == 2 && s.data.starts_with(ISO_21496_1_URN))
            || (s.is_xmp()
                && std::str::from_utf8(&s.data)
                    .is_ok_and(|x| x.contains("hdrgm:") || x.contains("http://ns.adobe.com/hdr-gain-map/")))
            || (s.is_mpf() && ultrahdr_rs::container::parse_mpf_segment(&s.data, s.offset).is_ok_and(|m| m.entries.len() >= 2))
    })
}

/// Strips MPF APP2, ISO 21496-1 APP2, `hdrgm:` XMP APP1 segments and any appended secondary
/// gain-map JPEG after the primary EOI (`0xFF 0xD9`).
pub fn strip_ultrahdr_jpeg_segments(bytes: &[u8]) -> Result<Vec<u8>> {
    let bounds = ultrahdr_rs::container::primary_bounds(bytes).context("invalid primary JPEG bounds")?;
    let primary = &bytes[bounds];
    let mut out = Vec::with_capacity(primary.len());
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut pos = 2usize;
    while pos + 1 < primary.len() {
        if primary[pos] != 0xFF {
            out.extend_from_slice(&primary[pos..]);
            break;
        }
        let marker = primary[pos + 1];
        if marker == 0xDA || marker == 0xD9 {
            out.extend_from_slice(&primary[pos..]);
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) || marker == 0xFF {
            out.push(primary[pos]);
            out.push(marker);
            pos += 2;
            continue;
        }
        if pos + 4 > primary.len() {
            out.extend_from_slice(&primary[pos..]);
            break;
        }
        let len = u16::from_be_bytes([primary[pos + 2], primary[pos + 3]]) as usize;
        if len < 2 || pos + 2 + len > primary.len() {
            out.extend_from_slice(&primary[pos..]);
            break;
        }
        let seg_data = &primary[pos + 4..pos + 2 + len];
        let drop_seg = (marker == 0xE2 && (seg_data.starts_with(b"MPF\0") || seg_data.starts_with(ISO_21496_1_URN)))
            || (marker == 0xE1
                && seg_data.starts_with(b"http://ns.adobe.com/xap/1.0/\0")
                && std::str::from_utf8(seg_data)
                    .is_ok_and(|x| x.contains("hdrgm:") || x.contains("http://ns.adobe.com/hdr-gain-map/")));
        if !drop_seg {
            out.extend_from_slice(&primary[pos..pos + 2 + len]);
        }
        pos += 2 + len;
    }
    Ok(out)
}

/// Converts linear sRGB (D65) primaries to linear BT.2020 (D65) primaries for BT.2446a tone-mapping.
#[inline]
fn srgb_to_bt2020_linear(rgb: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = rgb;
    [
        0.627_404 * r + 0.329_283 * g + 0.043_313 * b,
        0.069_097 * r + 0.919_540 * g + 0.011_362 * b,
        0.016_391 * r + 0.088_013 * g + 0.895_595 * b,
    ]
}

/// Flattens a decoded UltraHDR SDR base + grayscale gain map + metadata into a single canonical
/// 8-bit sRGB RGBA image by reconstructing HDR and tone-mapping through ITU-R BT.2446 Method A
/// (`ultrahdr_core::Bt2446A`).
pub fn flatten_ultrahdr_pixels_bt2446a(
    sdr_rgba: &[u8],
    sdr_w: u32,
    sdr_h: u32,
    gainmap_gray: &[u8],
    gm_w: u32,
    gm_h: u32,
    metadata: &ultrahdr_rs::GainMapMetadata,
) -> Result<Vec<u8>> {
    let pixels = (sdr_w as usize).checked_mul(sdr_h as usize).context("UltraHDR dimensions overflow")?;
    if sdr_rgba.len() < pixels * 4 {
        bail!("UltraHDR SDR RGBA buffer truncated");
    }
    let gm_pixels = (gm_w as usize).checked_mul(gm_h as usize).context("gain-map dimensions overflow")?;
    if gainmap_gray.len() < gm_pixels {
        bail!("UltraHDR gain-map buffer truncated");
    }

    // Bridge ultrahdr-rs (0.4 core) metadata into ultrahdr-core 0.6 metadata.
    let mut meta06 = ultrahdr_core::GainMapMetadata::default();
    for ch in 0..3 {
        meta06.channels[ch].min = metadata.gain_map_min[ch];
        meta06.channels[ch].max = metadata.gain_map_max[ch];
        meta06.channels[ch].gamma = metadata.gamma[ch].max(0.01);
        meta06.channels[ch].base_offset = metadata.base_offset[ch];
        meta06.channels[ch].alternate_offset = metadata.alternate_offset[ch];
    }
    meta06.base_hdr_headroom = metadata.base_hdr_headroom;
    meta06.alternate_hdr_headroom = metadata.alternate_hdr_headroom;
    meta06.use_base_color_space = metadata.use_base_color_space;
    meta06.backward_direction = metadata.backward_direction;

    let display_boost = (2.0_f64.powf(metadata.alternate_hdr_headroom.clamp(0.0, 6.0)) as f32).max(1.0);
    if display_boost <= 1.001 {
        return Ok(sdr_rgba[..pixels * 4].to_vec());
    }

    let sdr_buf = ultrahdr_core::pixel_buffer_from_vec(
        sdr_rgba[..pixels * 4].to_vec(),
        sdr_w,
        sdr_h,
        ultrahdr_core::PixelFormat::Rgba8,
        ultrahdr_core::ColorPrimaries::Bt709,
        ultrahdr_core::TransferFunction::Srgb,
    )
    .map_err(|e| anyhow::anyhow!("building UltraHDR SDR pixel buffer: {e}"))?;
    let gm = ultrahdr_core::GainMap {
        width: gm_w,
        height: gm_h,
        channels: 1,
        data: gainmap_gray[..gm_pixels].to_vec(),
    };
    let hdr_buf = ultrahdr_core::gainmap::apply::apply_gainmap(
        &sdr_buf,
        &gm,
        &meta06,
        display_boost,
        ultrahdr_core::HdrOutputFormat::LinearFloat,
        ultrahdr_core::Unstoppable,
    )
    .map_err(|e| anyhow::anyhow!("applying UltraHDR gain map: {e}"))?;

    // Tone-map linear HDR (1.0 = 203 nits) -> SDR via ITU-R BT.2446 Method A.
    const SDR_WHITE_NITS: f32 = 203.0;
    let hdr_peak_nits = (display_boost * SDR_WHITE_NITS).max(SDR_WHITE_NITS + 1.0);
    let tmo = ultrahdr_core::Bt2446A::new(hdr_peak_nits, SDR_WHITE_NITS);
    let hdr_slice = hdr_buf.as_slice();
    let mut out = vec![0u8; pixels * 4];
    for y in 0..sdr_h {
        let row = hdr_slice.row(y);
        for x in 0..sdr_w as usize {
            let off = x * 16;
            let rf = f32::from_ne_bytes(row[off..off + 4].try_into().unwrap_or([0; 4]));
            let gf = f32::from_ne_bytes(row[off + 4..off + 8].try_into().unwrap_or([0; 4]));
            let bf = f32::from_ne_bytes(row[off + 8..off + 12].try_into().unwrap_or([0; 4]));
            let af = f32::from_ne_bytes(row[off + 12..off + 16].try_into().unwrap_or([0; 4]));
            let lin_srgb = [
                if rf.is_finite() { rf.max(0.0) } else { 0.0 },
                if gf.is_finite() { gf.max(0.0) } else { 0.0 },
                if bf.is_finite() { bf.max(0.0) } else { 0.0 },
            ];
            let bt2020_norm = srgb_to_bt2020_linear([lin_srgb[0] / display_boost, lin_srgb[1] / display_boost, lin_srgb[2] / display_boost]);
            let mapped_bt2020 = tmo.map_rgb([
                bt2020_norm[0].clamp(0.0, 1.0),
                bt2020_norm[1].clamp(0.0, 1.0),
                bt2020_norm[2].clamp(0.0, 1.0),
            ]);
            let mapped_srgb = bt2020_to_srgb_linear(mapped_bt2020);
            let dst = (y as usize * sdr_w as usize + x) * 4;
            out[dst] = srgb_u8(linear_to_srgb(mapped_srgb[0]));
            out[dst + 1] = srgb_u8(linear_to_srgb(mapped_srgb[1]));
            out[dst + 2] = srgb_u8(linear_to_srgb(mapped_srgb[2]));
            out[dst + 3] = srgb_u8(if af.is_finite() { af } else { 1.0 });
        }
    }
    Ok(out)
}

fn decode_jpeg_with_ffmpeg(tools: &Tools, jpeg: &[u8], pix_fmt: &str, bpp: usize, dir: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("uhdr-dec-{}-{seq}.partial.jpg", std::process::id()));
    std::fs::write(&tmp, jpeg).with_context(|| format!("writing {}", tmp.display()))?;
    let probe = Media::probe(tools, &tmp);
    let dec = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(&tmp)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", pix_fmt, "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let _ = std::fs::remove_file(&tmp);

    let media = probe.context("probing JPEG plane dimensions")?;
    let dec = dec.context("running FFmpeg to decode JPEG plane")?;
    if !dec.status.success() {
        bail!("FFmpeg could not decode JPEG plane: {}", String::from_utf8_lossy(&dec.stderr).trim());
    }
    let (w, h) = (media.video.width, media.video.height);
    let need = (w as usize).checked_mul(h as usize).and_then(|p| p.checked_mul(bpp)).context("JPEG dimensions overflow")?;
    if dec.stdout.len() < need {
        bail!("FFmpeg JPEG decode truncated (need {need} bytes, got {})", dec.stdout.len());
    }
    Ok((w, h, dec.stdout[..need].to_vec()))
}

fn normalize_ultrahdr_jpeg(
    tools: &Tools,
    path: &Path,
    bytes: &[u8],
    dir: &Path,
    source_kind: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    cancel.check()?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let hash16 = hex_prefix_16(&Sha256::digest(bytes));
    let target = dir.join(format!("{hash16}.png"));

    if !target.is_file() {
        report("Flattening UltraHDR image (DRJanus safety gate)".into());
        cancel.check()?;
        let stripped_primary = strip_ultrahdr_jpeg_segments(bytes)
            .with_context(|| format!("stripping UltraHDR gain-map segments from {}", path.display()))?;
        let (sdr_w, sdr_h, mut rgba) = decode_jpeg_with_ffmpeg(tools, &stripped_primary, "rgba", 4, dir)
            .with_context(|| format!("decoding UltraHDR base image {}", path.display()))?;
        cancel.check()?;

        // When a valid auxiliary HDR gain map + metadata are present, flatten the HDR rendition
        // via ITU-R BT.2446 Method A so safety checks and HDR displays see identical pixels.
        if let Ok(decoder) = ultrahdr_rs::Decoder::new(bytes)
            && let (Some(gm_jpeg), Some(meta)) = (decoder.gainmap_jpeg(), decoder.metadata())
            && meta.alternate_hdr_headroom > 0.0
            && let Ok((gm_w, gm_h, gm_gray)) = decode_jpeg_with_ffmpeg(tools, gm_jpeg, "gray", 1, dir)
            && let Ok(flattened) = flatten_ultrahdr_pixels_bt2446a(&rgba, sdr_w, sdr_h, &gm_gray, gm_w, gm_h, meta)
        {
            rgba = flattened;
        }

        let png = encode_png_rgba(sdr_w, sdr_h, &rgba).context("encoding flattened UltraHDR image as PNG")?;
        write_atomic(&target, &png)?;
    }

    record_manifest_entry(dir, &target, source_kind)?;
    Ok(PreparedMedia {
        path: target,
        origin_note: Some("Flattened from UltraHDR JPEG (auxiliary gain map removed)".into()),
        normalized: true,
    })
}

/// Converts a decoded `heif-oxide` image to 8-bit sRGB RGBA. `heif-oxide` already converts
/// Display P3 and BT.2020 primaries to sRGB for SDR transfers; if the container declares a
/// PQ (16) or HLG (18) transfer, tone-map those samples to SDR cleanly.
fn heif_to_srgb_rgba8(decoded: &heif_oxide::DecodedImage) -> Vec<u8> {
    let transfer = decoded.color.nclx.map(|n| n.transfer);
    if !matches!(transfer, Some(16 | 18)) {
        return decoded.to_rgba8();
    }
    let n = (decoded.width as usize) * (decoded.height as usize);
    let mut out = Vec::with_capacity(n * 4);
    let map_rgb = |r: f32, g: f32, b: f32| -> [u8; 3] {
        match transfer {
            Some(16) => tone_map_pq_to_srgb(r, g, b),
            Some(18) => tone_map_hlg_to_srgb(r, g, b),
            _ => [srgb_u8(r), srgb_u8(g), srgb_u8(b)],
        }
    };
    match &decoded.pixels {
        heif_oxide::Pixels::Rgb8(v) => {
            for px in v.as_chunks::<3>().0 {
                let rgb = map_rgb(f32::from(px[0]) / 255.0, f32::from(px[1]) / 255.0, f32::from(px[2]) / 255.0);
                out.extend_from_slice(&rgb);
                out.push(255);
            }
        }
        heif_oxide::Pixels::Rgba8(v) => {
            for px in v.as_chunks::<4>().0 {
                let rgb = map_rgb(f32::from(px[0]) / 255.0, f32::from(px[1]) / 255.0, f32::from(px[2]) / 255.0);
                out.extend_from_slice(&rgb);
                out.push(px[3]);
            }
        }
        heif_oxide::Pixels::Rgb16(v) => {
            for px in v.as_chunks::<3>().0 {
                let rgb = map_rgb(f32::from(px[0]) / 65535.0, f32::from(px[1]) / 65535.0, f32::from(px[2]) / 65535.0);
                out.extend_from_slice(&rgb);
                out.push(255);
            }
        }
        heif_oxide::Pixels::Rgba16(v) => {
            for px in v.as_chunks::<4>().0 {
                let rgb = map_rgb(f32::from(px[0]) / 65535.0, f32::from(px[1]) / 65535.0, f32::from(px[2]) / 65535.0);
                out.extend_from_slice(&rgb);
                out.push((px[3] >> 8) as u8);
            }
        }
    }
    out
}

/// Scans an ISOBMFF/EXIF payload for an `Exif\0\0` TIFF IFD0 orientation tag (`0x0112`).
fn extract_exif_orientation(data: &[u8]) -> Option<u16> {
    let pos = data.windows(6).position(|w| w == b"Exif\0\0")?;
    let tiff = data.get(pos + 6..)?;
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |off: usize| -> Option<u16> {
        let b: [u8; 2] = tiff.get(off..off + 2)?.try_into().ok()?;
        Some(if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let b: [u8; 4] = tiff.get(off..off + 4)?.try_into().ok()?;
        Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    };
    if read_u16(2)? != 42 {
        return None;
    }
    let ifd_offset = read_u32(4)? as usize;
    let count = read_u16(ifd_offset)? as usize;
    for i in 0..count {
        let entry = ifd_offset.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        if read_u16(entry)? == 0x0112 {
            let val = read_u16(entry + 8)?;
            if (1..=8).contains(&val) {
                return Some(val);
            }
        }
    }
    None
}

/// Applies an EXIF orientation (`1..=8`) to an 8-bit RGBA image buffer, returning
/// `(oriented_rgba, new_width, new_height)`.
pub fn apply_exif_orientation(rgba: &[u8], width: u32, height: u32, orientation: u16) -> (Vec<u8>, u32, u32) {
    let (w, h) = (width as usize, height as usize);
    let expected = w.saturating_mul(h).saturating_mul(4);
    if orientation <= 1 || orientation > 8 || w == 0 || h == 0 || rgba.len() < expected {
        return (rgba[..expected.min(rgba.len())].to_vec(), width, height);
    }
    let (out_w, out_h) = match orientation {
        5..=8 => (h, w),
        _ => (w, h),
    };
    let mut out = vec![0u8; out_w * out_h * 4];
    for dy in 0..out_h {
        for dx in 0..out_w {
            let (sx, sy) = match orientation {
                2 => (w - 1 - dx, dy),               // Mirror horizontal
                3 => (w - 1 - dx, h - 1 - dy),       // Rotate 180
                4 => (dx, h - 1 - dy),               // Mirror vertical
                5 => (dy, dx),                       // Transpose
                6 => (dy, h - 1 - dx),               // Rotate 90 CW
                7 => (w - 1 - dy, h - 1 - dx),       // Transverse
                8 => (w - 1 - dy, dx),               // Rotate 270 CW (90 CCW)
                _ => (dx, dy),
            };
            let src = (sy * w + sx) * 4;
            let dst = (dy * out_w + dx) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    (out, out_w as u32, out_h as u32)
}

// ---------------------------------------------------------------------------------------------
// JXR (Windows HDR capture) normalization

fn normalize_jxr(
    path: &Path,
    dir: &Path,
    source_kind: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    cancel.check()?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let hash16 = hex_prefix_16(&Sha256::digest(&bytes));
    let target = dir.join(format!("{hash16}.png"));

    if !target.is_file() {
        report("Tone-mapping JXR HDR capture".into());
        cancel.check()?;
        let (width, height, rgba) = decode_jxr_to_srgb_rgba8(&bytes)
            .with_context(|| format!("decoding JXR image {}", path.display()))?;
        cancel.check()?;
        let png = encode_png_rgba(width, height, &rgba).context("encoding JXR image as PNG")?;
        write_atomic(&target, &png)?;
    }

    record_manifest_entry(dir, &target, source_kind)?;
    Ok(PreparedMedia {
        path: target,
        origin_note: Some("Tone-mapped from JXR HDR capture".into()),
        normalized: true,
    })
}

fn decode_jxr_to_srgb_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let view = jxr::JxrView::parse(bytes).map_err(|e| anyhow::anyhow!("parsing JXR: {e}"))?;
    let info = view.info().clone();
    let is_pq = view.icc_profile().is_some_and(icc_looks_like_pq);
    let candidates = jxr_pixel_format_candidates(&info);

    let mut decoder = view.decoder();
    let mut last_err = None;
    let mut decoded_img = None;
    for fmt in candidates {
        let req = jxr::DecodeRequest::new(fmt);
        match decoder.decode_oriented(&req).or_else(|_| decoder.decode(&req)) {
            Ok(img) => {
                decoded_img = Some(img);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let decoded = decoded_img.ok_or_else(|| {
        anyhow::anyhow!(
            "unsupported JXR pixel format ({:?}/{:?}): {}",
            info.primary.color_format,
            info.primary.sample_format,
            last_err.map_or_else(|| "decode failed".into(), |e| e.to_string())
        )
    })?;

    let width = decoded.decoded_region.w;
    let height = decoded.decoded_region.h;
    let rgba = jxr_samples_to_srgb_rgba8(&decoded, is_pq)?;
    Ok((width, height, rgba))
}

fn icc_looks_like_pq(icc: &[u8]) -> bool {
    let lower: Vec<u8> = icc.iter().map(u8::to_ascii_lowercase).collect();
    lower.windows(4).any(|w| w == b"2084") || lower.windows(6).any(|w| w == b"pq2020")
}

fn jxr_pixel_format_candidates(info: &jxr::ImageInfo) -> Vec<jxr::PixelFormat> {
    use jxr::{AlphaMode, AnnexAPixelFormat, ChannelLayout, ColorFormat, PixelFormat, SampleFormat};

    let has_alpha = info.alpha_mode != AlphaMode::None;
    let mut out = Vec::new();

    if let Some(AnnexAPixelFormat::Known(desc)) = info.metadata.annex_a_pixel_format
        && let Some(pf) = annex_a_to_pixel_format(desc, has_alpha)
    {
        out.push(pf);
    }

    let layouts: Vec<ChannelLayout> = match info.primary.color_format {
        ColorFormat::Luma => {
            if has_alpha {
                vec![ChannelLayout::LumaAlpha, ChannelLayout::Rgba]
            } else {
                vec![ChannelLayout::Luma, ChannelLayout::Rgb]
            }
        }
        ColorFormat::Rgbe => vec![ChannelLayout::Rgb],
        _ => {
            if has_alpha {
                vec![ChannelLayout::Rgba, ChannelLayout::Bgra]
            } else {
                vec![ChannelLayout::Rgb, ChannelLayout::Bgr, ChannelLayout::Rgbx, ChannelLayout::Bgrx]
            }
        }
    };

    match info.primary.sample_format {
        SampleFormat::Float16 => {
            for l in layouts {
                out.push(PixelFormat::F16(l));
            }
        }
        SampleFormat::Float32 => {
            for l in layouts {
                out.push(PixelFormat::F32(l));
            }
        }
        SampleFormat::Unsigned { bits: 8 } => {
            if info.primary.color_format == ColorFormat::Rgbe {
                out.push(PixelFormat::Rgbe);
            }
            for l in layouts {
                out.push(PixelFormat::U8(l));
            }
        }
        SampleFormat::Unsigned { bits: 10 } => {
            out.push(PixelFormat::Rgb101010);
            for l in layouts {
                out.push(PixelFormat::U16(l));
            }
        }
        SampleFormat::Unsigned { bits: 16 } => {
            for l in layouts {
                out.push(PixelFormat::U16(l));
            }
        }
        SampleFormat::Signed { bits: 16 } | SampleFormat::FixedPoint { bits: 16, .. } => {
            for l in layouts {
                out.push(PixelFormat::I16(l));
            }
        }
        SampleFormat::Signed { bits: 32 } | SampleFormat::FixedPoint { bits: 32, .. } => {
            for l in layouts {
                out.push(PixelFormat::I32(l));
            }
        }
        SampleFormat::Bit1 => {
            out.push(PixelFormat::BitPacked(ChannelLayout::Luma));
        }
        _ => {
            for l in layouts {
                out.push(PixelFormat::U8(l));
                out.push(PixelFormat::U16(l));
            }
        }
    }
    out
}

fn annex_a_to_pixel_format(desc: jxr::AnnexAPixelFormatDescriptor, has_alpha: bool) -> Option<jxr::PixelFormat> {
    use jxr::{AnnexABitDepth, AnnexAChannelOrder, ChannelLayout, PixelFormat};

    let layout = match desc.order {
        AnnexAChannelOrder::Luma => {
            if has_alpha { ChannelLayout::LumaAlpha } else { ChannelLayout::Luma }
        }
        AnnexAChannelOrder::Rgb => {
            if has_alpha { ChannelLayout::Rgba } else { ChannelLayout::Rgb }
        }
        AnnexAChannelOrder::Rgbx => ChannelLayout::Rgbx,
        AnnexAChannelOrder::Rgba => ChannelLayout::Rgba,
        AnnexAChannelOrder::Bgr => {
            if has_alpha { ChannelLayout::Bgra } else { ChannelLayout::Bgr }
        }
        AnnexAChannelOrder::Bgrx => ChannelLayout::Bgrx,
        AnnexAChannelOrder::Bgra => ChannelLayout::Bgra,
        AnnexAChannelOrder::Rgbe => return Some(PixelFormat::Rgbe),
        _ => return None,
    };

    Some(match desc.bit_depth {
        AnnexABitDepth::Bit1 => PixelFormat::BitPacked(ChannelLayout::Luma),
        AnnexABitDepth::U8 => PixelFormat::U8(layout),
        AnnexABitDepth::U10 => PixelFormat::U16(layout),
        AnnexABitDepth::U16 => PixelFormat::U16(layout),
        AnnexABitDepth::I16 => PixelFormat::I16(layout),
        AnnexABitDepth::F16 => PixelFormat::F16(layout),
        AnnexABitDepth::I32 => PixelFormat::I32(layout),
        AnnexABitDepth::F32 => PixelFormat::F32(layout),
        AnnexABitDepth::Rgb555 => PixelFormat::Rgb555,
        AnnexABitDepth::Rgb565 => PixelFormat::Rgb565,
        AnnexABitDepth::Rgb101010 => PixelFormat::Rgb101010,
    })
}

fn jxr_samples_to_srgb_rgba8(decoded: &jxr::DecodedImage, is_pq: bool) -> Result<Vec<u8>> {
    use jxr::{ChannelLayout, DecodedSamples, PixelFormat};

    let w = decoded.decoded_region.w as usize;
    let h = decoded.decoded_region.h as usize;
    let pixels = w.checked_mul(h).context("JXR dimensions overflow")?;
    let premul = decoded.info.premultiplied_alpha;

    let layout = match decoded.format {
        PixelFormat::BitPacked(l)
        | PixelFormat::U8(l)
        | PixelFormat::U16(l)
        | PixelFormat::I16(l)
        | PixelFormat::I32(l)
        | PixelFormat::F16(l)
        | PixelFormat::F32(l) => l,
        PixelFormat::Rgb555 | PixelFormat::Rgb565 | PixelFormat::Rgb101010 | PixelFormat::Rgbe => ChannelLayout::Rgb,
    };

    let mut out = vec![0u8; pixels * 4];
    match &decoded.samples {
        DecodedSamples::F16(bits) => {
            let floats: Vec<f32> = bits.iter().copied().map(f16_to_f32).collect();
            linear_scrgb_buffer_to_srgb_rgba8(&floats, layout, premul, &mut out)?;
        }
        DecodedSamples::F32(floats) => {
            linear_scrgb_buffer_to_srgb_rgba8(floats, layout, premul, &mut out)?;
        }
        DecodedSamples::I16(vals) => {
            // Windows WIC 16-bit fixed-point scRGB uses 13 fractional bits (1.0 == 8192).
            let scale = 1.0 / 8192.0_f32;
            let floats: Vec<f32> = vals.iter().map(|&v| f32::from(v) * scale).collect();
            linear_scrgb_buffer_to_srgb_rgba8(&floats, layout, premul, &mut out)?;
        }
        DecodedSamples::I32(vals) => {
            // Windows WIC 32-bit fixed-point scRGB uses 24 fractional bits (1.0 == 16777216).
            let scale = 1.0 / 16_777_216.0_f32;
            let floats: Vec<f32> = vals.iter().map(|&v| (v as f32) * scale).collect();
            linear_scrgb_buffer_to_srgb_rgba8(&floats, layout, premul, &mut out)?;
        }
        DecodedSamples::U8(vals) => {
            let ch = layout.channel_count() as usize;
            if vals.len() < pixels * ch {
                bail!("JXR U8 sample buffer shorter than expected");
            }
            for i in 0..pixels {
                let s = &vals[i * ch..(i + 1) * ch];
                let (r, g, b, a) = unpack_channels_u8(s, layout);
                let dst = i * 4;
                if premul && a > 0 && a < 255 {
                    let inv = 255.0 / f32::from(a);
                    out[dst] = (f32::from(r) * inv).clamp(0.0, 255.0).round() as u8;
                    out[dst + 1] = (f32::from(g) * inv).clamp(0.0, 255.0).round() as u8;
                    out[dst + 2] = (f32::from(b) * inv).clamp(0.0, 255.0).round() as u8;
                } else {
                    out[dst] = r;
                    out[dst + 1] = g;
                    out[dst + 2] = b;
                }
                out[dst + 3] = a;
            }
        }
        DecodedSamples::U16(vals) => {
            let ch = layout.channel_count() as usize;
            if vals.len() < pixels * ch {
                bail!("JXR U16 sample buffer shorter than expected");
            }
            let denom = if matches!(decoded.info.primary.sample_format, jxr::SampleFormat::Unsigned { bits: 10 }) {
                1023.0_f32
            } else {
                65535.0_f32
            };
            for i in 0..pixels {
                let s = &vals[i * ch..(i + 1) * ch];
                let (mut r, mut g, mut b, a) = unpack_channels_f32_from_u16(s, layout, denom);
                if premul && a > 1e-5 {
                    r /= a;
                    g /= a;
                    b /= a;
                }
                let rgb = if is_pq {
                    tone_map_pq_to_srgb(r, g, b)
                } else {
                    [srgb_u8(r), srgb_u8(g), srgb_u8(b)]
                };
                let dst = i * 4;
                out[dst..dst + 3].copy_from_slice(&rgb);
                out[dst + 3] = (a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
        DecodedSamples::Rgb101010(words) => {
            if words.len() < pixels {
                bail!("JXR Rgb101010 sample buffer shorter than expected");
            }
            for (i, &w32) in words.iter().take(pixels).enumerate() {
                let r = (w32 & 0x3ff) as f32 / 1023.0;
                let g = ((w32 >> 10) & 0x3ff) as f32 / 1023.0;
                let b = ((w32 >> 20) & 0x3ff) as f32 / 1023.0;
                let rgb = if is_pq {
                    tone_map_pq_to_srgb(r, g, b)
                } else {
                    [srgb_u8(r), srgb_u8(g), srgb_u8(b)]
                };
                let dst = i * 4;
                out[dst..dst + 3].copy_from_slice(&rgb);
                out[dst + 3] = 255;
            }
        }
        DecodedSamples::Rgbe(words) => {
            if words.len() < pixels {
                bail!("JXR RGBE sample buffer shorter than expected");
            }
            let mut floats = Vec::with_capacity(pixels * 3);
            for &w32 in words.iter().take(pixels) {
                let r = (w32 & 0xff) as u8;
                let g = ((w32 >> 8) & 0xff) as u8;
                let b = ((w32 >> 16) & 0xff) as u8;
                let e = ((w32 >> 24) & 0xff) as u8;
                if e == 0 {
                    floats.extend_from_slice(&[0.0, 0.0, 0.0]);
                } else {
                    let scale = (2.0_f32).powi(i32::from(e) - 128 - 8);
                    floats.push(f32::from(r) * scale);
                    floats.push(f32::from(g) * scale);
                    floats.push(f32::from(b) * scale);
                }
            }
            linear_scrgb_buffer_to_srgb_rgba8(&floats, ChannelLayout::Rgb, false, &mut out)?;
        }
        DecodedSamples::Rgb555(words) => {
            for (i, &w16) in words.iter().take(pixels).enumerate() {
                let dst = i * 4;
                out[dst] = (((w16 & 0x1f) as u32 * 255 + 15) / 31) as u8;
                out[dst + 1] = ((((w16 >> 5) & 0x1f) as u32 * 255 + 15) / 31) as u8;
                out[dst + 2] = ((((w16 >> 10) & 0x1f) as u32 * 255 + 15) / 31) as u8;
                out[dst + 3] = 255;
            }
        }
        DecodedSamples::Rgb565(words) => {
            for (i, &w16) in words.iter().take(pixels).enumerate() {
                let dst = i * 4;
                out[dst] = (((w16 & 0x1f) as u32 * 255 + 15) / 31) as u8;
                out[dst + 1] = ((((w16 >> 5) & 0x3f) as u32 * 255 + 31) / 63) as u8;
                out[dst + 2] = ((((w16 >> 11) & 0x1f) as u32 * 255 + 15) / 31) as u8;
                out[dst + 3] = 255;
            }
        }
        DecodedSamples::BitPacked(bits) => {
            let stride = decoded.planes.first().map_or(w.div_ceil(8), |p| p.row_stride_bytes);
            for y in 0..h {
                for x in 0..w {
                    let byte = bits.get(y * stride + x / 8).copied().unwrap_or(0);
                    let v = if (byte & (0x80 >> (x % 8))) != 0 { 255 } else { 0 };
                    let dst = (y * w + x) * 4;
                    out[dst..dst + 4].copy_from_slice(&[v, v, v, 255]);
                }
            }
        }
    }
    Ok(out)
}

fn linear_scrgb_buffer_to_srgb_rgba8(
    floats: &[f32],
    layout: jxr::ChannelLayout,
    premul: bool,
    out: &mut [u8],
) -> Result<()> {
    let ch = layout.channel_count() as usize;
    let pixels = out.len() / 4;
    if floats.len() < pixels * ch {
        bail!("JXR float sample buffer shorter than expected");
    }

    // First pass: detect finite linear luminance peak so SDR captures stay 1:1 while HDR
    // captures roll off smoothly without hard clipping.
    let mut peak_linear = 1.0_f32;
    for i in 0..pixels {
        let s = &floats[i * ch..(i + 1) * ch];
        let (mut r, mut g, mut b, a) = unpack_channels_f32(s, layout);
        if premul && a > 1e-5 {
            r /= a;
            g /= a;
            b /= a;
        }
        if r.is_finite() && g.is_finite() && b.is_finite() {
            let lum = 0.2126 * r.max(0.0) + 0.7152 * g.max(0.0) + 0.0722 * b.max(0.0);
            if lum > peak_linear && lum <= 125.0 {
                peak_linear = lum;
            }
        }
    }

    for i in 0..pixels {
        let s = &floats[i * ch..(i + 1) * ch];
        let (mut r, mut g, mut b, a) = unpack_channels_f32(s, layout);
        if premul && a > 1e-5 {
            r /= a;
            g /= a;
            b /= a;
        }
        let rgb = tone_map_scrgb_to_srgb(r, g, b, peak_linear);
        let dst = i * 4;
        out[dst..dst + 3].copy_from_slice(&rgb);
        let alpha = if a.is_finite() { a.clamp(0.0, 1.0) } else { 1.0 };
        out[dst + 3] = (alpha * 255.0 + 0.5) as u8;
    }
    Ok(())
}

fn unpack_channels_u8(s: &[u8], layout: jxr::ChannelLayout) -> (u8, u8, u8, u8) {
    use jxr::ChannelLayout;
    match layout {
        ChannelLayout::Luma => (s[0], s[0], s[0], 255),
        ChannelLayout::LumaAlpha => (s[0], s[0], s[0], s[1]),
        ChannelLayout::Rgb | ChannelLayout::Rgbx => (s[0], s[1], s[2], 255),
        ChannelLayout::Rgba => (s[0], s[1], s[2], s[3]),
        ChannelLayout::Bgr | ChannelLayout::Bgrx => (s[2], s[1], s[0], 255),
        ChannelLayout::Bgra => (s[2], s[1], s[0], s[3]),
        _ => (s[0], s.get(1).copied().unwrap_or(s[0]), s.get(2).copied().unwrap_or(s[0]), 255),
    }
}

fn unpack_channels_f32_from_u16(s: &[u16], layout: jxr::ChannelLayout, denom: f32) -> (f32, f32, f32, f32) {
    let f = |v: u16| f32::from(v) / denom;
    use jxr::ChannelLayout;
    match layout {
        ChannelLayout::Luma => (f(s[0]), f(s[0]), f(s[0]), 1.0),
        ChannelLayout::LumaAlpha => (f(s[0]), f(s[0]), f(s[0]), f(s[1])),
        ChannelLayout::Rgb | ChannelLayout::Rgbx => (f(s[0]), f(s[1]), f(s[2]), 1.0),
        ChannelLayout::Rgba => (f(s[0]), f(s[1]), f(s[2]), f(s[3])),
        ChannelLayout::Bgr | ChannelLayout::Bgrx => (f(s[2]), f(s[1]), f(s[0]), 1.0),
        ChannelLayout::Bgra => (f(s[2]), f(s[1]), f(s[0]), f(s[3])),
        _ => (f(s[0]), f(s.get(1).copied().unwrap_or(s[0])), f(s.get(2).copied().unwrap_or(s[0])), 1.0),
    }
}

fn unpack_channels_f32(s: &[f32], layout: jxr::ChannelLayout) -> (f32, f32, f32, f32) {
    use jxr::ChannelLayout;
    match layout {
        ChannelLayout::Luma => (s[0], s[0], s[0], 1.0),
        ChannelLayout::LumaAlpha => (s[0], s[0], s[0], s[1]),
        ChannelLayout::Rgb | ChannelLayout::Rgbx => (s[0], s[1], s[2], 1.0),
        ChannelLayout::Rgba => (s[0], s[1], s[2], s[3]),
        ChannelLayout::Bgr | ChannelLayout::Bgrx => (s[2], s[1], s[0], 1.0),
        ChannelLayout::Bgra => (s[2], s[1], s[0], s[3]),
        _ => (s[0], s.get(1).copied().unwrap_or(s[0]), s.get(2).copied().unwrap_or(s[0]), 1.0),
    }
}

/// Decodes an IEEE 754 binary16 (half-precision float) bit pattern to `f32`.
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x03ff);
    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign);
        }
        let mut f = frac;
        let mut e: i32 = -14;
        while (f & 0x0400) == 0 {
            f <<= 1;
            e -= 1;
        }
        f &= 0x03ff;
        f32::from_bits(sign | (((e + 127) as u32) << 23) | (f << 13))
    } else if exp == 31 {
        if frac == 0 {
            f32::from_bits(sign | 0x7f80_0000)
        } else {
            f32::NAN
        }
    } else {
        f32::from_bits(sign | ((exp + 112) << 23) | (frac << 13))
    }
}

// ---------------------------------------------------------------------------------------------
// Pure-Rust color math & HDR tone mapping

/// Converts linear Display P3 (D65) RGB primaries to linear sRGB / BT.709 primaries.
pub fn display_p3_to_srgb_linear(rgb: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = rgb;
    [
        1.224_940_2 * r - 0.224_940_18 * g,
        -0.042_056_95 * r + 1.042_056_9 * g,
        -0.019_637_55 * r - 0.078_636_05 * g + 1.098_273_6 * b,
    ]
}

/// Converts linear Rec.2020 (D65) RGB primaries to linear sRGB / BT.709 primaries.
pub fn bt2020_to_srgb_linear(rgb: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = rgb;
    [
        1.660_491 * r - 0.587_641_1 * g - 0.072_849_86 * b,
        -0.124_550_47 * r + 1.132_899_9 * g - 0.008_349_42 * b,
        -0.018_150_76 * r - 0.100_578_9 * g + 1.118_729_7 * b,
    ]
}

/// sRGB OETF (linear `[0.0, 1.0]` -> sRGB `[0.0, 1.0]`).
pub(crate) fn linear_to_srgb(v: f32) -> f32 {
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_u8(v: f32) -> u8 {
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Tone-maps a linear scRGB pixel (`1.0` = SDR diffuse white, `> 1.0` = HDR highlights)
/// to 8-bit sRGB using a C1-continuous Reinhard/BT.2446a highlight shoulder with
/// luminance-preserving desaturation.
///
/// When `peak_linear <= 1.0` and all channels are within `[0.0, 1.0]`, SDR pixels pass
/// through 1:1 (`0.0 -> 0`, `1.0 -> 255`).
pub fn tone_map_scrgb_to_srgb(r: f32, g: f32, b: f32, peak_linear: f32) -> [u8; 3] {
    let sanitize = |v: f32| -> f32 {
        if v.is_nan() {
            0.0
        } else if v.is_infinite() {
            if v.is_sign_positive() { 125.0 } else { 0.0 }
        } else {
            v.max(0.0)
        }
    };
    let (r, g, b) = (sanitize(r), sanitize(g), sanitize(b));
    let peak = if peak_linear.is_finite() { peak_linear.max(1.0) } else { 1.0 };

    // Exact SDR passthrough when scene peak and sample are within SDR range.
    if peak <= 1.0 && r <= 1.0 && g <= 1.0 && b <= 1.0 {
        return [srgb_u8(linear_to_srgb(r)), srgb_u8(linear_to_srgb(g)), srgb_u8(linear_to_srgb(b))];
    }

    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if lum <= 0.0 {
        return [0, 0, 0];
    }

    // Smooth C1 knee/shoulder: preserves SDR shadows/midtones linearly up to KNEE, then
    // rolls highlights asymptotically toward 1.0 via rational Reinhard compression.
    const KNEE: f32 = 0.75;
    const HEAD: f32 = 1.0 - KNEE;
    let target_lum = if lum <= KNEE {
        lum
    } else {
        let u = lum - KNEE;
        KNEE + HEAD * (u / (HEAD + u))
    };

    let scale = target_lum / lum;
    let (mut mr, mut mg, mut mb) = (r * scale, g * scale, b * scale);

    // Luminance- and hue-preserving highlight desaturation if any channel still exceeds 1.0.
    let max_c = mr.max(mg).max(mb);
    if max_c > 1.0 {
        let denom = (max_c - target_lum).max(1e-6);
        let factor = ((1.0 - target_lum) / denom).clamp(0.0, 1.0);
        mr = target_lum + (mr - target_lum) * factor;
        mg = target_lum + (mg - target_lum) * factor;
        mb = target_lum + (mb - target_lum) * factor;
    }

    [srgb_u8(linear_to_srgb(mr)), srgb_u8(linear_to_srgb(mg)), srgb_u8(linear_to_srgb(mb))]
}

/// SMPTE ST 2084 (PQ) EOTF: maps `[0.0, 1.0]` PQ signal to absolute luminance in nits (`[0, 10000]`).
pub(crate) fn pq_to_linear_nits(v: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    if v <= 0.0 {
        return 0.0;
    }
    let vp = v.powf(1.0 / M2);
    let num = (vp - C1).max(0.0);
    let den = (C2 - C3 * vp).max(1e-6);
    10_000.0 * (num / den).powf(1.0 / M1)
}

/// Tone-maps a Rec.2020 PQ (SMPTE ST 2084) pixel `[0.0, 1.0]` to 8-bit sRGB using BT.2408
/// 203-nit reference diffuse white and Rec.2020 → sRGB gamut conversion.
pub fn tone_map_pq_to_srgb(r_pq: f32, g_pq: f32, b_pq: f32) -> [u8; 3] {
    const DIFFUSE_WHITE_NITS: f32 = 203.0;
    let lin2020 = [
        pq_to_linear_nits(r_pq) / DIFFUSE_WHITE_NITS,
        pq_to_linear_nits(g_pq) / DIFFUSE_WHITE_NITS,
        pq_to_linear_nits(b_pq) / DIFFUSE_WHITE_NITS,
    ];
    let [r, g, b] = bt2020_to_srgb_linear(lin2020);
    tone_map_scrgb_to_srgb(r, g, b, 10_000.0 / DIFFUSE_WHITE_NITS)
}

/// Tone-maps an HLG (ARIB STD-B67) pixel `[0.0, 1.0]` to 8-bit sRGB.
fn tone_map_hlg_to_srgb(r_hlg: f32, g_hlg: f32, b_hlg: f32) -> [u8; 3] {
    let inv_oetf = |v: f32| -> f32 {
        const A: f32 = 0.178_832_77;
        const B: f32 = 0.284_668_92;
        const C: f32 = 0.559_910_7;
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        if v <= 0.5 {
            (v * v) / 3.0
        } else {
            (((v - C) / A).exp() + B) / 12.0
        }
    };
    let [r, g, b] = bt2020_to_srgb_linear([inv_oetf(r_hlg) * 4.0, inv_oetf(g_hlg) * 4.0, inv_oetf(b_hlg) * 4.0]);
    tone_map_scrgb_to_srgb(r, g, b, 4.0)
}

// ---------------------------------------------------------------------------------------------
// HDR video normalization (FFmpeg mezzanine SDR MP4)

/// Builds the FFmpeg arguments for HDR → SDR mezzanine transcoding, enforcing the Dolby Vision
/// Profile 5 (`IPTPQc2`) guard:
/// - When `is_dv_profile5` is `true`, uses Vulkan `libplacebo=apply_dolbyvision=true:...` and
///   **never** falls back to CPU `zscale` (which crashes FFmpeg with error code 3074).
/// - For HDR10 / HLG (`is_dv_profile5 == false`), preserves `libplacebo` primary and `zscale`
///   + Hable CPU fallback.
pub fn hdr_video_args_for_media(
    input: &Path,
    output: &Path,
    is_dv_profile5: bool,
    use_placebo: bool,
    use_nvenc: bool,
) -> Result<Vec<String>> {
    if is_dv_profile5 && !use_placebo {
        bail!(
            "Dolby Vision Profile 5 (IPTPQc2) requires Vulkan libplacebo for SDR tone-mapping and cannot fall back to CPU zscale (FFmpeg error code 3074). Enable a Vulkan GPU driver and an FFmpeg build with libplacebo."
        );
    }
    let filter = if is_dv_profile5 {
        HDR_FILTER_PLACEBO_DV5
    } else if use_placebo {
        HDR_FILTER_PLACEBO
    } else {
        HDR_FILTER_ZSCALE
    };
    Ok(build_hdr_video_args(input, output, filter, use_nvenc))
}

/// Builds the FFmpeg arguments for HDR → SDR mezzanine transcoding.
///
/// - `use_placebo`: uses `libplacebo` BT.2390 when `true`, or `zscale` + Hable CPU fallback when `false`.
/// - `use_nvenc`: encodes with `h264_nvenc -cq 14` when `true`, or `libx264 -crf 14` when `false`.
pub fn hdr_video_args(input: &Path, output: &Path, use_placebo: bool, use_nvenc: bool) -> Vec<String> {
    let filter = if use_placebo { HDR_FILTER_PLACEBO } else { HDR_FILTER_ZSCALE };
    build_hdr_video_args(input, output, filter, use_nvenc)
}

fn build_hdr_video_args(input: &Path, output: &Path, filter: &str, use_nvenc: bool) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-y",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
        "-nostats",
    ]
    .map(String::from)
    .into();
    a.extend(["-i".into(), input.display().to_string()]);
    a.extend(["-vf".into(), filter.into()]);
    if use_nvenc {
        a.extend(["-c:v", "h264_nvenc", "-preset", "p5", "-rc", "vbr", "-cq", "14", "-b:v", "0", "-pix_fmt", "yuv420p"].map(String::from));
    } else {
        a.extend(["-c:v", "libx264", "-preset", "medium", "-crf", "14", "-pix_fmt", "yuv420p"].map(String::from));
    }
    a.extend(
        [
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-c:a",
            "aac",
            "-b:a",
            "256k",
            "-movflags",
            "+faststart",
        ]
        .map(String::from),
    );
    a.push(output.display().to_string());
    a
}

fn hdr_video_cache_key(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading metadata for {}", path.display()))?;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0u128, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(b"hdr-sdr-mezzanine-v1\0");
    hasher.update(abs.to_string_lossy().as_bytes());
    hasher.update(meta.len().to_le_bytes());
    hasher.update(mtime_nanos.to_le_bytes());
    Ok(hex_prefix_16(&hasher.finalize()))
}

fn normalize_hdr_video(
    tools: &Tools,
    path: &Path,
    media: &Media,
    dir: &Path,
    source_kind: &str,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<PreparedMedia> {
    cancel.check()?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let hash16 = hdr_video_cache_key(path)?;
    let target = dir.join(format!("{hash16}.mp4"));

    if target.is_file() && std::fs::metadata(&target).map_or(0, |m| m.len()) > 0 {
        record_manifest_entry(dir, &target, source_kind)?;
        return Ok(PreparedMedia {
            path: target,
            origin_note: Some("Tone-mapped from HDR video".into()),
            normalized: true,
        });
    }

    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let partial = dir.join(format!("{hash16}.partial-{}-{seq}.mp4", std::process::id()));
    let total_frames = media.video.frames;
    let is_dv5 = media.is_dv_profile5();

    // Dolby Vision Profile 5 (IPTPQc2) must NEVER fall back to CPU zscale (crashes FFmpeg 3074).
    let attempts: &[(bool, bool, &str)] = if is_dv5 {
        &[
            (true, true, "Tone-mapping Dolby Vision Profile 5 (libplacebo + NVENC)"),
            (true, false, "Tone-mapping Dolby Vision Profile 5 (libplacebo + x264)"),
        ]
    } else {
        &[
            (true, true, "Tone-mapping HDR video (libplacebo + NVENC)"),
            (false, true, "Tone-mapping HDR video (zscale + NVENC)"),
            (true, false, "Tone-mapping HDR video (libplacebo + x264)"),
            (false, false, "Tone-mapping HDR video (zscale + x264)"),
        ]
    };

    let mut last_err = None;
    let mut nvenc_failed = false;
    let mut placebo_failed = false;

    for &(use_placebo, use_nvenc, label) in attempts {
        if (use_nvenc && nvenc_failed) || (use_placebo && placebo_failed) {
            continue;
        }
        cancel.check()?;
        let _ = std::fs::remove_file(&partial);
        report(label.into());
        let args = hdr_video_args_for_media(path, &partial, is_dv5, use_placebo, use_nvenc)?;
        match run_ffmpeg_hdr(tools, &args, label, total_frames, cancel, report) {
            Ok(()) if partial.is_file() && std::fs::metadata(&partial).map_or(0, |m| m.len()) > 0 => {
                rename_into_cache(&partial, &target)?;
                record_manifest_entry(dir, &target, source_kind)?;
                return Ok(PreparedMedia {
                    path: target,
                    origin_note: Some("Tone-mapped from HDR video".into()),
                    normalized: true,
                });
            }
            Ok(()) => {
                let _ = std::fs::remove_file(&partial);
                last_err = Some(anyhow::anyhow!("FFmpeg exited without producing an output video."));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                if e.is::<Cancelled>() {
                    return Err(e);
                }
                let lower = format!("{e:#}").to_ascii_lowercase();
                if use_nvenc && (lower.contains("nvenc") || lower.contains("cuda") || lower.contains("nvcuda") || lower.contains("no capable devices")) {
                    nvenc_failed = true;
                }
                if use_placebo && (lower.contains("libplacebo") || lower.contains("vulkan") || lower.contains("no such filter")) {
                    placebo_failed = true;
                }
                tracing::debug!("HDR tone-map attempt (dv5={is_dv5}, placebo={use_placebo}, nvenc={use_nvenc}) failed: {e:#}");
                last_err = Some(e);
            }
        }
    }

    if is_dv5 {
        let detail = last_err.map_or_else(|| "Vulkan libplacebo unavailable".into(), |e| format!("{e:#}"));
        bail!(
            "Dolby Vision Profile 5 (IPTPQc2) tone-mapping requires Vulkan libplacebo and cannot fall back to CPU zscale (FFmpeg error code 3074). Install/enable a Vulkan GPU driver and an FFmpeg build with libplacebo. ({detail})"
        );
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("HDR video tone-mapping failed.")))
}

fn run_ffmpeg_hdr(
    tools: &Tools,
    args: &[String],
    label: &str,
    total_frames: Option<u64>,
    cancel: &Cancel,
    report: &mut dyn FnMut(String),
) -> Result<()> {
    let mut child = tools
        .ffmpeg()
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg for HDR tone-mapping")?;
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Cancelled.into());
            }
            if let Some(v) = line.strip_prefix("frame=")
                && let Ok(done) = v.trim().parse::<u64>()
                && let Some(total) = total_frames.filter(|&t| t > 0)
            {
                let pct = ((done as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
                report(format!("{label} · {pct:.0}%"));
            }
        }
    }
    let status = child.wait()?;
    let errors = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    if !status.success() {
        bail!("FFmpeg HDR tone-mapping failed: {}", errors.trim());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Clipboard reading

/// Inspects the OS clipboard for an image bitmap, a web URL, or an existing local file path.
pub fn read_clipboard() -> Result<Option<IngestSource>> {
    #[cfg(windows)]
    {
        let mut clipboard = arboard::Clipboard::new().context("opening Windows clipboard")?;
        if let Ok(img) = clipboard.get_image()
            && img.width > 0
            && img.height > 0
            && let (Ok(width), Ok(height)) = (u32::try_from(img.width), u32::try_from(img.height))
        {
            let expected = img.width.saturating_mul(img.height).saturating_mul(4);
            if img.bytes.len() >= expected {
                return Ok(Some(IngestSource::ClipboardImage {
                    width,
                    height,
                    rgba: img.bytes.into_owned(),
                }));
            }
        }
        if let Ok(text) = clipboard.get_text() {
            return Ok(parse_clipboard_text(&text));
        }
        Ok(None)
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

/// Parses clipboard text into a URL or local file [`IngestSource`].
pub(crate) fn parse_clipboard_text(text: &str) -> Option<IngestSource> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    if fetch::is_link(trimmed) {
        return Some(IngestSource::Url(trimmed.to_string()));
    }
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    if unquoted.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(unquoted);
    candidate.is_file().then_some(IngestSource::File(candidate))
}

// ---------------------------------------------------------------------------------------------
// Manifest, LRU sweep & lineage detection

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn manifest_store(dir: &Path) -> Store {
    Store::at(dir.join(MANIFEST_FILE))
}

fn record_manifest_entry(dir: &Path, file: &Path, source_kind: &str) -> Result<()> {
    let now = now_unix();
    let bytes = std::fs::metadata(file).map_or(0, |m| m.len());
    let key = normalize_path_key(file);
    manifest_store(dir).change::<IngestManifest, _>(|manifest| {
        if let Some(existing) = manifest.entries.iter_mut().find(|e| normalize_path_key(&e.file) == key) {
            existing.last_used_unix = now;
            existing.bytes = bytes;
            if !source_kind.is_empty() {
                existing.source_kind = source_kind.to_string();
            }
        } else {
            manifest.entries.push(IngestEntry {
                file: file.to_path_buf(),
                source_kind: source_kind.to_string(),
                created_unix: now,
                last_used_unix: now,
                bytes,
            });
        }
    })
}

/// Removes unreferenced files in `dir` older than 48 hours and evicts oldest unreferenced
/// entries until total cached bytes are `<= 10 GB`. Paths in `keep_paths` are never removed.
pub fn sweep_lru(dir: &Path, keep_paths: &[PathBuf]) {
    sweep_lru_at(dir, keep_paths, now_unix(), MAX_AGE_SECS, MAX_CACHE_BYTES);
}

fn sweep_lru_at(dir: &Path, keep_paths: &[PathBuf], now: u64, max_age_secs: u64, max_bytes: u64) {
    if !dir.is_dir() {
        return;
    }
    let keep: HashSet<String> = keep_paths.iter().map(|p| normalize_path_key(p)).collect();

    let _ = manifest_store(dir).change::<IngestManifest, _>(|manifest| {
        // Drop stale entries whose files are already gone and refresh disk sizes.
        manifest.entries.retain_mut(|entry| {
            let Ok(meta) = std::fs::metadata(&entry.file) else {
                return false;
            };
            entry.bytes = meta.len();
            true
        });

        // 1. Evict unreferenced entries older than `max_age_secs`.
        manifest.entries.retain(|entry| {
            let key = normalize_path_key(&entry.file);
            if keep.contains(&key) {
                return true;
            }
            let age = now.saturating_sub(entry.last_used_unix);
            if age > max_age_secs {
                let _ = std::fs::remove_file(&entry.file);
                return false;
            }
            true
        });

        // 2. Enforce total byte budget by evicting oldest unreferenced entries first.
        let mut total_bytes: u64 = manifest.entries.iter().map(|e| e.bytes).sum();
        if total_bytes > max_bytes {
            let mut candidate_indices: Vec<usize> = manifest
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !keep.contains(&normalize_path_key(&e.file)))
                .map(|(idx, _)| idx)
                .collect();
            candidate_indices.sort_by_key(|&idx| (manifest.entries[idx].last_used_unix, manifest.entries[idx].created_unix));

            let mut evict = HashSet::new();
            for idx in candidate_indices {
                if total_bytes <= max_bytes {
                    break;
                }
                let entry = &manifest.entries[idx];
                let _ = std::fs::remove_file(&entry.file);
                total_bytes = total_bytes.saturating_sub(entry.bytes);
                evict.insert(idx);
            }
            if !evict.is_empty() {
                let mut i = 0;
                manifest.entries.retain(|_| {
                    let keep_it = !evict.contains(&i);
                    i += 1;
                    keep_it
                });
            }
        }
    });

    // Best-effort cleanup of orphaned `.partial` temp files older than 1 hour.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if (name.contains(".partial-") || name.ends_with(".partial"))
                && let Ok(meta) = entry.metadata()
                && meta.is_file()
                && meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3600))
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Returns `true` if `path` resides inside the default [`ingest_dir`] or is listed in its
/// `ingest-manifest.json`, ensuring studio lineage always marks ingested media as imported.
pub fn is_ingested_path(path: &Path) -> bool {
    is_ingested_in(path, &ingest_dir())
}

/// Testable variant of [`is_ingested_path`] checked against a specific scratch `dir`.
pub fn is_ingested_in(path: &Path, dir: &Path) -> bool {
    let path_norm = normalize_path(path);
    let dir_norm = normalize_path(dir);
    if !dir_norm.as_os_str().is_empty() && path_norm.starts_with(&dir_norm) {
        return true;
    }
    if let Ok(manifest) = manifest_store(dir).read::<IngestManifest>() {
        let key = normalize_path_key(path);
        if manifest.entries.iter().any(|e| normalize_path_key(&e.file) == key) {
            return true;
        }
    }
    false
}

fn normalize_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    #[cfg(windows)]
    {
        PathBuf::from(stripped.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(stripped)
    }
}

fn normalize_path_key(path: &Path) -> String {
    normalize_path(path).to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------------------------
// File utilities

fn hex_prefix_16(digest: &[u8]) -> String {
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = target.file_stem().map_or_else(|| "ingest".to_string(), |s| s.to_string_lossy().into_owned());
    let ext = target.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let partial = target.with_file_name(format!("{stem}.partial-{}-{seq}{ext}", std::process::id()));
    std::fs::write(&partial, bytes).with_context(|| format!("writing {}", partial.display()))?;
    rename_into_cache(&partial, target)
}

fn rename_into_cache(from: &Path, to: &Path) -> Result<()> {
    let mut tries = 0;
    while let Err(e) = std::fs::rename(from, to) {
        if to.is_file() {
            let _ = std::fs::remove_file(from);
            return Ok(());
        }
        tries += 1;
        let transient = e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32));
        if !transient || tries >= 20 {
            let _ = std::fs::remove_file(from);
            return Err(e).with_context(|| format!("renaming {} to {}", from.display(), to.display()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cubiculum-ingest-test-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn clipboard_image_round_trips_to_png_manifest_and_lineage() {
        let dir = temp_dir("clip");
        let tools = Tools::none();
        let pixels = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            255, 255, 255, 128, // semi-transparent white
        ];
        let prepared = prepare_in(
            &tools,
            None,
            IngestSource::ClipboardImage { width: 2, height: 2, rgba: pixels.clone() },
            &dir,
            &Cancel::default(),
            &mut |_| {},
        )
        .unwrap();

        assert!(prepared.normalized);
        assert_eq!(prepared.origin_note.as_deref(), Some("Clipboard image"));
        assert!(prepared.path.is_file());
        assert_eq!(prepared.path.extension().and_then(|e| e.to_str()), Some("png"));
        assert!(is_ingested_in(&prepared.path, &dir));

        // Verify valid PNG round-trip.
        let png_bytes = std::fs::read(&prepared.path).unwrap();
        let decoded = eframe::icon_data::from_png_bytes(&png_bytes).expect("decodable PNG");
        assert_eq!((decoded.width, decoded.height, decoded.rgba), (2, 2, pixels));

        // Verify manifest entry persisted.
        let manifest: IngestManifest = manifest_store(&dir).read().unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].source_kind, "clipboard");
        assert_eq!(manifest.entries[0].bytes, png_bytes.len() as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sdr_local_file_is_zero_copy_passthrough() {
        let dir = temp_dir("sdr-cache");
        let src_dir = temp_dir("sdr-src");
        let photo = src_dir.join("sample.png");
        let png = encode_png_rgba(1, 1, &[12, 34, 56, 255]).unwrap();
        std::fs::write(&photo, &png).unwrap();

        let prepared = prepare_in(
            &Tools::none(),
            None,
            IngestSource::File(photo.clone()),
            &dir,
            &Cancel::default(),
            &mut |_| {},
        )
        .unwrap();

        assert!(!prepared.normalized);
        assert_eq!(prepared.path, photo);
        assert_eq!(prepared.origin_note, None);
        assert!(!is_ingested_in(&photo, &dir));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn sweep_lru_evicts_expired_and_over_budget_while_sparing_keep_paths() {
        let dir = temp_dir("lru");
        let f_expired = dir.join("expired.png");
        let f_keep_old = dir.join("keep_old.png");
        let f_oldest = dir.join("oldest.png");
        let f_newest = dir.join("newest.png");

        std::fs::write(&f_expired, vec![1u8; 100]).unwrap();
        std::fs::write(&f_keep_old, vec![2u8; 100]).unwrap();
        std::fs::write(&f_oldest, vec![3u8; 150]).unwrap();
        std::fs::write(&f_newest, vec![4u8; 150]).unwrap();

        let now = 1_000_000u64;
        manifest_store(&dir)
            .change::<IngestManifest, _>(|m| {
                m.entries = vec![
                    IngestEntry { file: f_expired.clone(), source_kind: "clipboard".into(), created_unix: now - 200_000, last_used_unix: now - MAX_AGE_SECS - 60, bytes: 100 },
                    IngestEntry { file: f_keep_old.clone(), source_kind: "heif".into(), created_unix: now - 200_000, last_used_unix: now - MAX_AGE_SECS - 60, bytes: 100 },
                    IngestEntry { file: f_oldest.clone(), source_kind: "jxr".into(), created_unix: now - 500, last_used_unix: now - 500, bytes: 150 },
                    IngestEntry { file: f_newest.clone(), source_kind: "url".into(), created_unix: now - 100, last_used_unix: now - 100, bytes: 150 },
                ];
            })
            .unwrap();

        // Budget of 260 bytes: `expired` evicted by age (>48h), `keep_old` spared despite age,
        // `oldest` evicted by LRU byte cap so `keep_old` (100) + `newest` (150) = 250 <= 260.
        sweep_lru_at(&dir, std::slice::from_ref(&f_keep_old), now, MAX_AGE_SECS, 260);

        assert!(!f_expired.exists(), "expired entry should be removed");
        assert!(f_keep_old.exists(), "referenced keep path must never be evicted");
        assert!(!f_oldest.exists(), "oldest unreferenced entry should be evicted for budget");
        assert!(f_newest.exists(), "newest entry within budget should remain");

        let manifest: IngestManifest = manifest_store(&dir).read().unwrap();
        assert_eq!(manifest.entries.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tone_map_scrgb_and_pq_behave_smoothly_without_nan_or_wrap() {
        // Pure SDR passthrough: black=0, SDR white=255.
        assert_eq!(tone_map_scrgb_to_srgb(0.0, 0.0, 0.0, 1.0), [0, 0, 0]);
        assert_eq!(tone_map_scrgb_to_srgb(1.0, 1.0, 1.0, 1.0), [255, 255, 255]);

        // HDR highlight roll-off: strictly monotonic, smooth, <= 255.
        let black_hdr = tone_map_scrgb_to_srgb(0.0, 0.0, 0.0, 4.0);
        let mid_hdr = tone_map_scrgb_to_srgb(0.5, 0.5, 0.5, 4.0);
        let sdr_white_in_hdr = tone_map_scrgb_to_srgb(1.0, 1.0, 1.0, 4.0);
        let hdr_4 = tone_map_scrgb_to_srgb(4.0, 4.0, 4.0, 4.0);
        let hdr_12 = tone_map_scrgb_to_srgb(12.5, 12.5, 12.5, 12.5);
        assert_eq!(black_hdr, [0, 0, 0]);
        assert!(mid_hdr[0] > 0 && mid_hdr[0] < sdr_white_in_hdr[0]);
        assert!(sdr_white_in_hdr[0] < hdr_4[0] && hdr_4[0] < 255);
        assert!(hdr_4[0] <= hdr_12[0]);

        // Adversarial inputs: NaN, negative, +/-inf must not panic or wrap.
        assert_eq!(tone_map_scrgb_to_srgb(f32::NAN, -0.5, f32::NEG_INFINITY, 4.0), [0, 0, 0]);
        let inf_blue = tone_map_scrgb_to_srgb(f32::NAN, -0.5, f32::INFINITY, 4.0);
        assert!(inf_blue[2] >= inf_blue[0] && inf_blue[2] >= inf_blue[1] && inf_blue[2] >= 250);

        // PQ tone-mapping: black -> 0, 203-nit white (~0.58 PQ) -> bright SDR, 1.0 PQ -> <= 255.
        assert_eq!(tone_map_pq_to_srgb(0.0, 0.0, 0.0), [0, 0, 0]);
        let pq_mid = tone_map_pq_to_srgb(0.58, 0.58, 0.58);
        let pq_peak = tone_map_pq_to_srgb(1.0, 1.0, 1.0);
        assert!(pq_mid[0] > 200 && pq_mid[0] <= pq_peak[0]);
        assert!(pq_peak[0] >= 250);

        // f16 decode sanity check.
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x4400), 4.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
    }

    #[test]
    fn display_p3_and_bt2020_matrices_preserve_d65_white() {
        let p3_white = display_p3_to_srgb_linear([1.0, 1.0, 1.0]);
        for c in p3_white {
            assert!((c - 1.0).abs() < 1e-4, "P3 white mismatch: {p3_white:?}");
        }
        // Pure P3 red is wider than sRGB red, so sRGB red > 1.0 and green < 0.0 before gamut clip.
        let p3_red = display_p3_to_srgb_linear([1.0, 0.0, 0.0]);
        assert!(p3_red[0] > 1.2 && p3_red[1] < 0.0);

        let bt2020_white = bt2020_to_srgb_linear([1.0, 1.0, 1.0]);
        for c in bt2020_white {
            assert!((c - 1.0).abs() < 1e-4, "BT.2020 white mismatch: {bt2020_white:?}");
        }
    }

    #[test]
    fn exif_orientation_transforms_all_eight_cases() {
        // 2x1 image: [A, B]
        let a = [10u8, 20, 30, 255];
        let b = [40u8, 50, 60, 255];
        let mut src = Vec::new();
        src.extend_from_slice(&a);
        src.extend_from_slice(&b);

        // 1: identity -> [A, B] (2x1)
        assert_eq!(apply_exif_orientation(&src, 2, 1, 1), (src.clone(), 2, 1));
        // 2: mirror horizontal -> [B, A] (2x1)
        let mut ba = Vec::new();
        ba.extend_from_slice(&b);
        ba.extend_from_slice(&a);
        assert_eq!(apply_exif_orientation(&src, 2, 1, 2), (ba.clone(), 2, 1));
        // 3: rotate 180 -> [B, A] (2x1)
        assert_eq!(apply_exif_orientation(&src, 2, 1, 3), (ba.clone(), 2, 1));
        // 6: rotate 90 CW -> 1x2 column [A; B]
        assert_eq!(apply_exif_orientation(&src, 2, 1, 6), (src.clone(), 1, 2));
        // 8: rotate 270 CW (90 CCW) -> 1x2 column [B; A]
        assert_eq!(apply_exif_orientation(&src, 2, 1, 8), (ba, 1, 2));

        // 2x2 image to verify transpose / transverse / vertical mirror.
        // [A, B]
        // [C, D]
        let c = [70u8, 80, 90, 255];
        let d = [100u8, 110, 120, 255];
        let mut grid = Vec::new();
        for p in [a, b, c, d] {
            grid.extend_from_slice(&p);
        }
        let (rot90, rw, rh) = apply_exif_orientation(&grid, 2, 2, 6);
        assert_eq!((rw, rh), (2, 2));
        // 90 CW: [[C, A], [D, B]]
        let mut exp90 = Vec::new();
        for p in [c, a, d, b] {
            exp90.extend_from_slice(&p);
        }
        assert_eq!(rot90, exp90);

        let (mirror_v, _, _) = apply_exif_orientation(&grid, 2, 2, 4);
        let mut exp_mv = Vec::new();
        for p in [c, d, a, b] {
            exp_mv.extend_from_slice(&p);
        }
        assert_eq!(mirror_v, exp_mv);
    }

    #[test]
    fn hdr_video_args_builds_placebo_and_zscale_fallback_commands() {
        let inp = Path::new(r"D:\clips\hdr10.mkv");
        let out = Path::new(r"C:\scratch\abc123.mp4");

        let placebo_nvenc = hdr_video_args(inp, out, true, true);
        assert!(placebo_nvenc.iter().any(|a| a == HDR_FILTER_PLACEBO));
        assert!(placebo_nvenc.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(placebo_nvenc.windows(2).any(|w| w == ["-cq", "14"]));
        assert!(placebo_nvenc.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        assert!(placebo_nvenc.windows(2).any(|w| w == ["-movflags", "+faststart"]));

        let zscale_x264 = hdr_video_args(inp, out, false, false);
        assert!(zscale_x264.iter().any(|a| a == HDR_FILTER_ZSCALE));
        assert!(zscale_x264.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(zscale_x264.windows(2).any(|w| w == ["-crf", "14"]));
        assert!(zscale_x264.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
    }

    #[test]
    fn url_ingest_rejects_ssrf_loopback_targets() {
        let dir = temp_dir("ssrf");
        let err = prepare_in(
            &Tools::none(),
            None,
            IngestSource::Url("http://127.0.0.1:8188/prompt".into()),
            &dir,
            &Cancel::default(),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("Loopback"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_clipboard_text_distinguishes_urls_files_and_plain_text() {
        let dir = temp_dir("clip-text");
        let f = dir.join("photo.png");
        std::fs::write(&f, b"x").unwrap();

        match parse_clipboard_text("  https://example.com/pic.png  ") {
            Some(IngestSource::Url(u)) => assert_eq!(u, "https://example.com/pic.png"),
            other => panic!("expected Url, got {other:?}"),
        }
        // Windows "Copy as path" wraps paths in quotes.
        match parse_clipboard_text(&format!("\"{}\"", f.display())) {
            Some(IngestSource::File(p)) => assert_eq!(p, f),
            other => panic!("expected File, got {other:?}"),
        }
        assert!(parse_clipboard_text("just some plain text").is_none());
        assert!(parse_clipboard_text("line1\nline2").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dv_profile5_uses_libplacebo_and_refuses_cpu_zscale_fallback() {
        let inp = Path::new(r"D:\clips\dv5.mp4");
        let out = Path::new(r"C:\scratch\dv5.mp4");

        let dv5_args = hdr_video_args_for_media(inp, out, true, true, true).unwrap();
        assert!(dv5_args.iter().any(|a| a == HDR_FILTER_PLACEBO_DV5), "{dv5_args:?}");
        assert!(!dv5_args.iter().any(|a| a.contains("zscale")), "{dv5_args:?}");

        // CPU zscale fallback MUST be rejected for DV Profile 5.
        let err = hdr_video_args_for_media(inp, out, true, false, false).unwrap_err();
        assert!(err.to_string().contains("Profile 5") && err.to_string().contains("3074"), "{err:#}");

        // Standard HDR10 / HLG retains zscale fallback.
        let hdr10_zscale = hdr_video_args_for_media(inp, out, false, false, false).unwrap();
        assert!(hdr10_zscale.iter().any(|a| a == HDR_FILTER_ZSCALE));
    }

    #[test]
    fn drjanus_safety_gate_flattens_ultrahdr_jpeg_to_single_plane_srgb_png() {
        // 1. Verify BT.2446a pixel flattening in pure Rust (no external tools required).
        let sdr_rgba = vec![
            180, 120, 80, 255, // warm midtone
            240, 240, 240, 255, // bright highlight
            40, 80, 200, 255, // saturated blue
            20, 20, 20, 255, // dark shadow
        ];
        let gm_gray = vec![255u8; 4]; // full HDR boost
        let mut meta = ultrahdr_rs::GainMapMetadata::new();
        meta.gain_map_max = [2.0; 3];
        meta.alternate_hdr_headroom = 2.0;
        let flat_rgba = flatten_ultrahdr_pixels_bt2446a(&sdr_rgba, 2, 2, &gm_gray, 2, 2, &meta).unwrap();
        assert_eq!(flat_rgba.len(), 16);
        assert!(flat_rgba[4] > flat_rgba[12], "highlight must stay brighter than shadow after BT.2446a");

        // 2. Verify stripping removes MPF / ISO 21496-1 / hdrgm XMP segments.
        let minimal = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0x00, 0xFF, 0xD9];
        let uhdr_min = ultrahdr_rs::encode_ultrahdr(&minimal, &minimal, &meta, ultrahdr_rs::ColorGamut::Bt709).unwrap();
        assert!(is_ultrahdr_jpeg(&uhdr_min));
        let stripped = strip_ultrahdr_jpeg_segments(&uhdr_min).unwrap();
        assert!(!is_ultrahdr_jpeg(&stripped));

        // 3. Full ingest::prepare_in round-trip when FFmpeg is available on this PC:
        //    an UltraHDR JPEG must be normalized to a single-plane sRGB PNG with no gain map.
        let tools = Tools { ffmpeg: PathBuf::from("ffmpeg"), ffprobe: PathBuf::from("ffprobe"), ..Tools::none() };
        let ffmpeg_ok = tools.ffmpeg().arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        if !ffmpeg_ok {
            return;
        }
        let dir = temp_dir("drjanus-cache");
        let src_dir = temp_dir("drjanus-src");
        let base_jpg_path = src_dir.join("base.jpg");
        let gm_jpg_path = src_dir.join("gm.jpg");
        let make_jpg = |out_p: &Path, color: &str| {
            let st = tools
                .ffmpeg()
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("color=c={color}:s=16x16:d=1"), "-frames:v", "1"])
                .arg(out_p)
                .status()
                .unwrap();
            assert!(st.success());
            std::fs::read(out_p).unwrap()
        };
        let base_bytes = make_jpg(&base_jpg_path, "blue");
        let gm_bytes = make_jpg(&gm_jpg_path, "white");
        let uhdr_bytes = ultrahdr_rs::encode_ultrahdr(&base_bytes, &gm_bytes, &meta, ultrahdr_rs::ColorGamut::Bt709).unwrap();
        assert!(is_ultrahdr_jpeg(&uhdr_bytes));

        let uhdr_path = src_dir.join("photo_ultrahdr.jpg");
        std::fs::write(&uhdr_path, &uhdr_bytes).unwrap();

        let prepared = prepare_in(
            &tools,
            None,
            IngestSource::File(uhdr_path),
            &dir,
            &Cancel::default(),
            &mut |_| {},
        )
        .unwrap();

        assert!(prepared.normalized, "UltraHDR JPEG must not pass through zero-copy");
        assert_eq!(prepared.path.extension().and_then(|e| e.to_str()), Some("png"));
        assert!(is_ingested_in(&prepared.path, &dir), "ingested path must carry imported lineage");
        let out_bytes = std::fs::read(&prepared.path).unwrap();
        assert!(&out_bytes[..8] == b"\x89PNG\r\n\x1a\n", "output must be a clean PNG");
        assert!(!is_ultrahdr_jpeg(&out_bytes), "output PNG must have no auxiliary gain map");
        assert!(!out_bytes.windows(6).any(|w| w == b"hdrgm:"), "output PNG must not carry hdrgm XMP");
        let decoded = eframe::icon_data::from_png_bytes(&out_bytes).expect("decodable single-plane sRGB PNG");
        assert_eq!((decoded.width, decoded.height), (16, 16));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&src_dir);
    }
}
