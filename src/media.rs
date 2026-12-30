//! What the chosen file is, read with `ffprobe -print_format json`.
//!
//! The app shows this to the user and [`crate::options`] decides from it what to offer: the
//! picture size sets which resolutions are worth going to, the codec and chroma format decide
//! whether the RTX card's decoder (NVDEC) can read it, HDR rules out the AI path (which works
//! on 8-bit pictures), and the audio and subtitle formats decide what an MP4 can carry.
//!
//! The same reading tells a picture from a video ([`Kind`]): FFmpeg reads PNG, JPEG, WebP,
//! AVIF, BMP, TIFF and one-frame GIFs as one-frame videos.
//!
//! The JSON parse is separate from running `ffprobe` so it is tested on literal output.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::tools::Tools;
use crate::units;

/// Extensions the window app accepts as videos.
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "m2ts", "mts", "wmv", "flv", "mpg", "mpeg", "vob", "3gp"];
/// Extensions accepted as pictures. GIFs that move are treated as videos once read.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "jfif", "webp", "avif", "heic", "heif", "bmp", "tif", "tiff", "gif"];

fn has_extension(p: &Path, list: &[&str]) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| list.contains(&e.to_ascii_lowercase().as_str()))
}

/// A file the app takes, by its extension: a video or a picture.
pub fn is_media_file(p: &Path) -> bool {
    has_extension(p, VIDEO_EXTENSIONS) || has_extension(p, IMAGE_EXTENSIONS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Video,
    Image,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub path: PathBuf,
    pub kind: Kind,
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
    /// The picture has a transparency channel (or a palette, which may have one).
    pub alpha: bool,
    /// The shape of a pixel as `width/height`, when it isn't square (DVDs and some camcorders).
    pub pixel_aspect: Option<String>,
    /// Stored on its side, as phones do for upright video. The size here is the upright one,
    /// which is how FFmpeg hands frames over, unless they stay on the graphics card.
    pub rotated: bool,
    /// Dolby Vision profile (`5`, `7`, `8`, `10`, …) from stream or frame-0 side data.
    pub dv_profile: Option<u8>,
    /// Dolby Vision base-layer signal compatibility ID (`1` = HDR10 / 8.1, `4` = HLG / 8.4).
    pub dv_bl_signal_compatibility_id: Option<u8>,
    /// Whether `HDR Dynamic Metadata SMPTE2094-40` (HDR10+) side data is present.
    pub has_hdr10plus: bool,
}

impl Video {
    pub fn dv_profile(&self) -> Option<u8> {
        self.dv_profile
    }

    pub fn dv_bl_signal_compatibility_id(&self) -> Option<u8> {
        self.dv_bl_signal_compatibility_id
    }

    pub fn is_dv_profile5(&self) -> bool {
        self.dv_profile == Some(5)
    }

    pub fn has_hdr10plus(&self) -> bool {
        self.has_hdr10plus
    }

    pub fn has_dynamic_hdr(&self) -> bool {
        self.dv_profile.is_some() || self.has_hdr10plus
    }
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
    /// Bits per second, from the stream or (in Matroska) its `BPS` tag, when known.
    pub bit_rate: Option<u64>,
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
    sample_aspect_ratio: Option<String>,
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
    bit_rate: Option<String>,
    tags: Tags,
    disposition: Disposition,
    side_data_list: Vec<SideData>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Tags {
    language: Option<String>,
    title: Option<String>,
    /// Matroska's statistics tag: the stream's average bitrate, where the stream has none.
    #[serde(rename = "BPS", alias = "BPS-eng")]
    bps: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Disposition {
    attached_pic: u8,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Format {
    format_name: Option<String>,
    format_long_name: Option<String>,
    duration: Option<String>,
    start_time: Option<String>,
    bit_rate: Option<String>,
    size: Option<String>,
}

/// Pixel formats with a transparency channel. `pal8` (GIF, PNG) can have one too.
fn has_alpha(pix_fmt: &str) -> bool {
    pix_fmt.starts_with("yuva") || pix_fmt.starts_with("ya") || pix_fmt.starts_with("gbrap") || pix_fmt.contains("rgba") || pix_fmt.contains("bgra") || pix_fmt.contains("argb") || pix_fmt.contains("abgr") || pix_fmt == "pal8"
}

#[derive(Deserialize)]
struct FrameProbe {
    #[serde(default)]
    frames: Vec<FrameInfo>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FrameInfo {
    side_data_list: Vec<SideData>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SideData {
    side_data_type: Option<String>,
    rotation: Option<f64>,
    #[serde(alias = "dovi_profile")]
    dv_profile: Option<u8>,
    #[serde(alias = "bl_signal_compatibility_id")]
    dv_bl_signal_compatibility_id: Option<u8>,
}

/// Extracts `(dv_profile, dv_bl_signal_compatibility_id, has_hdr10plus)` from ffprobe side data.
fn extract_dynamic_hdr(list: &[SideData]) -> (Option<u8>, Option<u8>, bool) {
    let mut dv_profile = None;
    let mut dv_compat = None;
    let mut has_hdr10plus = false;
    for s in list {
        if let Some(p) = s.dv_profile {
            dv_profile = Some(p);
        }
        if let Some(c) = s.dv_bl_signal_compatibility_id {
            dv_compat = Some(c);
        }
        if let Some(kind) = s.side_data_type.as_deref() {
            let lower = kind.to_ascii_lowercase();
            if lower.contains("2094-40") || lower.contains("hdr10+") || lower.contains("dynamic hdr plus") {
                has_hdr10plus = true;
            }
        }
    }
    (dv_profile, dv_compat, has_hdr10plus)
}

/// Dynamic HDR side data on a video's first frame, from `ffprobe -show_frames`.
pub fn parse_dynamic_hdr(json: &[u8]) -> (Option<u8>, Option<u8>, bool) {
    let Ok(probe) = serde_json::from_slice::<FrameProbe>(json) else { return (None, None, false) };
    probe.frames.first().map_or((None, None, false), |f| extract_dynamic_hdr(&f.side_data_list))
}

/// The rotation FFmpeg applies when it reads a picture's first frame (from the EXIF
/// orientation), from `ffprobe -show_frames`. FFmpeg turns pictures upright by itself, so the
/// app only needs this to know the upright size.
pub fn parse_rotation(json: &[u8]) -> i32 {
    let Ok(probe) = serde_json::from_slice::<FrameProbe>(json) else { return 0 };
    probe.frames.first().and_then(|f| f.side_data_list.iter().find_map(|s| s.rotation)).map_or(0, |r| r.round() as i32)
}

const BITMAP_SUBTITLES: &[&str] = &["hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle", "xsub"];

fn known(v: &Option<String>) -> Option<String> {
    v.clone().filter(|v| !v.is_empty() && v != "unknown" && v != "reserved" && v != "unspecified")
}

impl Media {
    pub fn probe(tools: &Tools, path: &Path) -> Result<Self> {
        if crate::picture::is_heic_path(path) {
            match crate::picture::probe_heic(path) {
                Ok(media) => return Ok(media),
                Err(e) => tracing::warn!(path = %path.display(), error = %e, "native HEIC probe failed; falling back to ffprobe"),
            }
        }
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
        if media.kind == Kind::Image {
            let frame = tools.ffprobe().args(["-v", "error", "-print_format", "json", "-read_intervals", "%+#1", "-show_frames", "-show_entries", "frame=side_data_list"]).arg(path).output();
            if let Ok(frame) = frame {
                media.turn(parse_rotation(&frame.stdout));
            }
        } else if media.dynamic() != Dynamic::Sdr || media.video.bit_depth >= 10 || matches!(media.video.codec.as_str(), "hevc" | "av1") {
            // Frame-0 side data carries SMPTE 2094-40 (HDR10+) and in-band DV RPU metadata that
            // containers don't always mirror in stream-level side_data_list.
            let frame = tools.ffprobe().args(["-v", "error", "-print_format", "json", "-read_intervals", "%+#1", "-show_frames", "-show_entries", "frame=side_data_list"]).arg(path).output();
            if let Ok(frame) = frame {
                let (dv_profile, dv_compat, hdr10plus) = parse_dynamic_hdr(&frame.stdout);
                media.merge_dynamic_hdr(dv_profile, dv_compat, hdr10plus);
            }
        }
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
        let bit_depth = if ["48", "64", "16"].iter().any(|b| pix_fmt.contains(b)) {
            16
        } else if pix_fmt.contains("12") {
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

        // FFmpeg reads still pictures through its image formats ("png_pipe", "image2", …);
        // AVIF and GIF come through containers, as one frame.
        let format_name = format.format_name.clone().unwrap_or_default();
        let one_frame = frames == Some(1) && probe.streams.iter().filter(|s| s.codec_type.as_deref() == Some("audio")).count() == 0;
        let kind = if format_name.ends_with("_pipe") || format_name == "image2" || one_frame { Kind::Image } else { Kind::Video };
        let alpha = has_alpha(&pix_fmt);
        let (dv_profile, dv_bl_signal_compatibility_id, has_hdr10plus) = extract_dynamic_hdr(&v.side_data_list);

        let mut media = Self {
            path: PathBuf::new(),
            kind,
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
                alpha,
                pixel_aspect: v.sample_aspect_ratio.as_deref().and_then(pixel_aspect),
                rotated: false,
                dv_profile,
                dv_bl_signal_compatibility_id,
                has_hdr10plus,
            },
            audio: probe
                .streams
                .iter()
                .filter(|s| s.codec_type.as_deref() == Some("audio"))
                .map(|s| Audio {
                    codec: s.codec_name.clone().unwrap_or_default(),
                    channels: s.channels.unwrap_or(0),
                    bit_rate: s.bit_rate.as_deref().or(s.tags.bps.as_deref()).and_then(|b| b.parse().ok()).filter(|&b| b > 0),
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
        };
        // A picture's is on its first frame (see `probe`).
        if kind == Kind::Video
            && let Some(degrees) = v.side_data_list.iter().find_map(|s| s.rotation)
        {
            media.turn(degrees.round() as i32);
        }
        Ok(media)
    }

    pub fn dynamic(&self) -> Dynamic {
        match self.video.color.transfer.as_deref() {
            Some("smpte2084") => Dynamic::Hdr10,
            Some("arib-std-b67") => Dynamic::Hlg,
            _ if self.video.dv_profile == Some(8) && self.video.dv_bl_signal_compatibility_id == Some(4) => Dynamic::Hlg,
            _ if self.video.dv_profile.is_some() || self.video.has_hdr10plus => Dynamic::Hdr10,
            _ => Dynamic::Sdr,
        }
    }

    pub fn merge_dynamic_hdr(&mut self, dv_profile: Option<u8>, dv_compat: Option<u8>, has_hdr10plus: bool) {
        if self.video.dv_profile.is_none() {
            self.video.dv_profile = dv_profile;
        }
        if self.video.dv_bl_signal_compatibility_id.is_none() {
            self.video.dv_bl_signal_compatibility_id = dv_compat;
        }
        self.video.has_hdr10plus |= has_hdr10plus;
    }

    pub fn dv_profile(&self) -> Option<u8> {
        self.video.dv_profile()
    }

    pub fn dv_bl_signal_compatibility_id(&self) -> Option<u8> {
        self.video.dv_bl_signal_compatibility_id()
    }

    pub fn is_dv_profile5(&self) -> bool {
        self.video.is_dv_profile5()
    }

    pub fn has_hdr10plus(&self) -> bool {
        self.video.has_hdr10plus()
    }

    pub fn has_dynamic_hdr(&self) -> bool {
        self.video.has_dynamic_hdr()
    }

    /// Applies a rotation of `degrees` (a multiple of 90) to the size: FFmpeg reads pictures
    /// upright, so their size is the upright one.
    pub fn turn(&mut self, degrees: i32) {
        if degrees.rem_euclid(180) == 90 {
            std::mem::swap(&mut self.video.width, &mut self.video.height);
            self.video.rotated = !self.video.rotated;
        }
    }

    pub fn is_image(&self) -> bool {
        self.kind == Kind::Image
    }

    /// The side the "p" in 1080p counts: the height for landscape, the width for portrait.
    pub fn short_side(&self) -> u32 {
        self.video.width.min(self.video.height)
    }

    pub fn file_name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// FFprobe's `sample_aspect_ratio` ("8:9") as a fraction, or `None` for square or unknown
/// ("0:1") pixels.
fn pixel_aspect(ratio: &str) -> Option<String> {
    let (w, h) = ratio.split_once(':')?;
    let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0 && w != h).then(|| format!("{w}/{h}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_non_square_pixels_have_an_aspect() {
        assert_eq!(pixel_aspect("8:9").as_deref(), Some("8/9"));
        assert_eq!(pixel_aspect("1:1"), None);
        assert_eq!(pixel_aspect("0:1"), None);
        assert_eq!(pixel_aspect("N/A"), None);
    }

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
    fn pictures_are_told_from_videos() {
        let png = br#"{"streams":[{"codec_type":"video","codec_name":"png","width":720,"height":1280,"pix_fmt":"rgba","avg_frame_rate":"25/1"}],
            "format":{"format_name":"png_pipe","format_long_name":"piped png sequence"}}"#;
        let m = Media::parse(png).unwrap();
        assert!(m.is_image() && m.video.alpha);
        let jpeg = br#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","width":640,"height":360,"pix_fmt":"yuvj444p","duration":"0.040000"}],
            "format":{"format_name":"image2","duration":"0.040000"}}"#;
        let m = Media::parse(jpeg).unwrap();
        assert!(m.is_image() && !m.video.alpha);
        let avif = br#"{"streams":[{"codec_type":"video","codec_name":"av1","width":640,"height":360,"pix_fmt":"gbrp","nb_frames":"1","avg_frame_rate":"1/1"}],
            "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}"#;
        assert!(Media::parse(avif).unwrap().is_image());
        let webp = br#"{"streams":[{"codec_type":"video","codec_name":"webp","width":720,"height":1280,"pix_fmt":"yuva420p"}],"format":{"format_name":"webp_pipe"}}"#;
        assert!(Media::parse(webp).unwrap().video.alpha);
        let deep = br#"{"streams":[{"codec_type":"video","codec_name":"png","width":64,"height":64,"pix_fmt":"rgb48be"}],"format":{"format_name":"png_pipe"}}"#;
        assert_eq!(Media::parse(deep).unwrap().video.bit_depth, 16);
        let anim = br#"{"streams":[{"codec_type":"video","codec_name":"gif","width":160,"height":90,"pix_fmt":"bgra","nb_frames":"5","avg_frame_rate":"5/1","duration":"1.0"}],"format":{"format_name":"gif"}}"#;
        assert_eq!(Media::parse(anim).unwrap().kind, Kind::Video);
        let still = br#"{"streams":[{"codec_type":"video","codec_name":"gif","width":640,"height":360,"pix_fmt":"bgra","nb_frames":"1"}],"format":{"format_name":"gif"}}"#;
        assert!(Media::parse(still).unwrap().is_image());
        assert_eq!(Media::parse(FILM).unwrap().kind, Kind::Video);
    }

    #[test]
    fn exif_rotation_gives_the_upright_size() {
        let frames = br#"{"frames":[{"side_data_list":[{"side_data_type":"ICC profile"},{"side_data_type":"3x3 displaymatrix","rotation":-90},{"side_data_type":"EXIF metadata"}]}]}"#;
        assert_eq!(parse_rotation(frames), -90);
        assert_eq!(parse_rotation(br#"{"frames":[{}]}"#), 0);
        assert_eq!(parse_rotation(b"not json"), 0);
        let mut m = Media::parse(br#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","width":640,"height":360}],"format":{"format_name":"image2"}}"#).unwrap();
        m.turn(-90);
        assert_eq!((m.video.width, m.video.height), (360, 640));
        m.turn(180);
        assert_eq!((m.video.width, m.video.height), (360, 640));
    }

    #[test]
    fn upright_phone_video_has_its_upright_size() {
        let phone = |degrees: i32| {
            let json = format!(
                r#"{{"streams":[{{"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,"nb_frames":"90","side_data_list":[{{"side_data_type":"Display Matrix","rotation":{degrees}}}]}}],"format":{{"format_name":"mov,mp4"}}}}"#
            );
            let v = Media::parse(json.as_bytes()).unwrap().video;
            (v.width, v.height, v.rotated)
        };
        assert_eq!(phone(-90), (1080, 1920, true));
        assert_eq!(phone(180), (1920, 1080, false));
    }

    #[test]
    fn audio_only_files_are_refused() {
        assert!(Media::parse(br#"{"streams":[{"codec_type":"audio"}]}"#).is_err());
    }

    #[test]
    fn dynamic_hdr_side_data_detects_dolby_vision_profiles_and_hdr10plus() {
        // Dolby Vision Profile 5 (no smpte2084 tag; proprietary IPTPQc2).
        let dv5 = br#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"pix_fmt":"yuv420p10le","nb_frames":"120",
            "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":5,"dv_bl_signal_compatibility_id":0}]}]}"#;
        let m = Media::parse(dv5).unwrap();
        assert_eq!(m.dv_profile(), Some(5));
        assert_eq!(m.dv_bl_signal_compatibility_id(), Some(0));
        assert!(m.is_dv_profile5());
        assert!(!m.has_hdr10plus());
        assert!(m.has_dynamic_hdr());
        assert_eq!(m.dynamic(), Dynamic::Hdr10);

        // Dolby Vision Profile 7 + frame-0 HDR10+ (SMPTE 2094-40).
        let dv7 = br#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"pix_fmt":"yuv420p10le","color_transfer":"smpte2084","nb_frames":"120",
            "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":7,"dv_bl_signal_compatibility_id":6}]}]}"#;
        let mut m7 = Media::parse(dv7).unwrap();
        assert_eq!(m7.dv_profile(), Some(7));
        assert!(!m7.is_dv_profile5());
        let frame0 = br#"{"frames":[{"side_data_list":[{"side_data_type":"HDR Dynamic Metadata SMPTE2094-40"}]}]}"#;
        let (fp, fc, f10p) = parse_dynamic_hdr(frame0);
        m7.merge_dynamic_hdr(fp, fc, f10p);
        assert_eq!(m7.dv_profile(), Some(7));
        assert!(m7.has_hdr10plus());
        assert!(m7.has_dynamic_hdr());

        // Dolby Vision Profile 8.1, Profile 8.4 (HLG), and Profile 10 (AV1).
        let dv84 = br#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":3840,"height":2160,"pix_fmt":"yuv420p10le","nb_frames":"60",
            "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":8,"dv_bl_signal_compatibility_id":4}]}]}"#;
        let m84 = Media::parse(dv84).unwrap();
        assert_eq!(m84.dv_profile(), Some(8));
        assert_eq!(m84.dv_bl_signal_compatibility_id(), Some(4));
        assert_eq!(m84.dynamic(), Dynamic::Hlg);

        let dv10 = br#"{"streams":[{"codec_type":"video","codec_name":"av1","width":3840,"height":2160,"pix_fmt":"yuv420p10le","color_transfer":"smpte2084","nb_frames":"60",
            "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":10,"dv_bl_signal_compatibility_id":1}]}]}"#;
        let m10 = Media::parse(dv10).unwrap();
        assert_eq!(m10.dv_profile(), Some(10));
        assert!(m10.has_dynamic_hdr());
    }

    #[test]
    fn heic_and_heif_paths_are_recognized_for_native_probe_routing() {
        assert!(is_media_file(Path::new("IMG_0001.HEIC")));
        assert!(is_media_file(Path::new("photo.heif")));
        assert!(crate::picture::is_heic_path(Path::new("IMG_0001.HEIC")));
        assert!(crate::picture::is_heic_path(Path::new("photo.heif")));
        assert!(!crate::picture::is_heic_path(Path::new("photo.jpg")));
    }
}
