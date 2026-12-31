//! Rough output size and job time, before anything runs.
//!
//! Everything here comes from measurements on this PC (RTX 5070 Ti, Ryzen 7 9800X3D) with
//! busy 60 fps game footage, scaled from 1080p to 4K; see the README's speed tables. Other
//! sizes are scaled from those by pixel count. Calm film footage comes out smaller and
//! encodes a little faster, so these lean towards the high side. They are estimates for
//! planning ("about 3 GB, about 4 minutes"), not promises.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::gpu::Gpu;
use crate::job::{Cancel, Progress};
use crate::options::{AiEngine, Codec, Engine, Method, Plan, Provider, Quality, QualityTarget, TargetVmaf, nvenc_cq};
use crate::tools::Tools;

const PX_4K: f64 = 3840.0 * 2160.0;

/// Encoding speed at 4K in frames per second, and bitrate at 4K 60 fps in Mbit/s, for the
/// NVENC settings in `Plan::encoder_args` (split-frame encoding on, CQ from `nvenc_cq`).
/// Measured on the README's test clip (12 s of 1080p60 game footage); see its speed table.
fn nvenc_4k(codec: Codec, quality: Quality) -> (f64, f64) {
    match (codec, quality) {
        (Codec::Av1, Quality::Balanced) => (210.0, 20.0),
        (Codec::Av1, Quality::High) => (143.0, 28.0),
        (Codec::Av1, Quality::Maximum) => (95.0, 65.0),
        (Codec::Hevc, Quality::Balanced) => (186.0, 26.0),
        (Codec::Hevc, Quality::High) => (72.0, 39.0),
        (Codec::Hevc, Quality::Maximum) => (61.0, 55.0),
        (Codec::H264, Quality::Balanced) => (76.0, 37.0),
        (Codec::H264, Quality::High) => (85.0, 53.0),
        (Codec::H264, Quality::Maximum) => (63.0, 67.0),
        // Not made by NVENC; see `editing_4k_fps`.
        (Codec::ProRes | Codec::DnxHr, _) => (editing_4k_fps(codec), 0.0),
    }
}

/// shortcut: CPU encoder speeds at 4K are guesses (SVT-AV1 and x265/x264 on 8 cores), not
/// measured; the CPU path only runs when NVENC is broken.
fn cpu_4k_fps(quality: Quality) -> f64 {
    match quality {
        Quality::Balanced => 20.0,
        Quality::High => 8.0,
        Quality::Maximum => 3.0,
    }
}

/// Bits for each pixel of a frame in the formats for editing: DNxHR's fixed size, and what Apple
/// says of ProRes 422 HQ. Ours is 0.5 to 2.5 for clean upscaled footage, 5.6 for grain and up to 8 for more.
const EDITING_BITS_PER_PX: f64 = 3.54;

/// Speed of the formats for editing at 4K, decoding and scaling included: measured on the CPU
/// with grainy 1080p.
fn editing_4k_fps(codec: Codec) -> f64 {
    if codec == Codec::ProRes { 80.0 } else { 40.0 }
}

/// SPAN's rate in source pixels per second, end to end with the encoder: 720p60 to 4K ran at
/// 40 fps on TensorRT-RTX and 20 fps on DirectML (RTX 5070 Ti, AV1 High).
const SPAN_TENSORRT_SRC_PX_PER_S: f64 = 40.2 * 1280.0 * 720.0;
const SPAN_DIRECTML_SRC_PX_PER_S: f64 = 20.4 * 1280.0 * 720.0;
/// Native 2× SPAN processes about 2.8× as many source pixels per second as 4× SPAN.
const SPAN2X_SPEEDUP: f64 = 2.8;
/// The Sharp style (Real-ESRGAN x4plus): 4.2 fps for 854 × 480 on TensorRT-RTX.
const SHARP_TENSORRT_SRC_PX_PER_S: f64 = 4.2 * 854.0 * 480.0;
/// Sharp on DirectML: assumed half of TensorRT, as for SPAN (not measured).
const SHARP_DIRECTML_SRC_PX_PER_S: f64 = SHARP_TENSORRT_SRC_PX_PER_S / 2.0;

/// When the CPU decodes (ProRes, 4:2:2), it decoded 1080p at about 90 fps.
const CPU_DECODE_1080P_FPS: f64 = 90.0;

/// Changing the colours runs on the CPU, and so does the decoding then: 1080p H.264 at about
/// 180 fps, measured without the encoder.
const COLOURS_1080P_FPS: f64 = 180.0;

/// Taking out noise, on the CPU: measured at 1080p, with the decoding.
const NOISE_1080P_FPS: f64 = 75.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    pub bytes: u64,
    pub time: Duration,
}

/// Size and time for `plan`, or `None` when the length of the video is unknown.
pub fn estimate(plan: &Plan) -> Option<Estimate> {
    if !plan.choices.sound.is_none() && plan.sounds.is_empty() {
        // The measuring; the size is that of the sound after it. Unmeasured counts as changed.
        let mut after = plan.clone();
        after.sounds = plan.media.audio.iter().map(|_| crate::sound::Track { noise: Some(-50.0), loud: Some(crate::sound::Loud { i: -20.0, tp: -3.0, lra: 5.0, thresh: -30.0, offset: 0.0, more: 0.0 }), hum: None }).collect();
        if !after.sounds.is_empty() {
            let e = estimate(&after)?;
            return Some(Estimate { time: e.time + crate::sound::time(plan), ..e });
        }
    }
    if plan.repairs_first() {
        let upscale = estimate(&plan.repaired(plan.repaired_media()))?;
        return Some(Estimate { time: upscale.time + crate::repair::time(plan), ..upscale });
    }
    if plan.choices.smooth {
        let upscale = estimate(&plan.smoothed(plan.smoothed_media()))?;
        return Some(Estimate { time: upscale.time + crate::smooth::time(plan), ..upscale });
    }
    let v = &plan.media.video;
    let seconds = plan.trimmed_duration().filter(|d| *d > 0.0)?;
    let src_fps = if v.fps > 0.0 { v.fps } else { 30.0 };
    // Deinterlacing makes a frame of each field, so twice as many frames to encode.
    let fps = src_fps * plan.frames_per_frame();
    let frames = plan.out_frames().map(|f| f as f64).unwrap_or(seconds * fps).max(1.0);
    let out_px = f64::from(plan.width) * f64::from(plan.height);
    let (mut fps_4k, mut mbps_4k) = nvenc_4k(plan.choices.codec, plan.choices.quality);
    if plan.smaller() {
        // Measured: about a third of the speed, about 18% smaller (see `Plan::smaller`).
        fps_4k *= 0.35;
        mbps_4k *= 0.82;
    }

    // Bitrate grows more slowly than the pixel count and the frame rate: bigger pictures and
    // more of them each compress better.
    let mbps = mbps_4k * (out_px / PX_4K).powf(0.75) * (fps / 60.0).powf(0.75);
    let editing = plan.choices.codec.for_editing();
    let video = if editing { EDITING_BITS_PER_PX * out_px * fps } else { mbps * 1e6 } / 8.0 * seconds;
    let audio: f64 = (0..plan.media.audio.len()).map(|i| audio_bps(plan, i)).sum::<f64>() / 8.0 * seconds;
    let bytes = (video + audio) as u64;

    let encode_fps = match plan.engine {
        Engine::Nvidia => fps_4k * PX_4K / out_px,
        Engine::Cpu if editing => editing_4k_fps(plan.choices.codec) * PX_4K / out_px,
        Engine::Cpu => cpu_4k_fps(plan.choices.quality) * PX_4K / out_px,
    };
    let src_px = f64::from(v.width) * f64::from(v.height);
    let rate = match plan.choices.method {
        Method::Fast if !plan.choices.colours.is_neutral() => encode_fps.min(COLOURS_1080P_FPS * 1920.0 * 1080.0 / src_px),
        Method::Fast if !plan.gpu_decode => encode_fps.min(CPU_DECODE_1080P_FPS * 1920.0 * 1080.0 / src_px),
        Method::Fast => encode_fps,
        Method::Ai if plan.sharp() => match plan.ai_engine {
            Some(AiEngine::Span(Provider::DirectMl)) => (SHARP_DIRECTML_SRC_PX_PER_S / src_px).min(encode_fps),
            _ => (SHARP_TENSORRT_SRC_PX_PER_S / src_px).min(encode_fps),
        },
        Method::Ai => {
            let base = match plan.ai_engine {
                Some(AiEngine::Span(Provider::DirectMl)) => SPAN_DIRECTML_SRC_PX_PER_S,
                _ => SPAN_TENSORRT_SRC_PX_PER_S,
            };
            let px_per_s = if plan.use_span2x() { base * SPAN2X_SPEEDUP } else { base };
            (px_per_s / src_px).min(encode_fps)
        }
    };
    // Taking out noise is work for the processor, in between the others.
    let rate = if plan.choices.repair.noise == crate::repair::Noise::Off { rate } else { rate.min(NOISE_1080P_FPS * 1920.0 * 1080.0 / src_px) };
    let rate = if plan.choices.faces.is_some() && plan.choices.method == Method::Ai {
        1.0 / (1.0 / rate.max(0.1) + 0.020)
    } else {
        rate
    };
    Some(Estimate { bytes, time: Duration::from_secs_f64(frames / rate.max(0.1)) })
}

/// Bits per second of audio track `i` in the output: its own rate when it is copied (and the
/// file says it), the AAC rate when MP4 needs it re-encoded, else 256 kb/s.
fn audio_bps(plan: &Plan, i: usize) -> f64 {
    let a = &plan.media.audio[i];
    if plan.choices.codec.for_editing() {
        // Uncompressed: 24 bits, 48,000 times a second as nearly all videos have it.
        return f64::from(a.channels.max(1)) * 24.0 * 48e3;
    }
    match plan.audio_reencoded(i) {
        Some(rate) => rate as f64,
        None => a.bit_rate.map_or(256e3, |b| b as f64),
    }
}

/// Peak scratch space for the AI method: the finished segments, which add up to about the
/// size of the output. SPAN passes frames over pipes, so no frames touch disk.
pub fn ai_scratch_bytes(plan: &Plan) -> u64 {
    estimate(plan).map_or(0, |e| e.bytes)
}

/// Time and size for one picture. Measured on this PC with photos and video frames:
/// - The AI in tiles, per source megapixel: SPAN 0.09 s on TensorRT-RTX and 0.12 s on DirectML;
///   Sharp (x4plus) about 1 s on either for a whole photo. Loading a model takes about a
///   second, once for a run of pictures.
/// - Writing, per output megapixel: AVIF 0.11 s, PNG 0.08 s, WebP 0.05 s, JPEG 0.02 s.
/// - Size per output pixel: PNG about 1.0 bytes, JPEG 0.1, WebP 0.04, AVIF 0.03. Upscaled
///   pictures are smooth and compress well, but they vary a lot.
/// - Checked: a 12 MP JPEG to 2x took 3.4 s with Natural (3.3 s estimated) and 14.6 s with
///   Sharp (14.3 s estimated).
pub fn picture(plan: &crate::picture::Plan) -> Estimate {
    use crate::picture::Format;
    let src_mp = f64::from(plan.media.video.width) * f64::from(plan.media.video.height) / 1e6;
    let out_mp = f64::from(plan.width) * f64::from(plan.height) / 1e6;
    // Bytes per output pixel from upscaled photos on this PC: smooth, so they compress
    // better than camera photos of the same size.
    let (write_s, bytes_per_px) = match plan.choices.format {
        Format::Avif => (0.11, 0.03),
        Format::Png => (0.08, 1.0),
        Format::Webp => (0.05, 0.04),
        Format::Jpeg => (0.02, 0.1),
    };
    let ai = if !plan.ai() {
        0.0
    } else if plan.mixed().is_some() {
        // Both models, one after the other.
        2.0 + if plan.ai_engine == Some(AiEngine::Span(Provider::DirectMl)) { 1.12 } else { 1.09 } * src_mp
    } else {
        match (plan.ai_engine, plan.sharp()) {
            (Some(AiEngine::Span(Provider::DirectMl)), false) => 1.0 + 0.12 * src_mp,
            (_, false) => 1.0 + 0.09 * src_mp,
            (_, true) => 1.0 + 1.0 * src_mp,
        }
    };
    let faces = if plan.choices.faces.is_some() { 0.6 } else { 0.0 };
    let seconds = 0.3 + ai + faces + write_s * out_mp;
    Estimate { bytes: (bytes_per_px * out_mp * 1e6) as u64, time: Duration::from_secs_f64(seconds) }
}

// ---------------------------------------------------------------------------------------
// Packet-Quantile Stratified GOP Size Estimator & Live Rolling FPS ETA

/// Duration threshold (20 minutes) switching from K=3 to K=5 quantile GOP samples.
pub const LONG_VIDEO_THRESHOLD_SECS: f64 = 1200.0;
/// Number of frames encoded per quantile GOP slice during fast stratified probing.
pub const PROBE_SLICE_FRAMES: u32 = 48;
/// Lower clamp for log-log OLS slope `b_hat` in `ln(Y_hat) = a_hat + b_hat * ln(S)`.
pub const OLS_SLOPE_MIN: f64 = 0.2;
/// Upper clamp for log-log OLS slope `b_hat` in `ln(Y_hat) = a_hat + b_hat * ln(S)`.
pub const OLS_SLOPE_MAX: f64 = 1.3;

/// One keyframe-delimited GOP slice measured from packet headers (`ffprobe -show_packets`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GopSlice {
    pub start_sec: f64,
    pub duration_sec: f64,
    pub bytes: u64,
    pub bytes_per_sec: f64,
    pub frames: u32,
}

#[derive(Debug, Clone, Copy)]
struct PacketRow {
    pts: f64,
    size: u64,
    keyframe: bool,
}

/// Parses CSV lines from:
/// `ffprobe -v error -select_streams v:0 -show_packets -show_entries packet=pts_time,size,flags -of csv=p=0`
/// into keyframe-delimited [`GopSlice`] segments, optionally clipped to `[trim_start, trim_end]`.
pub fn parse_packet_gops(csv: &str, trim_start: Option<f64>, trim_end: Option<f64>) -> Vec<GopSlice> {
    let mut packets: Vec<PacketRow> = Vec::new();
    for line in csv.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut cols = trimmed.split(',');
        let Some(pts_s) = cols.next().map(str::trim) else { continue };
        let Some(size_s) = cols.next().map(str::trim) else { continue };
        let flags_s = cols.next().map(str::trim).unwrap_or("");
        let Ok(pts) = pts_s.parse::<f64>() else { continue };
        let Ok(size) = size_s.parse::<u64>() else { continue };
        if !pts.is_finite() {
            continue;
        }
        packets.push(PacketRow { pts, size, keyframe: flags_s.contains('K') });
    }
    if packets.is_empty() {
        return Vec::new();
    }
    // Sort by presentation timestamp so B-frame DTS ordering never breaks GOP boundaries.
    packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));

    // Estimate nominal per-frame duration for sizing the trailing GOP.
    let mut positive_deltas: Vec<f64> = packets
        .windows(2)
        .map(|w| w[1].pts - w[0].pts)
        .filter(|&d| d.is_finite() && d > 1e-5 && d < 1.0)
        .collect();
    let frame_dt = if positive_deltas.is_empty() {
        1.0 / 30.0
    } else {
        positive_deltas.sort_by(f64::total_cmp);
        positive_deltas[positive_deltas.len() / 2]
    };

    // Group into keyframe-delimited GOPs.
    let mut raw_groups: Vec<(f64, f64, u64, u32)> = Vec::new(); // (start_pts, last_pts, bytes, frames)
    for pkt in packets {
        let start_new = raw_groups.is_empty() || pkt.keyframe;
        if start_new {
            raw_groups.push((pkt.pts, pkt.pts, pkt.size, 1));
        } else if let Some(last) = raw_groups.last_mut() {
            last.1 = last.1.max(pkt.pts);
            last.2 = last.2.saturating_add(pkt.size);
            last.3 = last.3.saturating_add(1);
        }
    }

    let mut gops = Vec::with_capacity(raw_groups.len());
    for i in 0..raw_groups.len() {
        let (start, last_pts, bytes, frames) = raw_groups[i];
        let end = if let Some(&(next_start, _, _, _)) = raw_groups.get(i + 1) {
            if next_start > start { next_start } else { last_pts + frame_dt }
        } else {
            (last_pts - start).max(0.0) + start + frame_dt
        };
        let duration = (end - start).max(frame_dt);
        if duration <= 0.0 || !duration.is_finite() {
            continue;
        }
        let rate = bytes as f64 / duration;
        gops.push(GopSlice { start_sec: start, duration_sec: duration, bytes, bytes_per_sec: rate, frames });
    }

    // Apply optional trim window, clipping boundary GOPs proportionally.
    let t0 = trim_start.filter(|t| t.is_finite() && *t > 0.0);
    let t1 = trim_end.filter(|t| t.is_finite() && *t >= 0.0);
    if t0.is_none() && t1.is_none() {
        return gops;
    }
    let lo = t0.unwrap_or(f64::NEG_INFINITY);
    let hi = t1.unwrap_or(f64::INFINITY);
    if hi <= lo {
        return Vec::new();
    }
    let mut clipped = Vec::with_capacity(gops.len());
    for g in gops {
        let g_end = g.start_sec + g.duration_sec;
        let overlap_start = g.start_sec.max(lo);
        let overlap_end = g_end.min(hi);
        let overlap_dur = overlap_end - overlap_start;
        if overlap_dur <= 1e-4 {
            continue;
        }
        let frac = (overlap_dur / g.duration_sec).clamp(0.0, 1.0);
        let bytes = (g.bytes as f64 * frac).round() as u64;
        let frames = ((f64::from(g.frames) * frac).round() as u32).max(1);
        clipped.push(GopSlice {
            start_sec: overlap_start,
            duration_sec: overlap_dur,
            bytes,
            bytes_per_sec: g.bytes_per_sec,
            frames,
        });
    }
    clipped
}

/// Scans keyframe-delimited GOP bitrates in `< 60 ms` using packet headers only (no decoding).
pub fn scan_gop_rates(ffprobe: &Path, input: &Path, trim_start: Option<f64>, trim_end: Option<f64>) -> Result<Vec<GopSlice>> {
    let out = crate::tools::command(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts_time,size,flags",
            "-of",
            "csv=p=0",
        ])
        .arg(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("running ffprobe packet scan on {}", input.display()))?;
    if !out.status.success() {
        bail!("ffprobe packet scan failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(parse_packet_gops(&String::from_utf8_lossy(&out.stdout), trim_start, trim_end))
}

/// Selects stratified interior GOPs by compressed byte-rate quantiles:
/// - `K = 3` at `[16.7%, 50.0%, 83.3%]` for videos `<= 20 min`
/// - `K = 5` at `[10%, 30%, 50%, 70%, 90%]` for videos `> 20 min`
pub fn select_quantile_gops(gops: &[GopSlice], total_duration_sec: f64) -> Vec<GopSlice> {
    if gops.is_empty() {
        return Vec::new();
    }
    const Q3: &[f64] = &[1.0 / 6.0, 0.5, 5.0 / 6.0];
    const Q5: &[f64] = &[0.10, 0.30, 0.50, 0.70, 0.90];
    let quantiles = if total_duration_sec > LONG_VIDEO_THRESHOLD_SECS { Q5 } else { Q3 };
    let k = quantiles.len();

    // Exclude leading and trailing boundary GOPs when enough interior GOPs exist.
    let pool: &[GopSlice] = if gops.len() >= k + 2 { &gops[1..gops.len() - 1] } else { gops };
    let mut ranked: Vec<GopSlice> = pool.iter().copied().filter(|g| g.bytes_per_sec.is_finite() && g.bytes_per_sec > 0.0).collect();
    if ranked.is_empty() {
        ranked = pool.to_vec();
    }
    ranked.sort_by(|a, b| a.bytes_per_sec.total_cmp(&b.bytes_per_sec).then_with(|| a.start_sec.total_cmp(&b.start_sec)));
    if ranked.len() <= k {
        return ranked;
    }

    let n = ranked.len();
    let mut used = vec![false; n];
    let mut chosen = Vec::with_capacity(k);
    for &q in quantiles {
        let target = ((q * (n - 1) as f64).round() as usize).min(n - 1);
        let idx = if !used[target] {
            target
        } else {
            (0..n).filter(|&i| !used[i]).min_by_key(|&i| i.abs_diff(target)).unwrap_or(target)
        };
        used[idx] = true;
        chosen.push(ranked[idx]);
    }
    chosen
}

fn median_f64(vals: &mut [f64]) -> f64 {
    vals.sort_by(f64::total_cmp);
    let mid = vals.len() / 2;
    if vals.len().is_multiple_of(2) {
        0.5 * (vals[mid - 1] + vals[mid])
    } else {
        vals[mid]
    }
}

/// Fits a clamped log-log OLS model `ln(Y_hat) = a_hat + b_hat * ln(S)` from `(S_i, Y_i)`
/// source/output byte-rate pairs, clamping slope `b_hat` to `[0.2, 1.3]` and falling back to
/// the linear median ratio (`b = 1.0`, `a = ln(median(Y/S))`) if the sample set is degenerate.
pub fn fit_log_ols(samples: &[(f64, f64)]) -> (f64, f64) {
    let valid: Vec<(f64, f64)> = samples
        .iter()
        .copied()
        .filter(|&(s, y)| s.is_finite() && y.is_finite() && s > 0.0 && y > 0.0)
        .collect();
    if valid.is_empty() {
        return (0.0, 1.0);
    }
    let median_fallback = || {
        let mut ratios: Vec<f64> = valid.iter().map(|&(s, y)| y / s).collect();
        let med = median_f64(&mut ratios).max(1e-9);
        (med.ln(), 1.0)
    };
    if valid.len() < 2 {
        return median_fallback();
    }
    let n = valid.len() as f64;
    let xs: Vec<f64> = valid.iter().map(|&(s, _)| s.ln()).collect();
    let zs: Vec<f64> = valid.iter().map(|&(_, y)| y.ln()).collect();
    let x_bar = xs.iter().sum::<f64>() / n;
    let z_bar = zs.iter().sum::<f64>() / n;
    let var_x: f64 = xs.iter().map(|&x| (x - x_bar).powi(2)).sum();
    if !var_x.is_finite() || var_x <= 1e-12 {
        return median_fallback();
    }
    let cov_xz: f64 = xs.iter().zip(&zs).map(|(&x, &z)| (x - x_bar) * (z - z_bar)).sum();
    let raw_b = cov_xz / var_x;
    if !raw_b.is_finite() {
        return median_fallback();
    }
    let b = raw_b.clamp(OLS_SLOPE_MIN, OLS_SLOPE_MAX);
    let a = z_bar - b * x_bar;
    if !a.is_finite() {
        return median_fallback();
    }
    (a, b)
}

/// Predicts total encoded video bytes across all GOPs from log-log OLS parameters `(a, b)`.
pub fn predict_total_bytes(gops: &[GopSlice], a: f64, b: f64) -> u64 {
    let total: f64 = gops
        .iter()
        .filter(|g| g.bytes_per_sec > 0.0 && g.duration_sec > 0.0 && g.bytes_per_sec.is_finite() && g.duration_sec.is_finite())
        .map(|g| (a + b * g.bytes_per_sec.ln()).exp() * g.duration_sec)
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum();
    total.round().max(0.0) as u64
}

/// Encodes `frames` video frames starting at `start_sec` (fast keyframe seek `-ss` before `-i`)
/// using `plan`'s scaling filter and encoder settings (with optional NVENC CQ override), returning
/// `(encoded_bytes, elapsed_wall_time)`.
fn probe_slice_encode(tools: &Tools, plan: &Plan, start_sec: f64, frames: u32, cq_override: Option<u8>, out_path: Option<&Path>) -> Result<(u64, Duration)> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error"]);
    if plan.engine == Engine::Nvidia {
        if plan.gpu_decode {
            cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
        } else {
            cmd.args(["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]);
        }
    }
    if start_sec > 0.0 {
        cmd.args(["-ss", &format!("{start_sec:.3}")]);
    }
    cmd.arg("-i").arg(&plan.input);
    cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-frames:v", &frames.to_string(), "-vf", &plan.filter()]);
    let enc = if plan.engine == Engine::Nvidia {
        if let Some(cq) = cq_override {
            plan.clone().with_cq_override(cq).encoder_args()
        } else {
            plan.encoder_args()
        }
    } else {
        let mut a = plan.encoder_args();
        if let Some(cq) = cq_override {
            override_cq_arg(&mut a, cq);
        }
        a
    };
    cmd.args(&enc);
    match out_path {
        Some(path) => {
            cmd.arg(path);
        }
        None => {
            cmd.args(["-f", "matroska", "pipe:1"]);
        }
    }
    let t0 = Instant::now();
    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().context("running FFmpeg slice probe")?;
    let elapsed = t0.elapsed();
    if !out.status.success() {
        bail!("FFmpeg slice probe failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let bytes = match out_path {
        Some(path) => std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        None => out.stdout.len() as u64,
    };
    Ok((bytes, elapsed))
}

fn override_cq_arg(args: &mut [String], cq: u8) {
    if let Some(pos) = args.iter().position(|a| a == "-cq" || a == "-crf")
        && let Some(slot) = args.get_mut(pos + 1)
    {
        *slot = cq.to_string();
    }
}

/// Runs a packet-quantile stratified probe (`K=3` for `<= 20 min`, `K=5` for `> 20 min`) using
/// fast keyframe-seek (`-ss` before `-i`) 48-frame encodes and log-log OLS regression to predict
/// total output size and encode duration.
pub fn estimate_stratified(tools: &Tools, plan: &Plan, cancel: &Cancel) -> Result<Estimate> {
    cancel.check()?;
    if plan.choices.codec.for_editing() {
        return estimate(plan).context("video duration is unknown");
    }
    let plan = &plan.with_table()?;
    let gops = scan_gop_rates(&tools.ffprobe, &plan.input, plan.choices.trim_start, plan.choices.trim_end)?;
    if gops.is_empty() {
        return estimate(plan).context("no video packets found for stratified estimate");
    }
    let gop_duration: f64 = gops.iter().map(|g| g.duration_sec).sum();
    let total_duration = plan.trimmed_duration().filter(|&d| d > 0.0).unwrap_or(gop_duration);
    let selected = select_quantile_gops(&gops, total_duration);
    if selected.is_empty() {
        return estimate(plan).context("no quantile GOPs selected");
    }

    let src_fps = if plan.media.video.fps > 0.0 { plan.media.video.fps } else { 30.0 };
    let out_fps = src_fps * plan.frames_per_frame();
    let mut samples: Vec<(f64, f64)> = Vec::with_capacity(selected.len());
    let mut total_probed_frames = 0u64;
    let mut total_encode_secs = 0.0_f64;

    for gop in &selected {
        cancel.check()?;
        let slice_frames = PROBE_SLICE_FRAMES.min(gop.frames.max(12));
        let (encoded_bytes, elapsed) = probe_slice_encode(tools, plan, gop.start_sec, slice_frames, None, None)?;
        if encoded_bytes > 0 {
            let slice_dur = f64::from(slice_frames) / out_fps.max(1.0);
            let out_rate = encoded_bytes as f64 / slice_dur;
            samples.push((gop.bytes_per_sec, out_rate));
            total_probed_frames += u64::from(slice_frames);
            total_encode_secs += elapsed.as_secs_f64();
        }
    }
    if samples.is_empty() {
        return estimate(plan).context("stratified probe produced no valid samples");
    }

    let (a, b) = fit_log_ols(&samples);
    let video_bytes = predict_total_bytes(&gops, a, b);
    let audio_bytes = ((0..plan.media.audio.len()).map(|i| audio_bps(plan, i)).sum::<f64>() / 8.0 * total_duration).round() as u64;
    let bytes = video_bytes.saturating_add(audio_bytes);

    let analytical = estimate(plan);
    let total_frames = plan.out_frames().map(|f| f as f64).unwrap_or(total_duration * out_fps).max(1.0);
    let time = if total_probed_frames > 0 && total_encode_secs > 1e-3 && plan.choices.method == Method::Fast {
        let probed_fps = total_probed_frames as f64 / total_encode_secs;
        let est = Duration::from_secs_f64(total_frames / probed_fps.max(0.1));
        if plan.choices.smooth { est + crate::smooth::time(plan) } else { est }
    } else {
        analytical.map_or_else(|| Duration::from_secs_f64(total_duration), |e| e.time)
    };
    Ok(Estimate { bytes, time })
}

/// Blends an initial static/probed FPS prior with an exponentially weighted moving average of
/// live measured encoding FPS during warm-up, yielding steady, non-jittery ETAs.
#[derive(Debug, Clone)]
pub struct RollingEta {
    prior_fps: f64,
    ewma_fps: Option<f64>,
    alpha: f64,
    warmup_frames: u64,
    last_frames: u64,
    last_elapsed: Duration,
}

impl RollingEta {
    /// Creates a rolling ETA tracker from a static or probed FPS prior.
    pub fn new(prior_fps: f64) -> Self {
        Self::with_params(prior_fps, 0.25, 120)
    }

    /// Creates a rolling ETA tracker with explicit EWMA smoothing `alpha` and `warmup_frames`.
    pub fn with_params(prior_fps: f64, alpha: f64, warmup_frames: u64) -> Self {
        Self {
            prior_fps: if prior_fps.is_finite() && prior_fps > 0.0 { prior_fps } else { 0.0 },
            ewma_fps: None,
            alpha: alpha.clamp(0.05, 0.95),
            warmup_frames: warmup_frames.max(1),
            last_frames: 0,
            last_elapsed: Duration::ZERO,
        }
    }

    /// Records a new `(done_frames, elapsed)` measurement into the EWMA live FPS estimator.
    pub fn update(&mut self, done_frames: u64, elapsed: Duration) {
        if done_frames == 0 || elapsed.is_zero() {
            return;
        }
        let sample_fps = if done_frames > self.last_frames && elapsed > self.last_elapsed {
            let df = (done_frames - self.last_frames) as f64;
            let dt = (elapsed - self.last_elapsed).as_secs_f64();
            if dt > 1e-4 { Some(df / dt) } else { None }
        } else if self.ewma_fps.is_none() {
            let dt = elapsed.as_secs_f64();
            if dt > 1e-4 { Some(done_frames as f64 / dt) } else { None }
        } else {
            None
        };
        if let Some(fps) = sample_fps.filter(|f| f.is_finite() && *f > 0.0) {
            self.ewma_fps = Some(match self.ewma_fps {
                Some(prev) => self.alpha * fps + (1.0 - self.alpha) * prev,
                None => fps,
            });
            self.last_frames = done_frames;
            self.last_elapsed = elapsed;
        }
    }

    /// Returns the blended FPS estimate combining the initial prior and live EWMA FPS.
    pub fn blended_fps(&self, done_frames: u64, elapsed: Duration) -> f64 {
        let live = self.ewma_fps.or_else(|| {
            let dt = elapsed.as_secs_f64();
            (done_frames > 0 && dt > 1e-4).then(|| done_frames as f64 / dt)
        });
        match (self.prior_fps > 0.0, live) {
            (true, Some(live_fps)) => {
                let w = (done_frames as f64 / self.warmup_frames as f64).clamp(0.0, 1.0);
                (1.0 - w) * self.prior_fps + w * live_fps
            }
            (false, Some(live_fps)) => live_fps,
            (true, None) => self.prior_fps,
            (false, None) => 0.0,
        }
    }

    /// Updates live FPS telemetry and returns the estimated remaining duration.
    pub fn eta(&mut self, done_frames: u64, total_frames: u64, elapsed: Duration) -> Option<Duration> {
        if total_frames == 0 {
            return None;
        }
        if done_frames >= total_frames {
            return Some(Duration::ZERO);
        }
        self.update(done_frames, elapsed);
        let fps = self.blended_fps(done_frames, elapsed);
        if !fps.is_finite() || fps <= 0.0 {
            return None;
        }
        let remaining = (total_frames - done_frames) as f64;
        Some(Duration::from_secs_f64(remaining / fps))
    }
}

// ---------------------------------------------------------------------------------------
// Opt-In TargetVmaf 3-Step Interpolated Secant CQ Search

/// Lower bound of NVENC CQ search space for Target VMAF.
pub const VMAF_MIN_CQ: u8 = 18;
/// Upper bound of NVENC CQ search space for Target VMAF.
pub const VMAF_MAX_CQ: u8 = 38;

/// Quality metric backend selected automatically from [`Gpu`] capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricBackend {
    LibvmafCuda,
    Libvmaf,
    Xpsnr,
}

impl MetricBackend {
    pub fn label(self) -> &'static str {
        match self {
            MetricBackend::LibvmafCuda => "libvmaf_cuda",
            MetricBackend::Libvmaf => "libvmaf",
            MetricBackend::Xpsnr => "xpsnr",
        }
    }
}

/// Result of a 3-step interpolated secant Target-VMAF CQ search.
#[derive(Debug, Clone, PartialEq)]
pub struct VmafSearchResult {
    pub cq: u8,
    pub achieved_score: f64,
    pub target_vmaf: u8,
    pub backend: MetricBackend,
    pub probes: Vec<(u8, f64)>,
}

/// Picks the fastest quality metric backend supported by this FFmpeg/GPU build.
pub fn select_metric_backend(gpu: &Gpu) -> Option<MetricBackend> {
    if gpu.libvmaf_cuda {
        Some(MetricBackend::LibvmafCuda)
    } else if gpu.libvmaf {
        Some(MetricBackend::Libvmaf)
    } else if gpu.xpsnr {
        Some(MetricBackend::Xpsnr)
    } else {
        None
    }
}

/// Builds the FFmpeg `-filter_complex` string for comparing `[0:v]` (distorted) against `[1:v]`
/// (reference). For `xpsnr`, explicitly inserts `format=yuv420p10le` on BOTH streams to avoid
/// FFmpeg's 10-bit vertical-video `< 5 dB` bug.
pub fn metric_filtergraph(backend: MetricBackend, threads: usize) -> String {
    match backend {
        MetricBackend::LibvmafCuda => {
            "[0:v]format=nv12,hwupload_cuda[dist];[1:v]format=nv12,hwupload_cuda[ref];[dist][ref]libvmaf_cuda=pool=harmonic_mean".into()
        }
        MetricBackend::Libvmaf => {
            format!("[0:v]format=yuv420p[dist];[1:v]format=yuv420p[ref];[dist][ref]libvmaf=n_threads={}:pool=harmonic_mean", threads.max(1))
        }
        MetricBackend::Xpsnr => {
            "[0:v]format=yuv420p10le[dist];[1:v]format=yuv420p10le[ref];[dist][ref]xpsnr".into()
        }
    }
}

/// Parses a VMAF (or XPSNR-approximated VMAF) score from FFmpeg metric stderr output.
pub fn parse_metric_score(backend: MetricBackend, stderr: &str) -> Option<f64> {
    match backend {
        MetricBackend::LibvmafCuda | MetricBackend::Libvmaf => {
            for line in stderr.lines().rev() {
                if let Some((_, rest)) = line.split_once("VMAF score:")
                    && let Some(token) = rest.split_whitespace().next()
                    && let Ok(v) = token.parse::<f64>()
                    && v.is_finite()
                {
                    return Some(v.clamp(0.0, 100.0));
                }
            }
            None
        }
        MetricBackend::Xpsnr => {
            // FFmpeg xpsnr prints e.g.:
            // `XPSNR  y: 43.2100  u: 47.8000  v: 48.1000  (minimum: 43.2100)`
            for line in stderr.lines().rev() {
                if !line.contains("XPSNR") {
                    continue;
                }
                let find_val = |key: &str| -> Option<f64> {
                    let (_, after) = line.split_once(key)?;
                    let tok = after.split_whitespace().next()?;
                    if tok.eq_ignore_ascii_case("inf") {
                        return Some(60.0);
                    }
                    tok.trim_end_matches([',', ')']).parse::<f64>().ok().filter(|v| v.is_finite())
                };
                if let (Some(y), Some(u), Some(v)) = (find_val("y:"), find_val("u:"), find_val("v:")) {
                    let weighted_db = (6.0 * y + u + v) / 8.0;
                    // Monotonic perceptual mapping: ~38 dB -> 85, ~42 dB -> 95, ~44 dB -> 100.
                    let approx_vmaf = (50.0 + (weighted_db - 24.0) * 2.5).clamp(0.0, 100.0);
                    return Some(approx_vmaf);
                }
            }
            None
        }
    }
}

/// Pure interpolated secant step predicting the next NVENC CQ in `[min_cq..=max_cq]` to reach
/// `target` VMAF from two `(cq, score)` probes `p0` and `p1`.
pub fn secant_next_cq(p0: (u8, f64), p1: (u8, f64), target: f64, min_cq: u8, max_cq: u8) -> u8 {
    let (lo, hi) = if min_cq <= max_cq { (min_cq, max_cq) } else { (max_cq, min_cq) };
    let (cq0, s0) = p0;
    let (cq1, s1) = p1;
    let dx = f64::from(cq1) - f64::from(cq0);
    let dy = s1 - s0;
    let fallback = || -> u8 {
        if s1 < target {
            cq1.saturating_sub(2).clamp(lo, hi)
        } else if s1 > target {
            cq1.saturating_add(2).clamp(lo, hi)
        } else {
            cq1.clamp(lo, hi)
        }
    };
    if dx.abs() < 1e-6 || dy.abs() < 1e-6 || !dy.is_finite() {
        return fallback();
    }
    let next = f64::from(cq1) + (target - s1) * (dx / dy);
    if !next.is_finite() {
        return fallback();
    }
    let mut rounded = next.clamp(f64::from(lo), f64::from(hi)).round() as u8;
    // Avoid stalling on identical CQ when still noticeably away from target.
    if rounded == cq1 && (s1 - target).abs() > 0.35 {
        rounded = if s1 < target {
            cq1.saturating_sub(1).clamp(lo, hi)
        } else {
            cq1.saturating_add(1).clamp(lo, hi)
        };
    }
    rounded
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static VMAF_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn measure_slice_metric(tools: &Tools, backend: MetricBackend, distorted: &Path, reference: &Path) -> Result<f64> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from).min(16);
    let filter = metric_filtergraph(backend, threads);
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "info"]);
    if backend == MetricBackend::LibvmafCuda {
        cmd.args(["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]);
    }
    cmd.arg("-i").arg(distorted).arg("-i").arg(reference);
    cmd.args(["-filter_complex", &filter, "-f", "null", "-"]);
    let out = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("running FFmpeg metric pass")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!("FFmpeg {} measurement failed: {}", backend.label(), stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("error").trim());
    }
    parse_metric_score(backend, &stderr).with_context(|| format!("could not parse {} score from FFmpeg output", backend.label()))
}

fn render_reference_slice(tools: &Tools, plan: &Plan, start_sec: f64, frames: u32, out_path: &Path) -> Result<()> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error"]);
    if start_sec > 0.0 {
        cmd.args(["-ss", &format!("{start_sec:.3}")]);
    }
    cmd.arg("-i").arg(&plan.input);
    let deint = if plan.choices.deinterlace { "bwdif=mode=send_field," } else { "" };
    let vf = format!(
        "{}{deint}{}scale={}:{}:flags=lanczos,format=yuv420p10le",
        plan.clean_filter(),
        plan.repair_filter(),
        plan.width,
        plan.height
    );
    cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-frames:v", &frames.to_string(), "-vf", &vf, "-c:v", "ffv1", "-level", "3"]);
    cmd.arg(out_path);
    let out = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("rendering VMAF reference slice")?;
    if !out.status.success() {
        bail!("FFmpeg reference slice failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Opt-in 3-step interpolated secant CQ search targeting `target_vmaf` (`pool=harmonic_mean`)
/// over NVENC `CQ [18..=38]`, gracefully selecting `libvmaf_cuda` -> `libvmaf` -> `xpsnr`.
pub fn search_target_vmaf_cq(
    tools: &Tools,
    gpu: &Gpu,
    plan: &Plan,
    target_vmaf: u8,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<VmafSearchResult> {
    TargetVmaf::new(target_vmaf)?;
    cancel.check()?;
    let backend = select_metric_backend(gpu).context("Target VMAF requires FFmpeg with libvmaf_cuda, libvmaf, or xpsnr")?;
    let plan = &plan.with_table()?;

    let gops = scan_gop_rates(&tools.ffprobe, &plan.input, plan.choices.trim_start, plan.choices.trim_end).unwrap_or_default();
    let total_dur = plan.trimmed_duration().filter(|&d| d > 0.0).unwrap_or_else(|| gops.iter().map(|g| g.duration_sec).sum());
    let sample_starts: Vec<f64> = if !gops.is_empty() {
        select_quantile_gops(&gops, total_dur).into_iter().take(3).map(|g| g.start_sec).collect()
    } else {
        let base = plan.choices.trim_start.unwrap_or(0.0).max(0.0);
        let span = total_dur.max(1.0);
        vec![base + span * 0.2, base + span * 0.5, base + span * 0.8]
    };

    let seq = VMAF_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = TempDirGuard(std::env::temp_dir().join(format!("officina-vmaf-{}-{seq}", std::process::id())));
    std::fs::create_dir_all(&dir.0).context("creating temporary directory for VMAF search")?;

    // Render reference slices once so all 3 secant steps compare against identical frames.
    report(Progress { stage: format!("Target VMAF · preparing references ({})", backend.label()), fraction: Some(0.05), ..Progress::default() });
    let mut refs: Vec<(f64, PathBuf)> = Vec::with_capacity(sample_starts.len());
    for (idx, &start_sec) in sample_starts.iter().enumerate() {
        cancel.check()?;
        let ref_path = dir.0.join(format!("ref-{idx}.mkv"));
        render_reference_slice(tools, plan, start_sec, PROBE_SLICE_FRAMES, &ref_path)?;
        refs.push((start_sec, ref_path));
    }

    let mut eval_cq = |step: usize, cq: u8| -> Result<f64> {
        report(Progress {
            stage: format!("Target VMAF {} · step {step}/3 (CQ {cq}, {})", target_vmaf, backend.label()),
            fraction: Some(0.15 + 0.25 * step as f32),
            ..Progress::default()
        });
        let mut scores = Vec::with_capacity(refs.len());
        for (idx, (start_sec, ref_path)) in refs.iter().enumerate() {
            cancel.check()?;
            let dist_path = dir.0.join(format!("dist-cq{cq}-{idx}.mkv"));
            let _ = probe_slice_encode(tools, plan, *start_sec, PROBE_SLICE_FRAMES, Some(cq), Some(&dist_path))?;
            let score = measure_slice_metric(tools, backend, &dist_path, ref_path)?;
            let _ = std::fs::remove_file(&dist_path);
            scores.push(score);
        }
        // Harmonic mean across slices emphasizes the hardest scene.
        let denom: f64 = scores.iter().map(|&s| 1.0 / s.max(1.0)).sum();
        Ok(scores.len() as f64 / denom.max(1e-9))
    };

    let target = f64::from(target_vmaf);
    let mut probes: Vec<(u8, f64)> = Vec::with_capacity(3);

    // Step 1: initial CQ guess from preset fallback.
    let fallback_q = QualityTarget::TargetVmaf(TargetVmaf { score: target_vmaf }).preset_fallback();
    let cq0 = nvenc_cq(plan.choices.codec, fallback_q).clamp(VMAF_MIN_CQ, VMAF_MAX_CQ);
    let s0 = eval_cq(1, cq0)?;
    probes.push((cq0, s0));

    // Step 2: bracket point unless already within 0.3 VMAF.
    if (s0 - target).abs() > 0.3 {
        let cq1 = if s0 < target {
            cq0.saturating_sub(6).clamp(VMAF_MIN_CQ, VMAF_MAX_CQ)
        } else {
            cq0.saturating_add(6).clamp(VMAF_MIN_CQ, VMAF_MAX_CQ)
        };
        let cq1 = if cq1 == cq0 {
            if cq0 > VMAF_MIN_CQ { cq0 - 1 } else { cq0 + 1 }
        } else {
            cq1
        };
        let s1 = eval_cq(2, cq1)?;
        probes.push((cq1, s1));

        // Step 3: interpolated secant step.
        if (s1 - target).abs() > 0.3 {
            let cq2 = secant_next_cq((cq0, s0), (cq1, s1), target, VMAF_MIN_CQ, VMAF_MAX_CQ);
            if cq2 != cq0 && cq2 != cq1 {
                let s2 = eval_cq(3, cq2)?;
                probes.push((cq2, s2));
            }
        }
    }

    // Prefer the highest CQ (smallest file) meeting `target - 0.25`, else the closest score.
    let best = probes
        .iter()
        .copied()
        .filter(|&(_, score)| score >= target - 0.25)
        .max_by_key(|&(cq, _)| cq)
        .unwrap_or_else(|| {
            probes
                .iter()
                .copied()
                .min_by(|a, b| (a.1 - target).abs().total_cmp(&(b.1 - target).abs()))
                .expect("at least one VMAF probe")
        });

    Ok(VmafSearchResult {
        cq: best.0,
        achieved_score: best.1,
        target_vmaf,
        backend,
        probes,
    })
}

/// Applies a [`VmafSearchResult`]'s exact NVENC CQ to `plan` via `plan.cq_override`.
pub fn apply_vmaf_cq(plan: &mut Plan, result: &VmafSearchResult) {
    plan.cq_override = Some(result.cq.clamp(VMAF_MIN_CQ, VMAF_MAX_CQ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_counts_at_its_own_rate_when_copied_and_at_aac_rates_when_reencoded() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Container, Offer};
        // The fixture has DTS 5.1 at 1509 kb/s and AAC stereo with no rate given.
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let plan = |container| o.plan(&crate::options::Choices { container, ..o.recommended }, "o.mkv".into()).unwrap();
        let mkv = plan(Container::Mkv);
        assert_eq!((audio_bps(&mkv, 0), audio_bps(&mkv, 1)), (1_509_000.0, 256_000.0));
        // MP4 can't hold DTS: it becomes 640 kb/s AAC, and the arguments say the same.
        let mp4 = plan(Container::Mp4);
        assert_eq!(audio_bps(&mp4, 0), 640_000.0);
        assert!(mp4.fast_args(std::path::Path::new("o.mp4")).join(" ").contains("-c:a:0 aac -b:a:0 640k"));
    }

    #[test]
    fn a_12_megapixel_photo_takes_seconds() {
        let json = br#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","width":4000,"height":3000,"pix_fmt":"yuvj420p"}],"format":{"format_name":"image2"}}"#;
        let media = crate::media::Media::parse(json).unwrap();
        let o = crate::picture::Offer::new(&media, Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        let e = picture(&o.plan(&o.recommended, "x.jpg".into()).unwrap());
        // Sharp, 2x to 8000 × 6000 JPEG: 13.0 s measured; about 5 MB.
        assert!((10.0..15.0).contains(&e.time.as_secs_f64()), "{e:?}");
        assert!((3_000_000..8_000_000).contains(&e.bytes), "{e:?}");
    }

    #[test]
    fn the_4k_figures_come_back_for_4k_60fps() {
        let (fps, mbps) = nvenc_4k(Codec::Av1, Quality::High);
        assert!(fps > 0.0 && mbps > 0.0);
        // 1 hour of 4K60 at 28 Mbit/s is about 12.6 GB.
        let gb = mbps * 1e6 / 8.0 * 3600.0 / 1e9;
        assert!((gb - 12.6).abs() < 0.1, "{gb}");
    }

    #[test]
    fn span2x_estimates_about_2_8x_faster_than_span4x() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer};
        for provider in [Provider::TensorRtRtx, Provider::DirectMl] {
            let engine = Some(AiEngine::Span(provider));
            let o4 = Offer::new(&media(1920, 1080), &rtx(), engine).unwrap().with_span2x_model(false);
            let o2 = Offer::new(&media(1920, 1080), &rtx(), engine).unwrap().with_span2x_model(true);
            let c = Choices { method: Method::Ai, resolution: 2160, sharp: false, ..o4.recommended };
            let t4 = estimate(&o4.plan(&c, "o.mkv".into()).unwrap()).unwrap().time.as_secs_f64();
            let t2 = estimate(&o2.plan(&c, "o.mkv".into()).unwrap()).unwrap().time.as_secs_f64();
            let ratio = t4 / t2;
            assert!((ratio - SPAN2X_SPEEDUP).abs() < 0.05, "{provider:?}: t4={t4:.3}s, t2={t2:.3}s, ratio={ratio:.3}");
        }
    }

    #[test]
    fn trimmed_plan_scales_size_and_time_estimates() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer};
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let full = estimate(&o.plan(&o.recommended, "o.mkv".into()).unwrap()).unwrap();
        let half_choices = Choices { trim_start: Some(2.5), trim_end: Some(7.5), ..o.recommended };
        let half = estimate(&o.plan(&half_choices, "o.mkv".into()).unwrap()).unwrap();
        let size_ratio = half.bytes as f64 / full.bytes as f64;
        let time_ratio = half.time.as_secs_f64() / full.time.as_secs_f64();
        assert!((size_ratio - 0.5).abs() < 0.02, "size_ratio={size_ratio:.3}");
        assert!((time_ratio - 0.5).abs() < 0.02, "time_ratio={time_ratio:.3}");
    }

    #[test]
    fn formats_for_editing_are_said_to_be_as_large_as_they_are() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer};
        let gpu = crate::gpu::Gpu { editing: Codec::EDITING.to_vec(), ..rtx() };
        let o = Offer::new(&media(1920, 1080), &gpu, None).unwrap();
        let e = |codec| estimate(&o.plan(&Choices { codec, ..o.recommended }, "o".into()).unwrap()).unwrap();
        let (av1, pro, dnx) = (e(Codec::Av1), e(Codec::ProRes), e(Codec::DnxHr));
        // 10 s of 4K at 23.976 fps: Avid says 699 Mbit/s for DNxHR HQX.
        assert!((850e6..900e6).contains(&(dnx.bytes as f64)), "{dnx:?}");
        assert!(pro.bytes == dnx.bytes && pro.bytes > 10 * av1.bytes && pro.time < dnx.time, "{av1:?} {pro:?}");
    }

    #[test]
    fn parse_packet_gops_groups_keyframes_handles_bframes_and_trims() {
        // 3 GOPs of 2.0 s each (4 packets at 0.5 s spacing per GOP), with B-frame out-of-order PTS in GOP 1.
        let csv = "\
0.000,100000,K__
1.000,20000,___
0.500,30000,___
1.500,50000,___
2.000,200000,K__
2.500,100000,___
3.000,100000,___
3.500,100000,___
4.000,50000,K__
4.500,25000,___
5.000,25000,___
5.500,20000,___
N/A,1234,___
";
        let gops = parse_packet_gops(csv, None, None);
        assert_eq!(gops.len(), 3);
        assert!((gops[0].start_sec - 0.0).abs() < 1e-6);
        assert!((gops[0].duration_sec - 2.0).abs() < 1e-6);
        assert_eq!(gops[0].bytes, 200_000);
        assert!((gops[0].bytes_per_sec - 100_000.0).abs() < 1e-3);
        assert_eq!(gops[0].frames, 4);

        assert!((gops[1].start_sec - 2.0).abs() < 1e-6);
        assert!((gops[1].duration_sec - 2.0).abs() < 1e-6);
        assert_eq!(gops[1].bytes, 500_000);
        assert!((gops[1].bytes_per_sec - 250_000.0).abs() < 1e-3);

        assert!((gops[2].start_sec - 4.0).abs() < 1e-6);
        assert!((gops[2].duration_sec - 2.0).abs() < 1e-6);
        assert_eq!(gops[2].bytes, 120_000);
        assert!((gops[2].bytes_per_sec - 60_000.0).abs() < 1e-3);

        // Trim window [1.0, 5.0] clips GOP 0 and GOP 2 in half while keeping GOP 1 intact.
        let trimmed = parse_packet_gops(csv, Some(1.0), Some(5.0));
        assert_eq!(trimmed.len(), 3);
        let total_dur: f64 = trimmed.iter().map(|g| g.duration_sec).sum();
        assert!((total_dur - 4.0).abs() < 1e-6, "total_dur={total_dur}");
        assert_eq!(trimmed[0].bytes, 100_000);
        assert_eq!(trimmed[1].bytes, 500_000);
        assert_eq!(trimmed[2].bytes, 60_000);
    }

    #[test]
    fn select_quantile_gops_picks_k3_under_20min_and_k5_over_20min() {
        // 12 GOPs with distinct byte rates (0 and 11 are extreme boundary GOPs that should be excluded).
        let mut gops = Vec::new();
        for i in 0..12 {
            let rate = if i == 0 {
                10.0
            } else if i == 11 {
                99_999_999.0
            } else {
                f64::from(i) * 100_000.0
            };
            gops.push(GopSlice {
                start_sec: f64::from(i) * 2.0,
                duration_sec: 2.0,
                bytes: (rate * 2.0) as u64,
                bytes_per_sec: rate,
                frames: 48,
            });
        }
        let short = select_quantile_gops(&gops, 600.0);
        assert_eq!(short.len(), 3);
        assert!(short.iter().all(|g| g.start_sec > 0.0 && g.start_sec < 22.0), "interior GOPs only: {short:?}");
        assert!(short[0].bytes_per_sec < short[1].bytes_per_sec && short[1].bytes_per_sec < short[2].bytes_per_sec);

        let long = select_quantile_gops(&gops, 1800.0);
        assert_eq!(long.len(), 5);
        assert!(long.iter().all(|g| g.start_sec > 0.0 && g.start_sec < 22.0), "interior GOPs only: {long:?}");
        for w in long.windows(2) {
            assert!(w[0].bytes_per_sec < w[1].bytes_per_sec);
        }
    }

    #[test]
    fn fit_log_ols_and_predict_total_bytes_accuracy_and_clamping() {
        // Synthetic power-law curve: Y = 4.2 * S^0.78 (realistic 1080p -> 4K bitrate relationship).
        let true_a = 4.2_f64.ln();
        let true_b = 0.78_f64;
        let gops: Vec<GopSlice> = (1..=30)
            .map(|i| {
                let s = 200_000.0 * (1.0 + 0.35 * f64::from(i));
                let dur = 2.0;
                GopSlice { start_sec: f64::from(i - 1) * dur, duration_sec: dur, bytes: (s * dur) as u64, bytes_per_sec: s, frames: 48 }
            })
            .collect();
        let true_total: f64 = gops.iter().map(|g| (true_a + true_b * g.bytes_per_sec.ln()).exp() * g.duration_sec).sum();

        let selected = select_quantile_gops(&gops, 60.0);
        let samples: Vec<(f64, f64)> = selected
            .iter()
            .enumerate()
            .map(|(k, g)| {
                // Inject ±1.5% realistic noise on each probe.
                let noise = [0.985, 1.012, 0.994][k % 3];
                let y = (true_a + true_b * g.bytes_per_sec.ln()).exp() * noise;
                (g.bytes_per_sec, y)
            })
            .collect();
        let (a, b) = fit_log_ols(&samples);
        assert!((OLS_SLOPE_MIN..=OLS_SLOPE_MAX).contains(&b), "b={b}");
        let predicted = predict_total_bytes(&gops, a, b) as f64;
        let rel_err = (predicted - true_total).abs() / true_total;
        assert!(rel_err < 0.05, "predicted={predicted:.0}, true={true_total:.0}, rel_err={rel_err:.4}");

        // Slope clamping: extreme steep or flat slopes clamp to [0.2, 1.3].
        let (_, b_hi) = fit_log_ols(&[(100.0, 100.0), (200.0, 1000.0)]);
        assert!((b_hi - OLS_SLOPE_MAX).abs() < 1e-9, "b_hi={b_hi}");
        let (_, b_lo) = fit_log_ols(&[(100.0, 1000.0), (1000.0, 500.0)]);
        assert!((b_lo - OLS_SLOPE_MIN).abs() < 1e-9, "b_lo={b_lo}");

        // Degenerate constant S falls back to linear median ratio (b = 1.0).
        let (a_deg, b_deg) = fit_log_ols(&[(500.0, 1000.0), (500.0, 1500.0), (500.0, 2000.0)]);
        assert!((b_deg - 1.0).abs() < 1e-9);
        assert!((a_deg.exp() - 3.0).abs() < 1e-9, "median ratio should be 3.0, got {}", a_deg.exp());
    }

    #[test]
    fn secant_next_cq_converges_and_clamps_to_bounds() {
        // Realistic monotonic VMAF curve: score(cq) = 100.0 - 0.03 * (cq - 16)^2.
        let score_at = |cq: u8| 100.0 - 0.03 * (f64::from(cq) - 16.0).powi(2);
        let target = 95.0; // exact root near cq ≈ 28.9
        let p0 = (28u8, score_at(28)); // 95.68
        let p1 = (34u8, score_at(34)); // 90.28
        let cq2 = secant_next_cq(p0, p1, target, VMAF_MIN_CQ, VMAF_MAX_CQ);
        assert!((28..=30).contains(&cq2), "expected CQ near 29, got {cq2}");
        assert!((score_at(cq2) - target).abs() < 0.7, "score_at({cq2})={:.2}", score_at(cq2));

        // Bounds clamping at lower and upper limits [18..=38].
        let too_low = secant_next_cq((24, 82.0), (28, 78.0), 99.0, VMAF_MIN_CQ, VMAF_MAX_CQ);
        assert_eq!(too_low, VMAF_MIN_CQ);
        let too_high = secant_next_cq((24, 99.5), (28, 99.0), 80.0, VMAF_MIN_CQ, VMAF_MAX_CQ);
        assert_eq!(too_high, VMAF_MAX_CQ);
    }

    #[test]
    fn rolling_eta_blends_prior_with_live_ewma_during_warmup() {
        // Prior is 100 fps, actual live encode runs at 200 fps, warmup over 100 frames.
        let mut tracker = RollingEta::with_params(100.0, 0.5, 100);
        // At frame 0 -> relies purely on prior (1000 frames / 100 fps = 10s).
        let e0 = tracker.eta(0, 1000, Duration::ZERO).unwrap();
        assert!((e0.as_secs_f64() - 10.0).abs() < 0.05, "e0={e0:?}");

        // At frame 50 (0.25s elapsed -> 200 fps live, weight 0.5 -> blended 150 fps -> 950/150 ≈ 6.33s).
        let e1 = tracker.eta(50, 1000, Duration::from_millis(250)).unwrap();
        assert!((e1.as_secs_f64() - (950.0 / 150.0)).abs() < 0.15, "e1={e1:?}");

        // At frame 100 (0.50s elapsed -> weight 1.0 -> full live 200 fps -> 900/200 = 4.5s).
        let e2 = tracker.eta(100, 1000, Duration::from_millis(500)).unwrap();
        assert!((e2.as_secs_f64() - 4.5).abs() < 0.15, "e2={e2:?}");

        // Completed job returns Duration::ZERO.
        assert_eq!(tracker.eta(1000, 1000, Duration::from_secs(5)), Some(Duration::ZERO));
        assert_eq!(tracker.eta(0, 0, Duration::ZERO), None);
    }

    #[test]
    fn xpsnr_filtergraph_guards_both_streams_with_yuv420p10le_and_backend_selection() {
        let xpsnr_fg = metric_filtergraph(MetricBackend::Xpsnr, 8);
        assert_eq!(xpsnr_fg.matches("format=yuv420p10le").count(), 2, "must apply yuv420p10le to both ref and dist: {xpsnr_fg}");
        assert!(xpsnr_fg.contains("[0:v]format=yuv420p10le") && xpsnr_fg.contains("[1:v]format=yuv420p10le"));
        assert!(xpsnr_fg.contains("xpsnr"));

        let vmaf_fg = metric_filtergraph(MetricBackend::Libvmaf, 8);
        assert!(vmaf_fg.contains("libvmaf=n_threads=8:pool=harmonic_mean"), "{vmaf_fg}");

        let cuda_fg = metric_filtergraph(MetricBackend::LibvmafCuda, 8);
        assert!(cuda_fg.contains("libvmaf_cuda=pool=harmonic_mean"), "{cuda_fg}");

        // Priority order: libvmaf_cuda > libvmaf > xpsnr > None.
        let mut gpu = Gpu::default();
        assert_eq!(select_metric_backend(&gpu), None);
        gpu.xpsnr = true;
        assert_eq!(select_metric_backend(&gpu), Some(MetricBackend::Xpsnr));
        gpu.libvmaf = true;
        assert_eq!(select_metric_backend(&gpu), Some(MetricBackend::Libvmaf));
        gpu.libvmaf_cuda = true;
        assert_eq!(select_metric_backend(&gpu), Some(MetricBackend::LibvmafCuda));

        // Metric stderr parsing.
        assert!((parse_metric_score(MetricBackend::Libvmaf, "[Parsed_libvmaf_2] VMAF score: 95.621400\n").unwrap() - 95.6214).abs() < 1e-4);
        let x_score = parse_metric_score(MetricBackend::Xpsnr, "XPSNR  y: 42.0000  u: 42.0000  v: 42.0000  (minimum: 42.0000)\n").unwrap();
        assert!((x_score - 95.0).abs() < 1e-3, "x_score={x_score}");
    }

    #[test]
    fn apply_vmaf_cq_wires_exact_cq_into_plan_encoder_args() {
        use crate::options::tests::{media, rtx};
        use crate::options::Offer;
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let mut plan = o.plan(&o.recommended, "o.mkv".into()).unwrap();
        let res = VmafSearchResult {
            cq: 29,
            achieved_score: 95.1,
            target_vmaf: 95,
            backend: MetricBackend::LibvmafCuda,
            probes: vec![(28, 95.8), (34, 91.2), (29, 95.1)],
        };
        apply_vmaf_cq(&mut plan, &res);
        assert_eq!(plan.cq_override, Some(29));
        let args = plan.encoder_args().join(" ");
        assert!(args.contains("-cq 29"), "{args}");
    }
}
