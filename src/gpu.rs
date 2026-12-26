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
//! If no NVIDIA encoder works (no driver, FFmpeg without NVENC, another card), the app still
//! works, on the CPU with x265/SVT-AV1/x264, and says so plainly.

use std::process::Stdio;

use anyhow::{Result, bail};

use crate::options::Codec;
use crate::tools::{Tools, command};

#[derive(Debug, Clone, Default)]
pub struct Card {
    pub name: String,
    pub memory_mb: Option<u64>,
    pub driver: Option<String>,
    /// CUDA compute capability, e.g. 12.0 for the RTX 50 series (Blackwell).
    pub compute: Option<f32>,
}

#[derive(Debug, Clone, Default)]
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
}

impl Gpu {
    pub fn has_nvenc(&self) -> bool {
        !self.nvenc.is_empty()
    }

    /// Whether NVDEC reads 4:2:2 H.264 and HEVC: new with Blackwell (compute capability 10
    /// and up), so on the RTX 50 series but not before.
    pub fn decodes_422(&self) -> bool {
        self.card.as_ref().and_then(|c| c.compute).is_some_and(|c| c >= 10.0)
    }

    pub fn codecs(&self) -> &[Codec] {
        if self.has_nvenc() { &self.nvenc } else { &self.software }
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

/// `nvidia-smi` comes with every NVIDIA driver and is on `PATH` (in System32).
fn card() -> Option<Card> {
    // Ask for compute_cap in the same query; drivers older than ~510 don't know it and fail
    // the query, so fall back to the three basic fields only then.
    if let Ok(out) = command("nvidia-smi".as_ref())
        .args(["--query-gpu=name,memory.total,driver_version,compute_cap", "--format=csv,noheader,nounits"])
        .output()
        && out.status.success()
        && let Some(card) = parse_smi(&String::from_utf8_lossy(&out.stdout))
    {
        return Some(card);
    }
    let out = command("nvidia-smi".as_ref())
        .args(["--query-gpu=name,memory.total,driver_version", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_smi(&String::from_utf8_lossy(&out.stdout))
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

fn parse_smi(text: &str) -> Option<Card> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split(',').map(str::trim);
    let name = parts.next()?.to_string();
    let memory_mb = parts.next().and_then(|m| m.parse().ok());
    let driver = parts.next().map(str::to_string).filter(|d| !d.is_empty());
    let compute = parts.next().and_then(|c| c.parse().ok());
    Some(Card { name, memory_mb, driver, compute })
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
    let nvenc_codecs = [Codec::Av1, Codec::Hevc, Codec::H264];
    let (card, editing, nvenc_results) = std::thread::scope(|scope| {
        let card_h = scope.spawn(card);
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
        (card_h.join().ok().flatten(), editing, results)
    });
    let mut gpu = Gpu { card, editing, ..Gpu::default() };
    for (codec, res) in nvenc_results {
        match res {
            Ok(()) => gpu.nvenc.push(codec),
            Err(e) => {
                tracing::info!(encoder = codec.nvenc(), "not usable: {e:#}");
                gpu.nvenc_error.get_or_insert_with(|| e.to_string());
            }
        }
    }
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
        let sw_results = std::thread::scope(|scope| {
            let probes: Vec<_> = sw_codecs
                .into_iter()
                .map(|codec| (codec, scope.spawn(move || try_encoder(tools, codec.software(), false, &[]).is_ok())))
                .collect();
            probes.into_iter().map(|(codec, h)| (codec, h.join().unwrap_or(false))).collect::<Vec<_>>()
        });
        for (codec, ok) in sw_results {
            if ok {
                gpu.software.push(codec);
            }
        }
    }
    tracing::info!(card = %gpu.summary(), nvenc = ?gpu.nvenc, av1_uhq = gpu.av1_uhq, split_encode = ?gpu.split_encode, software = ?gpu.software, "graphics checked");
    gpu
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
