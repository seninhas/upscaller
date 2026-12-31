//! Pictures: what the app offers for one, and the FFmpeg arguments the choice turns into. The
//! picture counterpart of [`crate::options`], pure functions tested without a card.
//!
//! The choices:
//! - **Size**: 2x, 3x or 4x, or a long side of 4K (3840) or 8K (7680), up to 16384 pixels.
//! - **Method**: *Fast* (Lanczos) or *AI*, which runs the picture through the model in tiles
//!   ([`crate::image`]). AI is offered for 8-bit pictures up to 4096 pixels on the long side,
//!   since its 4x step would pass 16384.
//! - **AI style**: Natural (SPAN) or Sharp (Real-ESRGAN x4plus). Sharp is recommended: a
//!   picture takes seconds even with it.
//! - **Format**: as the original (PNG, JPEG, WebP or AVIF), or any of those.
//!
//! FFmpeg reads the picture upright (it applies the EXIF orientation) and keeps the colour
//! profile in PNG and JPEG output. For AI, the decoded picture goes to the model and the
//! upscaled one comes back over a pipe; FFmpeg lays it over the original so the colour profile
//! carries over, and puts the original's transparency back, scaled with Lanczos.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::look::{Grade, TableFile};
use crate::media::{Color, Dynamic, Kind, Media, Video};
use crate::options::{AiEngine, Area, Method, Style, UPSCALED_MARK, Wish, WishedSize};
use crate::tools::Tools;

/// Capability token advertised for native pure-Rust HEIC/HEIF decoding via `heif-oxide`.
pub const CAPABILITY_HEIC_NATIVE: &str = "heic_native";

/// No side larger than this is made (WebP's limit is one less; see [`Format::max_side`]).
pub const MAX_SIDE: u32 = 16384;
/// AI works up to this long side: its 4x picture must stay within [`MAX_SIDE`].
pub const AI_MAX_SOURCE: u32 = MAX_SIDE / 4;
/// The recommended size aims for at most this long side.
const COMFORTABLE_SIDE: u32 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Size {
    /// Times the original, both sides.
    Times(u32),
    /// This many pixels on the long side.
    Long(u32),
}

impl Size {
    pub const ALL: [Size; 5] = [Size::Times(2), Size::Times(3), Size::Times(4), Size::Long(3840), Size::Long(7680)];

    /// The output size for a `width` × `height` original, keeping its shape.
    pub fn of(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            Size::Times(k) => (width.saturating_mul(k), height.saturating_mul(k)),
            Size::Long(long) => {
                let (w, h) = (u64::from(width.max(1)), u64::from(height.max(1)));
                let l = u64::from(long);
                let round = |v: u64, d: u64| ((v + d / 2) / d).max(1) as u32;
                if w >= h { (long, round(h * l, w)) } else { (round(w * l, h), long) }
            }
        }
    }

    pub fn label(self) -> String {
        match self {
            Size::Times(k) => format!("{k}×"),
            Size::Long(3840) => "4K".into(),
            Size::Long(7680) => "8K".into(),
            Size::Long(l) => format!("{l} px"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Png,
    Jpeg,
    Webp,
    Avif,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Png, Format::Jpeg, Format::Webp, Format::Avif];

    pub fn label(self) -> &'static str {
        match self {
            Format::Png => "PNG",
            Format::Jpeg => "JPEG",
            Format::Webp => "WebP",
            Format::Avif => "AVIF",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Format::Png => "Lossless. Biggest files; keeps transparency and the colour profile.",
            Format::Jpeg => "Opens everywhere. High quality, small files; keeps the colour profile.",
            Format::Webp => "Smaller than JPEG at the same quality; keeps transparency. Opens in browsers and most apps.",
            Format::Avif => "Smallest files. Opens in browsers and Windows 11's Photos app.",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg => "jpg",
            Format::Webp => "webp",
            Format::Avif => "avif",
        }
    }

    /// The format a picture already is in, or PNG for those not offered as output (BMP, TIFF,
    /// GIF), which keeps everything they have.
    pub fn of(media: &Media) -> Format {
        match media.video.codec.as_str() {
            "mjpeg" | "jpegls" => Format::Jpeg,
            "webp" => Format::Webp,
            "av1" => Format::Avif,
            _ => Format::Png,
        }
    }

    pub fn max_side(self) -> u32 {
        match self {
            Format::Webp => 16383,
            _ => MAX_SIDE,
        }
    }

    /// Encoder and quality settings. JPEG at FFmpeg's q 2 is about quality 92-95, without
    /// colour subsampling; AVIF at libaom's speed 6 took 0.9 s for a 4K picture on a 9800X3D.
    fn encoder_args(self) -> Vec<String> {
        let a: &[&str] = match self {
            Format::Png => &["-c:v", "png", "-f", "image2", "-update", "1"],
            Format::Jpeg => &["-c:v", "mjpeg", "-q:v", "2", "-pix_fmt", "yuvj444p", "-f", "image2", "-update", "1"],
            Format::Webp => &["-c:v", "libwebp", "-quality", "90", "-f", "image2", "-update", "1"],
            Format::Avif => &[
                "-c:v", "libaom-av1", "-still-picture", "1", "-crf", "18", "-cpu-used", "6", "-row-mt", "1", "-tiles", "2x2",
                "-color_range", "pc", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "iec61966-2-1", "-f", "avif",
            ],
        };
        a.iter().map(|s| s.to_string()).collect()
    }

    /// What the picture is converted to before the encoder, where FFmpeg's own choice isn't
    /// right: AVIF in full-range BT.709 4:4:4, matching the tags above.
    fn final_filter(self) -> Option<&'static str> {
        match self {
            Format::Avif => Some("scale=out_color_matrix=bt709:out_range=full,format=yuv444p"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Choices {
    pub size: Size,
    pub method: Method,
    /// AI method, ONNX engine only: Real-ESRGAN x4plus instead of SPAN.
    pub sharp: bool,
    /// How much of the Sharp style, in percent; the rest is Natural.
    pub strength: u8,
    pub format: Format,
    /// Optional ONNX face restoration strength (`0.1..=1.0`, `None` = off).
    #[serde(default)]
    pub faces: Option<f32>,
    /// Colour correction, for SDR (see [`crate::look::Grade`]).
    #[serde(default)]
    pub colours: Grade,
    /// An old photograph: less grain and its faded colours back (see [`crate::old_photo`]).
    #[serde(default)]
    pub old_photo: bool,
}

/// All of the Sharp style, as it always was.
pub const FULL: u8 = 100;

/// Picture choices made before, carried over to the next picture where they fit it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferred {
    pub size: Option<Size>,
    /// `None`: the format of each original.
    pub format: Option<Format>,
    /// How sharp the Sharp style is; none: [`FULL`].
    pub strength: Option<u8>,
}

/// All the settings a preset holds for pictures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    #[serde(flatten)]
    pub preferred: Preferred,
    /// None: what is recommended for each picture. So with the style.
    pub method: Option<Method>,
    pub sharp: Option<bool>,
    pub faces: Option<f32>,
    pub colours: Grade,
    pub old_photo: bool,
}

impl Saved {
    /// In a few words, e.g. "4×, AI detail (Sharp 60%), WebP".
    pub fn describe(&self) -> String {
        let p = &self.preferred;
        let mut out = Vec::new();
        out.extend(p.size.map(Size::label));
        out.extend(self.method.map(|m| match (m, self.sharp, p.strength) {
            (Method::Fast, ..) => "Fast".into(),
            (Method::Ai, None, _) => "AI detail".into(),
            (Method::Ai, Some(false), _) => "AI detail (Natural)".into(),
            (Method::Ai, Some(true), None) => "AI detail (Sharp)".into(),
            (Method::Ai, Some(true), Some(s)) => format!("AI detail (Sharp {s}%)"),
        }));
        out.push(p.format.map_or("format as the original", Format::label).into());
        out.extend(self.faces.map(|f| format!("faces {:.0}%", f * 100.0)));
        out.extend((!self.colours.is_neutral()).then(|| self.colours.describe()));
        out.extend(self.old_photo.then(|| "old photo".into()));
        out.join(", ")
    }
}

impl From<Preferred> for Saved {
    fn from(preferred: Preferred) -> Self {
        Self { preferred, ..Self::default() }
    }
}

/// What the app offers for one picture.
#[derive(Debug, Clone)]
pub struct Offer {
    pub media: Media,
    /// The sizes on offer, smallest first.
    pub sizes: Vec<Size>,
    /// `Err(reason)` when AI can't be used for this picture or on this PC.
    pub ai: Result<(), String>,
    pub ai_engine: Option<AiEngine>,
    /// The Natural/Sharp choice applies (the ONNX engine runs AI).
    pub styles: bool,
    /// `Err(reason)` when the Sharp style's model file isn't on this PC (see
    /// [`Offer::with_sharp_model`]).
    pub sharp_model: Result<(), String>,
    /// Whether ONNX face restoration models were found (see [`Offer::with_face_models`]).
    pub face_models: bool,
    pub recommended: Choices,
    pub notes: Vec<String>,
}

impl Offer {
    pub fn new(media: &Media, ai_engine: Option<AiEngine>) -> Result<Self> {
        let (w, h) = (media.video.width, media.video.height);
        if w == 0 || h == 0 {
            bail!("the picture has no size");
        }
        let long = w.max(h);
        let mut sizes: Vec<Size> = Size::ALL
            .into_iter()
            .filter(|s| {
                let (ow, oh) = s.of(w, h);
                ow.max(oh) <= MAX_SIDE && ow.max(oh) > long
            })
            .collect();
        // Smallest first, and no two sizes that come out the same.
        sizes.sort_by_key(|s| s.of(w, h).0);
        sizes.dedup_by_key(|s| s.of(w, h));
        if sizes.is_empty() {
            bail!("this picture is already {w} × {h}; {MAX_SIDE} pixels is {}", crate::options::LARGEST_MADE);
        }

        let ai = if ai_engine.is_none() {
            Err("No AI runtime was found on this PC.".into())
        } else if media.dynamic() != Dynamic::Sdr || media.video.bit_depth > 8 {
            Err("Not for HDR or 16-bit pictures: the AI model works on 8-bit pictures.".into())
        } else if long > AI_MAX_SOURCE {
            Err(format!("Not for pictures over {AI_MAX_SOURCE} pixels on the long side: the AI's 4× step would pass {MAX_SIDE}."))
        } else {
            Ok(())
        };
        let styles = matches!(ai_engine, Some(AiEngine::Span(_))) && ai.is_ok();

        // 4x for small pictures (up to about a megapixel), 2x for the rest; never past 8K
        // unless nothing smaller is on offer.
        let want = if u64::from(w) * u64::from(h) <= 1_100_000 { 4 } else { 2 };
        let fits = |s: &Size| {
            let (ow, oh) = s.of(w, h);
            ow.max(oh) <= COMFORTABLE_SIDE
        };
        let size = [Size::Times(want), Size::Times(2), Size::Times(3)]
            .into_iter()
            .find(|s| sizes.contains(s) && fits(s))
            .or_else(|| sizes.iter().copied().rfind(fits))
            .unwrap_or(sizes[0]);

        let mut format = Format::of(media);
        if Offer::format_problem(media, format, size).is_some() {
            format = Format::Png;
        }
        let mut notes = Vec::new();
        if media.video.alpha {
            notes.push("The picture has transparency. It is kept, scaled smoothly; JPEG and AVIF are left out.".into());
        }
        if matches!(media.video.codec.as_str(), "heic" | "heif") {
            notes.push("HEIC/HEIF picture decoded natively (heif-oxide) and saved as PNG unless you choose another format.".into());
        } else if !matches!(media.video.codec.as_str(), "png" | "mjpeg" | "webp" | "av1") {
            notes.push(format!("{} pictures are saved as PNG unless you choose another format.", media.video.codec.to_uppercase()));
        }
        Ok(Self {
            media: media.clone(),
            sizes,
            recommended: Choices { size, method: if ai.is_ok() { Method::Ai } else { Method::Fast }, sharp: styles, strength: FULL, format, faces: None, colours: Grade::default(), old_photo: false },
            ai,
            ai_engine,
            styles,
            sharp_model: Ok(()),
            face_models: false,
            notes,
        })
    }

    fn format_problem(media: &Media, format: Format, size: Size) -> Option<&'static str> {
        let (w, h) = size.of(media.video.width, media.video.height);
        if media.video.alpha && format == Format::Jpeg {
            Some("JPEG has no transparency.")
        } else if media.video.alpha && format == Format::Avif {
            Some("Transparency in AVIF isn't supported here.")
        } else if w.max(h) > format.max_side() {
            Some("Too big for this format: WebP stops at 16383 pixels.")
        } else {
            None
        }
    }

    /// Why `format` can't be used at `size`, or `None` if it can.
    pub fn why_not(&self, format: Format, size: Size) -> Option<&'static str> {
        Self::format_problem(&self.media, format, size)
    }

    /// The recommendation, with the preferred size and format swapped in where they fit.
    /// Says whether the Sharp style's model file was found: without it Sharp is shown but
    /// can't be picked, and Natural is recommended.
    pub fn with_sharp_model(mut self, found: bool) -> Self {
        if !found {
            self.sharp_model = Err(crate::onnx::x4plus_missing());
            self.recommended.sharp = false;
        }
        self
    }

    /// Says whether the ONNX face restoration models were found ([`crate::tools::Tools::face`]).
    pub fn with_face_models(mut self, found: bool) -> Self {
        self.face_models = found;
        self
    }

    /// Whether ONNX face restoration can run on this picture.
    pub fn can_faces(&self) -> Result<(), String> {
        if self.media.dynamic() != Dynamic::Sdr || self.media.video.bit_depth > 8 {
            return Err("Not for HDR or 16-bit pictures: face restoration works on 8-bit SDR pictures.".into());
        }
        if !self.face_models {
            return Err("Face restoration models are not installed.".into());
        }
        Ok(())
    }

    /// `size`, or the one on offer that comes to the same: of two such only one is offered.
    fn on_offer(&self, size: Size) -> Option<Size> {
        let (w, h) = (self.media.video.width, self.media.video.height);
        self.sizes.iter().copied().find(|s| s.of(w, h) == size.of(w, h))
    }

    pub fn choices_for(&self, preferred: &Preferred) -> Choices {
        let mut c = self.recommended;
        if let Some(size) = preferred.size.and_then(|s| self.on_offer(s)) {
            c.size = size;
        }
        c.strength = preferred.strength.unwrap_or(FULL).min(FULL);
        if let Some(format) = preferred.format.filter(|&f| self.why_not(f, c.size).is_none()) {
            c.format = format;
        } else if self.why_not(c.format, c.size).is_some() {
            c.format = Format::Png;
        }
        c
    }

    /// What a preset sets, where this picture allows it.
    pub fn choices_saved(&self, saved: &Saved) -> Choices {
        let mut c = self.choices_for(&saved.preferred);
        if let Some(method) = saved.method {
            c.method = if self.ai.is_ok() { method } else { Method::Fast };
        }
        if let Some(sharp) = saved.sharp {
            c.sharp = sharp && self.styles && self.sharp_model.is_ok();
        }
        c.faces = saved.faces.filter(|s| s.is_finite() && *s > 0.0 && *s <= 1.0 && self.can_faces().is_ok());
        c.colours = if self.can_colour().is_ok() { saved.colours.sanitized() } else { Grade::default() };
        c.old_photo = saved.old_photo && self.can_repair().is_ok();
        c
    }

    /// What of `choices` goes into a preset.
    pub fn to_save(&self, choices: &Choices) -> Saved {
        // The format only when it isn't simply the original's.
        let format = (choices.format != self.recommended.format).then_some(choices.format);
        let sharp = (choices.method == Method::Ai && self.styles).then_some(choices.sharp);
        Saved { preferred: Preferred { size: Some(choices.size), format, strength: (choices.strength != FULL).then_some(choices.strength) }, method: Some(choices.method), sharp, faces: choices.faces, colours: choices.colours, old_photo: choices.old_photo }
    }

    /// What of `saved` this picture didn't get, in a few words each.
    pub fn missed(&self, saved: &Saved, got: &Choices) -> Vec<&'static str> {
        let ai = saved.method == Some(Method::Ai);
        [
            (saved.preferred.size.is_some_and(|s| self.on_offer(s) != Some(got.size)), "the size"),
            (saved.preferred.format.is_some_and(|f| f != got.format), "the format"),
            (ai && got.method != Method::Ai, "AI detail"),
            (ai && got.method == Method::Ai && saved.sharp == Some(true) && !got.sharp, "the Sharp style"),
            (saved.faces.is_some() && got.faces.is_none(), "restored faces"),
            (saved.colours != got.colours, "the colours"),
            (saved.old_photo && !got.old_photo, "the repair of old photos"),
        ]
        .into_iter()
        .filter_map(|(missed, what)| missed.then_some(what))
        .collect()
    }

    /// What was set for this picture before, dropping only what can't be done any more (such as
    /// missing face/Sharp models or a deleted `.cube` file); None if it no longer fits.
    pub fn choices_again(&self, was: &Choices) -> Option<Choices> {
        let mut colours_opts = vec![was.colours];
        let sanitized = was.colours.sanitized();
        if sanitized != was.colours {
            colours_opts.push(sanitized);
        }
        if !colours_opts.contains(&Grade::default()) {
            colours_opts.push(Grade::default());
        }
        let masks = [0b00u8, 0b01, 0b10, 0b11];
        for colours in colours_opts {
            if let Some(c) = masks.into_iter().find_map(|without| {
                let kept = |bit: u8| without & bit == 0;
                let c = Choices {
                    faces: was.faces.filter(|s| kept(1) && s.is_finite() && *s > 0.0 && *s <= 1.0),
                    sharp: was.sharp && kept(2),
                    strength: was.strength.min(FULL),
                    colours,
                    ..*was
                };
                self.plan(&c, PathBuf::new()).is_ok().then_some(c)
            }) {
                return Some(c);
            }
        }
        None
    }

    /// [`Offer::choices_saved`], with a wish on top where this picture allows it.
    pub fn choices_wished(&self, saved: &Saved, wish: &Wish) -> Choices {
        let wanted = wish.size.map(|s| match s {
            WishedSize::Twice => Size::Times(2),
            WishedSize::FourK => Size::Long(3840),
        });
        let size = wanted.and_then(|s| self.on_offer(s));
        let mut c = self.choices_saved(&Saved { preferred: Preferred { size: size.or(saved.preferred.size), ..saved.preferred }, ..*saved });
        if self.styles {
            match wish.style {
                Some(Style::Natural) => (c.method, c.sharp) = (Method::Ai, false),
                Some(Style::Sharp) if self.sharp_model.is_ok() => (c.method, c.sharp) = (Method::Ai, true),
                _ => {}
            }
        }
        if wish.old_photo && self.can_repair().is_ok() {
            c.old_photo = true;
            // Redrawn detail and faces are only for who asks: they can change how someone looks.
            c.sharp &= wish.style == Some(Style::Sharp);
            c.faces = (wish.faces && self.can_faces().is_ok()).then_some(crate::face::DEFAULT_STRENGTH);
        }
        c
    }

    /// Whether this can be treated as an old photograph.
    pub fn can_repair(&self) -> Result<(), String> {
        let v = &self.media.video;
        if self.media.dynamic() != Dynamic::Sdr || v.bit_depth > 8 {
            Err("Not for HDR or 16-bit pictures.".into())
        } else if v.alpha {
            Err("Not for pictures with transparency.".into())
        } else if is_heic_path(&self.media.path) {
            Err("Not for HEIC pictures.".into())
        } else {
            Ok(())
        }
    }

    /// Whether the colours can be changed: HDR would need tables of another kind.
    pub fn can_colour(&self) -> Result<(), String> {
        if self.media.dynamic() == Dynamic::Sdr { Ok(()) } else { Err("Not for HDR.".into()) }
    }

    pub fn plan(&self, choices: &Choices, output: PathBuf) -> Result<Plan> {
        if !self.sizes.contains(&choices.size) {
            bail!("that size is not on offer for this picture");
        }
        if let Some(why) = self.why_not(choices.format, choices.size) {
            bail!("{} can't be used here: {why}", choices.format.label());
        }
        if choices.method == Method::Ai
            && let Err(why) = &self.ai
        {
            bail!("{why}");
        }
        if choices.method == Method::Ai
            && choices.sharp
            && choices.strength > 0
            && self.styles
            && let Err(why) = &self.sharp_model
        {
            bail!("{why}");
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
        if choices.old_photo
            && let Err(why) = self.can_repair()
        {
            bail!("this can't be repaired as an old photo: {why}");
        }
        if let Some(strength) = choices.faces {
            if !strength.is_finite() || strength <= 0.0 || strength > 1.0 {
                bail!("face restoration strength must be between 0.1 and 1.0");
            }
            if let Err(why) = self.can_faces() {
                bail!("{why}");
            }
        }
        let (width, height) = choices.size.of(self.media.video.width, self.media.video.height);
        Ok(Plan { input: self.media.path.clone(), output, media: self.media.clone(), choices: *choices, width, height, ai_engine: self.ai_engine, table: None })
    }
}

/// `D:\Pictures\cat.jpg` → `D:\Pictures\cat (upscaled 4032x3024).jpg`, next to the original.
pub fn default_output(input: &Path, width: u32, height: u32, format: Format) -> PathBuf {
    let stem = input.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "picture".into());
    let dir = input.parent().unwrap_or(Path::new(""));
    dir.join(format!("{stem}{UPSCALED_MARK}{width}x{height}).{}", format.ext()))
}

/// One picture job, fully decided.
#[derive(Debug, Clone)]
pub struct Plan {
    pub input: PathBuf,
    pub output: PathBuf,
    pub media: Media,
    pub choices: Choices,
    pub width: u32,
    pub height: u32,
    pub ai_engine: Option<AiEngine>,
    /// The colour table's file, once it is written (see [`Plan::with_table`]).
    pub table: Option<Arc<TableFile>>,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Where the AI's upscaled picture comes from, for [`Plan::encode_args`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiPicture {
    /// rgb24 of this size on stdin (the ONNX models).
    Pipe(u32, u32),
}

impl Plan {
    /// This plan with its colour table written out, which FFmpeg needs before it runs any of it.
    pub fn with_table(&self) -> Result<Plan> {
        Ok(Plan { table: self.choices.colours.file()?, ..self.clone() })
    }

    /// Changes the finished picture's colours, with a comma before it; empty without any. It is
    /// the last step, so that trying other colours doesn't need the AI again.
    fn colour_filter(&self) -> String {
        if self.choices.colours.is_neutral() {
            return String::new();
        }
        let v = &self.media.video;
        let format = match (v.alpha, v.bit_depth > 8) {
            (false, false) => "gbrp",
            (true, false) => "gbrap",
            (false, true) => "gbrp16le",
            (true, true) => "gbrap16le",
        };
        format!(",format={format},{}", self.table.as_ref().map_or_else(|| "lut3d".into(), |t| t.filter()))
    }

    pub fn ai(&self) -> bool {
        self.choices.method == Method::Ai
    }

    /// The Sharp style is chosen and applies (the ONNX engine runs AI).
    pub fn sharp(&self) -> bool {
        self.ai() && self.choices.sharp && self.choices.strength > 0 && matches!(self.ai_engine, Some(AiEngine::Span(_)))
    }

    /// The percentage of Sharp, when it is mixed with Natural.
    pub fn mixed(&self) -> Option<u8> {
        Some(self.choices.strength).filter(|&s| self.sharp() && s < FULL)
    }

    /// The size the AI model gives: 4x the (upright) original.
    pub fn ai_size(&self) -> (u32, u32) {
        (self.media.video.width * 4, self.media.video.height * 4)
    }

    /// FFmpeg decoding the picture, upright, to rgb24 on stdout.
    pub fn decode_args(&self) -> Vec<String> {
        let mut a = s(&["-hide_banner", "-nostdin", "-v", "error", "-i"]);
        a.push(self.input.display().to_string());
        a.extend(s(&["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]));
        a
    }

    /// The filter graph that makes the output picture. Fast scales the original. AI lays the
    /// model's picture (input 1) over the scaled original, which carries the colour profile
    /// along, then puts the original's transparency back.
    pub fn filter(&self, ai: bool) -> String {
        let (w, h) = (self.width, self.height);
        let scale = format!("scale={w}:{h}:flags=lanczos+accurate_rnd+full_chroma_int");
        let fin = self.colour_filter() + &self.choices.format.final_filter().map(|f| format!(",{f}")).unwrap_or_default();
        match (ai, self.media.video.alpha) {
            (false, _) => format!("[0:v]{scale}{fin}[out]"),
            (true, false) => format!("[0:v]{scale},format=rgb24[bg];[1:v]{scale}[up];[bg][up]overlay=format=auto{fin}[out]"),
            (true, true) => format!(
                "[0:v]{scale},format=rgba,split[bg][a0];[a0]alphaextract[a];[1:v]{scale}[up];[bg][up]overlay=format=auto[o];[o][a]alphamerge{fin}[out]"
            ),
        }
    }

    /// FFmpeg writing the output picture to `partial`: from the original alone (Fast), or with
    /// the model's picture (AI).
    pub fn encode_args(&self, ai: Option<&AiPicture>, partial: &Path) -> Vec<String> {
        let mut a = s(&["-hide_banner", "-v", "error", "-y", "-i"]);
        a.push(self.input.display().to_string());
        match ai {
            Some(AiPicture::Pipe(w, h)) => a.extend(s(&["-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{w}x{h}"), "-i", "-"])),
            None => a.push("-nostdin".into()),
        }
        a.extend(s(&["-filter_complex", &self.filter(ai.is_some()), "-map", "[out]", "-frames:v", "1"]));
        a.extend(self.choices.format.encoder_args());
        a.push(partial.display().to_string());
        a
    }

    /// FFmpeg writing the output picture to `partial` directly from an `rgb24` frame piped on
    /// stdin (used for native-decoded `.heic`/`.heif` pictures so FFmpeg never opens the source).
    pub fn encode_raw_pipe_args(&self, in_w: u32, in_h: u32, partial: &Path) -> Vec<String> {
        let mut a = s(&["-hide_banner", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{in_w}x{in_h}"), "-i", "-"]);
        a.extend(s(&["-filter_complex", &self.filter(false), "-map", "[out]", "-frames:v", "1"]));
        a.extend(self.choices.format.encoder_args());
        a.push(partial.display().to_string());
        a
    }
}

// ---------------------------------------------------------------------------------------------
// Native HEIC / HEIF probing & decoding (heif-oxide)

/// Returns `true` when `path` has a `.heic` or `.heif` extension.
pub fn is_heic_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"))
}

fn nclx_to_color(nclx: heif_oxide::Nclx) -> Color {
    let primaries = match nclx.primaries {
        1 => Some("bt709".into()),
        9 => Some("bt2020".into()),
        12 => Some("smpte432".into()), // Display P3
        _ => None,
    };
    let transfer = match nclx.transfer {
        1 => Some("bt709".into()),
        13 => Some("iec61966-2-1".into()),
        16 => Some("smpte2084".into()),
        18 => Some("arib-std-b67".into()),
        _ => None,
    };
    let space = match nclx.matrix {
        1 => Some("bt709".into()),
        5 | 6 => Some("smpte170m".into()),
        9 => Some("bt2020nc".into()),
        _ => None,
    };
    let range = Some(if nclx.full_range { "pc".into() } else { "tv".into() });
    Color { primaries, transfer, space, range }
}

/// Probes a `.heic`/`.heif` image natively via `heif-oxide` without invoking FFprobe, returning
/// upright display dimensions and declared color space.
pub fn probe_heic(path: &Path) -> Result<Media> {
    let bytes = std::fs::read(path).with_context(|| format!("reading HEIF file {}", path.display()))?;
    let meta = heif_oxide::read_metadata(&bytes).with_context(|| format!("reading HEIF metadata from {}", path.display()))?;
    let file_size = bytes.len() as u64;
    let pix_fmt = match (meta.has_alpha, meta.bit_depth > 8) {
        (false, false) => "rgb24",
        (true, false) => "rgba",
        (false, true) => "rgb48le",
        (true, true) => "rgba64le",
    };
    Ok(Media {
        path: path.to_path_buf(),
        kind: Kind::Image,
        file_size,
        container: "HEIF / HEIC".into(),
        duration: None,
        start_time: 0.0,
        bit_rate: None,
        video: Video {
            width: meta.width,
            height: meta.height,
            codec: "heic".into(),
            codec_long: "HEIF / HEIC (heif-oxide native)".into(),
            profile: String::new(),
            pix_fmt: pix_fmt.into(),
            bit_depth: meta.bit_depth.max(8),
            frame_rate: "1/1".into(),
            fps: 1.0,
            frames: Some(1),
            interlaced: false,
            color: meta.color.nclx.map(nclx_to_color).unwrap_or_default(),
            alpha: meta.has_alpha,
            pixel_aspect: None,
            rotated: false,
            dv_profile: None,
            dv_bl_signal_compatibility_id: None,
            has_hdr10plus: false,
        },
        audio: Vec::new(),
        subtitles: Vec::new(),
    })
}

/// Decodes a `.heic`/`.heif` file natively via `heif-oxide` into upright 8-bit SDR RGB24 pixels
/// alongside its declared color info (ICC profile / `nclx`).
pub fn decode_heic_rgb24(path: &Path) -> Result<(u32, u32, Vec<u8>, heif_oxide::ColorInfo)> {
    let decoded = heif_oxide::decode_file(path).with_context(|| format!("decoding HEIF image {}", path.display()))?;
    let rgb = match &decoded.pixels {
        heif_oxide::Pixels::Rgb8(v) => v.clone(),
        heif_oxide::Pixels::Rgba8(v) => v.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect(),
        heif_oxide::Pixels::Rgb16(v) => v.iter().map(|&s| (s >> 8) as u8).collect(),
        heif_oxide::Pixels::Rgba16(v) => v.as_chunks::<4>().0.iter().flat_map(|p| [(p[0] >> 8) as u8, (p[1] >> 8) as u8, (p[2] >> 8) as u8]).collect(),
    };
    Ok((decoded.width, decoded.height, rgb, decoded.color))
}

// ---------------------------------------------------------------------------------------------
// Dual-plane UltraHDR detection, monotone clamped guided gain-map upsampling & re-encoding

const ISO_21496_1_URN: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";

/// Extracted dual-plane UltraHDR JPEG structure (primary SDR JPEG, gain-map JPEG, and metadata).
#[derive(Debug, Clone)]
pub struct UltraHdrInfo {
    pub metadata: ultrahdr_rs::GainMapMetadata,
    pub primary_jpeg: Vec<u8>,
    pub gainmap_jpeg: Vec<u8>,
    pub has_iso21496: bool,
    pub has_xmp_hdrgm: bool,
    pub has_mpf: bool,
}

/// Inspects raw JPEG bytes for an ISO 21496-1 / MPF / Adobe `hdrgm:` XMP UltraHDR gain map.
pub fn detect_ultrahdr_bytes(bytes: &[u8]) -> Option<UltraHdrInfo> {
    let decoder = ultrahdr_rs::Decoder::new(bytes).ok()?;
    let primary_segments = ultrahdr_rs::container::scan_segments(bytes);
    let has_mpf = primary_segments.iter().any(|s| s.is_mpf());
    let has_iso_primary = primary_segments.iter().any(|s| s.marker_num == 2 && s.data.starts_with(ISO_21496_1_URN));
    let has_xmp_primary = primary_segments.iter().any(|s| {
        s.is_xmp()
            && std::str::from_utf8(&s.data)
                .is_ok_and(|x| x.contains("hdrgm:") || x.contains("http://ns.adobe.com/hdr-gain-map/"))
    });

    let gainmap_jpeg = decoder.gainmap_jpeg()?;
    let gm_segments = ultrahdr_rs::container::scan_segments(gainmap_jpeg);
    let has_iso_gm = gm_segments.iter().any(|s| s.marker_num == 2 && s.data.starts_with(ISO_21496_1_URN));
    let has_xmp_gm = gm_segments.iter().any(|s| {
        s.is_xmp()
            && std::str::from_utf8(&s.data)
                .is_ok_and(|x| x.contains("hdrgm:") || x.contains("http://ns.adobe.com/hdr-gain-map/"))
    });

    let has_iso21496 = has_iso_primary || has_iso_gm;
    let has_xmp_hdrgm = has_xmp_primary || has_xmp_gm;
    if !decoder.is_ultrahdr() && !has_iso21496 && !has_xmp_hdrgm {
        return None;
    }

    let primary_jpeg = decoder.primary_jpeg()?.to_vec();
    let metadata = decoder.metadata().cloned().unwrap_or_default();
    Some(UltraHdrInfo {
        metadata,
        primary_jpeg,
        gainmap_jpeg: gainmap_jpeg.to_vec(),
        has_iso21496,
        has_xmp_hdrgm,
        has_mpf,
    })
}

/// Inspects a JPEG file on disk for an UltraHDR gain map (ISO 21496-1 / MPF / `hdrgm:` XMP).
pub fn detect_ultrahdr(path: &Path) -> Result<Option<UltraHdrInfo>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(detect_ultrahdr_bytes(&bytes))
}

/// Zero-halo monotone clamped joint bilateral / guided gain-map upsampler.
///
/// Upsamples `src_gain` (`src_w × src_h`) to `(dst_w × dst_h)` guided by `guide_sdr_luma`
/// (either already at `(dst_w × dst_h)` or at full `2×` upscaled SDR resolution
/// `(2*dst_w × 2*dst_h)`, which is box-averaged to `(dst_w × dst_h)` automatically).
///
/// Every output sample is strictly clamped to `[min_2x2, max_2x2]` of its enclosing source `2×2`
/// gain neighborhood so high-contrast HDR edges exhibit zero overshoot halos.
pub fn upsample_gainmap_guided_clamped(
    src_gain: &[u8],
    src_w: usize,
    src_h: usize,
    guide_sdr_luma: &[u8],
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src_gain.len() < src_w * src_h {
        return Vec::new();
    }
    let dst_n = dst_w * dst_h;
    // Normalize guide to (dst_w x dst_h) f32 luma in [0, 255].
    let dst_guide: Vec<f32> = if guide_sdr_luma.len() >= dst_n * 4 {
        let gw = dst_w * 2;
        let mut g = vec![0.0f32; dst_n];
        for y in 0..dst_h {
            let r0 = (y * 2) * gw;
            let r1 = (y * 2 + 1) * gw;
            for x in 0..dst_w {
                let x2 = x * 2;
                let s = f32::from(guide_sdr_luma[r0 + x2])
                    + f32::from(guide_sdr_luma[r0 + x2 + 1])
                    + f32::from(guide_sdr_luma[r1 + x2])
                    + f32::from(guide_sdr_luma[r1 + x2 + 1]);
                g[y * dst_w + x] = s * 0.25;
            }
        }
        g
    } else if guide_sdr_luma.len() >= dst_n {
        guide_sdr_luma[..dst_n].iter().map(|&v| f32::from(v)).collect()
    } else {
        vec![128.0f32; dst_n]
    };

    // Build source-resolution guide by area-averaging dst_guide over each source cell.
    let mut src_guide = vec![0.0f32; src_w * src_h];
    for sy in 0..src_h {
        let y0 = sy * dst_h / src_h;
        let y1 = ((sy + 1) * dst_h / src_h).max(y0 + 1).min(dst_h);
        for sx in 0..src_w {
            let x0 = sx * dst_w / src_w;
            let x1 = ((sx + 1) * dst_w / src_w).max(x0 + 1).min(dst_w);
            let mut sum = 0.0f32;
            let mut cnt = 0usize;
            for dy in y0..y1 {
                let row = dy * dst_w;
                for dx in x0..x1 {
                    sum += dst_guide[row + dx];
                    cnt += 1;
                }
            }
            src_guide[sy * src_w + sx] = if cnt > 0 { sum / cnt as f32 } else { 128.0 };
        }
    }

    // Joint bilateral filter over the local source neighborhood with strict 2x2 monotone clamping.
    const SIGMA_S: f32 = 0.75;
    const SIGMA_R: f32 = 16.0;
    let inv_2s2 = 1.0 / (2.0 * SIGMA_S * SIGMA_S);
    let inv_2r2 = 1.0 / (2.0 * SIGMA_R * SIGMA_R);

    let mut out = vec![0u8; dst_n];
    let sx_scale = src_w as f32 / dst_w as f32;
    let sy_scale = src_h as f32 / dst_h as f32;

    for dy in 0..dst_h {
        let sy = ((dy as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, (src_h - 1) as f32);
        let y0 = (sy.floor() as usize).min(src_h - 1);
        let y1 = (y0 + 1).min(src_h - 1);
        let ny_start = y0.saturating_sub(1);
        let ny_end = (y1 + 1).min(src_h - 1);

        for dx in 0..dst_w {
            let sx = ((dx as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, (src_w - 1) as f32);
            let x0 = (sx.floor() as usize).min(src_w - 1);
            let x1 = (x0 + 1).min(src_w - 1);

            // Enclosing source 2x2 neighborhood bounds for strict zero-halo monotone clamping.
            let g00 = src_gain[y0 * src_w + x0];
            let g10 = src_gain[y0 * src_w + x1];
            let g01 = src_gain[y1 * src_w + x0];
            let g11 = src_gain[y1 * src_w + x1];
            let min_2x2 = g00.min(g10).min(g01).min(g11);
            let max_2x2 = g00.max(g10).max(g01).max(g11);

            if min_2x2 == max_2x2 {
                out[dy * dst_w + dx] = min_2x2;
                continue;
            }

            let guide_d = dst_guide[dy * dst_w + dx];
            let nx_start = x0.saturating_sub(1);
            let nx_end = (x1 + 1).min(src_w - 1);

            let mut w_sum = 0.0f32;
            let mut v_sum = 0.0f32;
            for ny in ny_start..=ny_end {
                let d_y = ny as f32 - sy;
                let row = ny * src_w;
                for nx in nx_start..=nx_end {
                    let d_x = nx as f32 - sx;
                    let d_r = guide_d - src_guide[row + nx];
                    let w = (-(d_x * d_x + d_y * d_y) * inv_2s2 - (d_r * d_r) * inv_2r2).exp();
                    w_sum += w;
                    v_sum += w * f32::from(src_gain[row + nx]);
                }
            }

            let est = if w_sum > 1e-12 {
                v_sum / w_sum
            } else {
                // Bilinear fallback.
                let fx = sx - x0 as f32;
                let fy = sy - y0 as f32;
                f32::from(g00) * (1.0 - fx) * (1.0 - fy)
                    + f32::from(g10) * fx * (1.0 - fy)
                    + f32::from(g01) * (1.0 - fx) * fy
                    + f32::from(g11) * fx * fy
            };
            out[dy * dst_w + dx] = est.round().clamp(f32::from(min_2x2), f32::from(max_2x2)) as u8;
        }
    }
    out
}

/// Upsamples `src_gain` (`src_w × src_h`) to `1/2` of the upscaled SDR resolution
/// `(sdr_w.div_ceil(2), sdr_h.div_ceil(2))`, guided by BT.709 luma computed from `sdr_rgb24`.
pub fn upsample_gainmap_half_res_guided_clamped(
    src_gain: &[u8],
    src_w: usize,
    src_h: usize,
    sdr_rgb24: &[u8],
    sdr_w: usize,
    sdr_h: usize,
) -> (usize, usize, Vec<u8>) {
    let dst_w = sdr_w.div_ceil(2).max(1);
    let dst_h = sdr_h.div_ceil(2).max(1);
    let mut luma = vec![0u8; dst_w * dst_h];
    for dy in 0..dst_h {
        let sy0 = (dy * 2).min(sdr_h.saturating_sub(1));
        let sy1 = (sy0 + 1).min(sdr_h.saturating_sub(1));
        for dx in 0..dst_w {
            let sx0 = (dx * 2).min(sdr_w.saturating_sub(1));
            let sx1 = (sx0 + 1).min(sdr_w.saturating_sub(1));
            let mut sum = 0.0f32;
            for sy in [sy0, sy1] {
                for sx in [sx0, sx1] {
                    let i = (sy * sdr_w + sx) * 3;
                    if i + 2 < sdr_rgb24.len() {
                        sum += 0.2126 * f32::from(sdr_rgb24[i]) + 0.7152 * f32::from(sdr_rgb24[i + 1]) + 0.0722 * f32::from(sdr_rgb24[i + 2]);
                    }
                }
            }
            luma[dy * dst_w + dx] = (sum * 0.25).round().clamp(0.0, 255.0) as u8;
        }
    }
    let up = upsample_gainmap_guided_clamped(src_gain, src_w, src_h, &luma, dst_w, dst_h);
    (dst_w, dst_h, up)
}

/// Re-encodes a dual-plane UltraHDR JPEG embedding ISO 21496-1 APP2 + Adobe `hdrgm:` XMP + MPF
/// headers via `ultrahdr-rs`.
pub fn encode_ultrahdr_jpeg(
    base_jpeg: &[u8],
    gainmap_jpeg: &[u8],
    metadata: &ultrahdr_rs::GainMapMetadata,
    gamut: ultrahdr_rs::ColorGamut,
) -> Result<Vec<u8>> {
    ultrahdr_rs::encode_ultrahdr_with_format(
        base_jpeg,
        gainmap_jpeg,
        metadata,
        gamut,
        ultrahdr_rs::GainMapEncodingFormat::Both,
    )
    .map_err(|e| anyhow::anyhow!("encoding UltraHDR JPEG: {e}"))
}

/// Maps a probed [`Media`]'s declared color primaries to the corresponding UltraHDR color gamut.
pub fn ultrahdr_gamut(media: &Media) -> ultrahdr_rs::ColorGamut {
    match media.video.color.primaries.as_deref() {
        Some("bt2020") => ultrahdr_rs::ColorGamut::Bt2020,
        Some("smpte432") => ultrahdr_rs::ColorGamut::DisplayP3,
        _ => ultrahdr_rs::ColorGamut::Bt709,
    }
}

static UHDR_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Decodes a source UltraHDR gain-map JPEG via FFmpeg, upsamples it to `1/2` of the upscaled SDR
/// resolution using [`upsample_gainmap_half_res_guided_clamped`], re-encodes the grayscale gain
/// map JPEG, and reassembles a dual-plane UltraHDR JPEG preserving ISO 21496-1 + `hdrgm` XMP + MPF.
pub fn reassemble_ultrahdr_jpeg(
    tools: &Tools,
    src_ultrahdr: &UltraHdrInfo,
    upscaled_sdr_jpeg: &[u8],
    upscaled_sdr_rgb24: &[u8],
    sdr_w: usize,
    sdr_h: usize,
    gamut: ultrahdr_rs::ColorGamut,
) -> Result<Vec<u8>> {
    use std::io::Write;
    let seq = UHDR_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("officina-uhdr-gm-{}-{seq}.jpg", std::process::id()));
    std::fs::write(&tmp, &src_ultrahdr.gainmap_jpeg).context("writing temporary gain-map JPEG")?;
    let probe = Media::probe(tools, &tmp);
    let dec = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(&tmp)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let _ = std::fs::remove_file(&tmp);

    let gm_media = probe.context("probing gain-map JPEG dimensions")?;
    let dec = dec.context("decoding gain-map JPEG with FFmpeg")?;
    if !dec.status.success() {
        bail!("FFmpeg could not decode UltraHDR gain map: {}", String::from_utf8_lossy(&dec.stderr).trim());
    }
    let (gm_w, gm_h) = (gm_media.video.width as usize, gm_media.video.height as usize);
    if dec.stdout.len() < gm_w * gm_h {
        bail!("decoded UltraHDR gain map was truncated");
    }

    let (up_w, up_h, up_gm) = upsample_gainmap_half_res_guided_clamped(&dec.stdout[..gm_w * gm_h], gm_w, gm_h, upscaled_sdr_rgb24, sdr_w, sdr_h);

    let mut enc = tools
        .ffmpeg()
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-s",
            &format!("{up_w}x{up_h}"),
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-pix_fmt",
            "gray",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("encoding upsampled gain-map JPEG")?;
    if let Some(mut stdin) = enc.stdin.take() {
        stdin.write_all(&up_gm).context("piping upsampled gain map to FFmpeg")?;
    }
    let out = enc.wait_with_output().context("waiting for gain-map JPEG encoder")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!("FFmpeg could not encode upsampled gain map: {}", String::from_utf8_lossy(&out.stderr).trim());
    }

    encode_ultrahdr_jpeg(upscaled_sdr_jpeg, &out.stdout, &src_ultrahdr.metadata, gamut)
}

// ---------------------------------------------------------------------------------------------
// LGPL-safe pure-Rust harmonic boundary inpainter for AI pipe frames

/// Fills `area` inside an RGB24 frame (`width × height × 3`) by solving the 2D discrete Laplace
/// equation (harmonic boundary interpolation) from the 1-pixel ring around `area`.
///
/// 100% safe Rust and LGPL-clean (replaces GPL `vf_delogo` on AI pipe frames). Pixels outside
/// `area` are never modified.
pub fn inpaint_area_rgb24(rgb: &mut [u8], width: usize, height: usize, area: Area) {
    let (x0, y0, aw, ah) = (area.x as usize, area.y as usize, area.w as usize, area.h as usize);
    if aw == 0 || ah == 0 || x0 == 0 || y0 == 0 || x0 + aw >= width || y0 + ah >= height {
        return;
    }
    if rgb.len() < width.saturating_mul(height).saturating_mul(3) {
        return;
    }

    let gw = aw + 2;
    let gh = ah + 2;
    let mut grid = vec![0.0f32; gw * gh];
    const OMEGA: f32 = 1.65;
    const ITERATIONS: usize = 64;

    for ch in 0..3usize {
        // Populate fixed 1-pixel boundary ring from the surrounding image.
        for gy in 0..gh {
            let sy = y0 - 1 + gy;
            for gx in 0..gw {
                let sx = x0 - 1 + gx;
                if gx == 0 || gx == gw - 1 || gy == 0 || gy == gh - 1 {
                    grid[gy * gw + gx] = f32::from(rgb[(sy * width + sx) * 3 + ch]);
                }
            }
        }
        // Initialize interior with smooth edge-blended average to accelerate SOR convergence.
        for gy in 1..=ah {
            let fy = gy as f32 / (ah + 1) as f32;
            let left = grid[gy * gw];
            let right = grid[gy * gw + (gw - 1)];
            for gx in 1..=aw {
                let fx = gx as f32 / (aw + 1) as f32;
                let top = grid[gx];
                let bottom = grid[(gh - 1) * gw + gx];
                let h_interp = left * (1.0 - fx) + right * fx;
                let v_interp = top * (1.0 - fy) + bottom * fy;
                grid[gy * gw + gx] = 0.5 * (h_interp + v_interp);
            }
        }
        // Gauss-Seidel SOR relaxation for harmonic interior (Laplacian = 0).
        for _ in 0..ITERATIONS {
            for gy in 1..=ah {
                let row = gy * gw;
                for gx in 1..=aw {
                    let avg = 0.25 * (grid[row + gx - 1] + grid[row + gx + 1] + grid[row - gw + gx] + grid[row + gw + gx]);
                    let cur = grid[row + gx];
                    grid[row + gx] = cur + OMEGA * (avg - cur);
                }
            }
        }
        // Write interior back to the frame.
        for gy in 1..=ah {
            let sy = y0 - 1 + gy;
            let row = gy * gw;
            for gx in 1..=aw {
                let sx = x0 - 1 + gx;
                rgb[(sy * width + sx) * 3 + ch] = grid[row + gx].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Provider;

    fn picture(codec: &str, w: u32, h: u32, pix_fmt: &str) -> Media {
        let json = format!(
            r#"{{"streams":[{{"codec_type":"video","codec_name":"{codec}","width":{w},"height":{h},"pix_fmt":"{pix_fmt}"}}],"format":{{"format_name":"image2"}}}}"#
        );
        let mut m = Media::parse(json.as_bytes()).unwrap();
        m.path = PathBuf::from(r"D:\Pictures\cat.jpg");
        m
    }

    const SPAN: Option<AiEngine> = Some(AiEngine::Span(Provider::TensorRtRtx));

    #[test]
    fn sizes_keep_the_shape() {
        assert_eq!(Size::Times(3).of(640, 360), (1920, 1080));
        assert_eq!(Size::Long(3840).of(4000, 3000), (3840, 2880));
        assert_eq!(Size::Long(3840).of(1000, 1333), (2881, 3840));
        assert_eq!(Size::Long(7680).label(), "8K");
    }

    #[test]
    fn the_strength_of_sharp_is_kept_for_the_next_picture() {
        let o = Offer::new(&picture("mjpeg", 640, 480, "yuvj420p"), SPAN).unwrap();
        let plan = |strength: Option<u8>| o.plan(&o.choices_for(&Preferred { strength, ..Preferred::default() }), "out.jpg".into()).unwrap();
        assert_eq!((plan(None).mixed(), plan(None).sharp()), (None, true));
        assert_eq!((plan(Some(60)).mixed(), plan(Some(60)).sharp()), (Some(60), true));
        // Nothing of Sharp is Natural, and runs only that model.
        assert_eq!((plan(Some(0)).mixed(), plan(Some(0)).sharp()), (None, false));
        assert_eq!(plan(Some(200)).choices.strength, FULL);
        // A phone that asks for Sharp gets it as strong as it is set here.
        let c = o.choices_wished(&Preferred { strength: Some(60), ..Preferred::default() }.into(), &Wish::parse(Some("sharp"), None));
        assert_eq!((c.sharp, c.strength), (true, 60));
    }

    #[test]
    fn a_small_photo_gets_4x_sharp_ai_in_its_own_format() {
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.recommended, Choices { size: Size::Times(4), method: Method::Ai, sharp: true, strength: FULL, format: Format::Jpeg, faces: None, colours: Grade::default(), old_photo: false });
        assert_eq!(o.sizes, vec![Size::Times(2), Size::Times(3), Size::Times(4), Size::Long(3840), Size::Long(7680)]);
        assert!(o.styles);
    }

    #[test]
    fn a_big_photo_gets_2x_and_no_ai_past_4096() {
        let o = Offer::new(&picture("mjpeg", 4032, 3024, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.recommended.size, Size::Times(2));
        assert_eq!(o.recommended.method, Method::Ai);
        let o = Offer::new(&picture("mjpeg", 6000, 4000, "yuvj420p"), SPAN).unwrap();
        assert!(o.ai.is_err() && !o.styles);
        assert_eq!(o.recommended.method, Method::Fast);
        // 2x is 12000 wide: past 8K, but nothing smaller is on offer except 7680.
        assert_eq!(o.recommended.size, Size::Long(7680));
        assert!(Offer::new(&picture("png", 9000, 6000, "rgb24"), SPAN).is_err());
    }

    #[test]
    fn transparency_rules_out_jpeg_and_avif() {
        let o = Offer::new(&picture("png", 500, 500, "rgba"), SPAN).unwrap();
        assert_eq!(o.recommended.format, Format::Png);
        assert!(o.why_not(Format::Jpeg, Size::Times(2)).is_some());
        assert!(o.why_not(Format::Avif, Size::Times(2)).is_some());
        assert!(o.why_not(Format::Webp, Size::Times(2)).is_none());
        let c = o.choices_for(&Preferred { size: Some(Size::Times(3)), format: Some(Format::Jpeg), ..Preferred::default() });
        assert_eq!((c.size, c.format), (Size::Times(3), Format::Png));
    }

    #[test]
    fn a_preset_gives_each_picture_what_fits_it() {
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap().with_face_models(true);
        let set = Choices { size: Size::Times(3), method: Method::Ai, sharp: true, strength: 60, faces: Some(0.5), colours: Grade { saturation: -100, ..Default::default() }, ..o.recommended };
        let saved = o.to_save(&set);
        assert_eq!(o.choices_saved(&saved), set);
        assert_eq!(saved.describe(), "3×, AI detail (Sharp 60%), format as the original, faces 50%, saturation -100");
        // JPEG was simply the original's format, so a PNG stays one.
        let png = Offer::new(&picture("png", 800, 600, "rgba"), SPAN).unwrap();
        let c = png.choices_saved(&saved);
        assert_eq!((c.format, c.size, c.strength, c.faces), (Format::Png, Size::Times(3), 60, None));
        assert_eq!(png.missed(&saved, &c), ["restored faces"]);
        // A big one without AI: still something that can be done.
        let big = Offer::new(&picture("mjpeg", 6000, 4000, "yuvj420p"), SPAN).unwrap();
        let c = big.choices_saved(&Saved { preferred: Preferred { format: Some(Format::Webp), ..saved.preferred }, ..saved });
        assert!(big.plan(&c, PathBuf::from("o")).is_ok() && c.method == Method::Fast);
    }

    #[test]
    fn colours_come_last_with_the_transparency_and_the_depth_kept() {
        let filter = |codec: &str, pix_fmt: &str, ai: bool| {
            let o = Offer::new(&picture(codec, 500, 500, pix_fmt), SPAN).unwrap();
            let c = Choices { colours: Grade { brightness: 10, ..Default::default() }, format: Format::Avif, ..o.recommended };
            let c = if o.media.video.alpha { Choices { format: Format::Png, ..c } } else { c };
            o.plan(&c, PathBuf::from("o")).unwrap().filter(ai)
        };
        assert!(filter("png", "rgb24", true).ends_with("overlay=format=auto,format=gbrp,lut3d,scale=out_color_matrix=bt709:out_range=full,format=yuv444p[out]"));
        assert!(filter("png", "rgba", true).ends_with("alphamerge,format=gbrap,lut3d[out]"));
        assert!(filter("png", "rgb48be", false).contains(",format=gbrp16le,lut3d,"));
    }

    #[test]
    fn deep_pictures_and_no_engine() {
        let o = Offer::new(&picture("png", 500, 500, "rgb48be"), SPAN).unwrap();
        assert!(o.ai.is_err());
        assert!(Offer::new(&picture("png", 500, 500, "rgb24"), None).unwrap().ai.is_err());
        assert_eq!(Offer::new(&picture("bmp", 500, 500, "bgr24"), SPAN).unwrap().recommended.format, Format::Png);
    }

    #[test]
    fn a_wish_holds_where_it_is_on_offer() {
        let wish = |style, size| Wish::parse(style, size);
        let any = Preferred::default();
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.choices_wished(&any.into(), &Wish::default()), o.choices_for(&any));
        let c = o.choices_wished(&any.into(), &wish(Some("natural"), Some("2x")));
        assert_eq!((c.size, c.method, c.sharp), (Size::Times(2), Method::Ai, false));
        assert_eq!(o.choices_wished(&any.into(), &wish(Some("sharp"), Some("4k"))).size, Size::Long(3840));
        // Without its model there is no Sharp.
        assert!(!o.clone().with_sharp_model(false).choices_wished(&any.into(), &wish(Some("sharp"), None)).sharp);
        // 4K is 2x here, and offered as that.
        let o = Offer::new(&picture("png", 1920, 1080, "rgb24"), SPAN).unwrap();
        assert_eq!(o.choices_wished(&Preferred { size: Some(Size::Times(4)), ..any }.into(), &wish(None, Some("4k"))).size, Size::Times(2));
        assert_eq!(o.choices_for(&Preferred { size: Some(Size::Long(3840)), ..any }).size, Size::Times(2));
        // Too big for AI, and 4K already: as recommended.
        let o = Offer::new(&picture("mjpeg", 6000, 4000, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.choices_wished(&any.into(), &wish(Some("natural"), Some("4k"))), o.recommended);
    }

    #[test]
    fn an_old_photo_is_repaired_without_redrawing_it() {
        let scan = |faces, style| Wish { old_photo: true, faces, style, ..Wish::default() };
        let any: Saved = Preferred::default().into();
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap();
        assert!(o.recommended.sharp && !o.recommended.old_photo);
        let c = o.choices_wished(&any, &scan(false, None));
        assert_eq!((c.old_photo, c.sharp, c.faces, c.method), (true, false, None, Method::Ai));
        assert!(o.choices_wished(&any, &scan(false, Some(Style::Sharp))).sharp);
        // Faces only when they were asked for, even if the preset has them.
        let with_faces = Saved { faces: Some(0.5), ..any };
        assert_eq!(o.choices_wished(&with_faces, &scan(false, None)).faces, None);
        assert_eq!(o.choices_wished(&any, &scan(true, None)).faces.is_some(), o.can_faces().is_ok());
        assert_eq!(o.choices_wished(&any, &Wish { faces: true, ..Wish::default() }).faces, None);
        // It is kept with the other settings, where it can be had.
        assert!(o.choices_saved(&o.to_save(&c)).old_photo);
        for (codec, pix) in [("png", "rgba"), ("png", "rgb48be")] {
            let o = Offer::new(&picture(codec, 800, 600, pix), SPAN).unwrap();
            let c = o.choices_wished(&any, &scan(false, None));
            assert!(!c.old_photo && o.can_repair().is_err(), "{pix}");
            assert!(o.plan(&Choices { old_photo: true, ..c }, PathBuf::from("out.png")).is_err());
        }
    }

    #[test]
    fn webp_stops_at_16383() {
        let o = Offer::new(&picture("webp", 4096, 2000, "yuv420p"), SPAN).unwrap();
        assert!(o.why_not(Format::Webp, Size::Times(4)).is_some());
        assert!(o.why_not(Format::Webp, Size::Times(3)).is_none());
    }

    #[test]
    fn output_is_named_after_the_original() {
        assert_eq!(default_output(Path::new(r"D:\Pictures\cat.jpeg"), 3200, 2400, Format::Jpeg), PathBuf::from(r"D:\Pictures\cat (upscaled 3200x2400).jpg"));
    }

    #[test]
    fn ffmpeg_arguments() {
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap();
        let p = o.plan(&o.recommended, PathBuf::from("out.jpg")).unwrap();
        assert!(p.sharp());
        assert_eq!(p.ai_size(), (3200, 2400));
        assert_eq!(p.decode_args().join(" "), r"-hide_banner -nostdin -v error -i D:\Pictures\cat.jpg -frames:v 1 -f rawvideo -pix_fmt rgb24 -");
        let (w, h) = p.ai_size();
        let a = p.encode_args(Some(&AiPicture::Pipe(w, h)), Path::new("out.partial.jpg")).join(" ");
        assert!(a.contains(r"-i D:\Pictures\cat.jpg -f rawvideo -pix_fmt rgb24 -s 3200x2400 -i - -filter_complex "), "{a}");
        assert!(a.contains("[bg][up]overlay=format=auto[out]"), "{a}");
        assert!(a.ends_with("-c:v mjpeg -q:v 2 -pix_fmt yuvj444p -f image2 -update 1 out.partial.jpg"), "{a}");

        let mut c = o.recommended;
        (c.method, c.format, c.size) = (Method::Fast, Format::Avif, Size::Times(2));
        let p = o.plan(&c, PathBuf::from("out.avif")).unwrap();
        let a = p.encode_args(None, Path::new("o.avif")).join(" ");
        assert!(a.contains("-filter_complex [0:v]scale=1600:1200:flags=lanczos+accurate_rnd+full_chroma_int,scale=out_color_matrix=bt709:out_range=full,format=yuv444p[out]"), "{a}");
        assert!(!a.contains("rawvideo") && a.contains("-nostdin"));

        let o = Offer::new(&picture("png", 300, 200, "rgba"), SPAN).unwrap();
        let p = o.plan(&o.recommended, PathBuf::from("out.png")).unwrap();
        assert!(p.filter(true).ends_with("[bg][up]overlay=format=auto[o];[o][a]alphamerge[out]"));
        assert!(o.plan(&Choices { format: Format::Jpeg, ..o.recommended }, PathBuf::from("x.jpg")).is_err());
    }

    #[test]
    fn missing_cube_invalid_values_and_zero_strength_without_sharp_model() {
        use crate::look::Cube;
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap().with_face_models(true);
        let missing = Cube::at(Path::new("C:/no-such-folder/missing-pic.cube"));

        // choices_saved drops invalid faces (0.0 / NaN), resets out-of-range sliders, and strips missing cube.
        let saved = Saved {
            faces: Some(0.0),
            colours: Grade { saturation: -40, brightness: 125, cube: Some(missing), ..Default::default() },
            ..Default::default()
        };
        let got = o.choices_saved(&saved);
        assert_eq!(got.faces, None);
        assert_eq!(got.colours, Grade { saturation: -40, brightness: 0, cube: None, ..Default::default() });
        assert_eq!(o.missed(&saved, &got), vec!["restored faces", "the colours"]);
        assert!(o.plan(&got, PathBuf::from("o.jpg")).is_ok());

        let nan_saved = Saved { faces: Some(f32::NAN), ..Default::default() };
        assert_eq!(o.choices_saved(&nan_saved).faces, None);

        // plan() rejects missing cube, out-of-range sliders, and invalid faces.
        assert!(o.plan(&Choices { colours: Grade { cube: Some(missing), ..Default::default() }, ..o.recommended }, "o.jpg".into()).is_err());
        assert!(o.plan(&Choices { colours: Grade { brightness: -120, ..Default::default() }, ..o.recommended }, "o.jpg".into()).is_err());
        assert!(o.plan(&Choices { faces: Some(0.0), ..o.recommended }, "o.jpg".into()).is_err());
        assert!(o.plan(&Choices { faces: Some(f32::NAN), ..o.recommended }, "o.jpg".into()).is_err());

        // choices_again drops missing sharp model / cube while keeping valid settings.
        let no_sharp = o.clone().with_sharp_model(false);
        let was = Choices { sharp: true, strength: FULL, faces: Some(0.6), colours: Grade { saturation: -20, cube: Some(missing), ..Default::default() }, ..o.recommended };
        let again = no_sharp.choices_again(&was).expect("recovers without sharp and missing cube");
        assert!(!again.sharp && again.faces == Some(0.6) && again.colours == Grade { saturation: -20, cube: None, ..Default::default() });

        // strength == 0 runs Natural only and does not require x4plus.
        let zero_sharp = Choices { method: Method::Ai, sharp: true, strength: 0, ..no_sharp.recommended };
        assert!(no_sharp.plan(&zero_sharp, PathBuf::from("o.jpg")).is_ok());

        // saturating_mul prevents overflow panic on huge Times(k).
        assert_eq!(Size::Times(u32::MAX).of(800, 600), (u32::MAX, u32::MAX));
    }

    #[test]
    fn guided_gainmap_upsampler_has_zero_overshoot_on_sharp_high_contrast_edges() {
        // 8x8 source gain map: left half g = 0 (0.0), right half g = 217 (~0.85).
        let (sw, sh) = (8usize, 8usize);
        let (dw, dh) = (32usize, 32usize);
        let mut src_gain = vec![0u8; sw * sh];
        for y in 0..sh {
            for x in 4..sw {
                src_gain[y * sw + x] = 217; // 0.85 * 255
            }
        }
        // High-res SDR luma guide aligned with the same sharp step edge (dark 20 vs bright 240).
        let mut guide = vec![20u8; dw * dh];
        for y in 0..dh {
            for x in 16..dw {
                guide[y * dw + x] = 240;
            }
        }

        let up = upsample_gainmap_guided_clamped(&src_gain, sw, sh, &guide, dw, dh);
        assert_eq!(up.len(), dw * dh);

        let sx_scale = sw as f32 / dw as f32;
        let sy_scale = sh as f32 / dh as f32;
        for dy in 0..dh {
            let sy = ((dy as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, (sh - 1) as f32);
            let y0 = (sy.floor() as usize).min(sh - 1);
            let y1 = (y0 + 1).min(sh - 1);
            for dx in 0..dw {
                let sx = ((dx as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, (sw - 1) as f32);
                let x0 = (sx.floor() as usize).min(sw - 1);
                let x1 = (x0 + 1).min(sw - 1);
                let g00 = src_gain[y0 * sw + x0];
                let g10 = src_gain[y0 * sw + x1];
                let g01 = src_gain[y1 * sw + x0];
                let g11 = src_gain[y1 * sw + x1];
                let lo = g00.min(g10).min(g01).min(g11);
                let hi = g00.max(g10).max(g01).max(g11);
                let v = up[dy * dw + dx];
                assert!(v >= lo && v <= hi, "overshoot at ({dx},{dy}): {v} not in [{lo}, {hi}]");
            }
        }
        // Guided edge snaps cleanly across x=15 -> x=16 without dark/bright halo smearing.
        assert!(up[16 * dw + 15] <= 5, "left of sharp edge should stay near 0, got {}", up[16 * dw + 15]);
        assert!(up[16 * dw + 16] >= 212, "right of sharp edge should stay near 217, got {}", up[16 * dw + 16]);
    }

    #[test]
    fn ultrahdr_decode_guided_upsample_and_reencode_round_trip() {
        // Minimal valid JPEG wrappers (SOI + APP0 + EOI) accepted by ultrahdr-rs container encoder/decoder.
        let minimal_jpeg = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0x00, // APP0
            0xFF, 0xD9, // EOI
        ];
        let mut meta = ultrahdr_rs::GainMapMetadata::new();
        meta.gain_map_min = [0.0; 3];
        meta.gain_map_max = [2.0; 3]; // 4x HDR peak boost
        meta.gamma = [1.0; 3];
        meta.base_offset = [1.0 / 64.0; 3];
        meta.alternate_offset = [1.0 / 64.0; 3];
        meta.base_hdr_headroom = 0.0;
        meta.alternate_hdr_headroom = 2.0;

        // 1. Assemble an UltraHDR JPEG with ISO 21496-1 + hdrgm XMP + MPF.
        let uhdr = encode_ultrahdr_jpeg(&minimal_jpeg, &minimal_jpeg, &meta, ultrahdr_rs::ColorGamut::Bt709).unwrap();

        // 2. Detect and decode its components via detect_ultrahdr_bytes.
        let info = detect_ultrahdr_bytes(&uhdr).expect("UltraHDR JPEG must be detected");
        assert!(info.has_mpf && info.has_xmp_hdrgm && info.has_iso21496);
        assert!((info.metadata.alternate_hdr_headroom - 2.0).abs() < 1e-3);
        assert!((info.metadata.gain_map_max[0] - 2.0).abs() < 1e-3);

        // 3. Run guided half-res gain-map upsampling from 4x4 -> 8x8 for a 16x16 upscaled SDR image.
        let src_gm = vec![128u8; 4 * 4];
        let upscaled_sdr_rgb = vec![180u8; 16 * 16 * 3];
        let (up_w, up_h, up_gm) = upsample_gainmap_half_res_guided_clamped(&src_gm, 4, 4, &upscaled_sdr_rgb, 16, 16);
        assert_eq!((up_w, up_h, up_gm.len()), (8, 8, 64));
        assert!(up_gm.iter().all(|&v| v == 128));

        // 4. Re-encode dual-plane UltraHDR output and verify round-trip detection.
        let reencoded = encode_ultrahdr_jpeg(&info.primary_jpeg, &info.gainmap_jpeg, &info.metadata, ultrahdr_rs::ColorGamut::Bt709).unwrap();
        let info2 = detect_ultrahdr_bytes(&reencoded).expect("re-encoded UltraHDR JPEG must be detected");
        assert!(info2.has_mpf && info2.has_xmp_hdrgm && info2.has_iso21496);
        assert!((info2.metadata.alternate_hdr_headroom - 2.0).abs() < 1e-3);

        // Plain JPEG without gain map returns None.
        assert!(detect_ultrahdr_bytes(&minimal_jpeg).is_none());
    }

    #[test]
    fn harmonic_inpaint_area_rgb24_fills_smoothly_and_preserves_exterior() {
        let (w, h) = (32usize, 32usize);
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 3;
                rgb[i] = 100;
                rgb[i + 1] = (50 + x * 4) as u8;
                rgb[i + 2] = 200;
            }
        }
        let clean_orig = rgb.clone();
        // Stamp a bright logo inside area (10, 10, 8, 8).
        let area = Area { x: 10, y: 10, w: 8, h: 8 };
        for y in 10..18 {
            for x in 10..18 {
                let i = (y * w + x) * 3;
                rgb[i..i + 3].copy_from_slice(&[255, 0, 0]);
            }
        }
        inpaint_area_rgb24(&mut rgb, w, h, area);

        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 3;
                let inside = (10..18).contains(&x) && (10..18).contains(&y);
                if !inside {
                    assert_eq!(&rgb[i..i + 3], &clean_orig[i..i + 3], "exterior pixel changed at ({x},{y})");
                } else {
                    // Constant channels R=100, B=200 and linear ramp G=50+4x are harmonic -> exact!
                    assert!((i32::from(rgb[i]) - 100).abs() <= 1, "R mismatch at ({x},{y}): {}", rgb[i]);
                    assert!((i32::from(rgb[i + 1]) - (50 + x as i32 * 4)).abs() <= 2, "G mismatch at ({x},{y}): {}", rgb[i + 1]);
                    assert!((i32::from(rgb[i + 2]) - 200).abs() <= 1, "B mismatch at ({x},{y}): {}", rgb[i + 2]);
                }
            }
        }
    }

    #[test]
    fn heic_raw_pipe_args_and_ultrahdr_gamut_mapping() {
        let mut m = picture("heic", 1200, 900, "rgb24");
        m.path = PathBuf::from(r"D:\Photos\IMG_1024.HEIC");
        assert!(is_heic_path(&m.path));
        assert!(is_heic_path(Path::new("shot.heif")));
        assert!(!is_heic_path(Path::new("shot.jpg")));

        let o = Offer::new(&m, SPAN).unwrap();
        let plan = o.plan(&Choices { format: Format::Jpeg, size: Size::Times(2), ..o.recommended }, PathBuf::from("out.jpg")).unwrap();
        let raw_args = plan.encode_raw_pipe_args(1200, 900, Path::new("out.partial.jpg")).join(" ");
        assert!(!raw_args.contains("IMG_1024.HEIC"), "FFmpeg must not open .heic directly: {raw_args}");
        assert!(raw_args.contains("-f rawvideo -pix_fmt rgb24 -s 1200x900 -i -"), "{raw_args}");
        assert!(raw_args.contains("scale=2400:1800:flags=lanczos+accurate_rnd+full_chroma_int"), "{raw_args}");

        assert_eq!(ultrahdr_gamut(&m), ultrahdr_rs::ColorGamut::Bt709);
        m.video.color.primaries = Some("smpte432".into());
        assert_eq!(ultrahdr_gamut(&m), ultrahdr_rs::ColorGamut::DisplayP3);
        m.video.color.primaries = Some("bt2020".into());
        assert_eq!(ultrahdr_gamut(&m), ultrahdr_rs::ColorGamut::Bt2020);
    }
}
