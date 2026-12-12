//! What the chosen file is, read with `ffprobe -print_format json`.
//!
//! The app shows this to the user and [`crate::options`] decides from it what to offer: the
//! picture size sets which resolutions are worth going to, the codec and chroma format decide
//! whether the RTX card's decoder (NVDEC) can read it, HDR rules out the AI path (which works
//! on 8-bit pictures), and the audio and subtitle formats decide what an MP4 can carry.
//!
//! The JSON parse is separate from running `ffprobe` so it is tested on literal output.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::tools::Tools;
use crate::units;

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub path: PathBuf,
    pub file_size: u64,
    /// ffprobe's long container name, e.g. "Matroska / WebM".
    pub container: String,
    pub duration: Option<f64>,
    /// Where the file's timeline starts, in seconds: usually 0, but MPEG-TS and some
    /// recordings start later, and a stream can start after the file does.
    pub start_time: f64,
    pub bit_rate: Option<u64>,
    pub video: Video,
    pub audio: Vec<Audio>,
    pub subtitles: Vec<Subtitle>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub codec_long: String,
    pub profile: String,
    pub pix_fmt: String,
    pub bit_depth: u8,
    /// As ffprobe gives it, e.g. `24000/1001`; handed back to FFmpeg unchanged.
    pub frame_rate: String,
    pub fps: f64,
    pub frames: Option<u64>,
    pub interlaced: bool,
    pub color: Color,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Color {
    pub primaries: Option<String>,
    pub transfer: Option<String>,
    pub space: Option<String>,
    pub range: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dynamic {
    Sdr,
    Hdr10,
    Hlg,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub codec: String,
    pub channels: u32,
    pub language: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Subtitle {
    pub codec: String,
    pub language: Option<String>,
    /// Picture-based (Blu-ray PGS, DVD): cannot become text.
    pub bitmap: bool,
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    format: Option<Format>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Stream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    codec_long_name: Option<String>,
    profile: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    bits_per_raw_sample: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    nb_frames: Option<String>,
    duration: Option<String>,
    field_order: Option<String>,
    color_primaries: Option<String>,
    color_transfer: Option<String>,
    color_space: Option<String>,
    color_range: Option<String>,
    channels: Option<u32>,
    tags: Tags,
    disposition: Disposition,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Tags {
    language: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Disposition {
    attached_pic: u8,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Format {
    format_long_name: Option<String>,
    duration: Option<String>,
    start_time: Option<String>,
    bit_rate: Option<String>,
    size: Option<String>,
}

const BITMAP_SUBTITLES: &[&str] = &["hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle", "xsub"];

fn known(v: &Option<String>) -> Option<String> {
    v.clone().filter(|v| !v.is_empty() && v != "unknown" && v != "reserved" && v != "unspecified")
}

impl Media {
    pub fn probe(tools: &Tools, path: &Path) -> Result<Self> {
        let out = tools
            .ffprobe()
            .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
            .arg(path)
            .output()
            .with_context(|| format!("running {}", tools.ffprobe.display()))?;
        if !out.status.success() {
            bail!("This file could not be read as a video: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let mut media = Self::parse(&out.stdout).context("reading ffprobe's answer")?;
        media.path = path.to_path_buf();
        if media.file_size == 0 {
            media.file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        }
        Ok(media)
    }

    pub fn parse(json: &[u8]) -> Result<Self> {
        let probe: Probe = serde_json::from_slice(json)?;
        let format = probe.format.unwrap_or_default();
        let v = probe
            .streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some("video") && s.width.is_some() && s.disposition.attached_pic == 0)
            .context("this file has no video in it")?;

        let usable = |r: &Option<String>| r.clone().filter(|r| units::rate(r) > 0.0);
        let frame_rate = usable(&v.avg_frame_rate).or(usable(&v.r_frame_rate)).unwrap_or_else(|| "30".into());
        let fps = units::rate(&frame_rate);
        let duration = v.duration.as_deref().or(format.duration.as_deref()).and_then(|d| d.parse::<f64>().ok());
        let pix_fmt = v.pix_fmt.clone().unwrap_or_default();
        let bit_depth = if pix_fmt.contains("12") {
            12
        } else if pix_fmt.contains("10") {
            10
        } else {
            v.bits_per_raw_sample.as_deref().and_then(|b| b.parse().ok()).unwrap_or(8)
        };
        let frames = v
            .nb_frames
            .as_deref()
            .and_then(|n| n.parse().ok())
            .filter(|&n: &u64| n > 0)
            .or_else(|| duration.map(|d| (d * fps).round() as u64));

        Ok(Self {
            path: PathBuf::new(),
            file_size: format.size.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0),
            container: format.format_long_name.unwrap_or_default(),
            duration,
            start_time: format.start_time.as_deref().and_then(|t| t.parse::<f64>().ok()).filter(|t| t.is_finite()).unwrap_or(0.0),
            bit_rate: format.bit_rate.as_deref().and_then(|b| b.parse().ok()),
            video: Video {
                width: v.width.unwrap_or(0),
                height: v.height.unwrap_or(0),
                codec: v.codec_name.clone().unwrap_or_default(),
                codec_long: v.codec_long_name.clone().unwrap_or_default(),
                profile: v.profile.clone().unwrap_or_default(),
                pix_fmt,
                bit_depth,
                frame_rate,
                fps,
                frames,
                interlaced: matches!(v.field_order.as_deref(), Some("tt" | "bb" | "tb" | "bt")),
                color: Color {
                    primaries: known(&v.color_primaries),
                    transfer: known(&v.color_transfer),
                    space: known(&v.color_space),
                    range: known(&v.color_range),
                },
            },
            audio: probe
                .streams
                .iter()
                .filter(|s| s.codec_type.as_deref() == Some("audio"))
                .map(|s| Audio {
                    codec: s.codec_name.clone().unwrap_or_default(),
                    channels: s.channels.unwrap_or(0),
                    language: known(&s.tags.language).filter(|l| l != "und"),
                    title: s.tags.title.clone(),
                })
                .collect(),
            subtitles: probe
                .streams
                .iter()
                .filter(|s| s.codec_type.as_deref() == Some("subtitle"))
                .map(|s| {
                    let codec = s.codec_name.clone().unwrap_or_default();
                    Subtitle { bitmap: BITMAP_SUBTITLES.contains(&codec.as_str()), codec, language: known(&s.tags.language).filter(|l| l != "und") }
                })
                .collect(),
        })
    }

    pub fn dynamic(&self) -> Dynamic {
        match self.video.color.transfer.as_deref() {
            Some("smpte2084") => Dynamic::Hdr10,
            Some("arib-std-b67") => Dynamic::Hlg,
            _ => Dynamic::Sdr,
        }
    }

    /// The side the "p" in 1080p counts: the height for landscape, the width for portrait.
    pub fn short_side(&self) -> u32 {
        self.video.width.min(self.video.height)
    }

    pub fn file_name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILM: &[u8] = br#"{"streams":[
        {"codec_type":"video","codec_name":"h264","codec_long_name":"H.264 / AVC","profile":"High",
         "width":1920,"height":1080,"pix_fmt":"yuv420p","avg_frame_rate":"24000/1001",
         "r_frame_rate":"24000/1001","field_order":"progressive","color_primaries":"bt709",
         "color_transfer":"bt709","color_space":"bt709","color_range":"tv","tags":{"language":"und"}},
        {"codec_type":"audio","codec_name":"dts","channels":6,"tags":{"language":"eng","title":"Surround"}},
        {"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"jpn"}},
        {"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}},
        {"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"},
        {"codec_type":"video","codec_name":"mjpeg","width":600,"height":600,"disposition":{"attached_pic":1}}],
        "format":{"format_long_name":"Matroska / WebM","duration":"5400.0","bit_rate":"12000000","size":"8100000000"}}"#;

    #[test]
    fn reads_everything_the_app_shows() {
        let m = Media::parse(FILM).unwrap();
        assert_eq!((m.video.width, m.video.height, m.short_side()), (1920, 1080, 1080));
        assert_eq!(m.video.codec, "h264");
        assert_eq!(m.video.bit_depth, 8);
        assert_eq!(m.video.frame_rate, "24000/1001");
        assert_eq!(m.video.frames, Some(129_471));
        assert!(!m.video.interlaced);
        assert_eq!(m.dynamic(), Dynamic::Sdr);
        assert_eq!(m.container, "Matroska / WebM");
        assert_eq!(m.file_size, 8_100_000_000);
        assert_eq!(m.audio.len(), 2);
        assert_eq!(m.audio[0].language.as_deref(), Some("eng"));
        assert_eq!(m.subtitles.len(), 2);
        assert!(m.subtitles[1].bitmap && !m.subtitles[0].bitmap);
    }

    #[test]
    fn cover_art_is_not_the_video() {
        let json = br#"{"streams":[{"codec_type":"video","codec_name":"png","width":500,"height":500,"disposition":{"attached_pic":1}}]}"#;
        assert!(Media::parse(json).is_err());
    }

    #[test]
    fn hdr_and_interlacing_are_recognised() {
        let json = br#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,
            "pix_fmt":"yuv420p10le","avg_frame_rate":"0/0","r_frame_rate":"25/1","field_order":"tt",
            "color_transfer":"smpte2084","color_primaries":"bt2020","nb_frames":"250"}]}"#;
        let m = Media::parse(json).unwrap();
        assert_eq!(m.dynamic(), Dynamic::Hdr10);
        assert_eq!(m.video.bit_depth, 10);
        assert_eq!(m.video.frame_rate, "25/1");
        assert_eq!(m.video.frames, Some(250));
        assert!(m.video.interlaced);
    }

    #[test]
    fn audio_only_files_are_refused() {
        assert!(Media::parse(br#"{"streams":[{"codec_type":"audio"}]}"#).is_err());
    }
}
