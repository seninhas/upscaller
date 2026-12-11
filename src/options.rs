//! From "this file on this card" to the choices the app offers, the one it recommends, and
//! the exact FFmpeg arguments a choice turns into.
//!
//! Everything here is a pure function of [`Media`] and [`Gpu`], so the decisions are tested
//! without a card or an FFmpeg install.
//!
//! The choices, kept to what changes the result:
//! - **Resolution**: the standard sizes above the source, up to 4K (1080p, 1440p, 4K),
//!   measured on the short side so portrait phone videos work too. 8K is left out: files
//!   are huge and nothing here plays them. H.264 stops at 4096 wide, so it is not offered
//!   for wider-than-16:9 video at 4K.
//! - **Method**: *Fast* (CUDA Lanczos, frames never leave the card, many times real time) or
//!   *AI* (Real-ESRGAN on the card through Vulkan; restores detail, much slower, needs
//!   scratch disk space, SDR only because it works on 8-bit RGB pictures).
//! - **Format**: AV1 (smallest files; the 5070 Ti encodes it in hardware), HEVC (plays on
//!   most TVs), H.264 (plays everywhere, biggest files). AV1 and HEVC are written in 10-bit,
//!   which costs the card nothing and avoids banding in skies and gradients after scaling.
//! - **Quality**: three NVENC presets, Balanced to Maximum.
//! - **Container**: MKV keeps every audio and subtitle track as is; MP4 plays on more
//!   devices but cannot carry picture subtitles, and some audio formats are converted.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::gpu::Gpu;
use crate::media::{Dynamic, Media};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Av1,
    Hevc,
    H264,
}

impl Codec {
    pub fn nvenc(self) -> &'static str {
        match self {
            Codec::Av1 => "av1_nvenc",
            Codec::Hevc => "hevc_nvenc",
            Codec::H264 => "h264_nvenc",
        }
    }

    pub fn software(self) -> &'static str {
        match self {
            Codec::Av1 => "libsvtav1",
            Codec::Hevc => "libx265",
            Codec::H264 => "libx264",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Codec::Av1 => "AV1",
            Codec::Hevc => "HEVC (H.265)",
            Codec::H264 => "H.264",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Codec::Av1 => "Smallest files at the same quality. Plays on recent PCs, phones, TVs and YouTube.",
            Codec::Hevc => "Plays on almost every TV and phone from the last ten years.",
            Codec::H264 => "Plays on anything, but files are about twice the size. Up to 4096 wide.",
        }
    }

    /// Longest side NVENC accepts for this codec.
    pub fn max_side(self) -> u32 {
        match self {
            Codec::H264 => 4096,
            Codec::Av1 | Codec::Hevc => 8192,
        }
    }

    pub fn ten_bit(self) -> bool {
        !matches!(self, Codec::H264)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Fast,
    Ai,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Fast => "Fast (GPU scaling)",
            Method::Ai => "AI detail (Real-ESRGAN)",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Method::Fast => "Sharp Lanczos scaling on the GPU. Many times faster than real time. Adds no detail that isn't there.",
            Method::Ai => "A neural network redraws detail. Best for animation and soft or low-resolution video. Much slower; needs free disk space.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Balanced,
    High,
    Maximum,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Quality::Balanced => "Balanced",
            Quality::High => "High",
            Quality::Maximum => "Maximum",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Quality::Balanced => "Smaller files, fastest encode.",
            Quality::High => "Hard to tell from the source. The best trade-off.",
            Quality::Maximum => "Largest files and the slowest encode, for archiving.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Container {
    Mkv,
    Mp4,
}

impl Container {
    pub fn ext(self) -> &'static str {
        match self {
            Container::Mkv => "mkv",
            Container::Mp4 => "mp4",
        }
    }
}

/// How frames get to the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// NVENC, with CUDA scaling.
    Nvidia,
    /// Software encoders, when NVENC is unusable.
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// Short side, e.g. 2160.
    pub short: u32,
    pub width: u32,
    pub height: u32,
    pub name: &'static str,
}

impl Resolution {
    pub fn label(&self) -> String {
        format!("{} · {} × {}", self.name, self.width, self.height)
    }

    pub fn long_side(&self) -> u32 {
        self.width.max(self.height)
    }
}

const PRESETS: [(u32, &str); 4] = [(720, "720p HD"), (1080, "1080p Full HD"), (1440, "1440p QHD"), (2160, "4K UHD")];

/// Output size with the short side at `short`, keeping the aspect ratio, in even numbers.
pub fn fit(width: u32, height: u32, short: u32) -> (u32, u32) {
    let even = |v: u64| ((v + 1) & !1) as u32;
    if width >= height {
        (even((u64::from(width) * u64::from(short)).div_ceil(u64::from(height.max(1)))), even(u64::from(short)))
    } else {
        (even(u64::from(short)), even((u64::from(height) * u64::from(short)).div_ceil(u64::from(width.max(1)))))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choices {
    /// Short side of the output.
    pub resolution: u32,
    pub method: Method,
    pub codec: Codec,
    pub quality: Quality,
    pub container: Container,
    pub deinterlace: bool,
}

/// What the app offers for one file.
#[derive(Debug, Clone)]
pub struct Offer {
    pub media: Media,
    pub engine: Engine,
    pub resolutions: Vec<Resolution>,
    /// `Err(reason)` when the AI method cannot be used for this file or on this PC.
    pub ai: Result<(), String>,
    pub codecs: Vec<Codec>,
    /// NVDEC can read this file (else the CPU decodes and uploads frames to the card).
    pub gpu_decode: bool,
    pub recommended: Choices,
    /// Things worth telling the user about this file, in plain words.
    pub notes: Vec<String>,
}

const NVDEC_CODECS: &[&str] = &["h264", "hevc", "av1", "vp9", "vp8", "mpeg2video", "mpeg4", "vc1"];
const NVDEC_FORMATS: &[&str] = &["yuv420p", "yuvj420p", "nv12", "yuv420p10le", "p010le"];
/// Audio an MP4 can hold as is; anything else becomes AAC.
const MP4_AUDIO: &[&str] = &["aac", "ac3", "eac3", "mp3", "opus", "flac", "alac"];

impl Offer {
    pub fn new(media: &Media, gpu: &Gpu, realesrgan: bool) -> Result<Self> {
        let (w, h) = (media.video.width, media.video.height);
        if w == 0 || h == 0 {
            bail!("the video has no picture size");
        }
        let short = media.short_side();
        let resolutions: Vec<Resolution> = PRESETS
            .iter()
            .filter(|(s, _)| *s > short)
            .map(|&(s, name)| {
                let (width, height) = fit(w, h, s);
                Resolution { short: s, width, height, name }
            })
            .filter(|r| r.long_side() <= 8192)
            .collect();
        if resolutions.is_empty() {
            bail!("this video is already {w} × {h}; 4K is the largest size this app makes");
        }
        let engine = if gpu.has_nvenc() { Engine::Nvidia } else { Engine::Cpu };
        let codecs = gpu.codecs().to_vec();
        if codecs.is_empty() {
            bail!("no working video encoder was found in this FFmpeg build");
        }

        let ai = if !realesrgan {
            Err("Real-ESRGAN is not installed. Put realesrgan-ncnn-vulkan.exe and its models folder next to this app.".into())
        } else if media.dynamic() != Dynamic::Sdr {
            Err("Not for HDR video: the AI model works on 8-bit pictures and would lose the HDR.".into())
        } else {
            Ok(())
        };

        let gpu_decode = engine == Engine::Nvidia
            && NVDEC_CODECS.contains(&media.video.codec.as_str())
            && NVDEC_FORMATS.contains(&media.video.pix_fmt.as_str());

        let method = if ai.is_ok() && short <= 720 { Method::Ai } else { Method::Fast };
        let max_factor = if method == Method::Ai { 4.0 } else { 3.0 };
        let resolution = resolutions
            .iter()
            .rev()
            .find(|r| r.short <= 2160 && f64::from(r.short) / f64::from(short) <= max_factor)
            .unwrap_or(&resolutions[0])
            .short;
        let sdr = media.dynamic() == Dynamic::Sdr;
        let Some(codec) = codecs.iter().copied().find(|c| sdr || c.ten_bit()) else {
            bail!("this is HDR video, and the only working encoder here is 8-bit, which would lose the HDR");
        };

        let mut notes = Vec::new();
        match engine {
            Engine::Nvidia if gpu_decode => notes.push("Decoding, scaling and encoding all run on the graphics card.".to_string()),
            Engine::Nvidia => notes.push(format!(
                "The card's decoder can't read {} ({}), so the CPU decodes it and the card does the rest.",
                media.video.codec, media.video.pix_fmt
            )),
            Engine::Cpu => notes.push("NVIDIA's encoder is not available, so everything runs on the CPU. This is much slower.".to_string()),
        }
        if let Some(note) = hdr_note(media.dynamic(), engine) {
            notes.push(note.to_string());
        }
        if media.video.interlaced {
            notes.push("The video is interlaced. Deinterlacing is switched on.".into());
        }

        Ok(Self {
            media: media.clone(),
            engine,
            resolutions,
            ai,
            codecs,
            gpu_decode,
            recommended: Choices { resolution, method, codec, quality: Quality::High, container: Container::Mkv, deinterlace: media.video.interlaced },
            notes,
        })
    }

    pub fn resolution(&self, short: u32) -> Option<&Resolution> {
        self.resolutions.iter().find(|r| r.short == short)
    }

    /// Codecs usable at this output size.
    pub fn codecs_for(&self, res: &Resolution) -> Vec<Codec> {
        self.codecs.iter().copied().filter(|&c| self.why_not(c, res).is_none()).collect()
    }

    /// Why `codec` can't be used at `res` for this file, or `None` if it can.
    pub fn why_not(&self, codec: Codec, res: &Resolution) -> Option<&'static str> {
        if !self.codecs.contains(&codec) {
            Some("Not available on this PC.")
        } else if self.media.dynamic() != Dynamic::Sdr && !codec.ten_bit() {
            Some("Not for HDR video: this format is 8-bit and would show banding.")
        } else if res.long_side() > codec.max_side() {
            Some("Too wide for this format at this size: H.264 stops at 4096 pixels wide.")
        } else {
            None
        }
    }

    /// Warnings about what MP4 would drop or convert in this file.
    pub fn mp4_losses(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.media.subtitles.is_empty() {
            out.push(format!("{} subtitle track(s) will be left out.", self.media.subtitles.len()));
        }
        let converted: Vec<&str> = self.media.audio.iter().filter(|a| !MP4_AUDIO.contains(&a.codec.as_str())).map(|a| a.codec.as_str()).collect();
        if !converted.is_empty() {
            out.push(format!("Audio in {} will be converted to AAC.", converted.join(", ")));
        }
        out
    }

    /// Rough peak scratch space for the AI method at `res`; see [`ai_scratch_bytes`].
    pub fn ai_scratch_bytes(&self, res: &Resolution) -> u64 {
        ai_scratch_bytes(&self.media, esrgan_factor("", self.media.short_side(), res.short))
    }

    pub fn plan(&self, choices: &Choices, output: PathBuf, realesrgan_model: &str) -> Result<Plan> {
        let res = self.resolution(choices.resolution).cloned().ok_or_else(|| anyhow::anyhow!("that size is not on offer"))?;
        if let Some(why) = self.why_not(choices.codec, &res) {
            bail!("{} can't be used for {} × {}: {why}", choices.codec.label(), res.width, res.height);
        }
        if choices.method == Method::Ai
            && let Err(why) = &self.ai
        {
            bail!("{why}");
        }
        Ok(Plan {
            input: self.media.path.clone(),
            output,
            media: self.media.clone(),
            choices: *choices,
            width: res.width,
            height: res.height,
            engine: self.engine,
            gpu_decode: self.gpu_decode,
            esrgan_factor: esrgan_factor(realesrgan_model, self.media.short_side(), res.short),
        })
    }
}

/// `D:\Videos\clip.mp4` → `D:\Videos\clip (upscaled 3840x2160).mkv`, next to the source.
pub fn default_output(input: &Path, width: u32, height: u32, container: Container) -> PathBuf {
    let stem = input.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "video".into());
    let dir = input.parent().unwrap_or(Path::new(""));
    dir.join(format!("{stem}{}{width}x{height}).{}", UPSCALED_MARK, container.ext()))
}

/// What every output's name carries after the source's name; the watcher looks for it.
pub const UPSCALED_MARK: &str = " (upscaled ";

/// What happens to HDR, for the notes on the options screen. Checked on the RTX 5070 Ti with
/// FFmpeg 9.1: NVENC AV1, HEVC and H.264, in MKV and MP4, all keep the colour tags and the
/// HDR10 mastering-display and content-light-level metadata. H.264 is written 8-bit, so it
/// isn't offered for HDR (`Offer::why_not`). The CPU encoders have not been checked.
fn hdr_note(dynamic: Dynamic, engine: Engine) -> Option<&'static str> {
    match (dynamic, engine) {
        (Dynamic::Sdr, _) => None,
        (Dynamic::Hdr10, Engine::Nvidia) => {
            Some("HDR10 video: the output stays 10-bit and keeps its colour tags and HDR10 brightness metadata. H.264 is 8-bit, so it isn't offered.")
        }
        (Dynamic::Hdr10, Engine::Cpu) => Some(
            "HDR10 video: the output stays 10-bit and keeps its colour tags. HDR10 brightness metadata may not be carried over by the CPU encoders. H.264 is 8-bit, so it isn't offered.",
        ),
        (Dynamic::Hlg, _) => Some("HLG video: the output stays 10-bit and keeps its colour tags. H.264 is 8-bit, so it isn't offered."),
    }
}

/// Rough peak scratch space for the AI method: the source frames and the frames Real-ESRGAN
/// enlarged `factor` times, as PNG, both on disk at once. Measured on 720p game footage:
/// 0.86 bytes per pixel for the source frames, 0.92 for the upscaled ones. Grainy film
/// compresses worse, so this allows 1.5 for both: an estimate, not a bound.
pub fn ai_scratch_bytes(media: &Media, factor: u32) -> u64 {
    let frames = media.video.frames.unwrap_or(0) as f64;
    let factor = f64::from(factor);
    let src = f64::from(media.video.width) * f64::from(media.video.height);
    (frames * src * 1.5 * (1.0 + factor * factor)) as u64
}

/// Smallest factor Real-ESRGAN offers that reaches the target; the GPU scales the rest.
/// shortcut: the general-photo models (`realesrgan-x4plus*`) only do 4x; the anime video
/// model does 2, 3 and 4.
pub fn esrgan_factor(model: &str, source_short: u32, target_short: u32) -> u32 {
    if model.contains("x4plus") {
        return 4;
    }
    [2, 3, 4].into_iter().find(|&s| source_short * s >= target_short).unwrap_or(4)
}

/// One job, fully decided.
#[derive(Debug, Clone)]
pub struct Plan {
    pub input: PathBuf,
    pub output: PathBuf,
    pub media: Media,
    pub choices: Choices,
    pub width: u32,
    pub height: u32,
    pub engine: Engine,
    pub gpu_decode: bool,
    pub esrgan_factor: u32,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

impl Plan {
    pub fn encoder_name(&self) -> &'static str {
        match self.engine {
            Engine::Nvidia => self.choices.codec.nvenc(),
            Engine::Cpu => self.choices.codec.software(),
        }
    }

    /// `-c:v <encoder>` and its quality settings.
    pub fn encoder_args(&self) -> Vec<String> {
        let mut a = s(&["-c:v", self.encoder_name()]);
        let q = self.choices.quality;
        match self.engine {
            Engine::Nvidia => {
                let (preset, cq, extra): (&str, &str, &[&str]) = match q {
                    Quality::Balanced => ("p5", "24", &["-rc-lookahead", "20", "-spatial-aq", "1"]),
                    Quality::High => ("p6", "21", &["-multipass", "qres", "-rc-lookahead", "32", "-spatial-aq", "1", "-temporal-aq", "1"]),
                    Quality::Maximum => ("p7", "18", &["-multipass", "fullres", "-rc-lookahead", "48", "-spatial-aq", "1", "-temporal-aq", "1"]),
                };
                // shortcut: one CQ scale for all three codecs; not tuned per codec by measurement.
                a.extend(s(&["-preset", preset, "-tune", "hq", "-rc", "vbr", "-cq", cq, "-b:v", "0"]));
                a.extend(s(extra));
                if self.choices.codec == Codec::Hevc {
                    // Without a maxrate, hevc_nvenc holds the bitrate to the Main-tier limit of the
                    // level it picks (5.1 for 4K, about 31 Mbit/s in practice), so High and Maximum
                    // came out no bigger than Balanced. With one it writes High tier, which allows
                    // 160 Mbit/s at level 5.1, and CQ alone sets the rate. Measured on an RTX 5070 Ti.
                    a.extend(s(&["-tier", "high", "-maxrate", "160M", "-bufsize", "160M"]));
                }
                if self.choices.codec != Codec::H264 {
                    // Split-frame encoding: the card's two NVENC engines each take half of every
                    // frame. Measured on an RTX 5070 Ti, 1080p game footage to 1440p and 4K: AV1
                    // and HEVC 1.6x to 1.9x faster at every quality, same size, VMAF within 0.15.
                    // NVENC only splits these on its own at the fastest presets; H.264 can't.
                    a.extend(s(&["-split_encode_mode", "2"]));
                }
            }
            Engine::Cpu => {
                let (preset, crf) = match (self.choices.codec, q) {
                    (Codec::Av1, Quality::Balanced) => ("8", "32"),
                    (Codec::Av1, Quality::High) => ("6", "28"),
                    (Codec::Av1, Quality::Maximum) => ("4", "24"),
                    (_, Quality::Balanced) => ("medium", "23"),
                    (_, Quality::High) => ("slow", "20"),
                    (_, Quality::Maximum) => ("slower", "17"),
                };
                a.extend(s(&["-preset", preset, "-crf", crf]));
            }
        }
        if self.choices.container == Container::Mp4 && self.choices.codec == Codec::Hevc {
            a.extend(s(&["-tag:v", "hvc1"])); // what Apple devices and many TVs look for
        }
        a
    }

    fn pixel_format(&self) -> &'static str {
        match (self.engine, self.choices.codec.ten_bit()) {
            (Engine::Nvidia, true) => "p010le",
            (Engine::Nvidia, false) => "nv12",
            (Engine::Cpu, true) => "yuv420p10le",
            (Engine::Cpu, false) => "yuv420p",
        }
    }

    /// The format frames are uploaded to the card in, when the CPU decodes.
    fn upload_format(&self, ten_bit_source: bool) -> &'static str {
        if ten_bit_source { "p010le" } else { "nv12" }
    }

    /// The video filter from decoded frames (or, for AI, upscaled PNGs) to encoder input.
    pub fn filter(&self, from_png: bool) -> String {
        let (w, h) = (self.width, self.height);
        let deint = self.choices.deinterlace && !from_png;
        let fmt = self.pixel_format();
        let mut f: Vec<String> = Vec::new();
        match self.engine {
            Engine::Nvidia => {
                if from_png {
                    // RGB from the model → limited-range BT.709 YUV, on the CPU, then upload.
                    f.push(format!("scale=out_color_matrix=bt709:out_range=limited,format={}", self.upload_format(self.choices.codec.ten_bit())));
                    f.push("hwupload".into());
                } else if !self.gpu_decode {
                    f.push(format!("format={}", self.upload_format(self.media.video.bit_depth > 8)));
                    f.push("hwupload".into());
                }
                if deint {
                    f.push("bwdif_cuda=mode=send_frame".into());
                }
                f.push(format!("scale_cuda=w={w}:h={h}:interp_algo=lanczos:format={fmt}"));
            }
            Engine::Cpu => {
                if deint {
                    f.push("bwdif=mode=send_frame".into());
                }
                let matrix = if from_png { ":out_color_matrix=bt709:out_range=limited" } else { "" };
                f.push(format!("scale={w}:{h}:flags=lanczos{matrix}"));
                f.push(format!("format={fmt}"));
            }
        }
        f.join(",")
    }

    /// Colour tags for the output: the source's for the fast method, BT.709 for the AI one.
    fn color_args(&self, from_png: bool) -> Vec<String> {
        if from_png {
            return s(&["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709", "-color_range", "tv"]);
        }
        let c = &self.media.video.color;
        let mut a = Vec::new();
        for (flag, v) in [("-color_primaries", &c.primaries), ("-color_trc", &c.transfer), ("-colorspace", &c.space), ("-color_range", &c.range)] {
            if let Some(v) = v {
                a.push(flag.to_string());
                a.push(v.clone());
            }
        }
        a
    }

    /// Stream selection and audio/subtitle handling, with the source as input `n`.
    fn stream_args(&self, n: usize) -> Vec<String> {
        let mut a = Vec::new();
        a.extend(["-map".to_string(), format!("{}:v:0", if self.choices.method == Method::Ai { 0 } else { n })]);
        a.extend(["-map".into(), format!("{n}:a?")]);
        match self.choices.container {
            Container::Mkv => {
                a.extend(["-map".into(), format!("{n}:s?"), "-map".into(), format!("{n}:t?")]);
                a.extend(s(&["-c:a", "copy", "-c:s", "copy", "-c:t", "copy"]));
                // MP4's text subtitles have no Matroska form; SubRip carries the same text.
                for (i, sub) in self.media.subtitles.iter().enumerate() {
                    if sub.codec == "mov_text" {
                        a.extend([format!("-c:s:{i}"), "srt".into()]);
                    }
                }
            }
            Container::Mp4 => {
                a.extend(s(&["-c:a", "copy"]));
                for (i, audio) in self.media.audio.iter().enumerate() {
                    if !MP4_AUDIO.contains(&audio.codec.as_str()) {
                        let rate = if audio.channels > 2 { "640k" } else { "256k" };
                        a.extend([format!("-c:a:{i}"), "aac".into(), format!("-b:a:{i}"), rate.into()]);
                    }
                }
                a.extend(s(&["-movflags", "+faststart"]));
            }
        }
        a
    }

    fn common() -> Vec<String> {
        s(&["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-progress", "pipe:1", "-nostats"])
    }

    /// The single FFmpeg run of the fast method, writing to `output`.
    pub fn fast_args(&self, output: &Path) -> Vec<String> {
        let mut a = Self::common();
        if self.engine == Engine::Nvidia {
            if self.gpu_decode {
                a.extend(s(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]));
            } else {
                a.extend(s(&["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]));
            }
        }
        a.push("-i".into());
        a.push(self.input.display().to_string());
        a.extend(self.stream_args(0));
        a.push("-vf".into());
        a.push(self.filter(false));
        a.extend(self.encoder_args());
        a.extend(self.color_args(false));
        a.push(output.display().to_string());
        a
    }

    /// Input YUV matrix for turning the source into RGB for the AI model. Untagged video is
    /// BT.709 from 720p up and BT.601 below, as players assume.
    fn source_matrix(&self) -> &'static str {
        match self.media.video.color.space.as_deref() {
            Some("bt709") => "bt709",
            Some("bt470bg" | "smpte170m") => "bt601",
            Some("bt2020nc" | "bt2020c") => "bt2020",
            _ if self.media.short_side() >= 720 => "bt709",
            _ => "bt601",
        }
    }

    /// AI step 1: the source's frames as numbered PNGs in `dir`.
    pub fn extract_args(&self, dir: &Path) -> Vec<String> {
        let mut a = Self::common();
        a.push("-i".into());
        a.push(self.input.display().to_string());
        // A constant rate, so frame n sits at n / rate and step 3 can re-time the PNGs with
        // `-framerate` without drifting from the audio. Game captures and phone video have a
        // variable rate; this duplicates or drops the odd frame to even it out.
        a.extend(s(&["-map", "0:v:0", "-fps_mode", "cfr", "-r", &self.media.video.frame_rate, "-vf"]));
        let deint = if self.choices.deinterlace { "bwdif=mode=send_frame," } else { "" };
        a.push(format!("{deint}scale=in_color_matrix={}:out_range=full,format=rgb24", self.source_matrix()));
        // Fast PNG compression: these files live for minutes and the 9800X3D has cores to spare.
        a.extend(s(&["-compression_level", "1"]));
        a.push(dir.join("%08d.png").display().to_string());
        a
    }

    /// AI step 2: `realesrgan-ncnn-vulkan` arguments. PNG reading and writing on the CPU is
    /// what holds this step back, so `-j 8:2:8` gives each eight threads (the 9800X3D has 16).
    /// Measured on the RTX 5070 Ti, 720p→4K (3x): 1:2:2 (the default) 4.4 fps, 4:2:4 8.5 fps,
    /// 8:2:8 14.1 fps; 16:4:16 was no faster.
    pub fn esrgan_args(&self, from: &Path, to: &Path, model: &str) -> Vec<String> {
        vec![
            "-i".into(),
            from.display().to_string(),
            "-o".into(),
            to.display().to_string(),
            "-n".into(),
            model.into(),
            "-s".into(),
            self.esrgan_factor.to_string(),
            "-f".into(),
            "png".into(),
            "-j".into(),
            "8:2:8".into(),
        ]
    }

    /// AI step 3: encode the upscaled PNGs in `dir`, with audio and subtitles from the source.
    pub fn encode_args(&self, dir: &Path, output: &Path) -> Vec<String> {
        let mut a = Self::common();
        if self.engine == Engine::Nvidia {
            a.extend(s(&["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]));
        }
        a.extend(s(&["-framerate", &self.media.video.frame_rate, "-i"]));
        a.push(dir.join("%08d.png").display().to_string());
        a.push("-i".into());
        a.push(self.input.display().to_string());
        a.extend(self.stream_args(1));
        a.push("-vf".into());
        a.push(self.filter(true));
        a.extend(self.encoder_args());
        a.extend(self.color_args(true));
        a.push("-shortest".into());
        a.push(output.display().to_string());
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{Audio, Color, Subtitle, Video};

    fn media(w: u32, h: u32) -> Media {
        Media {
            path: PathBuf::from("in/clip.mkv"),
            file_size: 1,
            container: "Matroska".into(),
            duration: Some(10.0),
            bit_rate: None,
            video: Video {
                width: w,
                height: h,
                codec: "h264".into(),
                codec_long: String::new(),
                profile: String::new(),
                pix_fmt: "yuv420p".into(),
                bit_depth: 8,
                frame_rate: "24000/1001".into(),
                fps: 23.976,
                frames: Some(240),
                interlaced: false,
                color: Color { primaries: Some("bt709".into()), transfer: Some("bt709".into()), space: Some("bt709".into()), range: Some("tv".into()) },
            },
            audio: vec![Audio { codec: "dts".into(), channels: 6, language: None, title: None }, Audio { codec: "aac".into(), channels: 2, language: None, title: None }],
            subtitles: vec![Subtitle { codec: "subrip".into(), language: None, bitmap: false }],
        }
    }

    fn rtx() -> Gpu {
        Gpu { nvenc: vec![Codec::Av1, Codec::Hevc, Codec::H264], ..Gpu::default() }
    }

    #[test]
    fn sizes_keep_the_aspect_ratio_on_the_short_side() {
        assert_eq!(fit(1920, 1080, 2160), (3840, 2160));
        assert_eq!(fit(1080, 1920, 2160), (2160, 3840));
        assert_eq!(fit(1440, 1080, 2160), (2880, 2160));
        assert_eq!(fit(853, 480, 1080), (1920, 1080));
    }

    #[test]
    fn a_1080p_film_gets_4k_av1_fast_on_the_card() {
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        assert_eq!(o.resolutions.iter().map(|r| r.short).collect::<Vec<_>>(), vec![1440, 2160]);
        assert_eq!(o.recommended.resolution, 2160);
        assert_eq!(o.recommended.method, Method::Fast);
        assert_eq!(o.recommended.codec, Codec::Av1);
        assert!(o.gpu_decode);
        assert!(o.ai.is_err());
    }

    #[test]
    fn low_resolution_sources_get_the_ai_method_when_installed() {
        let o = Offer::new(&media(640, 480), &rtx(), true).unwrap();
        assert_eq!(o.recommended.method, Method::Ai);
        assert_eq!(o.recommended.resolution, 1440, "3x is within the AI model's 4x");
        let o = Offer::new(&media(640, 480), &rtx(), false).unwrap();
        assert_eq!(o.recommended.resolution, 1440, "and 3x is the limit for plain scaling");
    }

    #[test]
    fn hdr_rules_out_ai() {
        let mut m = media(1920, 1080);
        m.video.color.transfer = Some("smpte2084".into());
        let o = Offer::new(&m, &rtx(), true).unwrap();
        assert!(o.ai.is_err());
        assert!(o.notes.iter().any(|n| n.contains("HDR")));
    }

    #[test]
    fn hdr_note_says_what_is_kept() {
        let n = hdr_note(Dynamic::Hdr10, Engine::Nvidia).unwrap();
        assert!(n.contains("keeps its colour tags and HDR10 brightness metadata") && !n.contains("may not"), "{n}");
        assert!(hdr_note(Dynamic::Hdr10, Engine::Cpu).unwrap().contains("may not be carried over"));
        let n = hdr_note(Dynamic::Hlg, Engine::Nvidia).unwrap();
        assert!(n.starts_with("HLG video") && !n.contains("HDR10"), "{n}");
        assert!(hdr_note(Dynamic::Sdr, Engine::Nvidia).is_none());
    }

    #[test]
    fn hdr_video_is_not_offered_8_bit_formats() {
        let mut m = media(1920, 1080);
        m.video.color.transfer = Some("smpte2084".into());
        let o = Offer::new(&m, &rtx(), false).unwrap();
        let uhd = o.resolution(2160).unwrap();
        assert_eq!(o.codecs_for(uhd), vec![Codec::Av1, Codec::Hevc]);
        assert_eq!(o.why_not(Codec::H264, uhd), Some("Not for HDR video: this format is 8-bit and would show banding."));
        let mut c = o.recommended;
        c.codec = Codec::H264;
        assert!(o.plan(&c, PathBuf::from("o.mkv"), "").is_err());
        // SDR still gets H.264.
        let sdr = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        assert!(sdr.codecs_for(sdr.resolution(2160).unwrap()).contains(&Codec::H264));
    }

    #[test]
    fn hdr_video_with_only_an_8_bit_encoder_is_refused() {
        let mut m = media(1920, 1080);
        m.video.color.transfer = Some("smpte2084".into());
        let gpu = Gpu { nvenc: vec![Codec::H264], ..Gpu::default() };
        assert!(Offer::new(&m, &gpu, false).is_err());
    }

    #[test]
    fn h264_is_not_offered_when_4k_is_wider_than_4096() {
        let wide = Offer::new(&media(2560, 1080), &rtx(), false).unwrap();
        let uhd = wide.resolution(2160).unwrap();
        assert!(uhd.width > 4096, "{uhd:?}");
        assert!(!wide.codecs_for(uhd).contains(&Codec::H264));
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        assert!(o.codecs_for(o.resolution(2160).unwrap()).contains(&Codec::H264));
    }

    #[test]
    fn nothing_above_4k_is_offered() {
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        assert!(o.resolution(4320).is_none());
        assert!(Offer::new(&media(3840, 2160), &rtx(), false).is_err());
    }

    #[test]
    fn the_fast_path_keeps_frames_on_the_card() {
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        let plan = o.plan(&o.recommended, PathBuf::from("out.mkv"), "").unwrap();
        let a = plan.fast_args(Path::new("out.partial.mkv")).join(" ");
        assert!(a.contains("-hwaccel cuda -hwaccel_output_format cuda -i in/clip.mkv"), "{a}");
        assert!(a.contains("-vf scale_cuda=w=3840:h=2160:interp_algo=lanczos:format=p010le"), "{a}");
        assert!(a.contains("-c:v av1_nvenc -preset p6 -tune hq -rc vbr -cq 21 -b:v 0 -multipass qres"), "{a}");
        assert!(a.contains("-color_primaries bt709"), "{a}");
        assert!(a.contains("-map 0:s? -map 0:t? -c:a copy"), "{a}");
    }

    #[test]
    fn unsupported_decodes_are_uploaded() {
        let mut m = media(1920, 1080);
        m.video.codec = "prores".into();
        m.video.pix_fmt = "yuv422p10le".into();
        m.video.bit_depth = 10;
        m.video.interlaced = true;
        let o = Offer::new(&m, &rtx(), false).unwrap();
        assert!(!o.gpu_decode);
        let plan = o.plan(&o.recommended, PathBuf::from("o.mkv"), "").unwrap();
        assert_eq!(plan.filter(false), "format=p010le,hwupload,bwdif_cuda=mode=send_frame,scale_cuda=w=3840:h=2160:interp_algo=lanczos:format=p010le");
        assert!(plan.fast_args(Path::new("o.mkv")).join(" ").contains("-init_hw_device cuda=gpu -filter_hw_device gpu -i"));
    }

    #[test]
    fn mp4_converts_what_it_cannot_carry() {
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        assert_eq!(o.mp4_losses().len(), 2);
        let mut c = o.recommended;
        c.container = Container::Mp4;
        c.codec = Codec::Hevc;
        let a = o.plan(&c, PathBuf::from("o.mp4"), "").unwrap().fast_args(Path::new("o.mp4")).join(" ");
        assert!(a.contains("-c:a copy -c:a:0 aac -b:a:0 640k"), "{a}");
        assert!(!a.contains("0:s?"), "{a}");
        assert!(a.contains("-tag:v hvc1"), "{a}");
    }

    #[test]
    fn nvenc_hevc_is_not_held_to_the_main_tier_bitrate() {
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        let args = |codec| {
            let mut c = o.recommended;
            c.codec = codec;
            o.plan(&c, PathBuf::from("o.mkv"), "").unwrap().encoder_args().join(" ")
        };
        assert!(args(Codec::Hevc).contains("-tier high -maxrate 160M -bufsize 160M"), "{}", args(Codec::Hevc));
        assert!(!args(Codec::Av1).contains("-maxrate"));
        assert!(!args(Codec::H264).contains("-maxrate"));
    }

    #[test]
    fn nvenc_av1_and_hevc_split_frames_across_both_engines() {
        let o = Offer::new(&media(1920, 1080), &rtx(), false).unwrap();
        let args = |codec| {
            let mut c = o.recommended;
            c.codec = codec;
            o.plan(&c, PathBuf::from("o.mkv"), "").unwrap().encoder_args().join(" ")
        };
        assert!(args(Codec::Av1).contains("-split_encode_mode 2"));
        assert!(args(Codec::Hevc).contains("-split_encode_mode 2"));
        assert!(!args(Codec::H264).contains("-split_encode_mode"));
    }

    #[test]
    fn the_ai_path_extracts_upscales_and_reencodes() {
        let o = Offer::new(&media(640, 480), &rtx(), true).unwrap();
        let plan = o.plan(&o.recommended, PathBuf::from("o.mkv"), "realesr-animevideov3").unwrap();
        assert_eq!(plan.esrgan_factor, 3);
        let r = plan.esrgan_args(Path::new("f"), Path::new("u"), "realesr-animevideov3").join(" ");
        assert_eq!(r, "-i f -o u -n realesr-animevideov3 -s 3 -f png -j 8:2:8");
        let x = plan.extract_args(Path::new("f")).join(" ");
        assert!(x.contains("scale=in_color_matrix=bt709:out_range=full,format=rgb24"), "{x}");
        assert!(x.contains("-fps_mode cfr -r 24000/1001"), "{x}");
        let e = plan.encode_args(Path::new("u"), Path::new("o.mkv")).join(" ");
        assert!(e.contains("-framerate 24000/1001 -i u"), "{e}");
        assert!(e.contains("-map 0:v:0 -map 1:a?"), "{e}");
        assert!(e.contains("format=p010le,hwupload,scale_cuda=w=1920:h=1440"), "{e}");
        assert!(o.ai_scratch_bytes(o.resolution(1440).unwrap()) > 0);
    }

    #[test]
    fn cpu_fallback_uses_software_encoders() {
        let gpu = Gpu { software: vec![Codec::Hevc], ..Gpu::default() };
        let o = Offer::new(&media(1280, 720), &gpu, false).unwrap();
        assert_eq!(o.engine, Engine::Cpu);
        let a = o.plan(&o.recommended, PathBuf::from("o.mkv"), "").unwrap().fast_args(Path::new("o.mkv")).join(" ");
        assert!(a.contains("scale=3840:2160:flags=lanczos,format=yuv420p10le -c:v libx265 -preset slow -crf 20"), "{a}");
        assert!(!a.contains("cuda"));
    }

    #[test]
    fn outputs_sit_next_to_the_source() {
        assert_eq!(default_output(Path::new("v/clip.mp4"), 3840, 2160, Container::Mkv), Path::new("v").join("clip (upscaled 3840x2160).mkv"));
    }
}
