//! The graphics card: which one it is, and which of its video engines really work.
//!
//! The app is built around an RTX 5070 Ti (Blackwell, 16 GB, 9th-generation NVENC with AV1,
//! HEVC and H.264). The fast path keeps every frame on the card: NVDEC decodes, CUDA resizes
//! (`scale_cuda`, Lanczos), NVENC encodes. The CPU only moves packets and copies audio.
//!
//! Why we test instead of trusting lists: an FFmpeg build lists `av1_nvenc` whether or not
//! the driver can run it. Each encoder is tried on eight generated frames through the same
//! CUDA chain a real job uses; only what passes is offered.
//!
//! To keep warm startup under 35 ms without waking NVENC clocks on every launch, probe
//! results are cached in `%LOCALAPPDATA%\Officina\gpu-cache.toml`, keyed by the raw
//! `nvidia-smi` GPU/driver/UUID/VRAM/compute-cap line and the canonical FFmpeg binary path,
//! byte length, and modification timestamp.
//!
//! If no NVIDIA encoder works (no driver, FFmpeg without NVENC, another card), the app still
//! works, on the CPU with x265/SVT-AV1/x264 (or Windows Media Foundation `hevc_mf`/`h264_mf`
//! on LGPL builds), and says so plainly.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::UNIX_EPOCH;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::options::Codec;
use crate::tools::{Tools, command};

const GPU_CACHE_SCHEMA: u32 = 2;
const GPU_CACHE_FILE: &str = "gpu-cache.toml";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Card {
    pub name: String,
    pub memory_mb: Option<u64>,
    pub driver: Option<String>,
    /// CUDA compute capability, e.g. 12.0 for the RTX 50 series (Blackwell).
    pub compute: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gpu {
    /// `None` when `nvidia-smi` is missing or found no NVIDIA card.
    pub card: Option<Card>,
    /// Codecs NVENC encoded in the test, best first.
    pub nvenc: Vec<Codec>,
    /// Why NVENC is unusable, when `nvenc` is empty.
    pub nvenc_error: Option<String>,
    /// Software encoders that passed, used only when NVENC did not.
    pub software: Vec<Codec>,
    /// `av1_nvenc` takes `-tune uhq` (RTX 50 series and later).
    pub av1_uhq: bool,
    /// Codecs whose NVENC took `-split_encode_mode 2` (each frame split across two encoders)
    /// in the test. FFmpeg documents it as splitting only on cards with more than one NVENC;
    /// testing it means a driver that refuses it never fails a job.
    pub split_encode: Vec<Codec>,
    /// Formats for editing programs that this FFmpeg can write, on the CPU.
    pub editing: Vec<Codec>,
    /// FFmpeg includes the Vulkan `libplacebo` filter (for HDR tone mapping / spline scaling).
    pub libplacebo: bool,
    /// FFmpeg includes the GPU-accelerated `libvmaf_cuda` filter.
    pub libvmaf_cuda: bool,
    /// FFmpeg includes the CPU `libvmaf` filter.
    pub libvmaf: bool,
    /// FFmpeg includes the fast `xpsnr` quality metric filter.
    pub xpsnr: bool,
    /// Which of the filters for repairing videos FFmpeg has ([`crate::repair::FILTERS`]).
    pub filters: Vec<String>,
    /// FFmpeg has a working Windows Media Foundation HEVC encoder (`hevc_mf`, LGPL fallback).
    pub hevc_mf: bool,
    /// FFmpeg has a working Windows Media Foundation H.264 encoder (`h264_mf`, LGPL fallback).
    pub h264_mf: bool,
    /// FFmpeg includes GPL `libx265` (when absent, `Codec::software_for` falls back to `hevc_mf`).
    pub has_libx265: bool,
    /// FFmpeg includes GPL `libx264` (when absent, `Codec::software_for` falls back to `h264_mf`).
    pub has_libx264: bool,
    /// CUDA compute capability major version (e.g. `12` for Blackwell, `8` for Ampere/Ada).
    pub compute_major: u32,
    /// CUDA compute capability minor version (e.g. `0` for `12.0`, `6` for `8.6`, `9` for `8.9`).
    pub compute_minor: u32,
}

impl Gpu {
    pub fn has_nvenc(&self) -> bool {
        !self.nvenc.is_empty()
    }

    /// CUDA compute capability as `(major, minor)`, falling back to `card.compute` when
    /// constructed directly without explicit `compute_major`/`compute_minor`.
    pub fn compute_cap(&self) -> Option<(u32, u32)> {
        if self.compute_major > 0 {
            return Some((self.compute_major, self.compute_minor));
        }
        let c = self.card.as_ref()?.compute?;
        if !c.is_finite() || c <= 0.0 {
            return None;
        }
        let major = c.trunc() as u32;
        let minor = ((c - f32::from(major as u16)) * 10.0).round().max(0.0) as u32;
        Some((major, minor))
    }

    /// Whether this card's CUDA compute capability is at least `(major, minor)`.
    pub fn compute_ge(&self, major: u32, minor: u32) -> bool {
        self.compute_cap().is_some_and(|cap| cap >= (major, minor))
    }

    /// Whether NVDEC reads 4:2:2 H.264 and HEVC: new with Blackwell (compute capability 10
    /// and up), so on the RTX 50 series but not before.
    pub fn decodes_422(&self) -> bool {
        self.compute_ge(10, 0)
    }

    pub fn codecs(&self) -> &[Codec] {
        if self.has_nvenc() { &self.nvenc } else { &self.software }
    }

    /// Short filesystem-safe identifier for this GPU (used for per-GPU EPContext caches).
    pub fn gpu_tag(&self) -> String {
        let base = match &self.card {
            Some(c) if !c.name.trim().is_empty() => match self.compute_cap() {
                Some((maj, min)) => format!("{}-sm{maj}{min}", c.name),
                None => c.name.clone(),
            },
            _ => "generic".into(),
        };
        let mut tag = String::with_capacity(base.len());
        let mut prev_dash = false;
        for ch in base.chars() {
            if ch.is_ascii_alphanumeric() {
                tag.push(ch.to_ascii_lowercase());
                prev_dash = false;
            } else if !prev_dash && !tag.is_empty() {
                tag.push('-');
                prev_dash = true;
            }
        }
        let trimmed = tag.trim_matches('-');
        if trimmed.is_empty() { "generic".into() } else { trimmed.to_string() }
    }

    pub fn summary(&self) -> String {
        match &self.card {
            Some(c) => {
                let mut s = c.name.clone();
                if let Some(mb) = c.memory_mb {
                    s.push_str(&format!(" · {} GB", (mb + 512) / 1024));
                }
                if let Some(d) = &c.driver {
                    s.push_str(&format!(" · driver {d}"));
                }
                s
            }
            None => "No NVIDIA graphics card found".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GpuCacheKey {
    schema_version: u32,
    nvidia_smi_raw: String,
    ffmpeg_path: String,
    ffmpeg_len: u64,
    ffmpeg_mtime_secs: i64,
    ffmpeg_mtime_nanos: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct GpuCache {
    key: GpuCacheKey,
    gpu: Gpu,
}

/// Path to the warm GPU probe cache: `%LOCALAPPDATA%\Officina\gpu-cache.toml`.
pub fn cache_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join(GPU_CACHE_FILE))
}

/// Single fast `nvidia-smi` query (~20 ms, zero NVENC clock wakeup) used both as the GPU
/// cache key and to extract card identity, VRAM, driver, and compute capability.
fn query_nvidia_smi_raw() -> Option<String> {
    if let Ok(out) = command("nvidia-smi".as_ref())
        .args(["--query-gpu=name,driver_version,uuid,memory.total,compute_cap", "--format=csv,noheader"])
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }
    // Drivers older than ~510 do not recognize `compute_cap`; fall back cleanly.
    let out = command("nvidia-smi".as_ref())
        .args(["--query-gpu=name,driver_version,uuid,memory.total", "--format=csv,noheader"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Fast compute-capability lookup (reads `gpu-cache.toml` first if available, else a single
/// `nvidia-smi` query) without running any FFmpeg or NVENC probes.
pub(crate) fn quick_compute_cap() -> Option<(u32, u32)> {
    if let Some(path) = cache_path()
        && let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(cached) = toml::from_str::<GpuCache>(&text)
        && let Some(cap) = cached.gpu.compute_cap()
    {
        return Some(cap);
    }
    let raw = query_nvidia_smi_raw()?;
    let (_, cap) = parse_smi_cache_line(&raw)?;
    (cap.0 > 0).then_some(cap)
}

fn parse_compute_cap(text: &str) -> Option<(u32, u32)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        return None;
    }
    let (maj, min) = trimmed.split_once('.')?;
    Some((maj.trim().parse().ok()?, min.trim().parse().ok()?))
}

fn parse_memory_mb_field(text: &str) -> Option<u64> {
    let first = text.split_whitespace().next()?;
    first.parse().ok()
}

/// Parses a line from:
/// `nvidia-smi --query-gpu=name,driver_version,uuid,memory.total,compute_cap --format=csv,noheader`
fn parse_smi_cache_line(text: &str) -> Option<(Card, (u32, u32))> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split(',').map(str::trim);
    let name = parts.next()?.to_string();
    let driver = parts.next().map(str::to_string).filter(|d| !d.is_empty());
    let _uuid = parts.next();
    let memory_mb = parts.next().and_then(parse_memory_mb_field);
    let compute_str = parts.next();
    let cap = compute_str.and_then(parse_compute_cap).unwrap_or((0, 0));
    let compute = compute_str.and_then(|c| c.parse::<f32>().ok());
    Some((Card { name, memory_mb, driver, compute }, cap))
}

fn ffmpeg_fingerprint(path: &Path) -> (String, u64, i64, u32) {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let canonical_str = canonical.to_string_lossy().into_owned();
    let Ok(meta) = std::fs::metadata(&canonical) else {
        return (canonical_str, 0, 0, 0);
    };
    let len = meta.len();
    let (secs, nanos) = match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => (-(e.duration().as_secs() as i64), e.duration().subsec_nanos()),
        },
        Err(_) => (0, 0),
    };
    (canonical_str, len, secs, nanos)
}

fn make_cache_key(nvidia_smi_raw: Option<&str>, ffmpeg: &Path) -> GpuCacheKey {
    let (ffmpeg_path, ffmpeg_len, ffmpeg_mtime_secs, ffmpeg_mtime_nanos) = ffmpeg_fingerprint(ffmpeg);
    GpuCacheKey {
        schema_version: GPU_CACHE_SCHEMA,
        nvidia_smi_raw: nvidia_smi_raw.unwrap_or("").trim().to_string(),
        ffmpeg_path,
        ffmpeg_len,
        ffmpeg_mtime_secs,
        ffmpeg_mtime_nanos,
    }
}

fn load_cached(path: &Path, expected: &GpuCacheKey) -> Option<Gpu> {
    let text = std::fs::read_to_string(path).ok()?;
    let entry: GpuCache = toml::from_str(&text).ok()?;
    (entry.key == *expected).then_some(entry.gpu)
}

fn save_cached(path: &Path, key: GpuCacheKey, gpu: &Gpu) {
    let entry = GpuCache { key, gpu: gpu.clone() };
    let res = toml::to_string_pretty(&entry).map_err(std::io::Error::other).and_then(|text| crate::prefs::atomic_write(path, text));
    if let Err(e) = res {
        tracing::warn!(path = %path.display(), "could not save GPU probe cache: {e}");
    }
}

/// Graphics memory in use by all programs together, and what the card has, in MB.
pub fn memory() -> Option<(u64, u64)> {
    let out = command("nvidia-smi".as_ref()).args(["--query-gpu=memory.used,memory.total", "--format=csv,noheader,nounits"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_memory(&String::from_utf8_lossy(&out.stdout))
}

fn parse_memory(text: &str) -> Option<(u64, u64)> {
    let (used, total) = text.lines().find(|l| !l.trim().is_empty())?.split_once(',')?;
    Some((used.trim().parse().ok()?, total.trim().parse().ok()?))
}

#[cfg(test)]
fn parse_smi(text: &str) -> Option<Card> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split(',').map(str::trim);
    let name = parts.next()?.to_string();
    let memory_mb = parts.next().and_then(|m| m.parse().ok());
    let driver = parts.next().map(str::to_string).filter(|d| !d.is_empty());
    let compute = parts.next().and_then(|c| c.parse().ok());
    Some(Card { name, memory_mb, driver, compute })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FilterCaps {
    libplacebo: bool,
    libvmaf_cuda: bool,
    libvmaf: bool,
    xpsnr: bool,
    known: Vec<String>,
}

fn parse_filters(stdout: &str) -> FilterCaps {
    let mut caps = FilterCaps::default();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(_flags) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        match name {
            "libplacebo" => caps.libplacebo = true,
            "libvmaf_cuda" => caps.libvmaf_cuda = true,
            "libvmaf" => caps.libvmaf = true,
            "xpsnr" => caps.xpsnr = true,
            _ if crate::repair::FILTERS.contains(&name) => caps.known.push(name.into()),
            _ => {}
        }
    }
    caps
}

fn parse_encoders(stdout: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(flags) = parts.next() else { continue };
        // Video encoders begin with 'V' in FFmpeg's 6-character capability column.
        if !flags.starts_with('V') || flags.len() != 6 {
            continue;
        }
        if let Some(name) = parts.next() {
            names.insert(name.to_string());
        }
    }
    names
}

fn query_filters(tools: &Tools) -> FilterCaps {
    let Ok(out) = tools.ffmpeg().args(["-hide_banner", "-filters"]).stdout(Stdio::piped()).stderr(Stdio::null()).output() else {
        return FilterCaps::default();
    };
    if !out.status.success() {
        return FilterCaps::default();
    }
    parse_filters(&String::from_utf8_lossy(&out.stdout))
}

/// Which of the filters for repairing videos this FFmpeg has.
pub fn filters(tools: &Tools) -> Vec<String> {
    query_filters(tools).known
}

fn query_encoders(tools: &Tools) -> HashSet<String> {
    let Ok(out) = tools.ffmpeg().args(["-hide_banner", "-encoders"]).stdout(Stdio::piped()).stderr(Stdio::null()).output() else {
        return HashSet::new();
    };
    if !out.status.success() {
        return HashSet::new();
    }
    parse_encoders(&String::from_utf8_lossy(&out.stdout))
}

/// Encodes 8 generated frames: uploaded to the card, resized there, encoded by `encoder`.
fn try_encoder(tools: &Tools, encoder: &str, cuda: bool, extra: &[&str]) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if cuda {
        cmd.args(["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]);
    }
    cmd.args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=8:duration=1", "-frames:v", "8", "-vf"]);
    cmd.arg(if cuda { "format=nv12,hwupload,scale_cuda=w=640:h=360:interp_algo=lanczos:format=p010le" } else { "scale=640:360:flags=lanczos" });
    cmd.args(["-c:v", encoder]).args(extra).args(["-f", "null", "-"]);
    let out = cmd.stdout(Stdio::null()).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim());
    }
    Ok(())
}

pub fn detect(tools: &Tools) -> Gpu {
    detect_with_cache(tools, cache_path().as_deref())
}

fn detect_with_cache(tools: &Tools, cache_file: Option<&Path>) -> Gpu {
    let smi_raw = query_nvidia_smi_raw();
    let key = make_cache_key(smi_raw.as_deref(), &tools.ffmpeg);
    if let Some(path) = cache_file
        && let Some(cached) = load_cached(path, &key)
    {
        tracing::debug!(path = %path.display(), card = %cached.summary(), "using cached GPU capabilities");
        return cached;
    }
    let gpu = detect_fresh(tools, smi_raw.as_deref());
    if let Some(path) = cache_file {
        save_cached(path, key, &gpu);
    }
    gpu
}

fn detect_fresh(tools: &Tools, smi_raw: Option<&str>) -> Gpu {
    let parsed_card = smi_raw.and_then(parse_smi_cache_line);
    let (card, (compute_major, compute_minor)) = match parsed_card {
        Some((c, cap)) => (Some(c), cap),
        None => (None, (0, 0)),
    };

    let nvenc_codecs = [Codec::Av1, Codec::Hevc, Codec::H264];
    let (editing, nvenc_results, filters, encoders) = std::thread::scope(|scope| {
        let filters_h = scope.spawn(|| query_filters(tools));
        let encoders_h = scope.spawn(|| query_encoders(tools));
        let editing = Codec::EDITING.map(|codec| {
            let probe = scope.spawn(move || {
                let args = codec.editing_args();
                try_encoder(tools, codec.software(), false, &args.iter().map(String::as_str).collect::<Vec<_>>())
            });
            (codec, probe)
        });
        let probes: Vec<_> = nvenc_codecs
            .into_iter()
            .map(|codec| (codec, scope.spawn(move || try_encoder(tools, codec.nvenc(), true, &[]))))
            .collect();
        let results: Vec<_> = probes
            .into_iter()
            .map(|(codec, h)| (codec, h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("probe thread panicked")))))
            .collect();
        let editing = editing.into_iter().filter_map(|(codec, h)| h.join().is_ok_and(|r| r.is_ok()).then_some(codec)).collect();
        (
            editing,
            results,
            filters_h.join().unwrap_or_default(),
            encoders_h.join().unwrap_or_default(),
        )
    });

    let has_libx265 = encoders.contains("libx265");
    let has_libx264 = encoders.contains("libx264");
    let listed_hevc_mf = encoders.contains("hevc_mf");
    let listed_h264_mf = encoders.contains("h264_mf");

    let mut gpu = Gpu {
        card,
        editing,
        libplacebo: filters.libplacebo,
        libvmaf_cuda: filters.libvmaf_cuda,
        libvmaf: filters.libvmaf,
        xpsnr: filters.xpsnr,
        filters: filters.known,
        has_libx265,
        has_libx264,
        compute_major,
        compute_minor,
        ..Gpu::default()
    };

    for (codec, res) in nvenc_results {
        match res {
            Ok(()) => gpu.nvenc.push(codec),
            Err(e) => {
                tracing::info!(encoder = codec.nvenc(), "not usable: {e:#}");
                gpu.nvenc_error.get_or_insert_with(|| e.to_string());
            }
        }
    }

    // Probe Windows Media Foundation encoders when present in FFmpeg so LGPL fallbacks are verified.
    let (hevc_mf, h264_mf) = std::thread::scope(|scope| {
        let hevc = listed_hevc_mf.then(|| scope.spawn(|| try_encoder(tools, "hevc_mf", false, &[]).is_ok()));
        let h264 = listed_h264_mf.then(|| scope.spawn(|| try_encoder(tools, "h264_mf", false, &[]).is_ok()));
        (
            hevc.is_some_and(|h| h.join().unwrap_or(false)),
            h264.is_some_and(|h| h.join().unwrap_or(false)),
        )
    });
    gpu.hevc_mf = hevc_mf;
    gpu.h264_mf = h264_mf;

    if gpu.has_nvenc() {
        gpu.nvenc_error = None;
        let has_av1 = gpu.nvenc.contains(&Codec::Av1);
        let has_hevc = gpu.nvenc.contains(&Codec::Hevc);
        let (av1_uhq, av1_split, hevc_split) = std::thread::scope(|scope| {
            let uhq = has_av1.then(|| scope.spawn(|| try_encoder(tools, Codec::Av1.nvenc(), true, &["-tune", "uhq"]).is_ok()));
            let split_av1 = has_av1.then(|| scope.spawn(|| try_encoder(tools, Codec::Av1.nvenc(), true, &["-split_encode_mode", "2"]).is_ok()));
            let split_hevc = has_hevc.then(|| scope.spawn(|| try_encoder(tools, Codec::Hevc.nvenc(), true, &["-split_encode_mode", "2"]).is_ok()));
            (
                uhq.is_some_and(|h| h.join().unwrap_or(false)),
                split_av1.is_some_and(|h| h.join().unwrap_or(false)),
                split_hevc.is_some_and(|h| h.join().unwrap_or(false)),
            )
        });
        gpu.av1_uhq = av1_uhq;
        if av1_split {
            gpu.split_encode.push(Codec::Av1);
        }
        if hevc_split {
            gpu.split_encode.push(Codec::Hevc);
        }
    } else {
        let sw_codecs = [Codec::Hevc, Codec::Av1, Codec::H264];
        let gpu_ref = &gpu;
        let sw_results = std::thread::scope(|scope| {
            let probes: Vec<_> = sw_codecs
                .into_iter()
                .map(|codec| {
                    let enc = codec.software_for(gpu_ref);
                    (codec, scope.spawn(move || try_encoder(tools, enc, false, &[]).is_ok()))
                })
                .collect();
            probes.into_iter().map(|(codec, h)| (codec, h.join().unwrap_or(false))).collect::<Vec<_>>()
        });
        for (codec, ok) in sw_results {
            if ok {
                gpu.software.push(codec);
            }
        }
    }
    tracing::info!(
        card = %gpu.summary(),
        compute = format!("{}.{}", gpu.compute_major, gpu.compute_minor),
        nvenc = ?gpu.nvenc,
        av1_uhq = gpu.av1_uhq,
        split_encode = ?gpu.split_encode,
        software = ?gpu.software,
        libplacebo = gpu.libplacebo,
        libvmaf_cuda = gpu.libvmaf_cuda,
        libvmaf = gpu.libvmaf,
        xpsnr = gpu.xpsnr,
        hevc_mf = gpu.hevc_mf,
        h264_mf = gpu.h264_mf,
        "graphics checked"
    );
    gpu
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("officina-gpu-{label}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_nvidia_smi() {
        let c = parse_smi("NVIDIA GeForce RTX 5070 Ti, 16303, 581.57\n").unwrap();
        assert_eq!(c.name, "NVIDIA GeForce RTX 5070 Ti");
        assert_eq!(c.memory_mb, Some(16303));
        let gpu = Gpu { card: Some(c), ..Gpu::default() };
        assert_eq!(gpu.summary(), "NVIDIA GeForce RTX 5070 Ti · 16 GB · driver 581.57");
        assert!(parse_smi("\n").is_none());
        assert!(!gpu.decodes_422(), "unknown generation");
        let combined = parse_smi("NVIDIA GeForce RTX 5070 Ti, 16303, 581.57, 12.0\n").unwrap();
        assert_eq!(combined.compute, Some(12.0));
        assert!(Gpu { card: Some(combined), ..Gpu::default() }.decodes_422());
    }

    #[test]
    fn parses_cache_nvidia_smi_line_with_uuid_and_units() {
        let raw = "NVIDIA GeForce RTX 5070 Ti, 581.57, GPU-abcd-1234, 16303 MiB, 12.0\n";
        let (card, (maj, min)) = parse_smi_cache_line(raw).unwrap();
        assert_eq!(card.name, "NVIDIA GeForce RTX 5070 Ti");
        assert_eq!(card.driver.as_deref(), Some("581.57"));
        assert_eq!(card.memory_mb, Some(16303));
        assert_eq!(card.compute, Some(12.0));
        assert_eq!((maj, min), (12, 0));

        let gpu = Gpu { card: Some(card), compute_major: maj, compute_minor: min, ..Gpu::default() };
        assert!(gpu.compute_ge(8, 6));
        assert!(gpu.compute_ge(12, 0));
        assert!(!gpu.compute_ge(12, 1));
        assert_eq!(gpu.gpu_tag(), "nvidia-geforce-rtx-5070-ti-sm120");
    }

    #[test]
    fn reads_the_memory_in_use() {
        assert_eq!(parse_memory("13998, 16303\n"), Some((13998, 16303)));
        assert_eq!(parse_memory("[N/A], [N/A]\n"), None);
        assert_eq!(parse_memory(""), None);
    }

    #[test]
    fn only_blackwell_decodes_4_2_2() {
        let gpu = |cc: &str| Gpu { card: parse_smi(&format!("x, 1, 1, {cc}")), ..Gpu::default() };
        assert!(gpu("12.0\n").decodes_422());
        assert!(!gpu("8.9\n").decodes_422());
        assert!(!gpu("[N/A]\n").decodes_422());
    }

    #[test]
    fn parses_ffmpeg_filters_and_encoders() {
        let filters = " T.. libplacebo        V->V       Apply various GPU filters from libplacebo.\n ... libvmaf           VV->V      Calculate the VMAF between two video streams.\n ... libvmaf_cuda      VV->V      Calculate the VMAF between two video streams.\n ... xpsnr             VV->V      Calculate the extended peak signal-to-noise ratio.\n";
        let caps = parse_filters(filters);
        assert_eq!(caps, FilterCaps { libplacebo: true, libvmaf_cuda: true, libvmaf: true, xpsnr: true, known: vec![] });

        let encoders = " V..... libx265              libx265 H.265 / HEVC\n V....D hevc_mf              HEVC via MediaFoundation\n V....D h264_mf              H264 via MediaFoundation\n A..... aac                  AAC\n";
        let encs = parse_encoders(encoders);
        assert!(encs.contains("libx265") && encs.contains("hevc_mf") && encs.contains("h264_mf"));
        assert!(!encs.contains("libx264") && !encs.contains("aac"));
    }

    #[test]
    fn gpu_cache_hits_and_invalidates_on_driver_or_ffmpeg_change() {
        let dir = temp_dir("cache");
        let fake_ffmpeg = dir.join("ffmpeg.exe");
        let cache_file = dir.join("gpu-cache.toml");
        std::fs::write(&fake_ffmpeg, b"ffmpeg-v1").unwrap();

        let smi_v1 = "NVIDIA GeForce RTX 5070 Ti, 581.57, GPU-0001, 16303 MiB, 12.0";
        let key_v1 = make_cache_key(Some(smi_v1), &fake_ffmpeg);
        let sample = Gpu {
            card: Some(Card { name: "NVIDIA GeForce RTX 5070 Ti".into(), memory_mb: Some(16303), driver: Some("581.57".into()), compute: Some(12.0) }),
            nvenc: vec![Codec::Av1, Codec::Hevc, Codec::H264],
            av1_uhq: true,
            split_encode: vec![Codec::Av1, Codec::Hevc],
            editing: vec![Codec::ProRes, Codec::DnxHr],
            libplacebo: true,
            libvmaf_cuda: true,
            libvmaf: true,
            xpsnr: true,
            hevc_mf: true,
            h264_mf: true,
            has_libx265: true,
            has_libx264: true,
            compute_major: 12,
            compute_minor: 0,
            ..Gpu::default()
        };

        // Save and verify immediate cache hit.
        save_cached(&cache_file, key_v1.clone(), &sample);
        assert_eq!(load_cached(&cache_file, &key_v1), Some(sample.clone()));

        // Driver update changes nvidia_smi_raw -> cache miss.
        let smi_v2 = "NVIDIA GeForce RTX 5070 Ti, 582.10, GPU-0001, 16303 MiB, 12.0";
        let key_driver_changed = make_cache_key(Some(smi_v2), &fake_ffmpeg);
        assert_eq!(load_cached(&cache_file, &key_driver_changed), None);

        // FFmpeg binary update (different byte length) -> cache miss.
        std::fs::write(&fake_ffmpeg, b"ffmpeg-v2-updated-binary").unwrap();
        let key_ffmpeg_size_changed = make_cache_key(Some(smi_v1), &fake_ffmpeg);
        assert_ne!(key_ffmpeg_size_changed.ffmpeg_len, key_v1.ffmpeg_len);
        assert_eq!(load_cached(&cache_file, &key_ffmpeg_size_changed), None);

        // FFmpeg mtime change (same size, shifted timestamp) -> cache miss.
        let mut key_mtime_changed = key_v1.clone();
        key_mtime_changed.ffmpeg_mtime_secs += 1;
        assert_eq!(load_cached(&cache_file, &key_mtime_changed), None);

        // Partial/legacy cache entry without newer capability fields still deserializes cleanly via #[serde(default)].
        let partial_toml = r#"
[key]
schema_version = 1
nvidia_smi_raw = "x"
ffmpeg_path = "y"
ffmpeg_len = 9
ffmpeg_mtime_secs = 1
ffmpeg_mtime_nanos = 0

[gpu]
nvenc = ["av1"]
"#;
        let parsed: GpuCache = toml::from_str(partial_toml).unwrap();
        assert_eq!(parsed.gpu.nvenc, vec![Codec::Av1]);
        assert!(!parsed.gpu.libplacebo && !parsed.gpu.hevc_mf && parsed.gpu.compute_major == 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
