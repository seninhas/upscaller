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
//!   *AI* (a neural network on the graphics card; restores detail, slower, needs
//!   scratch disk space, SDR only because it works on 8-bit RGB pictures).
//! - **Format**: AV1 (smallest files; the 5070 Ti encodes it in hardware), HEVC (plays on
//!   most TVs), H.264 (plays everywhere, biggest files). AV1 and HEVC are written in 10-bit,
//!   which costs the card nothing and avoids banding in skies and gradients after scaling.
//! - **Quality**: three NVENC presets, Balanced to Maximum.
//! - **Container**: MKV keeps every audio and subtitle track as is; MP4 plays on more
//!   devices but cannot carry picture subtitles, and some audio formats are converted.
//! - **For editing**: ProRes and DNxHR, made on the CPU, in a `.mov` with uncompressed sound.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::gpu::Gpu;
use crate::look::{Grade, TableFile};
use crate::media::{Dynamic, Media};
use crate::repair::{Noise, Repair};
use crate::smooth::Smoother;
use crate::sound::Sound;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Av1,
    Hevc,
    H264,
    /// ProRes 422 HQ, for editing programs.
    #[value(name = "prores")]
    ProRes,
    /// DNxHR HQX, the same from Avid.
    #[value(name = "dnxhr")]
    DnxHr,
}

impl Codec {
    /// The formats for editing programs: every frame whole, 10 bits, 4:2:2, in a `.mov`.
    pub const EDITING: [Codec; 2] = [Codec::ProRes, Codec::DnxHr];

    pub fn for_editing(self) -> bool {
        Self::EDITING.contains(&self)
    }

    /// Encoder, quality and pixel format of a format for editing.
    ///
    /// `prores_aw` over `prores_ks`: measured on a Ryzen 7 9800X3D it was four times as fast to
    /// 4K (82 against 21 fps) and closer to the source, most of all in grain, where it takes
    /// more room instead.
    pub fn editing_args(self) -> Vec<String> {
        s(match self {
            Codec::DnxHr => &["-c:v", "dnxhd", "-profile:v", "dnxhr_hqx", "-pix_fmt", "yuv422p10le"],
            _ => &["-c:v", "prores_aw", "-profile:v", "3", "-vendor", "apl0", "-pix_fmt", "yuv422p10le"],
        })
    }

    pub fn nvenc(self) -> &'static str {
        match self {
            Codec::Av1 => "av1_nvenc",
            Codec::Hevc => "hevc_nvenc",
            Codec::H264 => "h264_nvenc",
            // No card writes these.
            Codec::ProRes | Codec::DnxHr => self.software(),
        }
    }

    pub fn software(self) -> &'static str {
        match self {
            Codec::Av1 => "libsvtav1",
            Codec::Hevc => "libx265",
            Codec::H264 => "libx264",
            Codec::ProRes => "prores_aw",
            Codec::DnxHr => "dnxhd",
        }
    }

    /// Software/fallback encoder for `gpu`: uses Windows Media Foundation (`hevc_mf` / `h264_mf`)
    /// when available on LGPL FFmpeg builds that omit GPL `libx265` / `libx264`.
    pub fn software_for(self, gpu: &Gpu) -> &'static str {
        match self {
            Codec::Hevc if gpu.hevc_mf && !gpu.has_libx265 => "hevc_mf",
            Codec::H264 if gpu.h264_mf && !gpu.has_libx264 => "h264_mf",
            _ => self.software(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Codec::Av1 => "AV1",
            Codec::Hevc => "HEVC (H.265)",
            Codec::H264 => "H.264",
            Codec::ProRes => "ProRes 422 HQ",
            Codec::DnxHr => "DNxHR HQX",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Codec::Av1 => "Smallest files at the same quality. Plays on recent PCs, phones, TVs and YouTube.",
            Codec::Hevc => "Plays on almost every TV and phone from the last ten years.",
            Codec::H264 => "Plays on anything, but files are about twice the size. Up to 4096 wide.",
            Codec::ProRes => "For editing programs, with uncompressed sound, in a .mov. Many times larger: about 6 GB a minute at 4K30, less for calm pictures and more for grainy ones.",
            Codec::DnxHr => "For editing programs such as Avid and DaVinci Resolve, with uncompressed sound, in a .mov. Always the same size: about 6.6 GB a minute at 4K30.",
        }
    }

    /// Longest side NVENC accepts for this codec.
    pub fn max_side(self) -> u32 {
        match self {
            Codec::H264 => 4096,
            _ => 8192,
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
            Method::Ai => "AI detail",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Method::Fast => "Sharp Lanczos scaling on the GPU. Many times faster than real time. Adds no detail that isn't there.",
            Method::Ai => "A neural network redraws detail. Best for animation and soft or low-resolution video. Slower, and needs room for the video's parts while it works.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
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
            Quality::Balanced => "Smallest files and the fastest encode. Looks the same as the source to most eyes.",
            Quality::High => "Hard to tell from the source even up close. The best trade-off.",
            Quality::Maximum => "Extra margin for archiving or editing later. Biggest files, slowest encode.",
        }
    }
}

/// Neural upscaling model family for the AI method.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AiStyle {
    /// SPAN 4× (or native 2×): fast, natural detail without oversharpening.
    #[default]
    Natural,
    /// SRVGGNetCompact (`realesr-general-x4v3`): balanced restoration and speed.
    Balanced,
    /// `PLKSR-tiny` (video) / `RealPLKSR` (photo): crisp detail at practical speed.
    Sharp,
    /// `TemporalSPAN`: multi-frame temporal consistency for video.
    Temporal,
    /// Real-ESRGAN `x4plus`: legacy heavy 4× model for very soft SD footage.
    #[value(name = "legacy-x4")]
    LegacyX4,
}

impl AiStyle {
    pub const ALL: [AiStyle; 5] = [AiStyle::Natural, AiStyle::Balanced, AiStyle::Sharp, AiStyle::Temporal, AiStyle::LegacyX4];

    pub fn label(self) -> &'static str {
        match self {
            AiStyle::Natural => "Natural",
            AiStyle::Balanced => "Balanced",
            AiStyle::Sharp => "Sharp",
            AiStyle::Temporal => "Temporal",
            AiStyle::LegacyX4 => "Legacy 4×",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            AiStyle::Natural => "Fast, natural detail with SPAN. Good default for most video and photos.",
            AiStyle::Balanced => "Balanced de-blocking and detail with SRVGGNetCompact (realesr-general-x4v3).",
            AiStyle::Sharp => "Crisp detail with PLKSR-tiny on video and RealPLKSR on photos.",
            AiStyle::Temporal => "Multi-frame TemporalSPAN for steadier fine textures across moving video.",
            AiStyle::LegacyX4 => "Heavy Real-ESRGAN x4plus model for very soft low-resolution footage.",
        }
    }

    pub fn video_supported(self) -> bool {
        matches!(self, AiStyle::Natural | AiStyle::Balanced | AiStyle::Sharp | AiStyle::Temporal | AiStyle::LegacyX4)
    }

    pub fn picture_supported(self) -> bool {
        !matches!(self, AiStyle::Temporal)
    }

    pub fn is_sharp_like(self) -> bool {
        matches!(self, AiStyle::Sharp | AiStyle::LegacyX4)
    }

    /// Maps the legacy two-way `sharp: bool` flag onto `AiStyle`.
    pub fn from_legacy_sharp(sharp: bool) -> Self {
        if sharp { AiStyle::LegacyX4 } else { AiStyle::Natural }
    }

    /// Parses a user- or phone-supplied style token (case-insensitive).
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "natural" | "span" => Some(AiStyle::Natural),
            "balanced" | "srvgg" => Some(AiStyle::Balanced),
            "sharp" | "plksr" => Some(AiStyle::Sharp),
            "temporal" | "temporal-span" => Some(AiStyle::Temporal),
            "legacy-x4" | "legacyx4" | "x4plus" => Some(AiStyle::LegacyX4),
            _ => None,
        }
    }
}

/// Perceptual quality target (VMAF 80–99) for closed-loop rate-control search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetVmaf {
    pub score: u8,
}

impl TargetVmaf {
    pub const MIN: u8 = 80;
    pub const MAX: u8 = 99;
    pub const DEFAULT: u8 = 95;

    pub fn new(score: u8) -> Result<Self> {
        if !(Self::MIN..=Self::MAX).contains(&score) {
            bail!("target VMAF must be between {} and {} (got {score})", Self::MIN, Self::MAX);
        }
        Ok(Self { score })
    }
}

impl Default for TargetVmaf {
    fn default() -> Self {
        Self { score: Self::DEFAULT }
    }
}

impl std::fmt::Display for TargetVmaf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VMAF {}", self.score)
    }
}

impl std::str::FromStr for TargetVmaf {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let score: u8 = s.trim().parse().map_err(|_| format!("expected an integer between {} and {}", Self::MIN, Self::MAX))?;
        Self::new(score).map_err(|e| e.to_string())
    }
}

/// Either a fixed encoder preset or a perceptual VMAF target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityTarget {
    Preset(Quality),
    TargetVmaf(TargetVmaf),
}

impl QualityTarget {
    pub fn label(self) -> String {
        match self {
            QualityTarget::Preset(q) => q.label().to_string(),
            QualityTarget::TargetVmaf(v) => v.to_string(),
        }
    }

    pub fn preset_fallback(self) -> Quality {
        match self {
            QualityTarget::Preset(q) => q,
            QualityTarget::TargetVmaf(v) if v.score >= 97 => Quality::Maximum,
            QualityTarget::TargetVmaf(v) if v.score >= 93 => Quality::High,
            QualityTarget::TargetVmaf(_) => Quality::Balanced,
        }
    }
}

/// Optional v1.0 overrides layered onto [`Choices`] when constructing a [`Plan`] via
/// [`Offer::plan_with`], keeping existing [`Choices`] callers source-compatible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanOverrides {
    pub style: Option<AiStyle>,
    pub preclean: bool,
    pub target_vmaf: Option<TargetVmaf>,
    pub cq_override: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Container {
    Mkv,
    Mp4,
    /// What the formats for editing go in. It comes with them and can't be chosen (see
    /// [`Choices::container`]).
    #[serde(skip)]
    #[value(skip)]
    Mov,
}

impl Container {
    pub fn ext(self) -> &'static str {
        match self {
            Container::Mkv => "mkv",
            Container::Mp4 => "mp4",
            Container::Mov => "mov",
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

/// In the message for a video or picture that is as big as the app makes them already.
pub const LARGEST_MADE: &str = "the largest size this app makes";

/// Is `why` (from an `Offer::new`) that there is nothing to upscale? A link's original is
/// kept then, as finished.
pub fn is_largest_already(why: &str) -> bool {
    why.contains(LARGEST_MADE)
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Choices {
    /// Short side of the output.
    pub resolution: u32,
    pub method: Method,
    pub codec: Codec,
    /// Not for the formats for editing, which have one quality.
    pub quality: Quality,
    /// What was chosen; [`Choices::container`] is what the file will be.
    pub container: Container,
    pub deinterlace: bool,
    /// AV1 only: NVENC's slowest tuning, for smaller files at the same quality.
    pub smaller: bool,
    /// AI method, SPAN engine only: the Sharp style (Real-ESRGAN x4plus) instead of Natural
    /// (SPAN). Much slower; for soft, low-resolution video.
    pub sharp: bool,
    /// Optional trim start time (seconds from the beginning of the video).
    pub trim_start: Option<f64>,
    /// Optional trim end time (seconds from the beginning of the video).
    pub trim_end: Option<f64>,
    /// A place the user marked in their own video, filled in from what is around it.
    pub clean: Option<Area>,
    /// Twice the frame rate, with frames made in between (see [`crate::smooth`]).
    pub smooth: bool,
    /// Optional ONNX face restoration strength (`0.1..=1.0`, `None` = off).
    #[serde(default)]
    pub faces: Option<f32>,
    /// Colour correction, for SDR (see [`crate::look::Grade`]).
    #[serde(default)]
    pub colours: Grade,
    /// What to repair in an old video (see [`crate::repair`]).
    #[serde(default)]
    pub repair: Repair,
    /// What to do with the sound (see [`crate::sound`]). Nothing: it is copied.
    #[serde(default)]
    pub sound: Sound,
}

impl Choices {
    /// The kind of file it becomes.
    pub fn container(&self) -> Container {
        if self.codec.for_editing() { Container::Mov } else { self.container }
    }

    /// These, with what is about one video alone taken from `was`.
    pub fn keeping(self, was: &Choices) -> Self {
        let repair = Repair { noise: self.repair.noise, ..was.repair };
        Self { deinterlace: was.deinterlace, trim_start: was.trim_start, trim_end: was.trim_end, clean: was.clean, repair, ..self }
    }

    /// The [`AiStyle`] implied by the legacy `sharp` flag.
    pub fn ai_style(&self) -> AiStyle {
        AiStyle::from_legacy_sharp(self.sharp)
    }

    /// The [`QualityTarget`] implied by `self.quality`.
    pub fn quality_target(&self) -> QualityTarget {
        QualityTarget::Preset(self.quality)
    }
}

/// A box in the source's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Area {
    /// The box between two corners given as fractions of the picture. None if it is too small
    /// to be meant. One pixel stays free at the edges: the filling is made from what is around.
    pub fn between(a: (f32, f32), b: (f32, f32), (width, height): (u32, u32)) -> Option<Self> {
        let span = |p: f32, q: f32, size: u32| {
            let at = |v: f32| (v.clamp(0.0, 1.0) * size as f32).round() as u32;
            let (from, to) = (at(p.min(q)).max(1), at(p.max(q)).min(size.saturating_sub(1)));
            (to >= from + 4).then_some((from, to - from))
        };
        let ((x, w), (y, h)) = (span(a.0, b.0, width)?, span(a.1, b.1, height)?);
        Some(Self { x, y, w, h })
    }

    /// Whether it fits in a picture of that size, with the pixel to spare.
    fn fits(self, (width, height): (u32, u32)) -> bool {
        let one = |at: u32, len: u32, size: u32| at >= 1 && len >= 1 && at.checked_add(len).is_some_and(|end| end < size);
        one(self.x, self.w, width) && one(self.y, self.h, height)
    }
}

impl std::str::FromStr for Area {
    type Err = String;

    /// `x,y,width,height` in pixels.
    fn from_str(s: &str) -> Result<Self, String> {
        let n: Vec<u32> = s.split(',').map(|p| p.trim().parse().map_err(|_| "expected x,y,width,height in pixels".to_string())).collect::<Result<_, _>>()?;
        let [x, y, w, h] = n[..] else { return Err("expected x,y,width,height in pixels".into()) };
        Ok(Self { x, y, w, h })
    }
}

/// Choices someone made before, carried over to the next file where they fit it: the window
/// app remembers them, and `upscaler watch` takes them from its settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferred {
    /// Short side of the output.
    pub resolution: Option<u32>,
    pub codec: Option<Codec>,
    pub quality: Option<Quality>,
    pub container: Option<Container>,
    pub smaller: Option<bool>,
    // The AI style isn't remembered: Sharp is right for soft, small video and too slow for
    // the rest, so each video gets the style recommended for it.
}

/// All the settings a preset holds: those that aren't about one video alone, as its trim is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    #[serde(flatten)]
    pub preferred: Preferred,
    /// None: what is recommended for each video. So with the style.
    pub method: Option<Method>,
    pub sharp: Option<bool>,
    pub smooth: bool,
    pub faces: Option<f32>,
    pub colours: Grade,
    pub noise: Noise,
    pub sound: Sound,
}

impl From<Preferred> for Saved {
    fn from(preferred: Preferred) -> Self {
        Self { preferred, ..Self::default() }
    }
}

impl Saved {
    /// In a few words, e.g. "4K, AI detail (Sharp), HEVC (H.265), High, MKV".
    pub fn describe(&self) -> String {
        let p = &self.preferred;
        let style = |s: bool| if s { " (Sharp)" } else { " (Natural)" };
        let mut out = Vec::new();
        out.extend(p.resolution.map(|r| if r == 2160 { "4K".into() } else { format!("{r}p") }));
        out.extend(self.method.map(|m| match m {
            Method::Fast => "Fast".into(),
            Method::Ai => format!("AI detail{}", self.sharp.map_or("", style)),
        }));
        out.extend(p.codec.map(|c| c.label().into()));
        // The quality and the kind of file come with a format for editing.
        if !p.codec.is_some_and(Codec::for_editing) {
            out.extend(p.quality.map(|q| q.label().into()));
            out.extend(p.container.map(|c| c.ext().to_uppercase()));
        }
        out.extend(p.smaller.filter(|&s| s).map(|_| "smaller files".into()));
        out.extend(self.smooth.then(|| "smoother motion".into()));
        out.extend(self.faces.map(|f| format!("faces {:.0}%", f * 100.0)));
        out.extend((!self.colours.is_neutral()).then(|| self.colours.describe()));
        out.extend((self.noise != Noise::Off).then(|| format!("less noise ({})", self.noise.label().to_lowercase())));
        out.extend((!self.sound.is_none()).then(|| self.sound.describe()));
        out.join(", ")
    }

    /// What of this a video didn't get, in a few words each.
    pub fn missed(&self, got: &Choices) -> Vec<&'static str> {
        let p = &self.preferred;
        let ai = self.method == Some(Method::Ai);
        [
            (p.resolution.is_some_and(|r| r != got.resolution), "the size"),
            (p.codec.is_some_and(|c| c != got.codec), "the format"),
            (ai && got.method != Method::Ai, "AI detail"),
            (ai && got.method == Method::Ai && self.sharp == Some(true) && !got.sharp, "the Sharp style"),
            (self.smooth && !got.smooth, "smoother motion"),
            (self.faces.is_some() && got.faces.is_none(), "restored faces"),
            (self.colours != got.colours, "the colours"),
            (self.noise != got.repair.noise, "less noise"),
        ]
        .into_iter()
        .filter_map(|(missed, what)| missed.then_some(what))
        .collect()
    }
}

/// What someone asks for when they send a file from their phone, or have files come by
/// themselves. It holds where the file's own offer has it; otherwise the file gets what it would
/// have got without.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wish {
    /// The settings to start from, by name (see [`crate::preset`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub style: Option<Style>,
    pub size: Option<WishedSize>,
    /// A photograph of an old photo, to be repaired (see [`crate::old_photo`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub old_photo: bool,
    /// For an old photo: restore faces, which can change how someone looks.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub faces: bool,
}

/// The two AI styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    Natural,
    Sharp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WishedSize {
    #[serde(rename = "2x")]
    Twice,
    #[serde(rename = "4k")]
    FourK,
}

impl Wish {
    /// From a phone's words. One this version doesn't know, from a newer app, is no wish.
    pub fn parse(style: Option<&str>, size: Option<&str>) -> Self {
        Self {
            style: match style {
                Some("natural") => Some(Style::Natural),
                Some("sharp") => Some(Style::Sharp),
                _ => None,
            },
            size: match size {
                Some("2x") => Some(WishedSize::Twice),
                Some("4k") => Some(WishedSize::FourK),
                _ => None,
            },
            ..Self::default()
        }
    }

    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

impl From<&Choices> for Preferred {
    fn from(c: &Choices) -> Self {
        Self { resolution: Some(c.resolution), codec: Some(c.codec), quality: Some(c.quality), container: Some(c.container), smaller: Some(c.smaller) }
    }
}

/// The runtime that runs the AI model in ONNX Runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// NVIDIA's TensorRT for RTX: the fastest on GeForce RTX cards.
    TensorRtRtx,
    /// Microsoft's DirectML: any DirectX 12 graphics card, about half the speed.
    DirectMl,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Provider::TensorRtRtx => "TensorRT-RTX",
            Provider::DirectMl => "DirectML",
        }
    }
}

/// What runs the AI method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AiEngine {
    /// SPAN in ONNX Runtime, frames passed over pipes: no scratch frames on disk.
    Span(Provider),
}

impl AiEngine {
    pub fn label(self) -> String {
        match self {
            AiEngine::Span(p) => format!("SPAN on {}", p.label()),
        }
    }
}

/// What the app offers for one file.
#[derive(Debug, Clone)]
pub struct Offer {
    pub media: Media,
    pub engine: Engine,
    pub resolutions: Vec<Resolution>,
    /// `Err(reason)` when the AI method cannot be used for this file or on this PC.
    pub ai: Result<(), String>,
    pub ai_engine: Option<AiEngine>,
    pub codecs: Vec<Codec>,
    /// NVDEC can read this file (else the CPU decodes and uploads frames to the card).
    pub gpu_decode: bool,
    /// The "smaller files" AV1 setting works here (see [`nvenc_cq`]).
    pub smaller_ok: bool,
    /// Codecs the card splits each frame for across its two encoders ([`Gpu::split_encode`]).
    pub split_encode: Vec<Codec>,
    /// The Sharp AI style can be used: the ONNX engine runs the AI method, and the video is
    /// at most 720p (x4plus at 4x of anything bigger needs more memory and time than is sane).
    pub sharp_ok: bool,
    /// `Err(reason)` when the Sharp style's model file isn't on this PC (see
    /// [`Offer::with_sharp_model`]).
    pub sharp_model: Result<(), String>,
    /// Whether the optional native 2× SPAN model for the active provider was found (see
    /// [`Offer::with_span2x_model`]).
    pub span2x_model: bool,
    /// Whether the ONNX face restoration models (YuNet + GFPGAN/CodeFormer) were found (see
    /// [`Offer::with_face_models`]).
    pub face_models: bool,
    /// Optional v1.0 AI models available on this PC.
    pub srvgg_balanced_model: bool,
    pub plksr_tiny_model: bool,
    pub temporal_span_model: bool,
    pub preclean_model: bool,
    /// Video AI styles currently usable for this file on this PC.
    pub available_styles: Vec<AiStyle>,
    /// Extended FFmpeg / GPU capabilities propagated from [`Gpu`].
    pub libplacebo: bool,
    pub libvmaf_cuda: bool,
    pub libvmaf: bool,
    pub xpsnr: bool,
    pub hevc_mf: bool,
    pub h264_mf: bool,
    pub has_libx265: bool,
    pub has_libx264: bool,
    /// The filters for repairing that this FFmpeg has ([`Gpu::filters`]).
    pub filters: Vec<String>,
    /// What makes smoother motion, or `Err(reason)` (see [`Offer::with_smoother`]).
    pub smoother: Result<Smoother, String>,
    pub recommended: Choices,
    /// Things worth telling the user about this file, in plain words.
    pub notes: Vec<String>,
}

const NVDEC_CODECS: &[&str] = &["h264", "hevc", "av1", "vp9", "vp8", "mpeg2video", "mpeg4", "vc1"];
const NVDEC_FORMATS: &[&str] = &["yuv420p", "yuvj420p", "nv12", "yuv420p10le", "p010le"];
/// 4:2:2 that the RTX 50 series' decoder reads, for H.264 and HEVC only. Measured on an
/// RTX 5070 Ti: 8- and 10-bit 4:2:2 in both decode on the card. Older cards can't, so this
/// depends on the card's generation.
const NVDEC_422_CODECS: &[&str] = &["h264", "hevc"];
const NVDEC_422_FORMATS: &[&str] = &["yuv422p", "yuvj422p", "yuv422p10le"];

/// Whether NVDEC on `gpu` reads this codec and pixel format.
fn nvdec_reads(gpu: &Gpu, codec: &str, pix_fmt: &str) -> bool {
    (NVDEC_CODECS.contains(&codec) && NVDEC_FORMATS.contains(&pix_fmt))
        || (gpu.decodes_422() && NVDEC_422_CODECS.contains(&codec) && NVDEC_422_FORMATS.contains(&pix_fmt))
}
/// Audio an MP4 can hold as is; anything else becomes AAC.
const MP4_AUDIO: &[&str] = &["aac", "ac3", "eac3", "mp3", "opus", "flac", "alac"];

impl Offer {
    pub fn new(media: &Media, gpu: &Gpu, ai_engine: Option<AiEngine>) -> Result<Self> {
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
            bail!("this video is already {w} × {h}; 4K is {LARGEST_MADE}");
        }
        let engine = if gpu.has_nvenc() { Engine::Nvidia } else { Engine::Cpu };
        let codecs = gpu.codecs().to_vec();
        if codecs.is_empty() {
            bail!("no working video encoder was found in this FFmpeg build");
        }

        let ai = if ai_engine.is_none() {
            Err("No AI runtime was found on this PC.".into())
        } else {
            Ok(())
        };

        // Frames that stay on the card can't be turned upright.
        let gpu_decode = engine == Engine::Nvidia && !media.video.rotated && nvdec_reads(gpu, &media.video.codec, &media.video.pix_fmt);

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

        let mut codecs = codecs;
        codecs.extend(&gpu.editing);

        let mut notes = Vec::new();
        match engine {
            Engine::Nvidia if gpu_decode => notes.push("Decoding, scaling and encoding all run on the graphics card.".to_string()),
            Engine::Nvidia if media.video.rotated => notes.push("This video is stored on its side, so the CPU decodes and turns it and the card does the rest.".to_string()),
            Engine::Nvidia => notes.push(format!(
                "The card's decoder can't read {} ({}), so the CPU decodes it and the card does the rest.",
                media.video.codec, media.video.pix_fmt
            )),
            Engine::Cpu => notes.push("NVIDIA's encoder is not available, so everything runs on the CPU. This is much slower.".to_string()),
        }
        if let Some(note) = hdr_note(media.dynamic(), engine) {
            notes.push(note.to_string());
        }
        if media.dynamic() != Dynamic::Sdr && ai.is_ok() {
            notes.push("HDR AI detail runs in BT.2100 ICtCp perceptual intensity space, preserving BT.2020 color and peak highlights.".into());
        }
        if media.has_dynamic_hdr() {
            let mut tags = Vec::new();
            if let Some(p) = media.dv_profile() {
                tags.push(format!("Dolby Vision Profile {p}"));
            }
            if media.has_hdr10plus() {
                tags.push("HDR10+".into());
            }
            notes.push(format!("Dynamic HDR metadata detected ({}): preserved via safe bitstream multiplexing.", tags.join(" + ")));
        }
        if media.video.interlaced {
            notes.push("The video is interlaced. Deinterlacing is switched on.".into());
        }

        let sharp_ok = matches!(ai_engine, Some(AiEngine::Span(_))) && ai.is_ok() && media.short_side() <= SHARP_MAX;
        let mut available_styles = Vec::new();
        if ai.is_ok() && matches!(ai_engine, Some(AiEngine::Span(_))) {
            available_styles.push(AiStyle::Natural);
            if sharp_ok {
                available_styles.push(AiStyle::LegacyX4);
            }
        }
        Ok(Self {
            media: media.clone(),
            engine,
            resolutions,
            ai,
            ai_engine,
            codecs,
            gpu_decode,
            smaller_ok: engine == Engine::Nvidia && gpu.av1_uhq,
            split_encode: gpu.split_encode.clone(),
            sharp_ok,
            sharp_model: Ok(()),
            span2x_model: false,
            face_models: false,
            srvgg_balanced_model: false,
            plksr_tiny_model: false,
            temporal_span_model: false,
            preclean_model: false,
            available_styles,
            libplacebo: gpu.libplacebo,
            libvmaf_cuda: gpu.libvmaf_cuda,
            libvmaf: gpu.libvmaf,
            xpsnr: gpu.xpsnr,
            hevc_mf: gpu.hevc_mf,
            h264_mf: gpu.h264_mf,
            has_libx265: gpu.has_libx265,
            has_libx264: gpu.has_libx264,
            filters: gpu.filters.clone(),
            smoother: Err("Smoother motion needs ComfyUI.".into()),
            recommended: Choices {
                resolution,
                method,
                codec,
                quality: Quality::High,
                container: Container::Mkv,
                deinterlace: media.video.interlaced,
                smaller: false,
                sharp: sharp_ok && media.short_side() <= SHARP_RECOMMENDED_MAX,
                trim_start: None,
                trim_end: None,
                clean: None,
                smooth: false,
                faces: None,
                colours: Grade::default(),
                repair: Repair::default(),
                sound: Sound::default(),
            },
            notes,
        })
    }

    /// Says whether the Sharp style's model file was found ([`crate::tools::Tools::x4plus`]):
    /// without it Sharp is shown but can't be picked, and isn't recommended.
    pub fn with_sharp_model(mut self, found: bool) -> Self {
        if !found {
            self.sharp_model = Err(crate::onnx::x4plus_missing());
            self.recommended.sharp = false;
            self.available_styles.retain(|&s| s != AiStyle::LegacyX4);
        } else if self.sharp_ok && !self.available_styles.contains(&AiStyle::LegacyX4) {
            self.available_styles.push(AiStyle::LegacyX4);
        }
        self
    }

    /// Registers optional v1.0 AI models found on this PC so [`Offer::available_styles`] and
    /// [`Offer::plan_with`] expose `Balanced` (`SRVGGNetCompact`), `Sharp` (`PLKSR-tiny`),
    /// `Temporal` (`TemporalSPAN`), and 1× SD pre-cleaning.
    pub fn with_v1_models(mut self, srvgg_balanced: bool, plksr_tiny: bool, temporal_span: bool, preclean_sd: bool) -> Self {
        self.srvgg_balanced_model = srvgg_balanced;
        self.plksr_tiny_model = plksr_tiny;
        self.temporal_span_model = temporal_span;
        self.preclean_model = preclean_sd;
        if self.ai.is_ok() && matches!(self.ai_engine, Some(AiEngine::Span(_))) {
            let mut styles = vec![AiStyle::Natural];
            if srvgg_balanced {
                styles.push(AiStyle::Balanced);
            }
            if plksr_tiny {
                styles.push(AiStyle::Sharp);
            }
            if temporal_span {
                styles.push(AiStyle::Temporal);
            }
            if self.sharp_ok && self.sharp_model.is_ok() {
                styles.push(AiStyle::LegacyX4);
            }
            self.available_styles = styles;
        }
        self
    }

    /// Whether `style` is available for this video on this PC.
    pub fn supports_style(&self, style: AiStyle) -> bool {
        style.video_supported() && self.available_styles.contains(&style)
    }

    /// Whether perceptual Target-VMAF closed-loop rate control can run with this FFmpeg build.
    pub fn supports_target_vmaf(&self) -> bool {
        self.libvmaf_cuda || self.libvmaf || self.xpsnr
    }

    /// Says whether the optional 2× SPAN model file for the active provider was found
    /// ([`crate::tools::Tools::span2x`]): when present, upscales of at most 2× use it.
    pub fn with_span2x_model(mut self, found: bool) -> Self {
        self.span2x_model = found;
        self
    }

    /// Says whether the ONNX face restoration models were found ([`crate::tools::Tools::face`]).
    pub fn with_face_models(mut self, found: bool) -> Self {
        self.face_models = found;
        self
    }

    /// Whether ONNX face restoration can run on this video (requires SDR + AI method + models).
    pub fn can_faces(&self) -> Result<(), String> {
        self.ai.as_ref().map_err(Clone::clone)?;
        if !self.face_models {
            return Err("Face restoration models are not installed.".into());
        }
        Ok(())
    }

    /// The recommendation, with each preferred choice swapped in where this file allows it.
    /// The method stays the recommended one: whether AI is worth it depends on the source.
    pub fn choices_for(&self, preferred: &Preferred) -> Choices {
        let mut c = self.recommended;
        if let Some(r) = preferred.resolution.filter(|&r| self.resolution(r).is_some()) {
            c.resolution = r;
        }
        if let Some(res) = self.resolution(c.resolution) {
            let usable = self.codecs_for(res);
            if let Some(codec) = preferred.codec.filter(|k| usable.contains(k)) {
                c.codec = codec;
            } else if !usable.contains(&c.codec)
                && let Some(&first) = usable.first()
            {
                c.codec = first;
            }
        }
        c.quality = preferred.quality.unwrap_or(c.quality);
        c.container = preferred.container.unwrap_or(c.container);
        c.smaller = self.smaller_ok && preferred.smaller.unwrap_or(false);
        c.sharp = self.recommended.sharp;
        c
    }

    /// What a preset sets, where this file allows it.
    pub fn choices_saved(&self, saved: &Saved) -> Choices {
        let mut c = self.choices_for(&saved.preferred);
        if let Some(method) = saved.method {
            c.method = if self.ai.is_ok() { method } else { Method::Fast };
        }
        if let Some(sharp) = saved.sharp {
            c.sharp = sharp && self.sharp_ok && self.sharp_model.is_ok();
        }
        c.smooth = saved.smooth && self.can_smooth().is_ok();
        c.faces = saved.faces.filter(|s| s.is_finite() && *s > 0.0 && *s <= 1.0 && c.method == Method::Ai && self.can_faces().is_ok());
        c.colours = if self.can_colour().is_ok() { saved.colours.sanitized() } else { Grade::default() };
        c.repair.noise = if self.can_noise().is_ok() { saved.noise } else { Noise::Off };
        // Set for a video without sound too: there is nothing to miss.
        c.sound = saved.sound;
        c
    }

    /// What of `choices` goes into a preset.
    pub fn to_save(&self, choices: &Choices) -> Saved {
        // The style only where there was one to choose.
        let sharp = (choices.method == Method::Ai && self.sharp_ok).then_some(choices.sharp);
        Saved { preferred: Preferred::from(choices), method: Some(choices.method), sharp, smooth: choices.smooth, faces: choices.faces, colours: choices.colours, noise: choices.repair.noise, sound: choices.sound }
    }

    /// What was set for this file before. What can't be done any more is left out (the smoother
    /// may be gone); None if it no longer fits the file at all.
    pub fn choices_again(&self, was: &Choices) -> Option<Choices> {
        let mut colours_opts = vec![was.colours];
        let sanitized = was.colours.sanitized();
        if sanitized != was.colours {
            colours_opts.push(sanitized);
        }
        if !colours_opts.contains(&Grade::default()) {
            colours_opts.push(Grade::default());
        }
        let mut repair = was.repair;
        if self.can_noise().is_err() {
            repair.noise = Noise::Off;
        }
        repair.steady &= self.can_steady().is_ok();
        repair.film &= self.can_film().is_ok();
        // As much of it as possible: first all, then without one of the three, then without more.
        let masks = [0b000u8, 0b001, 0b010, 0b100, 0b011, 0b101, 0b110, 0b111];
        for colours in colours_opts {
            if let Some(c) = masks.into_iter().find_map(|without| {
                let kept = |bit: u8| without & bit == 0;
                let c = Choices {
                    smaller: was.smaller && self.smaller_ok,
                    smooth: was.smooth && kept(1),
                    faces: was.faces.filter(|s| kept(2) && s.is_finite() && *s > 0.0 && *s <= 1.0),
                    sharp: was.sharp && kept(4),
                    colours,
                    repair,
                    ..*was
                };
                self.plan(&c, PathBuf::new()).is_ok().then_some(c)
            }) {
                return Some(c);
            }
        }
        None
    }

    /// [`Offer::choices_saved`], with a wish on top where this file allows it.
    pub fn choices_wished(&self, saved: &Saved, wish: &Wish) -> Choices {
        let short = self.media.short_side();
        let size = match wish.size {
            Some(WishedSize::FourK) => Some(2160),
            // Videos come in standard sizes: the one nearest to twice, unless that is far off.
            Some(WishedSize::Twice) => self.resolutions.iter().map(|r| r.short).filter(|r| (3 * short..=5 * short).contains(&(2 * r))).min_by_key(|r| r.abs_diff(2 * short)),
            None => None,
        };
        let mut c = match size.filter(|&s| self.resolution(s).is_some()) {
            Some(s) => self.choices_saved(&Saved { preferred: Preferred { resolution: Some(s), ..saved.preferred }, ..*saved }),
            None => self.choices_saved(saved),
        };
        let styles = self.ai.is_ok() && matches!(self.ai_engine, Some(AiEngine::Span(_)));
        match wish.style {
            Some(Style::Natural) if styles => (c.method, c.sharp) = (Method::Ai, false),
            Some(Style::Sharp) if self.sharp_ok && self.sharp_model.is_ok() => (c.method, c.sharp) = (Method::Ai, true),
            _ => {}
        }
        c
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

    /// Warnings about what such a file would drop or convert of this one.
    pub fn losses(&self, container: Container) -> Vec<String> {
        self.losses_for(self.recommended.codec, container)
    }

    /// Warnings about what a `codec` + `container` combination would drop, convert, or limit.
    pub fn losses_for(&self, codec: Codec, container: Container) -> Vec<String> {
        let mut out = Vec::new();
        if container == Container::Mkv {
            return out;
        }
        if !self.media.subtitles.is_empty() {
            out.push(format!("{} subtitle track(s) will be left out.", self.media.subtitles.len()));
        }
        let converted: Vec<&str> = self.media.audio.iter().filter(|a| !MP4_AUDIO.contains(&a.codec.as_str())).map(|a| a.codec.as_str()).collect();
        if container == Container::Mp4 && !converted.is_empty() {
            out.push(format!("Audio in {} will be converted to AAC.", converted.join(", ")));
        }
        if container == Container::Mp4
            && (self.media.dv_profile() == Some(10) || (self.media.dv_profile().is_some() && codec == Codec::Av1))
        {
            out.push(
                "AV1 Dolby Vision Profile 10 in MP4 requires FFmpeg -strict unofficial and may not play on older TVs or players; MKV or HEVC is more widely compatible.".into(),
            );
        }
        out
    }

    /// Whether AI detail on this HDR video runs in frequency-decoupled BT.2100 `ICtCp` space.
    pub fn hdr_ai_ictcp(&self) -> bool {
        self.ai.is_ok() && self.media.dynamic() != Dynamic::Sdr
    }


    /// Says what makes smoother motion on this PC, if anything ([`crate::smooth::find`]).
    pub fn with_smoother(mut self, found: Result<Smoother, String>) -> Self {
        self.smoother = found;
        self
    }

    /// Whether this video's frame rate can be doubled, here.
    pub fn can_smooth(&self) -> Result<(), String> {
        self.can_smooth_with(&Repair::default())
    }

    /// The same with these repairs: film has fewer frames without the ones TV added.
    pub fn can_smooth_with(&self, repair: &Repair) -> Result<(), String> {
        let v = &self.media.video;
        let fps = match repair.film {
            true => v.fps * 0.8,
            false if self.recommended.deinterlace => v.fps * 2.0,
            false => v.fps,
        };
        if self.engine != Engine::Nvidia {
            return Err("Needs an NVIDIA graphics card.".into());
        }
        if self.media.dynamic() != Dynamic::Sdr {
            return Err("Not for HDR video.".into());
        }
        if fps > 30.5 {
            return Err(format!("This video is smooth already, at {} frames a second.", crate::units::fps(fps)));
        }
        if v.width.min(v.height) > 1088 || v.width.max(v.height) > 2048 {
            return Err("For video up to 1080p.".into());
        }
        if v.width.min(v.height) < 160 {
            return Err("This video is too small.".into());
        }
        self.smoother.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// Whether an area of this video can be filled in (LGPL-safe blur/overlay on the fast path,
    /// harmonic boundary inpainting on AI frames).
    pub fn can_clean(&self) -> Result<(), String> {
        let v = &self.media.video;
        let known = ["yuv420p", "yuv422p", "yuv444p", "yuv440p", "yuvj420p", "yuvj422p", "yuvj444p", "yuvj440p"].contains(&v.pix_fmt.as_str());
        if known && self.media.dynamic() == Dynamic::Sdr { Ok(()) } else { Err("Only for ordinary 8-bit video: this one would lose colour depth.".into()) }
    }

    fn has_filters(&self, names: &[&str]) -> bool {
        names.iter().all(|n| self.filters.iter().any(|f| f == n))
    }

    /// Whether noise can be taken out of this video, here.
    pub fn can_noise(&self) -> Result<(), String> {
        self.can_repair(&["fftdnoiz"])
    }

    /// Whether this video can be steadied, here.
    pub fn can_steady(&self) -> Result<(), String> {
        self.can_clean()?;
        self.can_repair(&["vidstabdetect", "vidstabtransform"])
    }

    /// Whether this could be film converted for TV, and can be undone here. [`crate::repair::look`]
    /// says if it is.
    pub fn can_film(&self) -> Result<(), String> {
        if !crate::repair::tv_rate(&self.media) {
            return Err("Only for video with 29.97 frames a second.".into());
        }
        self.can_clean()?;
        self.can_repair(&["fieldmatch", "decimate"])
    }

    fn can_repair(&self, filters: &[&str]) -> Result<(), String> {
        if self.media.dynamic() != Dynamic::Sdr {
            return Err("Not for HDR.".into());
        }
        if self.has_filters(filters) { Ok(()) } else { Err("The FFmpeg on this PC can't do this.".into()) }
    }

    /// What the output measures with `choices`: without black bars it is smaller by as much as
    /// they took.
    pub fn output_size(&self, choices: &Choices) -> Option<(u32, u32)> {
        let res = self.resolution(choices.resolution)?;
        let Some(bars) = choices.repair.bars else { return Some((res.width, res.height)) };
        let part = |size: u32, of: u32, all: u32| {
            let (size, of, all) = (u64::from(size), u64::from(of), u64::from(all.max(1)));
            (((size * of + all) / (2 * all)) * 2).clamp(2, size) as u32
        };
        Some((part(res.width, bars.w, self.media.video.width), part(res.height, bars.h, self.media.video.height)))
    }

    /// Whether the colours can be changed: HDR would need tables of another kind.
    pub fn can_colour(&self) -> Result<(), String> {
        if self.media.dynamic() == Dynamic::Sdr { Ok(()) } else { Err("Not for HDR.".into()) }
    }

    pub fn plan(&self, choices: &Choices, output: PathBuf) -> Result<Plan> {
        self.plan_with(choices, PlanOverrides::default(), output)
    }

    /// Builds a [`Plan`] with optional v1.0 overrides (`AiStyle`, 1× SD `preclean`, `TargetVmaf`).
    pub fn plan_with(&self, choices: &Choices, overrides: PlanOverrides, output: PathBuf) -> Result<Plan> {
        let res = self.resolution(choices.resolution).cloned().ok_or_else(|| anyhow::anyhow!("that size is not on offer"))?;
        if let Some(why) = self.why_not(choices.codec, &res) {
            bail!("{} can't be used for {} × {}: {why}", choices.codec.label(), res.width, res.height);
        }
        if choices.method == Method::Ai
            && let Err(why) = &self.ai
        {
            bail!("{why}");
        }
        let ai_style = if choices.method == Method::Ai {
            match overrides.style {
                Some(style) => {
                    if !self.supports_style(style) {
                        if style == AiStyle::LegacyX4
                            && let Err(why) = &self.sharp_model
                        {
                            bail!("{why}");
                        }
                        bail!("the {} AI style is not available for this video on this PC", style.label());
                    }
                    style
                }
                None => {
                    if choices.sharp && self.sharp_ok {
                        if let Err(why) = &self.sharp_model {
                            bail!("{why}");
                        }
                        AiStyle::LegacyX4
                    } else {
                        AiStyle::Natural
                    }
                }
            }
        } else {
            AiStyle::Natural
        };
        if overrides.preclean {
            if choices.method != Method::Ai {
                bail!("1× SD pre-cleaning requires the AI method.");
            }
            if !self.preclean_model {
                bail!("1× SD pre-cleaning needs {} in the \"{}\" folder.", crate::onnx::PRECLEAN_SD_FILE, crate::tools::MODELS_FOLDER);
            }
        }
        if let Some(tv) = overrides.target_vmaf {
            TargetVmaf::new(tv.score)?;
            if choices.codec.for_editing() {
                bail!("target VMAF is not used for editing formats");
            }
            if !self.supports_target_vmaf() {
                bail!("target VMAF requires FFmpeg with libvmaf_cuda, libvmaf, or xpsnr");
            }
        }
        if let Some(start) = choices.trim_start
            && (!start.is_finite() || start < 0.0)
        {
            bail!("trim start must be 0 or later");
        }
        if let Some(end) = choices.trim_end {
            if !end.is_finite() || end < 0.0 {
                bail!("trim end must be 0 or later");
            }
            let start = choices.trim_start.unwrap_or(0.0);
            if end <= start {
                bail!("trim end must be after trim start");
            }
        }
        if let Some(area) = choices.clean {
            if let Err(why) = self.can_clean() {
                bail!("{why}");
            }
            if !area.fits((self.media.video.width, self.media.video.height)) {
                bail!("the area to clean up must lie inside the video, a pixel from its edges");
            }
        }
        let repair = &choices.repair;
        for (wanted, can) in [(repair.noise != Noise::Off, self.can_noise()), (repair.steady, self.can_steady()), (repair.film, self.can_film())] {
            if wanted && let Err(why) = can {
                bail!("this video can't be repaired like that: {why}");
            }
        }
        if let Some(bars) = repair.bars {
            if self.media.dynamic() != Dynamic::Sdr {
                bail!("black bars can't be cut off HDR video");
            }
            crate::repair::fits(bars, (self.media.video.width, self.media.video.height))?;
        }
        if !choices.colours.is_neutral() {
            choices.colours.check()?;
            if let Err(why) = self.can_colour() {
                bail!("the colours can't be changed: {why}");
            }
            if let Some(cube) = choices.colours.cube
                && !cube.path().is_file()
            {
                bail!("colour table {} was not found", cube.path().display());
            }
        }
        if choices.smooth
            && let Err(why) = self.can_smooth_with(repair)
        {
            bail!("{why}");
        }
        if let Some(strength) = choices.faces {
            if !strength.is_finite() || strength <= 0.0 || strength > 1.0 {
                bail!("face restoration strength must be between 0.1 and 1.0");
            }
            if choices.method != Method::Ai {
                bail!("Face restoration on video requires the AI method.");
            }
            if let Err(why) = self.can_faces() {
                bail!("{why}");
            }
        }
        let (width, height) = self.output_size(choices).unwrap_or((res.width, res.height));
        let mut media = self.media.clone();
        if let Some(bars) = repair.bars {
            (media.video.width, media.video.height) = (bars.w, bars.h);
        }
        Ok(Plan {
            input: self.media.path.clone(),
            output,
            media,
            whole_short: self.media.short_side(),
            // Undoing the conversion for TV puts the lines together by itself.
            choices: Choices { deinterlace: choices.deinterlace && !repair.film, ..*choices },
            width,
            height,
            // Editing formats are made on the CPU, and it scales to 4K several times faster than
            // it writes them, so the frames never need to go to the card.
            engine: if choices.codec.for_editing() { Engine::Cpu } else { self.engine },
            // The filling, the repairs and the colours run on the CPU, so the frames start there.
            gpu_decode: self.gpu_decode && choices.clean.is_none() && repair.is_none() && choices.colours.is_neutral() && !choices.codec.for_editing(),
            ai_engine: self.ai_engine,
            ai_style,
            preclean: overrides.preclean,
            target_vmaf: overrides.target_vmaf,
            cq_override: overrides.cq_override,
            libplacebo: self.libplacebo,
            software_hevc_mf: self.hevc_mf && !self.has_libx265,
            software_h264_mf: self.h264_mf && !self.has_libx264,
            split_encode: self.engine == Engine::Nvidia && self.split_encode.contains(&choices.codec),
            span2x_model: self.span2x_model,
            smoother: self.smoother.as_ref().ok().filter(|_| choices.smooth).cloned(),
            sounds: Vec::new(),
            table: None,
        })
    }
}

/// Sharp is suggested up to this short side (SD video). It can be chosen up to 720p.
pub const SHARP_RECOMMENDED_MAX: u32 = 576;
/// The largest short side Sharp works on.
pub const SHARP_MAX: u32 = 720;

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

/// NVENC's constant-quality level for each format and preset, so a preset means the same
/// picture quality whichever format it is: VMAF (4K model, against a CPU Lanczos upscale of
/// the source) of about 98 for Balanced, 99.2 for High and 99.7 for Maximum. All three are
/// past the point where most people see a difference; the higher ones leave a margin.
///
/// Measured on the RTX 5070 Ti with two 10 s clips of 1080p game footage (60 and 30 fps)
/// upscaled to 4K, CQ 16 to 36 in steps of 4 for every format and preset, and the level for
/// each target read off the curve (rounded towards better quality). The same CQ gives very
/// different quality per format: at CQ 28, AV1 scored 99.2, HEVC 97.9 and H.264 97.3. The
/// preset's encoder effort hardly moved VMAF at a given CQ (under 0.3); it mostly costs speed.
pub fn nvenc_cq(codec: Codec, quality: Quality) -> u8 {
    match (codec, quality) {
        (Codec::Av1, Quality::Balanced) => 34,
        (Codec::Av1, Quality::High) => 28,
        (Codec::Av1, Quality::Maximum) => 21,
        (Codec::Hevc, Quality::Balanced) => 26,
        (Codec::Hevc, Quality::High) => 23,
        (Codec::Hevc, Quality::Maximum) => 20,
        (Codec::H264, Quality::Balanced) => 25,
        (Codec::H264, Quality::High) => 22,
        (Codec::H264, Quality::Maximum) => 20,
        // Not made by NVENC, and of one quality.
        (Codec::ProRes | Codec::DnxHr, _) => 0,
    }
}

/// How a copy to work from is encoded: as good as the source.
const COPY_ON_CARD: &[&str] = &["-c:v", "hevc_nvenc", "-preset", "p4", "-tune", "hq", "-rc", "vbr", "-cq", "16", "-b:v", "0", "-tier", "high", "-maxrate", "160M", "-bufsize", "160M"];

/// The filter that says frames are BT.709.
pub(crate) const BT709_TAGS: &str = "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv";

/// The rate an editing program knows that is closest to `rate`, where that is within half a
/// percent: a phone's video has some 29.97 frames a second, never quite.
pub(crate) fn standard_rate(rate: &str) -> String {
    const KNOWN: [&str; 13] = ["24000/1001", "24/1", "25/1", "30000/1001", "30/1", "48000/1001", "48/1", "50/1", "60000/1001", "60/1", "100/1", "120000/1001", "120/1"];
    let fps = crate::units::rate(rate);
    let off = |r: &str| (crate::units::rate(r) / fps - 1.0).abs();
    KNOWN.into_iter().min_by(|a, b| off(a).total_cmp(&off(b))).filter(|r| off(r) < 0.005).map_or_else(|| rate.to_string(), str::to_string)
}

/// One job, fully decided.
#[derive(Debug, Clone)]
pub struct Plan {
    pub input: PathBuf,
    pub output: PathBuf,
    /// The source, at the size it has without its black bars when those are cut off.
    pub media: Media,
    /// The short side of the source with its bars: untagged colours are guessed by it.
    pub whole_short: u32,
    pub choices: Choices,
    pub width: u32,
    pub height: u32,
    pub engine: Engine,
    pub gpu_decode: bool,
    pub ai_engine: Option<AiEngine>,
    /// Selected neural upscaling model family (defaults to `LegacyX4` when `choices.sharp`, else `Natural`).
    pub ai_style: AiStyle,
    /// Optional 1× SD de-blocking/pre-cleaning pass before upscaling.
    pub preclean: bool,
    /// Optional perceptual VMAF target overriding fixed encoder presets.
    pub target_vmaf: Option<TargetVmaf>,
    /// Optional exact NVENC CQ (`18..=38`) from a closed-loop Target-VMAF search, overriding the
    /// 3-preset CQ table verbatim.
    pub cq_override: Option<u8>,
    /// Whether this FFmpeg build exposes `libplacebo` (used for Dolby Vision Profile 5 reshaping).
    pub libplacebo: bool,
    /// Whether CPU fallback should use Windows Media Foundation `hevc_mf` (LGPL FFmpeg).
    pub software_hevc_mf: bool,
    /// Whether CPU fallback should use Windows Media Foundation `h264_mf` (LGPL FFmpeg).
    pub software_h264_mf: bool,
    /// NVENC splits each frame across the card's two encoders (`-split_encode_mode 2`).
    pub split_encode: bool,
    /// Optional 2× SPAN model is available for the active provider.
    pub span2x_model: bool,
    /// Set when the frame rate is to be doubled first.
    pub smoother: Option<Smoother>,
    /// What was measured of each audio track, once it was (see [`crate::sound::measure`]).
    pub sounds: Vec<crate::sound::Track>,
    /// The colour table's file, once it is written (see [`Plan::with_table`]).
    pub table: Option<Arc<TableFile>>,
}

/// `rate` times two, in the same form.
fn doubled(rate: &str) -> String {
    match rate.split_once('/').and_then(|(n, d)| Some((n.trim().parse::<u64>().ok()?, d.trim()))) {
        Some((n, d)) => format!("{}/{d}", n * 2),
        None => format!("{:.6}", crate::units::rate(rate) * 2.0),
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

impl Plan {
    /// This plan with its colour table written out, which FFmpeg needs before it runs any of it.
    pub fn with_table(&self) -> Result<Plan> {
        Ok(Plan { table: self.choices.colours.file()?, ..self.clone() })
    }

    /// This plan with an exact NVENC CQ override (`18..=38`, e.g. from Target-VMAF search).
    pub fn with_cq_override(mut self, cq: u8) -> Self {
        self.cq_override = Some(cq.clamp(18, 38));
        self
    }

    /// Applies the colours to full-range RGB, with a comma after it; empty without any.
    pub(crate) fn colour_filter(&self) -> String {
        if self.choices.colours.is_neutral() {
            return String::new();
        }
        // More than 8 bits in between, so that no steps show.
        format!("format=gbrp10le,{},", self.table.as_ref().map_or_else(|| "lut3d".into(), |t| t.filter()))
    }

    /// The colours for the fast method: to RGB, changed, and back to what the source was.
    fn recolour(&self, format: &str) -> Vec<String> {
        let (matrix, range) = (self.source_matrix(), if self.media.video.color.range.as_deref() == Some("pc") { "full" } else { "limited" });
        vec![
            format!("scale=in_color_matrix={matrix}:out_range=full"),
            self.colour_filter().trim_end_matches(',').into(),
            format!("scale=out_color_matrix={matrix}:out_range={range}"),
            format!("format={format}"),
        ]
    }

    /// The Sharp AI style is on and applies (see [`Choices::sharp`]).
    pub fn sharp(&self) -> bool {
        self.choices.method == Method::Ai && (self.choices.sharp || self.ai_style.is_sharp_like()) && matches!(self.ai_engine, Some(AiEngine::Span(_)))
    }

    /// Whether this plan runs the faster native 2× SPAN model instead of 4× SPAN: true for
    /// Natural AI on SPAN when the 2× model is available and the output is at most 2× the source.
    pub fn use_span2x(&self) -> bool {
        self.choices.method == Method::Ai
            && matches!(self.ai_engine, Some(AiEngine::Span(_)))
            && self.ai_style == AiStyle::Natural
            && !self.sharp()
            && self.span2x_model
            && self.choices.resolution <= self.whole_short.saturating_mul(2)
    }

    /// What the ONNX model gives per frame: the output size for SPAN (resized inside the
    /// model), 4x the source for fixed-4× models (`LegacyX4` / `Sharp` / `Balanced` / `Temporal`).
    pub fn ai_out_size(&self) -> (u32, u32) {
        if self.sharp() || matches!(self.ai_style, AiStyle::LegacyX4) { (self.media.video.width * 4, self.media.video.height * 4) } else { (self.width, self.height) }
    }

    /// The "smaller files" setting is on and applies: AV1 on NVENC.
    ///
    /// It switches `av1_nvenc` to `-tune uhq` (lookahead and temporal filtering, new for AV1
    /// on the RTX 50 series). Measured on an RTX 5070 Ti, 1080p60 game footage to 4K, at the
    /// same VMAF (4K NEG model): about 15 to 20% smaller files at about a third of the speed
    /// (AV1 High: 147 → 50 fps). HEVC gained only about 5% at half the speed, so it isn't offered.
    pub fn smaller(&self) -> bool {
        self.choices.smaller && self.choices.codec == Codec::Av1 && self.engine == Engine::Nvidia
    }

    pub fn encoder_name(&self) -> &'static str {
        match self.engine {
            Engine::Nvidia => self.choices.codec.nvenc(),
            Engine::Cpu => match self.choices.codec {
                Codec::Hevc if self.software_hevc_mf => "hevc_mf",
                Codec::H264 if self.software_h264_mf => "h264_mf",
                _ => self.choices.codec.software(),
            },
        }
    }

    /// `-c:v <encoder>` and its quality settings.
    pub fn encoder_args(&self) -> Vec<String> {
        if self.choices.codec.for_editing() {
            return self.choices.codec.editing_args();
        }
        let mut a = s(&["-c:v", self.encoder_name()]);
        let q = self.choices.quality;
        match self.engine {
            Engine::Nvidia => {
                let (preset, extra): (&str, &[&str]) = match q {
                    Quality::Balanced => ("p5", &["-rc-lookahead", "20", "-spatial-aq", "1"]),
                    Quality::High => ("p6", &["-multipass", "qres", "-rc-lookahead", "32", "-spatial-aq", "1", "-temporal-aq", "1"]),
                    Quality::Maximum => ("p7", &["-multipass", "fullres", "-rc-lookahead", "48", "-spatial-aq", "1", "-temporal-aq", "1"]),
                };
                let tune = if self.smaller() { "uhq" } else { "hq" };
                let cq = match self.cq_override {
                    Some(cq) => cq.clamp(18, 38),
                    None if self.smaller() => nvenc_cq(self.choices.codec, q) - 1,
                    None => nvenc_cq(self.choices.codec, q),
                };
                let cq = cq.to_string();
                a.extend(s(&["-preset", preset, "-tune", tune, "-rc", "vbr", "-cq", &cq, "-b:v", "0"]));
                a.extend(s(extra));
                if self.choices.codec == Codec::Hevc {
                    // Without a maxrate, hevc_nvenc holds the bitrate to the Main-tier limit of the
                    // level it picks (5.1 for 4K, about 31 Mbit/s in practice), so High and Maximum
                    // came out no bigger than Balanced. With one it writes High tier, which allows
                    // 160 Mbit/s at level 5.1, and CQ alone sets the rate. Measured on an RTX 5070 Ti.
                    a.extend(s(&["-tier", "high", "-maxrate", "160M", "-bufsize", "160M"]));
                }
                if self.split_encode {
                    // Split-frame encoding: the card's two NVENC engines each take half of every
                    // frame. Measured on an RTX 5070 Ti, 1080p game footage to 1440p and 4K: AV1
                    // and HEVC 1.6x to 1.9x faster at every quality, same size, VMAF within 0.15.
                    // NVENC only splits these on its own at the fastest presets; H.264 can't.
                    a.extend(s(&["-split_encode_mode", "2"]));
                }
            }
            Engine::Cpu => {
                let enc = self.encoder_name();
                if matches!(enc, "hevc_mf" | "h264_mf") {
                    let quality = match q {
                        Quality::Balanced => "70",
                        Quality::High => "85",
                        Quality::Maximum => "95",
                    };
                    a.extend(s(&["-rate_control", "quality", "-quality", quality]));
                } else {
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
        }
        if self.choices.container() == Container::Mp4 && self.choices.codec == Codec::Hevc {
            a.extend(s(&["-tag:v", "hvc1"])); // what Apple devices and many TVs look for
        }
        a
    }

    fn pixel_format(&self) -> &'static str {
        if self.choices.codec.for_editing() {
            return "yuv422p10le";
        }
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

    /// The video filter from decoded frames to encoder input (Fast path).
    pub fn filter(&self) -> String {
        let (w, h) = (self.width, self.height);
        let clean = self.clean_filter();
        let deint = self.choices.deinterlace;
        let fmt = self.pixel_format();
        let mut f: Vec<String> = Vec::new();
        let colours = !self.choices.colours.is_neutral();
        // The repairs and the colours come before the scaling, where there are fewer pixels, and
        // after the deinterlacing, as lines and colour are stored for a field at a time.
        let on_cpu = colours || self.repairs_inline();
        if on_cpu && deint {
            f.push("bwdif=mode=send_field".into());
        }
        let deint = deint && !on_cpu;
        f.extend(Some(self.repair_filter().trim_end_matches(',').to_string()).filter(|r| !r.is_empty()));
        match self.engine {
            Engine::Nvidia => {
                if colours {
                    f.extend(self.recolour(self.upload_format(self.media.video.bit_depth > 8 || self.choices.codec.ten_bit())));
                    f.push("hwupload".into());
                } else if !self.gpu_decode {
                    f.push(format!("format={}", self.upload_format(self.media.video.bit_depth > 8)));
                    f.push("hwupload".into());
                }
                if deint {
                    f.push("bwdif_cuda=mode=send_field".into());
                }
                f.push(format!("scale_cuda=w={w}:h={h}:interp_algo=lanczos:format={fmt}"));
            }
            Engine::Cpu => {
                if deint {
                    f.push("bwdif=mode=send_field".into());
                }
                if self.choices.codec.for_editing() {
                    // One frame after another from the very start, whatever the source's timing:
                    // editing programs count frames.
                    f.push(format!("fps={}:start_time=0", self.out_frame_rate()));
                }
                if colours {
                    f.extend(self.recolour("yuv444p10le"));
                }
                f.push(format!("scale={w}:{h}:flags=lanczos{}", if self.to_bt709() { format!(":in_color_matrix={}:out_color_matrix=bt709:out_range=limited", self.source_matrix()) } else { String::new() }));
                f.push(format!("format={fmt}"));
            }
        }
        if self.to_bt709() {
            f.push(BT709_TAGS.into());
            return clean + &f.join(",");
        }
        // FFmpeg takes colour tags from the frames, and untagged frames say "unknown": the
        // tags made up for SD video go on the frames too, or only the matrix sticks. setparams
        // changes no pixels, so it works on frames on the card as well.
        if let Some((primaries, trc, space)) = self.sd_tags() {
            f.push(format!("setparams=color_primaries={primaries}:color_trc={trc}:colorspace={space}:range=tv"));
        }
        clean + &f.join(",")
    }

    /// Whether the fast method changes the colours to BT.709 too: SDR for editing programs, which
    /// take it for that at these sizes whatever the tags say. A DNxHR file can't say BT.601 at all.
    fn to_bt709(&self) -> bool {
        self.choices.codec.for_editing() && self.media.dynamic() == Dynamic::Sdr
    }

    /// The LGPL-safe filter that fills in the marked area (`split` + `crop` + `boxblur` +
    /// `overlay`), with a comma after it; empty without one. Emits zero GPL `delogo` filters.
    pub fn clean_filter(&self) -> String {
        self.choices.clean.map_or_else(String::new, |a| {
            let lr = (a.w.min(a.h) / 4).clamp(1, 10);
            let cr = (a.w.min(a.h) / 8).clamp(0, 5);
            format!(
                "split[clean_bg][clean_fg];[clean_fg]crop=w={}:h={}:x={}:y={},boxblur=lr={lr}:lp=2:cr={cr}:cp=2[clean_blur];[clean_bg][clean_blur]overlay=x={}:y={},",
                a.w, a.h, a.x, a.y, a.x, a.y
            )
        })
    }

    /// Whether this plan runs frequency-decoupled BT.2100 `ICtCp` AI super-resolution for HDR.
    pub fn uses_hdr_ictcp_ai(&self) -> bool {
        self.choices.method == Method::Ai && self.media.dynamic() != Dynamic::Sdr
    }

    /// Colour tags for the output: the source's for the fast method and HDR AI, BT.709 for SDR AI.
    pub fn color_args(&self, bt709: bool) -> Vec<String> {
        if bt709 {
            return s(&["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709", "-color_range", "tv"]);
        }
        let c = &self.media.video.color;
        // Untagged SD video is BT.601, as players assume at that size; at HD sizes they assume
        // BT.709, so the fast method (which keeps the pixels' colours as they are) has to say
        // BT.601 or the colours shift: greens and skin tones most. For HDR (including DV Profile 5
        // which omits static transfer tags), fall back to BT.2020 PQ/HLG defaults when absent.
        let sd = self.sd_tags();
        let hdr_defaults = match self.media.dynamic() {
            Dynamic::Hdr10 => Some(("bt2020", "smpte2084", "bt2020nc")),
            Dynamic::Hlg => Some(("bt2020", "arib-std-b67", "bt2020nc")),
            Dynamic::Sdr => None,
        };
        let fallback = hdr_defaults.or(sd);
        let pick = |v: &Option<String>, fb: Option<&str>| v.clone().or_else(|| fb.map(str::to_string));
        let mut a = Vec::new();
        for (flag, v) in [
            ("-color_primaries", pick(&c.primaries, fallback.map(|s| s.0))),
            ("-color_trc", pick(&c.transfer, fallback.map(|s| s.1))),
            ("-colorspace", pick(&c.space, fallback.map(|s| s.2))),
            ("-color_range", pick(&c.range, fallback.map(|_| "tv"))),
        ] {
            if let Some(v) = v {
                a.push(flag.to_string());
                a.push(v);
            }
        }
        a
    }

    /// The BT.601 tags for SD video that has no colour matrix tag (primaries, transfer,
    /// matrix), as players assume them at that size.
    fn sd_tags(&self) -> Option<(&'static str, &'static str, &'static str)> {
        (self.media.video.color.space.is_none() && self.source_matrix() == "bt601").then(|| self.sd_standard())
    }

    /// The SD standard an untagged SD video most likely follows, as FFmpeg names its primaries,
    /// transfer and matrix: PAL (576 lines, 25 or 50 fps) or NTSC (the rest).
    fn sd_standard(&self) -> (&'static str, &'static str, &'static str) {
        let fps = self.media.video.fps;
        let pal = self.whole_short == 576 || (fps - 25.0).abs() < 0.1 || (fps - 50.0).abs() < 0.1;
        if pal { ("bt470bg", "smpte170m", "bt470bg") } else { ("smpte170m", "smpte170m", "smpte170m") }
    }

    /// Stream selection and audio/subtitle handling, with the source as input `n`.
    fn stream_args(&self, n: usize) -> Vec<String> {
        self.stream_args_with(if self.choices.method == Method::Ai { 0 } else { n }, n)
    }

    /// The same with the picture from input `video`.
    pub(crate) fn stream_args_with(&self, video: usize, n: usize) -> Vec<String> {
        let mut a = Vec::new();
        a.extend(["-map".to_string(), format!("{video}:v:0")]);
        a.extend(["-map".into(), format!("{n}:a?")]);
        match self.choices.container() {
            Container::Mov => {
                // Uncompressed, with more depth than any source needs, from the very start on.
                const FROM_START: &str = "aresample=async=1:first_pts=0";
                a.extend(s(&["-c:a", "pcm_s24le"]));
                let sounds: Vec<Option<String>> = (0..self.media.audio.len()).map(|i| self.sound_filter(i)).collect();
                if sounds.iter().all(Option::is_none) {
                    a.extend(s(&["-af", FROM_START]));
                } else {
                    for (i, f) in sounds.into_iter().enumerate() {
                        a.extend([format!("-filter:a:{i}"), f.map_or_else(|| FROM_START.into(), |f| format!("{f},{FROM_START}"))]);
                    }
                }
            }
            Container::Mkv => {
                a.extend(["-map".into(), format!("{n}:s?"), "-map".into(), format!("{n}:t?")]);
                a.extend(s(&["-c:a", "copy", "-c:s", "copy", "-c:t", "copy"]));
                // Copied sound starts where the file was entered, which can be seconds before
                // the trim; Matroska would play that first, without a picture.
                if self.choices.trim_start.is_some_and(|s| s > 0.0) {
                    a.extend(s(&["-copypriorss:a", "0", "-copypriorss:s", "0"]));
                }
                // MP4's text subtitles have no Matroska form; SubRip carries the same text.
                for (i, sub) in self.media.subtitles.iter().enumerate() {
                    if sub.codec == "mov_text" {
                        a.extend([format!("-c:s:{i}"), "srt".into()]);
                    }
                }
                a.extend(self.sound_args());
            }
            Container::Mp4 => {
                a.extend(s(&["-c:a", "copy"]));
                a.extend(self.sound_args());
                a.extend(s(&["-movflags", "+faststart"]));
            }
        }
        a
    }

    /// The tracks that can't be copied, for MKV and MP4.
    fn sound_args(&self) -> Vec<String> {
        let mut a = Vec::new();
        for i in 0..self.media.audio.len() {
            if let Some(filter) = self.sound_filter(i) {
                a.extend([format!("-filter:a:{i}"), filter]);
            }
            if let Some(rate) = self.audio_reencoded(i) {
                a.extend([format!("-c:a:{i}"), "aac".into(), format!("-b:a:{i}"), format!("{}k", rate / 1000)]);
            }
        }
        a
    }

    /// The AAC bitrate audio track `i` is re-encoded at, when it is changed or MP4 can't take it
    /// as it is.
    pub fn audio_reencoded(&self, i: usize) -> Option<u64> {
        let audio = self.media.audio.get(i)?;
        // Before it was measured, and so before it is known what is done to it, all of it counts.
        let changed = if self.sounds.is_empty() { !self.choices.sound.is_none() } else { self.sound_filter(i).is_some() };
        let must = match self.choices.container() {
            Container::Mp4 => changed || !MP4_AUDIO.contains(&audio.codec.as_str()),
            Container::Mkv => changed,
            Container::Mov => false,
        };
        must.then_some(if audio.channels > 2 { 640_000 } else { 256_000 })
    }

    fn common() -> Vec<String> {
        s(&["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-progress", "pipe:1", "-nostats"])
    }

    /// Duration of the output in seconds, accounting for optional trim in/out points.
    pub fn trimmed_duration(&self) -> Option<f64> {
        let start = self.choices.trim_start.unwrap_or(0.0).max(0.0);
        match (self.media.duration.filter(|d| *d > 0.0), self.choices.trim_end) {
            (Some(total), Some(end)) => Some((end.min(total) - start).max(0.0)),
            (Some(total), None) => Some((total - start).max(0.0)),
            (None, Some(end)) => Some((end - start).max(0.0)),
            (None, None) => None,
        }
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
        if let Some(start) = self.choices.trim_start.filter(|&s| s > 0.0) {
            a.push("-ss".into());
            a.push(format!("{start:.3}"));
        }
        if let Some(end) = self.choices.trim_end {
            a.push("-to".into());
            a.push(format!("{end:.3}"));
        }
        a.push("-i".into());
        a.push(self.input.display().to_string());
        a.extend(self.stream_args(0));
        a.push("-vf".into());
        a.push(self.filter());
        a.extend(self.encoder_args());
        a.extend(self.color_args(self.to_bt709()));
        a.push(output.display().to_string());
        a
    }

    /// Input YUV matrix for turning `media` into RGB. Untagged video is BT.709 from 720p up and
    /// BT.601 below, as players assume.
    pub(crate) fn source_matrix_for(media: &Media) -> &'static str {
        Self::matrix_at(media, media.short_side())
    }

    fn matrix_at(media: &Media, short: u32) -> &'static str {
        match media.video.color.space.as_deref() {
            Some("bt709") => "bt709",
            Some("bt470bg" | "smpte170m") => "bt601",
            Some("bt2020nc" | "bt2020c") => "bt2020",
            _ if short >= 720 => "bt709",
            _ => "bt601",
        }
    }

    /// Input YUV matrix for turning the source into RGB for the AI model.
    pub(crate) fn source_matrix(&self) -> &'static str {
        Self::matrix_at(&self.media, self.whole_short)
    }

    /// The output's frame rate, as FFmpeg writes it: the source's, or twice that when
    /// deinterlacing, which makes a frame of each field (50i becomes 50p, not 25p), so motion
    /// stays as smooth as on a TV.
    pub fn out_frame_rate(&self) -> String {
        let r = &self.media.video.frame_rate;
        let r = if self.choices.repair.film {
            "24000/1001".into() // what film becomes 29.97 from
        } else if self.choices.deinterlace {
            doubled(r)
        } else {
            r.clone()
        };
        if self.choices.codec.for_editing() { standard_rate(&r) } else { r }
    }

    /// How many frames of the output one of the source becomes, before smoothing.
    pub(crate) fn frames_per_frame(&self) -> f64 {
        if self.choices.repair.film {
            0.8
        } else if self.choices.deinterlace {
            2.0
        } else {
            1.0
        }
    }

    /// Frames in the output, when the source says how many it has (or from the trimmed length).
    pub fn out_frames(&self) -> Option<u64> {
        if self.choices.trim_start.is_some() || self.choices.trim_end.is_some() {
            let seconds = self.trimmed_duration()?;
            let src_fps = if self.media.video.fps > 0.0 { self.media.video.fps } else { 30.0 };
            return Some((seconds * src_fps * self.frames_per_frame()).round().max(1.0) as u64);
        }
        self.media.video.frames.map(|f| (f as f64 * self.frames_per_frame()).round() as u64)
    }

    /// The frame rate the AI method works at: the output's.
    pub(crate) fn ai_rate(&self) -> f64 {
        let r = crate::units::rate(&self.out_frame_rate());
        if r > 0.0 { r } else { 30.0 }
    }

    /// Frames per AI chunk (each becomes one segment of the output, and the unit of resuming).
    /// SPAN writes no frames to disk, so its chunks are a minute of video.
    pub fn ai_chunk(&self) -> u64 {
        ((self.ai_rate() * 60.0).round() as u64).clamp(600, 7200)
    }

    /// Frame slots in the video at the AI method's constant rate, by its length.
    pub fn ai_frame_slots(&self) -> u64 {
        let seconds = self.trimmed_duration().or_else(|| self.out_frames().map(|f| f as f64 / self.ai_rate())).unwrap_or(0.0);
        (seconds * self.ai_rate()).ceil() as u64 + 1
    }

    /// The SPAN engine's input: frames `first..first + count` of the video on a constant-rate
    /// grid, as raw full-range rgb24 on standard output.
    ///
    /// The `fps` filter puts every frame on one fixed grid, slot `n` at `n / rate` seconds
    /// from the start of the file (`-copyts` keeps those times after the seek), and `select`
    /// keeps this chunk's slots. So the chunks fit together exactly, whatever the source's
    /// own timing; a variable-rate source has the odd frame repeated or dropped to even it
    /// out, and the result stays in step with the audio.
    pub fn pipe_read_args(&self, first: u64, count: u64) -> Vec<String> {
        let rate = self.ai_rate();
        let trim_start = self.choices.trim_start.unwrap_or(0.0).max(0.0);
        let base_time = self.media.start_time + trim_start;
        // Slot 0 is where the file (or trim) starts, so a video stream that starts after the audio
        // gets its first frame repeated to fill the gap, and stays in step.
        let origin = (base_time * rate).round();
        // Standard output carries the frames, so no `-progress pipe:1`.
        let mut a = s(&["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats"]);
        if first > 0 || trim_start > 0.0 {
            // Seek to before the chunk; the decoder starts at the keyframe before that.
            // What it reads from there must reach `fps` too: when the picture stands still for
            // longer than that, the frame that fills the chunk's start comes before it.
            a.extend(["-noaccurate_seek".to_string(), "-ss".to_string(), format!("{:.6}", self.seek_before((origin + first as f64) / rate))]);
        }
        a.extend(s(&["-copyts", "-i"]));
        a.push(self.input.display().to_string());
        a.extend(s(&["-map", "0:v:0", "-vf"]));
        let deint = self.clean_filter() + if self.choices.deinterlace { "bwdif=mode=send_field," } else { "" } + &self.repair_filter();
        let from = (origin + first as f64 - 0.5) / rate;
        let mut to = (origin + (first + count) as f64 - 0.5) / rate;
        if let Some(end) = self.choices.trim_end {
            to = to.min(self.media.start_time + end);
        }
        // Only the first chunk pads from the start of the file; later ones start mid-stream. `fps`
        // rounds from this time, so it has to be a slot's, or the first chunk's frames would be
        // off against the others'.
        let start = if first == 0 { format!(":start_time={:.6}", origin / rate) } else { String::new() };
        a.push(format!(
            "{deint}fps={}{start},select='gte(t,{from:.6})*lt(t,{to:.6})',scale=in_color_matrix={}:out_range=full,{}format=rgb24",
            self.out_frame_rate(),
            self.source_matrix(),
            self.colour_filter()
        ));
        a.extend(s(&["-fps_mode", "passthrough", "-frames:v", &count.to_string(), "-f", "rawvideo", "pipe:1"]));
        a
    }

    /// The position for `-ss` to get the frame shown at `time` on the file's own clock, and what it
    /// takes to decode it. `-ss` counts from where the file starts.
    fn seek_before(&self, time: f64) -> f64 {
        // MPEG streams have no index: FFmpeg can land after a keyframe and has to wait for the next.
        let lead = if self.media.container.starts_with("MPEG-") { 10.0 } else { 1.0 };
        (time - self.media.start_time - lead).max(0.0)
    }

    /// Decodes HDR source chunks as 10-bit `p010le` on the constant-rate grid for frequency-decoupled
    /// BT.2100 `ICtCp` AI super-resolution. Inserts `libplacebo` Dolby Vision Profile 5 reshaping
    /// (`IPTPQc2` → BT.2020 PQ `p010le`) when `self.media.is_dv_profile5()` and `self.libplacebo`.
    pub fn hdr_pipe_read_args(&self, first: u64, count: u64) -> Vec<String> {
        let rate = self.ai_rate();
        let trim_start = self.choices.trim_start.unwrap_or(0.0).max(0.0);
        let base_time = self.media.start_time + trim_start;
        let origin = (base_time * rate).round();
        let mut a = s(&["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats"]);
        if first > 0 || trim_start > 0.0 {
            a.extend(["-noaccurate_seek".to_string(), "-ss".to_string(), format!("{:.6}", self.seek_before((origin + first as f64) / rate))]);
        }
        a.extend(s(&["-copyts", "-i"]));
        a.push(self.input.display().to_string());
        a.extend(s(&["-map", "0:v:0", "-vf"]));
        let deint = if self.choices.deinterlace { "bwdif=mode=send_field," } else { "" };
        let from = (origin + first as f64 - 0.5) / rate;
        let mut to = (origin + (first + count) as f64 - 0.5) / rate;
        if let Some(end) = self.choices.trim_end {
            to = to.min(self.media.start_time + end);
        }
        let start = if first == 0 { format!(":start_time={:.6}", origin / rate) } else { String::new() };
        let fmt_stage = if self.media.is_dv_profile5() && self.libplacebo {
            "libplacebo=apply_dolbyvision=true:colorspace=bt2020nc:color_primaries=bt2020:color_trc=smpte2084:format=p010le"
        } else {
            "format=p010le"
        };
        a.push(format!("{deint}fps={}{start},select='gte(t,{from:.6})*lt(t,{to:.6})',{fmt_stage}", self.out_frame_rate()));
        a.extend(s(&["-fps_mode", "passthrough", "-frames:v", &count.to_string(), "-f", "rawvideo", "-pix_fmt", "p010le", "pipe:1"]));
        a
    }

    /// The frames smoother motion starts from: [`Plan::pipe_read_args`], with 16 bits per
    /// colour when the source has more than 8.
    pub fn smooth_read_args(&self, first: u64, count: u64) -> Vec<String> {
        let mut a = self.pipe_read_args(first, count);
        if self.media.video.bit_depth > 8 {
            a.iter_mut().for_each(|x| *x = x.replace("format=rgb24", "format=rgb48le"));
        }
        a
    }

    /// Twice as many of those on standard input, to a segment at the source's size that is as
    /// good as the source, for upscaling next.
    pub fn smooth_write_args(&self, segment: &Path) -> Vec<String> {
        let v = &self.media.video;
        let (from, to) = if v.bit_depth > 8 { ("rgb48le", "p010le") } else { ("rgb24", "nv12") };
        // The matrix is BT.709 from here on; the rest stays what the source says it is.
        let sd = self.sd_tags();
        let primaries = v.color.primaries.as_deref().or(sd.map(|t| t.0)).unwrap_or("bt709");
        let trc = v.color.transfer.as_deref().or(sd.map(|t| t.1)).unwrap_or("bt709");
        let mut a = Self::common();
        a.extend(s(&["-f", "rawvideo", "-pix_fmt", from, "-s", &format!("{}x{}", v.width, v.height), "-framerate", &doubled(&self.out_frame_rate()), "-i", "pipe:0"]));
        a.extend(["-map".into(), "0:v:0".into(), "-vf".into()]);
        a.push(format!("scale=trunc(iw/2)*2:trunc(ih/2)*2:out_color_matrix=bt709:out_range=limited,format={to},setparams=color_primaries={primaries}:color_trc={trc}:colorspace=bt709:range=tv"));
        a.extend(s(COPY_ON_CARD));
        a.extend(s(&["-color_primaries", primaries, "-color_trc", trc, "-colorspace", "bt709", "-color_range", "tv"]));
        a.push(segment.display().to_string());
        a
    }

    /// The source, from its trim on, for a copy of it with other pictures (see [`crate::repair`]).
    pub(crate) fn repair_input(&self) -> Vec<String> {
        let mut a = Self::common();
        if let Some(start) = self.choices.trim_start.filter(|&s| s > 0.0) {
            a.extend(["-ss".into(), format!("{start:.3}")]);
        }
        if let Some(end) = self.choices.trim_end {
            a.extend(["-to".into(), format!("{end:.3}")]);
        }
        a.extend(["-i".into(), self.input.display().to_string()]);
        a
    }

    /// The picture, and every other track as it is, for such a copy.
    pub(crate) fn kept_streams(&self) -> Vec<String> {
        let mut plan = self.clone();
        (plan.choices.method, plan.choices.container, plan.choices.codec) = (Method::Fast, Container::Mkv, Codec::Hevc);
        plan.choices.sound = Sound::default();
        plan.stream_args(0)
    }

    /// The pixels such a copy is stored in.
    pub(crate) fn copy_format(&self) -> &'static str {
        match (self.copies_on_card(), self.media.video.bit_depth > 8 && !self.software_h264_mf) {
            (true, false) => "format=nv12",
            (true, true) => "format=p010le",
            (false, false) => "format=yuv420p",
            (false, true) => "format=yuv420p10le",
        }
    }

    fn copies_on_card(&self) -> bool {
        self.engine == Engine::Nvidia
    }

    /// As good as the source, for upscaling next.
    pub(crate) fn copy_encoder(&self) -> Vec<String> {
        if self.copies_on_card() {
            s(COPY_ON_CARD)
        } else if self.software_h264_mf {
            s(&["-c:v", "h264_mf", "-rate_control", "quality", "-quality", "100"])
        } else {
            s(&["-c:v", "libx264", "-preset", "veryfast", "-crf", "12"])
        }
    }

    /// What the smoothed video will be like, before there is one.
    pub fn smoothed_media(&self) -> Media {
        let mut m = self.media.clone();
        let rate = doubled(&self.out_frame_rate());
        m.video.fps = crate::units::rate(&rate);
        m.video.frame_rate = rate;
        m.video.frames = self.out_frames().map(|f| f * 2);
        (m.duration, m.start_time) = (self.trimmed_duration(), 0.0);
        (m.video.interlaced, m.video.rotated) = (false, false);
        m.video.codec = "hevc".into();
        m
    }

    /// The upscaling that is left once `media`, the smoothed video, is there: trimming,
    /// deinterlacing, cleaning up and the colours are done.
    pub fn smoothed(&self, media: Media) -> Plan {
        let choices = Choices { smooth: false, deinterlace: false, trim_start: None, trim_end: None, clean: None, colours: Grade::default(), repair: Repair::default(), ..self.choices };
        Plan { table: None, input: media.path.clone(), media, choices, gpu_decode: self.engine == Engine::Nvidia, smoother: None, ..self.clone() }
    }

    /// The kind of file the AI's segments are. Matroska rounds times to milliseconds, and joined
    /// from it the frames of a `.mov` would no longer all be equally long, as an editing program
    /// wants them.
    pub fn segment_ext(&self) -> &'static str {
        if self.choices.codec.for_editing() { "mov" } else { "mkv" }
    }

    /// The SPAN engine's output: frames at the final size as raw `yuv444p` (BT.709, limited
    /// range) for SDR or 10-bit `p010le` (BT.2020 PQ/HLG) for HDR `ICtCp` AI on standard input,
    /// encoded to a video-only segment.
    pub fn pipe_segment_args(&self, segment: &Path) -> Vec<String> {
        let mut a = Self::common();
        let fmt = self.pixel_format();
        let hdr = self.uses_hdr_ictcp_ai();
        let (mw, mh) = self.ai_out_size();
        let resize = (mw, mh) != (self.width, self.height);
        let vf = match self.engine {
            Engine::Nvidia => {
                a.extend(s(&["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"]));
                if resize {
                    format!("hwupload,scale_cuda=w={}:h={}:interp_algo=lanczos:format={fmt}", self.width, self.height)
                } else {
                    format!("hwupload,scale_cuda=format={fmt}")
                }
            }
            // It has to be said what these are, or a DNxHR encoder has them converted.
            Engine::Cpu if self.choices.codec.for_editing() => {
                let resize = if resize { format!("scale={}:{}:flags=lanczos,", self.width, self.height) } else { String::new() };
                if hdr {
                    let trc = if self.media.dynamic() == Dynamic::Hlg { "arib-std-b67" } else { "smpte2084" };
                    format!("setparams=color_primaries=bt2020:color_trc={trc}:colorspace=bt2020nc:range=tv,{resize}format={fmt}")
                } else {
                    format!("{BT709_TAGS},{resize}format={fmt}")
                }
            }
            Engine::Cpu if resize => format!("scale={}:{}:flags=lanczos,format={fmt}", self.width, self.height),
            Engine::Cpu => format!("format={fmt}"),
        };
        let in_pix_fmt = if hdr { "p010le" } else { "yuv444p" };
        let size = format!("{mw}x{mh}");
        a.extend(s(&["-f", "rawvideo", "-pix_fmt", in_pix_fmt, "-s", &size, "-framerate", &self.out_frame_rate(), "-i", "pipe:0"]));
        a.extend(s(&["-map", "0:v:0", "-vf", &vf]));
        let enc = self.encoder_args();
        let tag = enc.iter().position(|x| x == "-tag:v");
        a.extend(enc.iter().enumerate().filter(|(i, _)| tag.is_none_or(|t| *i != t && *i != t + 1)).map(|(_, x)| x.clone()));
        a.extend(self.color_args(!hdr));
        a.push(segment.display().to_string());
        a
    }

    /// AI step 4: the segments listed in `list` (an FFmpeg concat file) joined without
    /// re-encoding, with audio and subtitles from the source.
    pub fn mux_args(&self, list: &Path, output: &Path) -> Vec<String> {
        let mut a = Self::common();
        a.extend(s(&["-f", "concat", "-safe", "0", "-i"]));
        a.push(list.display().to_string());
        if let Some(start) = self.choices.trim_start.filter(|&s| s > 0.0) {
            a.push("-ss".into());
            a.push(format!("{start:.3}"));
        }
        if let Some(end) = self.choices.trim_end {
            a.push("-to".into());
            a.push(format!("{end:.3}"));
        }
        a.push("-i".into());
        a.push(self.input.display().to_string());
        a.extend(self.stream_args(1));
        a.extend(s(&["-c:v", "copy"]));
        if self.choices.container() == Container::Mp4 && self.choices.codec == Codec::Hevc {
            a.extend(s(&["-tag:v", "hvc1"]));
        }
        a.push("-shortest".into());
        a.push(output.display().to_string());
        a
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::media::{Audio, Color, Subtitle, Video};

    pub(crate) fn media(w: u32, h: u32) -> Media {
        Media {
            path: PathBuf::from("in/clip.mkv"),
            kind: crate::media::Kind::Video,
            file_size: 1,
            container: "Matroska".into(),
            duration: Some(10.0),
            start_time: 0.0,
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
                alpha: false,
                pixel_aspect: None,
                rotated: false,
                dv_profile: None,
                dv_bl_signal_compatibility_id: None,
                has_hdr10plus: false,
            },
            audio: vec![Audio { codec: "dts".into(), channels: 6, bit_rate: Some(1_509_000), language: None, title: None }, Audio { codec: "aac".into(), channels: 2, bit_rate: None, language: None, title: None }],
            subtitles: vec![Subtitle { codec: "subrip".into(), language: None, bitmap: false }],
        }
    }

    pub(crate) fn rtx() -> Gpu {
        Gpu { nvenc: vec![Codec::Av1, Codec::Hevc, Codec::H264], split_encode: vec![Codec::Av1, Codec::Hevc], ..Gpu::default() }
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
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        assert_eq!(o.resolutions.iter().map(|r| r.short).collect::<Vec<_>>(), vec![1440, 2160]);
        assert_eq!(o.recommended.resolution, 2160);
        assert_eq!(o.recommended.method, Method::Fast);
        assert_eq!(o.recommended.codec, Codec::Av1);
        assert!(o.gpu_decode);
        assert!(o.ai.is_err());
    }

    #[test]
    fn a_marked_area_is_filled_in_before_anything_else() {
        assert_eq!(Area::between((0.5, 0.6), (0.25, 0.5), (640, 480)), Some(Area { x: 160, y: 240, w: 160, h: 48 }));
        assert_eq!(Area::between((-1.0, 0.0), (2.0, 1.0), (640, 480)), Some(Area { x: 1, y: 1, w: 638, h: 478 }));
        assert_eq!(Area::between((0.5, 0.5), (0.501, 0.9), (640, 480)), None);
        assert_eq!("8, 9,10,11".parse(), Ok(Area { x: 8, y: 9, w: 10, h: 11 }));
        assert!("8,9,10".parse::<Area>().is_err() && "8,9,10,-1".parse::<Area>().is_err());

        let mut m = media(640, 480);
        let o = Offer::new(&m, &rtx(), Some(AiEngine::Span(Provider::DirectMl))).unwrap();
        let clean = Some(Area { x: 160, y: 240, w: 160, h: 48 });
        let fast = o.plan(&Choices { method: Method::Fast, clean, ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        let expected_clean = "split[clean_bg][clean_fg];[clean_fg]crop=w=160:h=48:x=160:y=240,boxblur=lr=10:lp=2:cr=5:cp=2[clean_blur];[clean_bg][clean_blur]overlay=x=160:y=240,";
        assert!(!fast.gpu_decode && !fast.filter().contains("delogo") && fast.filter().starts_with(&format!("{expected_clean}format=nv12,hwupload,scale_cuda=")), "{}", fast.filter());
        let ai = o.plan(&Choices { method: Method::Ai, clean, ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        let ai_read = ai.pipe_read_args(0, 9).join(" ");
        assert!(!ai_read.contains("delogo") && ai_read.contains(&format!("-vf {expected_clean}fps=")), "{ai_read}");
        for outside in [Area { x: 0, y: 5, w: 9, h: 9 }, Area { x: 600, y: 5, w: 40, h: 9 }, Area { x: 5, y: 5, w: u32::MAX, h: 9 }] {
            assert!(o.plan(&Choices { clean: Some(outside), ..o.recommended }, PathBuf::from("o.mkv")).is_err());
        }
        let mut phone = media(1920, 1080);
        phone.turn(-90);
        let o9 = Offer::new(&phone, &rtx(), None).unwrap();
        assert!(!o9.gpu_decode && o9.resolutions.iter().all(|r| r.height > r.width), "{:?}", o9.resolutions);
        // Remembered choices never carry it to another video.
        assert_eq!(o.choices_for(&Preferred::from(&fast.choices)).clean, None);
        m.video.pix_fmt = "yuv420p10le".into();
        m.video.bit_depth = 10;
        let deep = Offer::new(&m, &rtx(), None).unwrap();
        assert!(deep.can_clean().is_err() && deep.plan(&Choices { clean, ..deep.recommended }, PathBuf::from("o.mkv")).is_err());
    }

    #[test]
    fn low_resolution_sources_get_the_ai_method_when_installed() {
        let o = Offer::new(&media(640, 480), &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        assert_eq!(o.recommended.method, Method::Ai);
        assert_eq!(o.recommended.resolution, 1440, "3x is within the AI model's 4x");
        let o = Offer::new(&media(640, 480), &rtx(), None).unwrap();
        assert_eq!(o.recommended.resolution, 1440, "and 3x is the limit for plain scaling");
    }

    #[test]
    fn hdr_unlocks_ictcp_ai_and_warns_for_av1_dv10_mp4() {
        let mut m = media(1920, 1080);
        m.video.color.transfer = Some("smpte2084".into());
        m.video.dv_profile = Some(10);
        m.video.has_hdr10plus = true;
        let o = Offer::new(&m, &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        assert!(o.ai.is_ok(), "HDR10 / DV / HDR10+ must unlock ICtCp AI: {:?}", o.ai);
        assert!(o.hdr_ai_ictcp());
        assert!(o.notes.iter().any(|n| n.contains("ICtCp")), "{:?}", o.notes);
        assert!(o.notes.iter().any(|n| n.contains("Dolby Vision Profile 10") && n.contains("HDR10+")), "{:?}", o.notes);
        let ai_plan = o.plan(&Choices { method: Method::Ai, ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        assert!(ai_plan.uses_hdr_ictcp_ai());
        let mp4_losses = o.losses(Container::Mp4);
        assert!(mp4_losses.iter().any(|l| l.contains("Profile 10") && l.contains("-strict unofficial")), "{mp4_losses:?}");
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
        let o = Offer::new(&m, &rtx(), None).unwrap();
        let uhd = o.resolution(2160).unwrap();
        assert_eq!(o.codecs_for(uhd), vec![Codec::Av1, Codec::Hevc]);
        assert_eq!(o.why_not(Codec::H264, uhd), Some("Not for HDR video: this format is 8-bit and would show banding."));
        let mut c = o.recommended;
        c.codec = Codec::H264;
        assert!(o.plan(&c, PathBuf::from("o.mkv")).is_err());
        // SDR still gets H.264.
        let sdr = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        assert!(sdr.codecs_for(sdr.resolution(2160).unwrap()).contains(&Codec::H264));
    }

    #[test]
    fn hdr_video_with_only_an_8_bit_encoder_is_refused() {
        let mut m = media(1920, 1080);
        m.video.color.transfer = Some("smpte2084".into());
        let gpu = Gpu { nvenc: vec![Codec::H264], ..Gpu::default() };
        assert!(Offer::new(&m, &gpu, None).is_err());
    }

    #[test]
    fn h264_is_not_offered_when_4k_is_wider_than_4096() {
        let wide = Offer::new(&media(2560, 1080), &rtx(), None).unwrap();
        let uhd = wide.resolution(2160).unwrap();
        assert!(uhd.width > 4096, "{uhd:?}");
        assert!(!wide.codecs_for(uhd).contains(&Codec::H264));
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        assert!(o.codecs_for(o.resolution(2160).unwrap()).contains(&Codec::H264));
    }

    #[test]
    fn nothing_above_4k_is_offered() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        assert!(o.resolution(4320).is_none());
        assert!(is_largest_already(&Offer::new(&media(3840, 2160), &rtx(), None).unwrap_err().to_string()));
    }

    #[test]
    fn the_fast_path_keeps_frames_on_the_card() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let plan = o.plan(&o.recommended, PathBuf::from("out.mkv")).unwrap();
        let a = plan.fast_args(Path::new("out.partial.mkv")).join(" ");
        assert!(a.contains("-hwaccel cuda -hwaccel_output_format cuda -i in/clip.mkv"), "{a}");
        assert!(a.contains("-vf scale_cuda=w=3840:h=2160:interp_algo=lanczos:format=p010le"), "{a}");
        assert!(a.contains("-c:v av1_nvenc -preset p6 -tune hq -rc vbr -cq 28 -b:v 0 -multipass qres"), "{a}");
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
        let o = Offer::new(&m, &rtx(), None).unwrap();
        assert!(!o.gpu_decode);
        let plan = o.plan(&o.recommended, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(plan.filter(), "format=p010le,hwupload,bwdif_cuda=mode=send_field,scale_cuda=w=3840:h=2160:interp_algo=lanczos:format=p010le");
        assert!(plan.fast_args(Path::new("o.mkv")).join(" ").contains("-init_hw_device cuda=gpu -filter_hw_device gpu -i"));
    }

    #[test]
    fn rtx_50_cards_decode_4_2_2_h264_and_hevc() {
        let mut m = media(1920, 1080);
        m.video.pix_fmt = "yuv422p10le".into();
        let blackwell = Gpu { card: Some(crate::gpu::Card { name: "RTX 5070 Ti".into(), memory_mb: None, driver: None, compute: Some(12.0) }), ..rtx() };
        assert!(Offer::new(&m, &blackwell, None).unwrap().gpu_decode);
        assert!(!Offer::new(&m, &rtx(), None).unwrap().gpu_decode, "older or unknown cards decode 4:2:2 on the CPU");
        m.video.codec = "av1".into();
        assert!(!Offer::new(&m, &blackwell, None).unwrap().gpu_decode, "only H.264 and HEVC");
    }

    #[test]
    fn deinterlacing_makes_a_frame_of_each_field() {
        let mut m = media(1920, 1080);
        m.video.interlaced = true;
        m.video.frame_rate = "25/1".into();
        m.video.frames = Some(250);
        let o = Offer::new(&m, &rtx(), None).unwrap();
        assert!(o.recommended.deinterlace);
        let plan = o.plan(&o.recommended, PathBuf::from("o.mkv")).unwrap();
        assert!(plan.filter().contains("bwdif_cuda=mode=send_field"));
        assert_eq!(plan.out_frame_rate(), "50/1");
        assert_eq!(plan.out_frames(), Some(500));
        let mut c = o.recommended;
        c.deinterlace = false;
        let plan = o.plan(&c, PathBuf::from("o.mkv")).unwrap();
        assert_eq!((plan.out_frame_rate().as_str(), plan.out_frames()), ("25/1", Some(250)));
    }

    #[test]
    fn deinterlaced_ai_frames_are_piped_and_encoded_at_the_field_rate() {
        let mut m = media(720, 576);
        m.video.interlaced = true;
        m.video.frame_rate = "30000/1001".into();
        let o = Offer::new(&m, &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        let plan = o.plan(&o.recommended, PathBuf::from("o.mkv")).unwrap();
        let x = plan.pipe_read_args(0, 10).join(" ");
        assert!(x.contains("bwdif=mode=send_field,fps=60000/1001:"), "{x}");
        assert!(plan.pipe_segment_args(Path::new("s.mkv")).join(" ").contains("-framerate 60000/1001"));
    }

    #[test]
    fn a_wish_holds_where_it_is_on_offer() {
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        let wish = |style, size| Wish::parse(style, size);
        let any = Preferred::default();
        let offer = |w, h| Offer::new(&media(w, h), &rtx(), span).unwrap();
        // Nothing wished: as before, with the window's choices.
        let o = offer(854, 480);
        let p = Preferred { resolution: Some(1440), codec: Some(Codec::Hevc), ..any };
        assert_eq!(o.choices_wished(&p.into(), &Wish::default()), o.choices_for(&p));
        // The size changes, the rest of the window's choices stay.
        let c = o.choices_wished(&p.into(), &wish(Some("natural"), Some("4k")));
        assert_eq!((c.resolution, c.codec, c.method, c.sharp), (2160, Codec::Hevc, Method::Ai, false));
        // Twice, in standard sizes.
        for ((w, h), twice) in [((640, 360), 720), ((854, 480), 1080), ((1280, 720), 1440), ((1920, 1080), 2160), ((1080, 1920), 2160)] {
            assert_eq!(offer(w, h).choices_wished(&any.into(), &wish(None, Some("2x"))).resolution, twice, "{w}x{h}");
        }
        // 240p has nothing near twice its size.
        let o = offer(426, 240);
        assert_eq!(o.choices_wished(&any.into(), &wish(None, Some("2x"))), o.recommended);
        // AI on 1080p isn't suggested, but can be had; Sharp can't.
        let o = offer(1920, 1080);
        assert_eq!(o.recommended.method, Method::Fast);
        assert_eq!(o.choices_wished(&any.into(), &wish(Some("natural"), None)).method, Method::Ai);
        assert_eq!(o.choices_wished(&any.into(), &wish(Some("sharp"), None)), o.recommended);
        assert!(!offer(854, 480).with_sharp_model(false).choices_wished(&any.into(), &wish(Some("sharp"), None)).sharp);
        // No AI here, or not for HDR.
        let o = Offer::new(&media(1280, 720), &rtx(), None).unwrap();
        assert_eq!(o.choices_wished(&any.into(), &wish(Some("natural"), None)), o.recommended);
        for w in [wish(None, None), wish(Some("Loud"), Some("9x"))] {
            assert!(w.is_none());
        }
    }

    #[test]
    fn smaller_files_switch_av1_to_uhq_one_step_lower() {
        let o = Offer::new(&media(1920, 1080), &Gpu { av1_uhq: true, ..rtx() }, None).unwrap();
        assert!(o.smaller_ok);
        let mut c = o.recommended;
        c.smaller = true;
        let a = o.plan(&c, PathBuf::from("o.mkv")).unwrap().encoder_args().join(" ");
        assert!(a.contains("-tune uhq -rc vbr -cq 27"), "{a}");
        c.codec = Codec::Hevc;
        let a = o.plan(&c, PathBuf::from("o.mkv")).unwrap().encoder_args().join(" ");
        assert!(a.contains("-tune hq") && a.contains("-cq 23"), "HEVC ignores it: {a}");
        // Cards without uhq never get it, even when it was remembered.
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        assert!(!o.choices_for(&Preferred { smaller: Some(true), ..Preferred::default() }).smaller);
    }

    #[test]
    fn sharp_is_for_soft_small_video_and_gives_4x_frames_that_ffmpeg_resizes() {
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        // 480p: offered and suggested.
        let o = Offer::new(&media(854, 480), &rtx(), span).unwrap();
        assert!(o.sharp_ok && o.recommended.sharp);
        let mut c = o.recommended;
        c.method = Method::Ai;
        c.resolution = 2160;
        let plan = o.plan(&c, PathBuf::from("o.mkv")).unwrap();
        assert!(plan.sharp());
        assert_eq!(plan.ai_out_size(), (3416, 1920));
        let a = plan.pipe_segment_args(Path::new("seg.mkv")).join(" ");
        assert!(a.contains("-s 3416x1920"), "{a}");
        assert!(a.contains(&format!("scale_cuda=w={}:h={}:interp_algo=lanczos", plan.width, plan.height)), "{a}");
        // Natural: the model gives the output size itself.
        c.sharp = false;
        let plan = o.plan(&c, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(plan.ai_out_size(), (plan.width, plan.height));
        assert!(plan.pipe_segment_args(Path::new("seg.mkv")).join(" ").contains("hwupload,scale_cuda=format="));
        // 720p: offered, not suggested, even when Sharp was remembered.
        let o = Offer::new(&media(1280, 720), &rtx(), span).unwrap();
        assert!(o.sharp_ok && !o.recommended.sharp);
        assert!(!o.choices_for(&Preferred::default()).sharp);
        // The style is never carried over: a soft 480p video gets Sharp whatever came before.
        let o = Offer::new(&media(854, 480), &rtx(), span).unwrap();
        assert!(o.choices_for(&Preferred::from(&Choices { sharp: false, ..o.recommended })).sharp);
        // 1080p, or no AI engine: not offered.
        assert!(!Offer::new(&media(1920, 1080), &rtx(), span).unwrap().sharp_ok);
        assert!(!Offer::new(&media(854, 480), &rtx(), None).unwrap().sharp_ok);
        // Without its model file, Sharp is shown greyed out and never recommended or planned.
        let o = Offer::new(&media(854, 480), &rtx(), span).unwrap().with_sharp_model(false);
        assert!(o.sharp_ok && o.sharp_model.is_err() && !o.recommended.sharp);
        let c = Choices { method: Method::Ai, sharp: true, ..o.recommended };
        assert!(o.plan(&c, PathBuf::from("o.mkv")).unwrap_err().to_string().contains("realesrgan-x4plus.onnx"));
        assert!(Offer::new(&media(854, 480), &rtx(), span).unwrap().with_sharp_model(true).recommended.sharp);
    }

    #[test]
    fn mp4_converts_what_it_cannot_carry() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        assert_eq!(o.losses(Container::Mp4).len(), 2);
        let mut c = o.recommended;
        c.container = Container::Mp4;
        c.codec = Codec::Hevc;
        let a = o.plan(&c, PathBuf::from("o.mp4")).unwrap().fast_args(Path::new("o.mp4")).join(" ");
        assert!(a.contains("-c:a copy -c:a:0 aac -b:a:0 640k"), "{a}");
        assert!(!a.contains("0:s?"), "{a}");
        assert!(a.contains("-tag:v hvc1"), "{a}");
    }

    #[test]
    fn nvenc_hevc_is_not_held_to_the_main_tier_bitrate() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let args = |codec| {
            let mut c = o.recommended;
            c.codec = codec;
            o.plan(&c, PathBuf::from("o.mkv")).unwrap().encoder_args().join(" ")
        };
        assert!(args(Codec::Hevc).contains("-tier high -maxrate 160M -bufsize 160M"), "{}", args(Codec::Hevc));
        assert!(!args(Codec::Av1).contains("-maxrate"));
        assert!(!args(Codec::H264).contains("-maxrate"));
    }

    #[test]
    fn untagged_sd_video_is_tagged_bt601_by_the_fast_method() {
        let untagged = |w, h, fps| {
            let mut m = media(w, h);
            m.video.color = Color::default();
            m.video.fps = fps;
            m
        };
        let tags = |m: &Media| {
            let o = Offer::new(m, &rtx(), None).unwrap();
            let plan = o.plan(&o.recommended, PathBuf::from("o.mkv")).unwrap();
            plan.fast_args(Path::new("o.mkv")).join(" ")
        };
        let ntsc = tags(&untagged(720, 480, 29.97));
        assert!(ntsc.contains("-color_primaries smpte170m -color_trc smpte170m -colorspace smpte170m -color_range tv"), "{ntsc}");
        assert!(ntsc.contains("setparams=color_primaries=smpte170m:color_trc=smpte170m:colorspace=smpte170m:range=tv"), "{ntsc}");
        let pal = tags(&untagged(720, 576, 25.0));
        assert!(pal.contains("-color_primaries bt470bg -color_trc smpte170m -colorspace bt470bg"), "{pal}");
        // HD without tags is BT.709, which players assume anyway: no tags are made up.
        assert!(!tags(&untagged(1280, 720, 30.0)).contains("-colorspace"));
        assert!(!tags(&media(720, 480)).contains("setparams"));
        // Tagged video keeps its own tags.
        assert!(tags(&media(720, 480)).contains("-colorspace bt709"));
    }

    #[test]
    fn nvenc_av1_and_hevc_split_frames_across_both_engines() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let args = |codec| {
            let mut c = o.recommended;
            c.codec = codec;
            o.plan(&c, PathBuf::from("o.mkv")).unwrap().encoder_args().join(" ")
        };
        assert!(args(Codec::Av1).contains("-split_encode_mode 2"));
        assert!(args(Codec::Hevc).contains("-split_encode_mode 2"));
        assert!(!args(Codec::H264).contains("-split_encode_mode"));
        // A card whose test encode refused it (or that has one encoder and said so) never
        // gets the flag.
        let single = Offer::new(&media(1920, 1080), &Gpu { split_encode: vec![], ..rtx() }, None).unwrap();
        let plan = single.plan(&single.recommended, PathBuf::from("o.mkv")).unwrap();
        assert!(!plan.encoder_args().join(" ").contains("-split_encode_mode"));
    }

    #[test]
    fn the_ai_path_pipes_upscales_and_muxes() {
        let o = Offer::new(&media(640, 480), &rtx(), Some(AiEngine::Span(Provider::TensorRtRtx))).unwrap();
        let plan = o.plan(&Choices { sharp: false, ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        let x = plan.pipe_read_args(0, 100).join(" ");
        assert!(!x.contains("-ss"), "{x}");
        assert!(x.contains("-copyts -i in"), "{x}");
        assert!(x.contains("fps=24000/1001:start_time=0.000000,select='gte(t,-0.020854)*lt(t,4.149979)',scale=in_color_matrix=bt709:out_range=full,format=rgb24"), "{x}");
        assert!(x.contains("-frames:v 100 -f rawvideo pipe:1"), "{x}");
        let x = plan.pipe_read_args(240, 100).join(" ");
        assert!(x.contains("-noaccurate_seek -ss 9.010000 -copyts"), "{x}");
        assert!(x.contains("select='gte(t,9.989146)*lt(t,14.159979)'"), "{x}");
        // A recording whose clock doesn't start at zero: `-ss` still counts from its start.
        let mut late = plan.clone();
        (late.media.start_time, late.media.container) = (5001.4, "MPEG-TS (MPEG-2 Transport Stream)".into());
        for x in [late.pipe_read_args(480, 100), late.hdr_pipe_read_args(480, 100)] {
            let ss: f64 = x[x.iter().position(|a| a == "-ss").unwrap() + 1].parse().unwrap();
            assert!((ss - 10.02).abs() < 0.05, "{x:?}");
            assert!(x.join(" ").contains("select='gte(t,5021."), "{x:?}");
        }
        // Slot 24 is at 1.001 s.
        let mut trimmed = plan.clone();
        trimmed.choices.trim_start = Some(0.99);
        for x in [trimmed.pipe_read_args(0, 100), trimmed.hdr_pipe_read_args(0, 100)] {
            assert!(x.join(" ").contains("start_time=1.001000,select='gte(t,0.980146)"), "{x:?}");
        }
        let e = plan.pipe_segment_args(Path::new("s.mkv")).join(" ");
        assert!(e.contains("-f rawvideo -pix_fmt yuv444p -s 1920x1440 -framerate 24000/1001 -i pipe:0"), "{e}");
        assert!(!e.contains("0:a"), "{e}");
        let m = plan.mux_args(Path::new("list.txt"), Path::new("o.mkv")).join(" ");
        assert!(m.contains("-f concat -safe 0 -i list.txt -i in"), "{m}");
        assert!(m.contains("-map 0:v:0 -map 1:a?"), "{m}");
        assert!(m.contains("-c:v copy"), "{m}");
    }

    #[test]
    fn cpu_fallback_uses_software_encoders() {
        let gpu = Gpu { software: vec![Codec::Hevc], ..Gpu::default() };
        let o = Offer::new(&media(1280, 720), &gpu, None).unwrap();
        assert_eq!(o.engine, Engine::Cpu);
        let a = o.plan(&o.recommended, PathBuf::from("o.mkv")).unwrap().fast_args(Path::new("o.mkv")).join(" ");
        assert!(a.contains("scale=3840:2160:flags=lanczos,format=yuv420p10le -c:v libx265 -preset slow -crf 20"), "{a}");
        assert!(!a.contains("cuda"));
    }

    #[test]
    fn preferred_choices_apply_where_the_file_allows_them() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let p = Preferred { resolution: Some(1440), codec: Some(Codec::H264), quality: Some(Quality::Maximum), container: Some(Container::Mp4), smaller: None };
        let c = o.choices_for(&p);
        assert_eq!((c.resolution, c.codec, c.quality, c.container), (1440, Codec::H264, Quality::Maximum, Container::Mp4));
        // 720p isn't offered for a 1080p source, so the recommendation stays.
        let c = o.choices_for(&Preferred { resolution: Some(720), ..p });
        assert_eq!(c.resolution, o.recommended.resolution);
        // H.264 can't do this ultrawide at 4K, so the recommended format stays.
        let wide = Offer::new(&media(2560, 1080), &rtx(), None).unwrap();
        let c = wide.choices_for(&Preferred { resolution: Some(2160), codec: Some(Codec::H264), ..Preferred::default() });
        assert_eq!((c.resolution, c.codec), (2160, Codec::Av1));
        assert_eq!(o.choices_for(&Preferred::default()), o.recommended);
    }

    #[test]
    fn outputs_sit_next_to_the_source() {
        assert_eq!(default_output(Path::new("v/clip.mp4"), 3840, 2160, Container::Mkv), Path::new("v").join("clip (upscaled 3840x2160).mkv"));
    }

    #[test]
    fn span2x_is_used_for_natural_span_up_to_2x_when_available() {
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        // 1080p -> 4K (2.0x) and 1440p (1.33x): uses span2x when model is present.
        let o = Offer::new(&media(1920, 1080), &rtx(), span).unwrap().with_span2x_model(true);
        let mut c = Choices { method: Method::Ai, resolution: 2160, sharp: false, ..o.recommended };
        let plan_4k = o.plan(&c, PathBuf::from("o.mkv")).unwrap();
        assert!(plan_4k.use_span2x());
        c.resolution = 1440;
        assert!(o.plan(&c, PathBuf::from("o.mkv")).unwrap().use_span2x());
        // Fast method never uses span2x.
        let fast = Choices { method: Method::Fast, ..c };
        assert!(!o.plan(&fast, PathBuf::from("o.mkv")).unwrap().use_span2x());
        // Without the model file, span2x stays off.
        let no_model = Offer::new(&media(1920, 1080), &rtx(), span).unwrap().with_span2x_model(false);
        assert!(!no_model.plan(&c, PathBuf::from("o.mkv")).unwrap().use_span2x());
        // 720p -> 1440p (2.0x) uses span2x, but 720p -> 4K (3.0x) falls back to 4x SPAN.
        let o720 = Offer::new(&media(1280, 720), &rtx(), span).unwrap().with_span2x_model(true);
        let p1440 = o720.plan(&Choices { method: Method::Ai, resolution: 1440, sharp: false, ..o720.recommended }, PathBuf::from("o.mkv")).unwrap();
        let p4k = o720.plan(&Choices { method: Method::Ai, resolution: 2160, sharp: false, ..o720.recommended }, PathBuf::from("o.mkv")).unwrap();
        assert!(p1440.use_span2x());
        assert!(!p4k.use_span2x());
        // Sharp never uses span2x.
        let p_sharp = o720.plan(&Choices { method: Method::Ai, resolution: 1440, sharp: true, ..o720.recommended }, PathBuf::from("o.mkv")).unwrap();
        assert!(!p_sharp.use_span2x());
    }

    #[test]
    fn trim_validates_bounds_and_applies_ffmpeg_flags() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        // Default: no trim flags and full duration.
        let base = o.plan(&o.recommended, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(base.trimmed_duration(), Some(10.0));
        let base_args = base.fast_args(Path::new("o.mkv")).join(" ");
        assert!(!base_args.contains("-ss") && !base_args.contains("-to") && !base_args.contains("-copypriorss"), "{base_args}");

        // Valid start + end.
        let c = Choices { trim_start: Some(2.0), trim_end: Some(7.5), ..o.recommended };
        let plan = o.plan(&c, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(plan.trimmed_duration(), Some(5.5));
        let args = plan.fast_args(Path::new("o.mkv")).join(" ");
        assert!(args.contains("-ss 2.000 -to 7.500 -i in/clip.mkv"), "{args}");

        // End clamped to source duration.
        let mkv = o.plan(&Choices { container: Container::Mkv, ..c }, PathBuf::from("o.mkv")).unwrap().fast_args(Path::new("o.mkv")).join(" ");
        assert!(mkv.contains("-copypriorss:a 0"), "{mkv}");

        let clamped = o.plan(&Choices { trim_start: Some(3.0), trim_end: Some(25.0), ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(clamped.trimmed_duration(), Some(7.0));

        // Start only.
        let start_only = o.plan(&Choices { trim_start: Some(4.0), trim_end: None, ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(start_only.trimmed_duration(), Some(6.0));
        let so_args = start_only.fast_args(Path::new("o.mkv")).join(" ");
        assert!(so_args.contains("-ss 4.000 -i") && !so_args.contains("-to"), "{so_args}");

        // End only.
        let end_only = o.plan(&Choices { trim_start: None, trim_end: Some(4.0), ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(end_only.trimmed_duration(), Some(4.0));
        let eo_args = end_only.fast_args(Path::new("o.mkv")).join(" ");
        assert!(!eo_args.contains("-ss") && eo_args.contains("-to 4.000 -i"), "{eo_args}");

        // Invalid ranges rejected.
        assert!(o.plan(&Choices { trim_start: Some(-1.0), ..o.recommended }, PathBuf::from("o.mkv")).is_err());
        assert!(o.plan(&Choices { trim_end: Some(-0.5), ..o.recommended }, PathBuf::from("o.mkv")).is_err());
        assert!(o.plan(&Choices { trim_end: Some(0.0), ..o.recommended }, PathBuf::from("o.mkv")).is_err());
        assert!(o.plan(&Choices { trim_start: Some(5.0), trim_end: Some(5.0), ..o.recommended }, PathBuf::from("o.mkv")).is_err());
        assert!(o.plan(&Choices { trim_start: Some(6.0), trim_end: Some(3.0), ..o.recommended }, PathBuf::from("o.mkv")).is_err());
    }

    #[test]
    fn colours_come_before_the_scaling_and_go_back_to_what_the_source_was() {
        let o = Offer::new(&media(1920, 1080), &rtx(), None).unwrap();
        let colours = Grade { temperature: -20, ..Default::default() };
        let c = Choices { codec: Codec::Hevc, colours, ..o.recommended };
        let plan = o.plan(&c, "o.mkv".into()).unwrap();
        assert!(!plan.gpu_decode && !plan.fast_args(Path::new("o.mkv")).contains(&"-hwaccel".to_string()));
        let recolour = "scale=in_color_matrix=bt709:out_range=full,format=gbrp10le,lut3d,scale=out_color_matrix=bt709:out_range=limited";
        assert!(plan.filter().starts_with(&format!("{recolour},format=p010le,hwupload,scale_cuda=")), "{}", plan.filter());
        // An 8-bit result is uploaded as such; fields are put together before their colours change.
        let old = o.plan(&Choices { codec: Codec::H264, deinterlace: true, ..c }, "o.mkv".into()).unwrap().filter();
        assert!(old.starts_with(&format!("bwdif=mode=send_field,{recolour},format=nv12,hwupload,scale_cuda=")) && !old.contains("bwdif_cuda"), "{old}");
        // The AI's input, on the way to RGB anyway.
        let read = plan.pipe_read_args(0, 10).join(" ");
        assert!(read.contains("scale=in_color_matrix=bt709:out_range=full,format=gbrp10le,lut3d,format=rgb24"), "{read}");
        // The table's file is there for as long as the plan.
        let ready = plan.with_table().unwrap();
        assert!(ready.filter().contains("lut3d=file='") && ready.pipe_read_args(0, 10).join(" ").contains("lut3d=file='"));
        // Without any, everything is as it was.
        let none = o.plan(&Choices { colours: Grade::default(), ..c }, "o.mkv".into()).unwrap();
        assert!(none.gpu_decode && none.with_table().unwrap().table.is_none() && !none.filter().contains("lut3d"));
        // Smoother motion takes them along in its own step.
        assert!(plan.smoothed(plan.smoothed_media()).choices.colours.is_neutral());

        let mut hdr = media(1920, 1080);
        hdr.video.color.transfer = Some("smpte2084".into());
        let o = Offer::new(&hdr, &rtx(), None).unwrap();
        assert!(o.plan(&Choices { colours, ..o.recommended }, "o.mkv".into()).is_err());
    }

    #[test]
    fn formats_for_editing_are_made_on_the_cpu_in_a_mov() {
        let gpu = Gpu { editing: Codec::EDITING.to_vec(), ..rtx() };
        assert!(!Offer::new(&media(1920, 1080), &rtx(), None).unwrap().codecs.iter().any(|c| c.for_editing()), "this FFmpeg can't");
        let o = Offer::new(&media(1920, 1080), &gpu, None).unwrap();
        assert!(o.codecs.ends_with(&Codec::EDITING) && !o.recommended.codec.for_editing());
        for (codec, encoder) in [(Codec::ProRes, "-c:v prores_aw -profile:v 3"), (Codec::DnxHr, "-c:v dnxhd -profile:v dnxhr_hqx")] {
            let c = Choices { codec, container: Container::Mp4, ..o.recommended };
            assert_eq!((c.container(), Choices { codec: Codec::Hevc, ..c }.container()), (Container::Mov, Container::Mp4));
            let plan = o.plan(&c, "o.mov".into()).unwrap();
            assert!(!plan.gpu_decode && plan.engine == Engine::Cpu && !plan.smaller());
            let a = plan.fast_args(Path::new("o.mov")).join(" ");
            for part in [encoder, "-pix_fmt yuv422p10le", "-c:a pcm_s24le -af aresample=async=1:first_pts=0", "-vf fps=24000/1001:start_time=0,scale=3840:2160:flags=lanczos:in_color_matrix=bt709:out_color_matrix=bt709:out_range=limited,format=yuv422p10le,setparams=", "-colorspace bt709"] {
                assert!(a.contains(part), "{part} in {a}");
            }
            assert!(!a.contains("cuda") && !a.contains("0:s?") && !a.contains("faststart") && !a.contains("hvc1"), "{a}");
            // The AI's frames are BT.709 already.
            let part = plan.pipe_segment_args(Path::new("s.mkv")).join(" ");
            assert!(part.contains("-vf setparams=color_primaries=bt709") && part.contains(encoder), "{part}");
        }
        // HDR keeps its colours and says so.
        let mut hdr = media(1920, 1080);
        (hdr.video.color.transfer, hdr.video.color.space) = (Some("smpte2084".into()), Some("bt2020nc".into()));
        let o = Offer::new(&hdr, &gpu, None).unwrap();
        let a = o.plan(&Choices { codec: Codec::ProRes, ..o.recommended }, "o.mov".into()).unwrap().fast_args(Path::new("o.mov")).join(" ");
        assert!(a.contains("-color_trc smpte2084 -colorspace bt2020nc") && !a.contains("out_color_matrix"), "{a}");
        // A preset for editing says no more than it has to.
        let saved = o.to_save(&Choices { codec: Codec::DnxHr, ..o.recommended });
        assert_eq!(saved.describe(), "4K, Fast, DNxHR HQX");
    }

    #[test]
    fn editing_programs_get_a_rate_they_know() {
        for (rate, known) in [("24000/1001", "24000/1001"), ("30/1", "30/1"), ("30", "30/1"), ("2997/100", "30000/1001"), ("1198800/40001", "30000/1001"), ("16/1", "16/1"), ("15/1", "15/1"), ("59940/1000", "60000/1001")] {
            assert_eq!(standard_rate(rate), known, "{rate}");
        }
    }

    #[test]
    fn missing_cube_and_invalid_saved_values_are_sanitized_and_rejected_by_plan() {
        use crate::look::Cube;
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        let o = Offer::new(&media(1280, 720), &rtx(), span).unwrap().with_face_models(true);
        let missing = Cube::at(Path::new("C:/no-such-folder/missing-lut.cube"));

        // Missing .cube in Saved is stripped while keeping valid sliders, and missed() reports it.
        let saved = Saved {
            method: Some(Method::Ai),
            faces: Some(0.0),
            colours: Grade { brightness: 20, contrast: 120, cube: Some(missing), ..Default::default() },
            ..Default::default()
        };
        let got = o.choices_saved(&saved);
        assert_eq!(got.faces, None, "faces=0.0 must be dropped");
        assert_eq!(got.colours, Grade { brightness: 20, contrast: 0, cube: None, ..Default::default() });
        assert_eq!(saved.missed(&got), vec!["restored faces", "the colours"]);
        assert!(o.plan(&got, PathBuf::from("o.mkv")).is_ok());

        // NaN faces is also filtered out.
        let nan_saved = Saved { method: Some(Method::Ai), faces: Some(f32::NAN), ..Default::default() };
        assert_eq!(o.choices_saved(&nan_saved).faces, None);

        // plan() rejects missing .cube, out-of-range sliders, and invalid faces directly.
        assert!(o.plan(&Choices { colours: Grade { cube: Some(missing), ..Default::default() }, ..o.recommended }, "o.mkv".into()).is_err());
        assert!(o.plan(&Choices { colours: Grade { contrast: -128, ..Default::default() }, ..o.recommended }, "o.mkv".into()).is_err());
        assert!(o.plan(&Choices { method: Method::Ai, faces: Some(0.0), ..o.recommended }, "o.mkv".into()).is_err());
        assert!(o.plan(&Choices { method: Method::Ai, faces: Some(f32::NAN), ..o.recommended }, "o.mkv".into()).is_err());

        // choices_again strips missing .cube while keeping valid slider adjustments.
        let was = Choices {
            method: Method::Ai,
            colours: Grade { brightness: 15, cube: Some(missing), ..Default::default() },
            ..o.recommended
        };
        let recovered = o.choices_again(&was).expect("recovers without missing cube");
        assert_eq!(recovered.colours, Grade { brightness: 15, cube: None, ..Default::default() });
    }

    #[test]
    fn ai_style_metadata_and_parsing() {
        for style in AiStyle::ALL {
            assert!(!style.label().is_empty());
            assert!(!style.blurb().is_empty());
            assert!(style.video_supported());
        }
        assert!(AiStyle::Natural.picture_supported());
        assert!(AiStyle::Balanced.picture_supported());
        assert!(AiStyle::Sharp.picture_supported());
        assert!(AiStyle::LegacyX4.picture_supported());
        assert!(!AiStyle::Temporal.picture_supported());
        assert_eq!(AiStyle::parse_str("natural"), Some(AiStyle::Natural));
        assert_eq!(AiStyle::parse_str("BALANCED"), Some(AiStyle::Balanced));
        assert_eq!(AiStyle::parse_str("plksr"), Some(AiStyle::Sharp));
        assert_eq!(AiStyle::parse_str("temporal"), Some(AiStyle::Temporal));
        assert_eq!(AiStyle::parse_str("legacy-x4"), Some(AiStyle::LegacyX4));
        assert_eq!(AiStyle::parse_str("unknown"), None);
    }

    #[test]
    fn target_vmaf_and_lgpl_software_fallbacks() {
        assert!(TargetVmaf::new(79).is_err());
        assert_eq!(TargetVmaf::new(80).unwrap().score, 80);
        assert_eq!(TargetVmaf::new(95).unwrap().to_string(), "VMAF 95");
        assert_eq!("97".parse::<TargetVmaf>().unwrap().score, 97);
        assert!(TargetVmaf::new(100).is_err());

        // LGPL FFmpeg: Media Foundation fallback when GPL libx265/libx264 are absent.
        let lgpl_gpu = Gpu { software: vec![Codec::Hevc, Codec::H264], hevc_mf: true, h264_mf: true, libvmaf_cuda: true, ..Gpu::default() };
        assert_eq!(Codec::Hevc.software_for(&lgpl_gpu), "hevc_mf");
        assert_eq!(Codec::H264.software_for(&lgpl_gpu), "h264_mf");
        assert_eq!(Codec::Av1.software_for(&lgpl_gpu), "libsvtav1");

        // GPL FFmpeg with both libx265 and hevc_mf keeps libx265.
        let gpl_gpu = Gpu { has_libx265: true, has_libx264: true, ..lgpl_gpu.clone() };
        assert_eq!(Codec::Hevc.software_for(&gpl_gpu), "libx265");
        assert_eq!(Codec::H264.software_for(&gpl_gpu), "libx264");

        // Plan uses MF encoder flags on LGPL builds and validates TargetVmaf + v1.0 AiStyle + preclean.
        let o = Offer::new(&media(1280, 720), &lgpl_gpu, Some(AiEngine::Span(Provider::TensorRtRtx)))
            .unwrap()
            .with_v1_models(true, true, true, true);
        assert!(o.supports_style(AiStyle::Balanced));
        assert!(o.supports_style(AiStyle::Sharp));
        assert!(o.supports_style(AiStyle::Temporal));
        assert!(o.supports_target_vmaf());
        let overrides = PlanOverrides { style: Some(AiStyle::Sharp), preclean: true, target_vmaf: Some(TargetVmaf::new(95).unwrap()), ..Default::default() };
        let plan = o.plan_with(&Choices { method: Method::Ai, ..o.recommended }, overrides, PathBuf::from("o.mkv")).unwrap();
        assert_eq!(plan.ai_style, AiStyle::Sharp);
        assert!(plan.preclean);
        assert_eq!(plan.target_vmaf, Some(TargetVmaf { score: 95 }));
        assert_eq!(plan.encoder_name(), "hevc_mf");
        let enc_args = plan.encoder_args().join(" ");
        assert!(enc_args.contains("-c:v hevc_mf -rate_control quality -quality 85"), "{enc_args}");
    }

    #[test]
    fn cq_override_emits_exact_cq_on_all_nvenc_codecs_and_clamps() {
        let gpu = Gpu { av1_uhq: true, ..rtx() };
        let o = Offer::new(&media(1920, 1080), &gpu, None).unwrap();
        for (codec, enc) in [(Codec::Av1, "av1_nvenc"), (Codec::Hevc, "hevc_nvenc"), (Codec::H264, "h264_nvenc")] {
            let overrides = PlanOverrides { cq_override: Some(29), ..Default::default() };
            let choices = Choices { codec, quality: Quality::High, smaller: codec == Codec::Av1, ..o.recommended };
            let plan = o.plan_with(&choices, overrides, PathBuf::from("o.mkv")).unwrap();
            let args = plan.encoder_args().join(" ");
            assert!(args.contains(&format!("-c:v {enc}")), "{args}");
            assert!(args.contains("-cq 29"), "expected exact -cq 29 for {enc}, got: {args}");

            // Clamping bounds [18..=38].
            let lo = plan.clone().with_cq_override(5).encoder_args().join(" ");
            assert!(lo.contains("-cq 18"), "low clamp failed for {enc}: {lo}");
            let hi = plan.with_cq_override(55).encoder_args().join(" ");
            assert!(hi.contains("-cq 38"), "high clamp failed for {enc}: {hi}");
        }
    }

    #[test]
    fn hdr_pipe_read_args_emits_p010le_and_libplacebo_for_dv_profile5() {
        let span = Some(AiEngine::Span(Provider::TensorRtRtx));
        // Standard HDR10 source.
        let mut hdr10 = media(1920, 1080);
        hdr10.video.pix_fmt = "yuv420p10le".into();
        hdr10.video.bit_depth = 10;
        hdr10.video.color = Color { primaries: Some("bt2020".into()), transfer: Some("smpte2084".into()), space: Some("bt2020nc".into()), range: Some("tv".into()) };
        let o = Offer::new(&hdr10, &Gpu { libplacebo: true, ..rtx() }, span).unwrap();
        let plan = o.plan(&Choices { method: Method::Ai, ..o.recommended }, PathBuf::from("o.mkv")).unwrap();
        let read = plan.hdr_pipe_read_args(0, 60).join(" ");
        assert!(read.contains("format=p010le"), "{read}");
        assert!(read.contains("-pix_fmt p010le pipe:1"), "{read}");
        assert!(!read.contains("libplacebo"), "{read}");
        let seg = plan.pipe_segment_args(Path::new("seg.mkv")).join(" ");
        assert!(seg.contains("-pix_fmt p010le"), "{seg}");
        assert!(seg.contains("-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv"), "{seg}");
        assert!(!seg.contains("-color_primaries bt709"), "{seg}");

        // Dolby Vision Profile 5 with libplacebo enabled inserts reshaping filter and BT.2020 PQ output tags.
        let mut dv5 = media(1920, 1080);
        dv5.video.pix_fmt = "yuv420p10le".into();
        dv5.video.bit_depth = 10;
        dv5.video.color = Color::default();
        dv5.video.dv_profile = Some(5);
        let o_dv5 = Offer::new(&dv5, &Gpu { libplacebo: true, ..rtx() }, span).unwrap();
        let plan_dv5 = o_dv5.plan(&Choices { method: Method::Ai, ..o_dv5.recommended }, PathBuf::from("o.mkv")).unwrap();
        let read_dv5 = plan_dv5.hdr_pipe_read_args(0, 60).join(" ");
        assert!(
            read_dv5.contains("libplacebo=apply_dolbyvision=true:colorspace=bt2020nc:color_primaries=bt2020:color_trc=smpte2084:format=p010le"),
            "{read_dv5}"
        );
        assert!(read_dv5.contains("-pix_fmt p010le pipe:1"), "{read_dv5}");
        let seg_dv5 = plan_dv5.pipe_segment_args(Path::new("seg.mkv")).join(" ");
        assert!(seg_dv5.contains("-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv"), "{seg_dv5}");

        // Without libplacebo support in FFmpeg, falls back to format=p010le.
        let o_no_lp = Offer::new(&dv5, &Gpu { libplacebo: false, ..rtx() }, span).unwrap();
        let plan_no_lp = o_no_lp.plan(&Choices { method: Method::Ai, ..o_no_lp.recommended }, PathBuf::from("o.mkv")).unwrap();
        let read_no_lp = plan_no_lp.hdr_pipe_read_args(0, 60).join(" ");
        assert!(!read_no_lp.contains("libplacebo") && read_no_lp.contains("format=p010le"), "{read_no_lp}");
    }
}
