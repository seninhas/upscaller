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

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::media::{Dynamic, Media};
use crate::options::{AiEngine, Method, Style, UPSCALED_MARK, Wish, WishedSize};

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
            Size::Times(k) => (width * k, height * k),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choices {
    pub size: Size,
    pub method: Method,
    /// AI method, ONNX engine only: Real-ESRGAN x4plus instead of SPAN.
    pub sharp: bool,
    /// How much of the Sharp style, in percent; the rest is Natural.
    pub strength: u8,
    pub format: Format,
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
        if !matches!(media.video.codec.as_str(), "png" | "mjpeg" | "webp" | "av1") {
            notes.push(format!("{} pictures are saved as PNG unless you choose another format.", media.video.codec.to_uppercase()));
        }
        Ok(Self {
            media: media.clone(),
            sizes,
            recommended: Choices { size, method: if ai.is_ok() { Method::Ai } else { Method::Fast }, sharp: styles, strength: FULL, format },
            ai,
            ai_engine,
            styles,
            sharp_model: Ok(()),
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

    /// [`Offer::choices_for`], with a wish on top where this picture allows it.
    pub fn choices_wished(&self, preferred: &Preferred, wish: Wish) -> Choices {
        let wanted = wish.size.map(|s| match s {
            WishedSize::Twice => Size::Times(2),
            WishedSize::FourK => Size::Long(3840),
        });
        let size = wanted.and_then(|s| self.on_offer(s));
        let mut c = self.choices_for(&Preferred { size: size.or(preferred.size), ..*preferred });
        if self.styles {
            match wish.style {
                Some(Style::Natural) => (c.method, c.sharp) = (Method::Ai, false),
                Some(Style::Sharp) if self.sharp_model.is_ok() => (c.method, c.sharp) = (Method::Ai, true),
                _ => {}
            }
        }
        c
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
            && self.styles
            && let Err(why) = &self.sharp_model
        {
            bail!("{why}");
        }
        let (width, height) = choices.size.of(self.media.video.width, self.media.video.height);
        Ok(Plan { input: self.media.path.clone(), output, media: self.media.clone(), choices: *choices, width, height, ai_engine: self.ai_engine })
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
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Where the AI's upscaled picture comes from, for [`Plan::encode_args`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiPicture {
    /// rgb24 of this size on stdin (the ONNX models).
    Pipe(u32, u32),
    /// A picture file (Real-ESRGAN's output).
    File(PathBuf),
}

impl Plan {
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

    /// FFmpeg writing the picture, upright and as plain RGB, to a PNG Real-ESRGAN can read
    /// (it ignores EXIF orientation and knows only PNG, JPEG and WebP).
    pub fn esrgan_input_args(&self, png: &Path) -> Vec<String> {
        let mut a = s(&["-hide_banner", "-nostdin", "-v", "error", "-y", "-i"]);
        a.push(self.input.display().to_string());
        a.extend(s(&["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "image2", "-update", "1"]));
        a.push(png.display().to_string());
        a
    }

    /// Real-ESRGAN (ncnn) on one picture: x4plus, the model for photos.
    pub fn esrgan_args(&self, from: &Path, to: &Path) -> Vec<String> {
        let mut a = vec!["-i".to_string(), from.display().to_string(), "-o".into(), to.display().to_string()];
        a.extend(s(&["-n", "realesrgan-x4plus", "-s", "4", "-f", "png"]));
        a
    }

    /// The filter graph that makes the output picture. Fast scales the original. AI lays the
    /// model's picture (input 1) over the scaled original, which carries the colour profile
    /// along, then puts the original's transparency back.
    pub fn filter(&self, ai: bool) -> String {
        let (w, h) = (self.width, self.height);
        let scale = format!("scale={w}:{h}:flags=lanczos+accurate_rnd+full_chroma_int");
        let fin = self.choices.format.final_filter().map(|f| format!(",{f}")).unwrap_or_default();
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
            Some(AiPicture::File(f)) => a.extend(["-i".to_string(), f.display().to_string()]),
            None => a.push("-nostdin".into()),
        }
        a.extend(s(&["-filter_complex", &self.filter(ai.is_some()), "-map", "[out]", "-frames:v", "1"]));
        a.extend(self.choices.format.encoder_args());
        a.push(partial.display().to_string());
        a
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
        let c = o.choices_wished(&Preferred { strength: Some(60), ..Preferred::default() }, Wish::parse(Some("sharp"), None));
        assert_eq!((c.sharp, c.strength), (true, 60));
    }

    #[test]
    fn a_small_photo_gets_4x_sharp_ai_in_its_own_format() {
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.recommended, Choices { size: Size::Times(4), method: Method::Ai, sharp: true, strength: FULL, format: Format::Jpeg });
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
    fn deep_pictures_and_other_engines() {
        let o = Offer::new(&picture("png", 500, 500, "rgb48be"), SPAN).unwrap();
        assert!(o.ai.is_err());
        let o = Offer::new(&picture("png", 500, 500, "rgb24"), Some(AiEngine::RealEsrgan)).unwrap();
        assert!(o.ai.is_ok() && !o.styles && !o.recommended.sharp);
        assert!(Offer::new(&picture("png", 500, 500, "rgb24"), None).unwrap().ai.is_err());
        assert_eq!(Offer::new(&picture("bmp", 500, 500, "bgr24"), SPAN).unwrap().recommended.format, Format::Png);
    }

    #[test]
    fn a_wish_holds_where_it_is_on_offer() {
        let wish = |style, size| Wish::parse(style, size);
        let any = Preferred::default();
        let o = Offer::new(&picture("mjpeg", 800, 600, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.choices_wished(&any, Wish::default()), o.choices_for(&any));
        let c = o.choices_wished(&any, wish(Some("natural"), Some("2x")));
        assert_eq!((c.size, c.method, c.sharp), (Size::Times(2), Method::Ai, false));
        assert_eq!(o.choices_wished(&any, wish(Some("sharp"), Some("4k"))).size, Size::Long(3840));
        // Without its model there is no Sharp.
        assert!(!o.clone().with_sharp_model(false).choices_wished(&any, wish(Some("sharp"), None)).sharp);
        // 4K is 2x here, and offered as that.
        let o = Offer::new(&picture("png", 1920, 1080, "rgb24"), SPAN).unwrap();
        assert_eq!(o.choices_wished(&Preferred { size: Some(Size::Times(4)), ..any }, wish(None, Some("4k"))).size, Size::Times(2));
        assert_eq!(o.choices_for(&Preferred { size: Some(Size::Long(3840)), ..any }).size, Size::Times(2));
        // Too big for AI, and 4K already: as recommended.
        let o = Offer::new(&picture("mjpeg", 6000, 4000, "yuvj420p"), SPAN).unwrap();
        assert_eq!(o.choices_wished(&any, wish(Some("natural"), Some("4k"))), o.recommended);
        // Another engine has no styles.
        let o = Offer::new(&picture("png", 500, 500, "rgb24"), Some(AiEngine::RealEsrgan)).unwrap();
        assert_eq!(o.choices_wished(&any, wish(Some("sharp"), None)), o.recommended);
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
        let a = p.encode_args(Some(&AiPicture::File("up.png".into())), Path::new("o.avif")).join(" ");
        assert!(a.contains(r"-i D:\Pictures\cat.jpg -i up.png -filter_complex"), "{a}");
        assert_eq!(p.esrgan_args(Path::new("a.png"), Path::new("b.png")).join(" "), "-i a.png -o b.png -n realesrgan-x4plus -s 4 -f png");

        let o = Offer::new(&picture("png", 300, 200, "rgba"), SPAN).unwrap();
        let p = o.plan(&o.recommended, PathBuf::from("out.png")).unwrap();
        assert!(p.filter(true).ends_with("[bg][up]overlay=format=auto[o];[o][a]alphamerge[out]"));
        assert!(o.plan(&Choices { format: Format::Jpeg, ..o.recommended }, PathBuf::from("x.jpg")).is_err());
    }
}
