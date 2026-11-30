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
}

impl Gpu {
    pub fn has_nvenc(&self) -> bool {
        !self.nvenc.is_empty()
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
    let out = command("nvidia-smi".as_ref())
        .args(["--query-gpu=name,memory.total,driver_version", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_smi(&String::from_utf8_lossy(&out.stdout))
}

fn parse_smi(text: &str) -> Option<Card> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split(',').map(str::trim);
    let name = parts.next()?.to_string();
    let memory_mb = parts.next().and_then(|m| m.parse().ok());
    let driver = parts.next().map(str::to_string).filter(|d| !d.is_empty());
    Some(Card { name, memory_mb, driver })
}

/// Encodes 8 generated frames: uploaded to the card, resized there, encoded by `encoder`.
fn try_encoder(tools: &Tools, encoder: &str, cuda: bool) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if cuda {
        cmd.args(["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]);
    }
    cmd.args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=8:duration=1", "-frames:v", "8", "-vf"]);
    cmd.arg(if cuda { "format=nv12,hwupload,scale_cuda=w=640:h=360:interp_algo=lanczos:format=p010le" } else { "scale=640:360:flags=lanczos" });
    cmd.args(["-c:v", encoder, "-f", "null", "-"]);
    let out = cmd.stdout(Stdio::null()).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim());
    }
    Ok(())
}

pub fn detect(tools: &Tools) -> Gpu {
    let card = card();
    let mut gpu = Gpu { card, ..Gpu::default() };
    for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
        match try_encoder(tools, codec.nvenc(), true) {
            Ok(()) => gpu.nvenc.push(codec),
            Err(e) => {
                tracing::info!(encoder = codec.nvenc(), "not usable: {e:#}");
                gpu.nvenc_error.get_or_insert_with(|| e.to_string());
            }
        }
    }
    if gpu.has_nvenc() {
        gpu.nvenc_error = None;
    } else {
        for codec in [Codec::Hevc, Codec::Av1, Codec::H264] {
            if try_encoder(tools, codec.software(), false).is_ok() {
                gpu.software.push(codec);
            }
        }
    }
    tracing::info!(card = %gpu.summary(), nvenc = ?gpu.nvenc, software = ?gpu.software, "graphics checked");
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
    }
}
