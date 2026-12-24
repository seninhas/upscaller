//! Rough output size and job time, before anything runs.
//!
//! Everything here comes from measurements on this PC (RTX 5070 Ti, Ryzen 7 9800X3D) with
//! busy 60 fps game footage, scaled from 1080p to 4K; see the README's speed tables. Other
//! sizes are scaled from those by pixel count. Calm film footage comes out smaller and
//! encodes a little faster, so these lean towards the high side. They are estimates for
//! planning ("about 3 GB, about 4 minutes"), not promises.

use std::time::Duration;

use crate::options::{AiEngine, Codec, Engine, Method, Plan, Provider, Quality};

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

/// Real-ESRGAN's output rate in pixels per second: 14.3 fps at 3840 × 2160 (720p at 3×).
const ESRGAN_PX_PER_S: f64 = 14.3 * PX_4K;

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    pub bytes: u64,
    pub time: Duration,
}

/// Size and time for `plan`, or `None` when the length of the video is unknown.
pub fn estimate(plan: &Plan) -> Option<Estimate> {
    if plan.choices.smooth {
        let upscale = estimate(&plan.smoothed(plan.smoothed_media()))?;
        return Some(Estimate { time: upscale.time + crate::smooth::time(plan), ..upscale });
    }
    let v = &plan.media.video;
    let seconds = plan.trimmed_duration().filter(|d| *d > 0.0)?;
    let src_fps = if v.fps > 0.0 { v.fps } else { 30.0 };
    // Deinterlacing makes a frame of each field, so twice as many frames to encode.
    let fps = if plan.choices.deinterlace { src_fps * 2.0 } else { src_fps };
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
    let video = mbps * 1e6 / 8.0 * seconds;
    let audio: f64 = (0..plan.media.audio.len()).map(|i| audio_bps(plan, i)).sum::<f64>() / 8.0 * seconds;
    let bytes = (video + audio) as u64;

    let encode_fps = match plan.engine {
        Engine::Nvidia => fps_4k * PX_4K / out_px,
        Engine::Cpu => cpu_4k_fps(plan.choices.quality) * PX_4K / out_px,
    };
    let src_px = f64::from(v.width) * f64::from(v.height);
    let rate = match plan.choices.method {
        Method::Fast if !plan.gpu_decode => encode_fps.min(CPU_DECODE_1080P_FPS * 1920.0 * 1080.0 / src_px),
        Method::Fast => encode_fps,
        Method::Ai if plan.sharp() => match plan.ai_engine {
            Some(AiEngine::Span(Provider::DirectMl)) => (SHARP_DIRECTML_SRC_PX_PER_S / src_px).min(encode_fps),
            _ => (SHARP_TENSORRT_SRC_PX_PER_S / src_px).min(encode_fps),
        },
        Method::Ai => match plan.ai_engine {
            Some(AiEngine::Span(provider)) => {
                let base = match provider {
                    Provider::TensorRtRtx => SPAN_TENSORRT_SRC_PX_PER_S,
                    Provider::DirectMl => SPAN_DIRECTML_SRC_PX_PER_S,
                };
                let px_per_s = if plan.use_span2x() { base * SPAN2X_SPEEDUP } else { base };
                (px_per_s / src_px).min(encode_fps)
            }
            _ => {
                // Real-ESRGAN sets the pace; reading frames and encoding run alongside it.
                let esrgan_px = src_px * f64::from(plan.esrgan_factor).powi(2);
                (ESRGAN_PX_PER_S / esrgan_px).min(encode_fps)
            }
        },
    };
    Some(Estimate { bytes, time: Duration::from_secs_f64(frames / rate.max(0.1)) })
}

/// Bits per second of audio track `i` in the output: its own rate when it is copied (and the
/// file says it), the AAC rate when MP4 needs it re-encoded, else 256 kb/s.
fn audio_bps(plan: &Plan, i: usize) -> f64 {
    let a = &plan.media.audio[i];
    match plan.audio_reencoded(i) {
        Some(rate) => rate as f64,
        None => a.bit_rate.map_or(256e3, |b| b as f64),
    }
}

/// Peak scratch space for the AI method: two chunks of source frames and two of upscaled
/// frames as PNG (one being upscaled while the next is read and the last encoded), plus the
/// finished segments, which add up to about the size of the output. Measured on 720p game
/// footage: PNGs take 0.86 bytes per pixel for the source frames and 0.92 for the upscaled
/// ones; grainy film compresses worse, so this allows 1.5.
pub fn ai_scratch_bytes(plan: &Plan) -> u64 {
    let src_px = u64::from(plan.media.video.width) * u64::from(plan.media.video.height);
    let frames = plan.ai_chunk().min(plan.ai_frame_slots());
    // SPAN passes frames over pipes and writes only the segments.
    let pngs = if matches!(plan.ai_engine, Some(AiEngine::Span(_))) { 0 } else { 2 * frames * (src_px + plan.esrgan_out_px()) * 3 / 2 };
    pngs + estimate(plan).map_or(0, |e| e.bytes)
}

/// Time and size for one picture. Measured on this PC with photos and video frames:
/// - The AI in tiles, per source megapixel: SPAN 0.09 s on TensorRT-RTX and 0.12 s on DirectML;
///   Sharp (x4plus) about 1 s on either for a whole photo. Loading a model takes about a
///   second, once for a run of pictures.
/// - Real-ESRGAN (ncnn) with x4plus: 4.5 s for 0.9 MP and 5.3 s for 1.4 MP, all told.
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
            (Some(AiEngine::Span(Provider::TensorRtRtx)), false) => 1.0 + 0.09 * src_mp,
            (Some(AiEngine::Span(Provider::DirectMl)), false) => 1.0 + 0.12 * src_mp,
            (Some(AiEngine::Span(_)), true) => 1.0 + 1.0 * src_mp,
            // Real-ESRGAN's ncnn program, with its start and the PNG it reads.
            _ => 2.5 + 1.6 * src_mp,
        }
    };
    let seconds = 0.3 + ai + write_s * out_mp;
    Estimate { bytes: (bytes_per_px * out_mp * 1e6) as u64, time: Duration::from_secs_f64(seconds) }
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
        let plan = |container| o.plan(&crate::options::Choices { container, ..o.recommended }, "o.mkv".into(), "").unwrap();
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
            let t4 = estimate(&o4.plan(&c, "o.mkv".into(), "").unwrap()).unwrap().time.as_secs_f64();
            let t2 = estimate(&o2.plan(&c, "o.mkv".into(), "").unwrap()).unwrap().time.as_secs_f64();
            let ratio = t4 / t2;
            assert!((ratio - SPAN2X_SPEEDUP).abs() < 0.05, "{provider:?}: t4={t4:.3}s, t2={t2:.3}s, ratio={ratio:.3}");
        }
    }

    #[test]
    fn trimmed_plan_scales_size_and_time_estimates() {
        use crate::options::tests::{media, rtx};
        use crate::options::{Choices, Offer};
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let full = estimate(&o.plan(&o.recommended, "o.mkv".into(), "").unwrap()).unwrap();
        let half_choices = Choices { trim_start: Some(2.5), trim_end: Some(7.5), ..o.recommended };
        let half = estimate(&o.plan(&half_choices, "o.mkv".into(), "").unwrap()).unwrap();
        let size_ratio = half.bytes as f64 / full.bytes as f64;
        let time_ratio = half.time.as_secs_f64() / full.time.as_secs_f64();
        assert!((size_ratio - 0.5).abs() < 0.02, "size_ratio={size_ratio:.3}");
        assert!((time_ratio - 0.5).abs() < 0.02, "time_ratio={time_ratio:.3}");
    }
}
