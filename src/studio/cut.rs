//! Puts a film together: each piece trimmed, sized and coloured on its own, then all of them joined
//! without encoding again.
//!
//! Everything is counted in frames of the film, and the sound in samples from the same count, so
//! picture and sound stay together however many pieces there are.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::animate::{self, Resolution};
use crate::create::Shape;
use crate::job::{Cancel, Cancelled, Progress};
use crate::look::{self, Look, Stats, Table};
use crate::media::{Dynamic, Media};
use crate::options::{Codec, standard_rate};
use crate::preview::matrix;
use crate::tools::Tools;

const SOUND_RATE: u64 = 48_000;
/// Bytes of one stereo sample.
const SAMPLE: u64 = 4;

/// One piece of a film: a clip or part of one, or a picture that stands still.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Piece {
    pub file: PathBuf,
    /// Seconds cut off at its start and its end.
    pub off_start: f64,
    pub off_end: f64,
    /// It starts with the frame that the piece before ended on, which is shown once.
    pub follows: bool,
    /// How long a picture is shown.
    pub seconds: f64,
    /// The user's own file, whose size and frame rate don't decide the film's.
    pub own: bool,
    /// Cut off what sticks out instead of black bars around it.
    pub fill: bool,
    /// Leave its colours alone.
    pub own_colours: bool,
}

/// Everything a film is made of, on its own: it can be made again without the film it came from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cut {
    pub name: String,
    /// What was asked for in its shots, for searching and the content rules.
    pub words: String,
    pub pieces: Vec<Piece>,
    pub shape: Shape,
    pub resolution: Resolution,
    /// Frames a second. None takes what most of its clips have.
    pub rate: Option<u32>,
    pub look: Look,
    /// The piece whose colours the others follow.
    pub match_to: Option<usize>,
    /// The format for editing programs it is made in. None makes an MP4 to watch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<Codec>,
}

/// What a film is written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Output {
    /// Small and quick, to look at the cut.
    Draft,
    /// 720p hardware-accelerated `+faststart` draft for LAN companion preview.
    PhoneDraft { nvenc: bool },
    Watch,
    Editing(Codec),
}

fn h264_cpu_args(gpu: &crate::gpu::Gpu, preset: &str, crf: &str, mf_quality: &str) -> Vec<String> {
    let enc = Codec::H264.software_for(gpu);
    if enc == "h264_mf" {
        ["-c:v", enc, "-rate_control", "quality", "-quality", mf_quality, "-pix_fmt", "yuv420p"]
            .into_iter()
            .map(String::from)
            .collect()
    } else {
        ["-c:v", enc, "-pix_fmt", "yuv420p", "-preset", preset, "-crf", crf]
            .into_iter()
            .map(String::from)
            .collect()
    }
}

impl Output {
    fn ext(self) -> &'static str {
        if matches!(self, Output::Editing(_)) { "mov" } else { "mp4" }
    }

    fn pixels(self) -> &'static str {
        if matches!(self, Output::Editing(_)) { "yuv422p10le" } else { "yuv420p" }
    }

    fn video(self, gpu: &crate::gpu::Gpu) -> Vec<String> {
        match self {
            Output::Editing(codec) => codec.editing_args(),
            Output::PhoneDraft { nvenc: true } => {
                ["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", "24", "-b:v", "0", "-pix_fmt", "yuv420p"]
                    .into_iter()
                    .map(String::from)
                    .collect()
            }
            Output::PhoneDraft { nvenc: false } => h264_cpu_args(gpu, "veryfast", "24", "75"),
            Output::Draft => h264_cpu_args(gpu, "ultrafast", "26", "65"),
            Output::Watch => h264_cpu_args(gpu, "medium", "16", "92"),
        }
    }

    fn sound(self) -> &'static [&'static str] {
        if matches!(self, Output::Editing(_)) { &["-c:a", "pcm_s16le"] } else { &["-c:a", "aac", "-b:a", "192k"] }
    }
}

/// Which frames of a piece are shown, counted at the film's rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    from: u64,
    to: u64,
}

impl Span {
    fn len(self) -> u64 {
        self.to - self.from
    }
}

/// Frames a second as a fraction.
type Rate = (u64, u64);

fn seconds(frames: u64, (n, d): Rate) -> f64 {
    frames as f64 * d as f64 / n as f64
}

fn frames(seconds: f64, (n, d): Rate) -> u64 {
    (seconds.max(0.0) * n as f64 / d as f64).round() as u64
}

fn rate_of(media: &Media) -> Option<Rate> {
    parse_rate(&media.video.frame_rate)
}

fn parse_rate(rate: &str) -> Option<Rate> {
    let (n, d) = rate.split_once('/').unwrap_or((rate, "1"));
    let (n, d): (u64, u64) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0 && d > 0 && (1.0..=120.0).contains(&(n as f64 / d as f64))).then_some((n, d))
}

/// The rate most clips have. Between two it is the faster one: showing a frame twice does less
/// harm than leaving some out. The user's own clips only decide when there are no others.
fn common_rate(pieces: &[(&Piece, &Media)]) -> Rate {
    for own in [false, true] {
        let rates: Vec<Rate> = pieces.iter().filter(|(p, m)| p.own == own && !m.is_image()).filter_map(|(_, m)| rate_of(m)).collect();
        let count = |r: &Rate| rates.iter().filter(|o| *o == r).count();
        if let Some(r) = rates.iter().max_by(|a, b| count(a).cmp(&count(b)).then((a.0 * b.1).cmp(&(b.0 * a.1)))) {
            return *r;
        }
    }
    (16, 1)
}

fn film_size(cut: &Cut, pieces: &[(&Piece, &Media)]) -> (u32, u32) {
    let made = pieces.iter().filter(|(p, m)| !p.own && !m.is_image()).map(|(_, m)| (m.video.width, m.video.height)).max_by_key(|(w, h)| u64::from(*w) * u64::from(*h));
    let (w, h) = made.unwrap_or_else(|| {
        let (w, h) = cut.shape.ratio();
        animate::target_size(w * 100, h * 100, cut.resolution.short_side(), 16)
    });
    (w.max(2) & !1, h.max(2) & !1)
}

fn span(piece: &Piece, media: &Media, rate: Rate) -> Option<Span> {
    let all = if media.is_image() {
        frames(piece.seconds, rate)
    } else {
        // The count is exact where the rates agree. A length may include sound that goes on longer.
        media.video.frames.filter(|_| rate_of(media) == Some(rate)).unwrap_or_else(|| frames(media.duration.unwrap_or(0.0), rate))
    };
    let from = frames(piece.off_start, rate);
    let from = if piece.follows && from == 0 { 1 } else { from };
    let to = all.saturating_sub(frames(piece.off_end, rate));
    (to > from).then_some(Span { from, to })
}

/// The seconds of a clip that are left of it, for drawing it and for carrying on from its end.
pub fn left_of(length: f64, off_start: f64, off_end: f64) -> f64 {
    (length - off_start.max(0.0) - off_end.max(0.0)).max(0.0)
}

/// Whole seconds to jump to before decoding, for a piece from far into a long video.
fn jump(span: Span, rate: Rate) -> u64 {
    (seconds(span.from, rate) - 1.0).max(0.0) as u64
}

/// Makes one piece ready to be joined: `lut` is a file in the folder FFmpeg runs in, as a path
/// inside a filter would need every `:` and `\` of it escaped.
#[allow(clippy::too_many_arguments)]
fn piece_args(piece: &Piece, media: &Media, span: Span, rate: Rate, (w, h): (u32, u32), space: &str, lut: Option<&str>, output: Output, gpu: &crate::gpu::Gpu, out: &Path) -> Vec<String> {
    let v = &media.video;
    let jump = if media.is_image() { 0 } else { jump(span, rate) };
    let skipped = frames(jump as f64, rate);
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-progress", "pipe:1"].map(String::from).into();
    if jump > 0 {
        a.extend(["-ss".into(), jump.to_string()]);
    }
    let file = std::path::absolute(&piece.file).unwrap_or_else(|_| piece.file.clone());
    a.extend(["-i".into(), file.display().to_string()]);

    let mut f: Vec<String> = Vec::new();
    if v.interlaced {
        f.push("bwdif=mode=send_frame".into());
    }
    f.push(format!("fps={}/{}:start_time=0", rate.0, rate.1));
    // The last frame stays if the video ends before its length says so, as does a picture.
    f.push("tpad=stop=-1:stop_mode=clone".into());
    f.push(format!("trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS", span.from - skipped, span.to - skipped));
    let mut shown = (f64::from(v.width), f64::from(v.height));
    if let Some((n, d)) = v.pixel_aspect.as_deref().and_then(|p| p.split_once('/')).and_then(|(n, d)| Some((n.parse::<f64>().ok()?, d.parse::<f64>().ok()?))) {
        if v.rotated { shown.1 *= n / d } else { shown.0 *= n / d }
        f.push("scale=trunc(iw*sar/2)*2:ih,setsar=1".into());
    }
    let ratio = (shown.0 / shown.1.max(1.0)) / (f64::from(w) / f64::from(h));
    // A sliver of black along an edge looks like a mistake.
    let fill = piece.fill || (0.95..=1.05).contains(&ratio);
    let fits = if (v.width, v.height) == (w, h) && v.pixel_aspect.is_none() {
        String::new()
    } else if fill {
        format!("{w}:{h}:flags=lanczos:force_original_aspect_ratio=increase:")
    } else {
        format!("{w}:{h}:flags=lanczos:force_original_aspect_ratio=decrease:force_divisible_by=2:")
    };
    let from = matrix(media);
    let pixels = output.pixels();
    match lut {
        Some(file) => f.push(format!("scale={fits}in_color_matrix={from}:out_range=full,format=gbrp10le,lut3d=file={file}:interp=tetrahedral,scale=out_color_matrix={space}:out_range=limited,format={pixels}")),
        None if fits.is_empty() && from == space && v.pix_fmt == pixels && v.color.range.as_deref() != Some("pc") && !media.is_image() => {}
        None => f.push(format!("scale={fits}in_color_matrix={from}:out_color_matrix={space}:out_range=limited,format={pixels}")),
    }
    if !fits.is_empty() {
        f.push(if fill { format!("crop={w}:{h}") } else { format!("pad={w}:{h}:(ow-iw)/2:(oh-ih)/2") });
    }
    let tag = if space == "bt601" { "smpte170m" } else { "bt709" };
    f.push(format!("setsar=1,setparams=color_primaries={tag}:color_trc={tag}:colorspace={tag}:range=tv"));

    a.extend(["-map".into(), "0:v:0".into(), "-vf".into(), f.join(","), "-frames:v".into(), span.len().to_string()]);
    a.extend(output.video(gpu));
    a.extend(["-an".into(), "-map_metadata".into(), "-1".into(), out.display().to_string()]);
    a
}

/// The sound of a piece as plain samples, with a few milliseconds faded at each cut against clicks.
fn sound_args(file: &Path, from: f64, length: f64) -> Vec<String> {
    let fade = (length / 4.0).min(0.008);
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-ss"].map(String::from).into();
    a.extend([format!("{from:.6}"), "-i".into(), file.display().to_string(), "-map".into(), "0:a:0".into()]);
    a.extend(["-af".into(), format!("aresample={SOUND_RATE}:async=1:first_pts=0,atrim=duration={length:.6},afade=t=in:d={fade:.4},afade=t=out:st={:.6}:d={fade:.4}", length - fade)]);
    a.extend(["-ac", "2", "-ar", "48000", "-f", "s16le", "-"].map(String::from));
    a
}

/// The sample at which the film's frame `n` starts.
fn sample(n: u64, (rn, rd): Rate) -> u64 {
    n * SOUND_RATE * rd / rn
}

/// Writes exactly `bytes` of a piece's sound to `to`, silence where it has none.
#[allow(clippy::too_many_arguments)]
fn write_sound(tools: &Tools, piece: &Piece, media: &Media, span: Span, rate: Rate, bytes: u64, to: &mut impl Write, cancel: &Cancel) -> Result<()> {
    let mut left = bytes;
    if !media.is_image() && !media.audio.is_empty() {
        let file = std::path::absolute(&piece.file).unwrap_or_else(|_| piece.file.clone());
        let mut child = tools.ffmpeg().args(sound_args(&file, seconds(span.from, rate), seconds(span.len(), rate))).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("starting FFmpeg")?;
        let mut from = child.stdout.take().context("reading FFmpeg's output")?;
        let mut buffer = vec![0u8; 1 << 16];
        while left > 0 {
            let most = buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = from.read(&mut buffer[..most])?;
            if n == 0 {
                break;
            }
            to.write_all(&buffer[..n])?;
            left -= n as u64;
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Cancelled.into());
            }
        }
        drop(from);
        let _ = child.wait();
    }
    std::io::copy(&mut std::io::repeat(0).take(left), to)?;
    Ok(())
}

/// A finished film in the scratch folder.
#[derive(Debug, Clone)]
pub struct Made {
    pub path: PathBuf,
    pub warning: Option<String>,
}

/// Scales `(w, h)` down to at most 720p on the short side (even dimensions) for LAN draft cuts.
pub fn draft_720p_size((w, h): (u32, u32)) -> (u32, u32) {
    let k = (720.0 / f64::from(w.min(h).max(1))).min(1.0);
    let even = |v: u32| ((f64::from(v) * k / 2.0).round() as u32 * 2).max(2);
    (even(w), even(h))
}

/// Builds FFmpeg arguments for a 720p `h264_nvenc` (or `Codec::H264.software_for(&gpu)` fallback)
/// `+faststart` Oklab/LUT draft cut segment.
#[allow(clippy::too_many_arguments)]
pub fn draft_cut_args(
    piece: &Piece,
    media: &Media,
    rate: (u64, u64),
    size: (u32, u32),
    space: &str,
    lut: Option<&str>,
    use_nvenc: bool,
    out: &Path,
) -> Result<Vec<String>> {
    draft_cut_args_for_gpu(piece, media, rate, size, space, lut, use_nvenc, &crate::gpu::Gpu::default(), out)
}

/// Like [`draft_cut_args`], honoring `gpu` for LGPL `h264_mf` vs GPL `libx264` CPU fallback.
#[allow(clippy::too_many_arguments)]
pub fn draft_cut_args_for_gpu(
    piece: &Piece,
    media: &Media,
    rate: (u64, u64),
    size: (u32, u32),
    space: &str,
    lut: Option<&str>,
    use_nvenc: bool,
    gpu: &crate::gpu::Gpu,
    out: &Path,
) -> Result<Vec<String>> {
    let sp = span(piece, media, rate).context("Nothing is left of the shot after trimming it.")?;
    let mut args = piece_args(piece, media, sp, rate, draft_720p_size(size), space, lut, Output::PhoneDraft { nvenc: use_nvenc }, gpu, out);
    // Insert -movflags +faststart right before the output path so single-segment drafts stream immediately.
    let insert_at = args.len().saturating_sub(1);
    args.splice(insert_at..insert_at, ["-movflags".to_string(), "+faststart".to_string()]);
    Ok(args)
}

/// Renders a 720p `h264_nvenc` (or `libx264` fallback) `+faststart` Oklab/LUT draft MP4 for LAN
/// streaming and atomically places it at `dest`.
pub fn build_draft_cut(
    tools: &Tools,
    scratch: &Path,
    cut: &Cut,
    use_nvenc: bool,
    dest: &Path,
    cancel: &Cancel,
    report: &mut dyn FnMut(Progress),
) -> Result<Made> {
    if cut.pieces.is_empty() {
        bail!("There is nothing in this film yet.");
    }
    let key = crate::library::new_key();
    let work = scratch.join(format!("film-draft-{key}"));
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let output = Output::PhoneDraft { nvenc: use_nvenc };
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let partial = dest.with_extension(format!("partial-{key}.mp4"));
    let result = join(tools, &work, cut, output, &partial, cancel, report);
    let _ = std::fs::remove_dir_all(&work);
    match result {
        Ok(warning) => {
            if let Err(e) = std::fs::rename(&partial, dest) {
                let _ = std::fs::remove_file(&partial);
                return Err(e).with_context(|| format!("moving draft cut into {}", dest.display()));
            }
            Ok(Made { path: dest.to_path_buf(), warning })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
        }
    }
}

/// Puts the film together. A `draft` is small and quick, to look at the cut.
pub fn run(tools: &Tools, scratch: &Path, cut: &Cut, draft: bool, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Made> {
    if cut.pieces.is_empty() {
        bail!("There is nothing in this film yet.");
    }
    let key = crate::library::new_key();
    let work = scratch.join(format!("film-{key}"));
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let output = if draft { Output::Draft } else { cut.format.filter(|c| c.for_editing()).map_or(Output::Watch, Output::Editing) };
    let out = scratch.join(format!("cubiculum-film-{key}.{}", output.ext()));
    let result = join(tools, &work, cut, output, &out, cancel, report);
    let _ = std::fs::remove_dir_all(&work);
    match result {
        Ok(warning) => Ok(Made { path: out, warning }),
        Err(e) => {
            let _ = std::fs::remove_file(&out);
            Err(e)
        }
    }
}

fn join(tools: &Tools, work: &Path, cut: &Cut, output: Output, out: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Option<String>> {
    let stop = || if cancel.is_cancelled() { Err(anyhow::Error::from(Cancelled)) } else { Ok(()) };
    let media = cut.pieces.iter().enumerate().map(|(n, p)| Media::probe(tools, &p.file).with_context(|| format!("Shot {}", n + 1))).collect::<Result<Vec<_>>>()?;
    let pieces: Vec<(&Piece, &Media)> = cut.pieces.iter().zip(&media).collect();
    if let Some(n) = media.iter().position(|m| m.dynamic() != Dynamic::Sdr) {
        bail!("Shot {} is an HDR video, and films are made in SDR. Turn it into SDR in Officina first.", n + 1);
    }
    let rate = cut.rate.map_or_else(|| common_rate(&pieces), |r| (u64::from(r.clamp(1, 120)), 1));
    let editing = matches!(output, Output::Editing(_));
    let rate = if editing { parse_rate(&standard_rate(&format!("{}/{}", rate.0, rate.1))).unwrap_or(rate) } else { rate };
    let size = film_size(cut, &pieces);
    let size = match output {
        Output::Draft => shrunk(size),
        Output::PhoneDraft { .. } => draft_720p_size(size),
        Output::Watch | Output::Editing(_) => size,
    };
    let spans = pieces.iter().enumerate().map(|(n, (p, m))| span(p, m, rate).with_context(|| format!("Nothing is left of shot {} after trimming it.", n + 1))).collect::<Result<Vec<_>>>()?;
    let total: u64 = spans.iter().map(|s| s.len()).sum();

    // Going from one to the other rounds every value, so it is left out where all clips agree, as
    // those of one model do. Editing programs expect BT.709.
    let space = if !editing && pieces.iter().all(|(_, m)| m.is_image() || matrix(m) == "bt601") && media.iter().any(|m| !m.is_image()) { "bt601" } else { "bt709" };
    let gpu = crate::gpu::detect(tools);
    let tables = tables(tools, cut, &pieces, &spans, rate, cancel, report)?;
    let mut done = 0u64;
    let mut list = String::new();
    for (n, ((piece, media), span)) in pieces.iter().zip(&spans).enumerate() {
        stop()?;
        let lut = tables[n].as_ref().map(|t| {
            let name = format!("look-{n:03}.cube");
            t.write(&work.join(&name)).map(|()| name)
        });
        let lut = lut.transpose()?;
        let segment = format!("piece-{n:03}.{}", output.ext());
        let args = piece_args(piece, media, *span, rate, size, space, lut.as_deref(), output, &gpu, Path::new(&segment));
        let stage = format!("Shot {} of {}", n + 1, pieces.len());
        let len = span.len();
        crate::job::ffmpeg(tools.ffmpeg().current_dir(work).args(args), &stage, Some(len), cancel, &mut |p| {
            let here = f64::from(p.fraction.unwrap_or(0.0).clamp(0.0, 1.0)) * len as f64;
            report(Progress { fraction: Some(((done as f64 + here) / total.max(1) as f64 * 0.97) as f32), eta: None, ..p });
        })
        .with_context(|| format!("Shot {}", n + 1))?;
        // FFmpeg reads the length a little short, and the next piece would start too early.
        list.push_str(&format!("file '{segment}'\nduration {:.6}\n", seconds(len, rate)));
        done += len;
    }

    let sound = pieces.iter().any(|(_, m)| !m.is_image() && !m.audio.is_empty());
    if sound {
        let mut to = std::io::BufWriter::new(std::fs::File::create(work.join("sound.pcm")).context("writing the sound")?);
        let mut at = 0;
        for ((piece, media), span) in pieces.iter().zip(&spans) {
            stop()?;
            // From the count so far, so that no rounding adds up.
            let bytes = (sample(at + span.len(), rate) - sample(at, rate)) * SAMPLE;
            write_sound(tools, piece, media, *span, rate, bytes, &mut to, cancel)?;
            at += span.len();
        }
        to.flush().context("writing the sound")?;
    }
    std::fs::write(work.join("pieces.txt"), list).context("writing the list of pieces")?;
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-progress", "pipe:1", "-f", "concat", "-safe", "0", "-i", "pieces.txt"].map(String::from).into();
    if sound {
        args.extend(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i", "sound.pcm", "-map", "0:v:0", "-map", "1:a:0"].iter().chain(output.sound()).map(|a| a.to_string()));
    }
    args.extend(["-c:v", "copy", "-map_metadata", "-1", "-movflags", "+faststart"].map(String::from));
    args.push(std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf()).display().to_string());
    report(Progress { stage: "Joining the shots".into(), fraction: Some(0.98), ..Progress::default() });
    crate::job::ffmpeg(tools.ffmpeg().current_dir(work).args(args), "Joining the shots", None, cancel, &mut |_| {})?;

    let made = Media::probe(tools, out)?.video.frames;
    Ok(made.filter(|n| *n != total).map(|n| format!("The film has {n} frames instead of {total}, so a cut may be off.")))
}

fn shrunk((w, h): (u32, u32)) -> (u32, u32) {
    let k = (360.0 / f64::from(w.min(h))).min(1.0);
    let even = |v: u32| ((f64::from(v) * k / 2.0).round() as u32 * 2).max(2);
    (even(w), even(h))
}

/// The colour table of each piece, None where nothing changes.
fn tables(tools: &Tools, cut: &Cut, pieces: &[(&Piece, &Media)], spans: &[Span], rate: Rate, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Vec<Option<Table>>> {
    let cube = cut.look.cube.as_deref().filter(|_| cut.look.strength > 0.0).map(Table::read).transpose()?;
    let lead = cut.match_to.filter(|n| *n < pieces.len());
    let mut stats: Vec<Option<Stats>> = vec![None; pieces.len()];
    if let Some(lead) = lead {
        report(Progress { stage: "Comparing the colours".into(), fraction: Some(0.0), ..Progress::default() });
        for (n, ((p, m), s)) in pieces.iter().zip(spans).enumerate() {
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            if n == lead || !p.own_colours {
                stats[n] = Some(Stats::measure(tools, m, seconds(s.from, rate), seconds(s.len(), rate))?);
            }
        }
    }
    let to = lead.and_then(|n| stats[n]);
    let plain = look::table(None, &cut.look, cube.as_ref());
    Ok(pieces
        .iter()
        .enumerate()
        .map(|(n, (p, _))| match (p.own_colours, stats[n].as_ref().zip(to.as_ref()).filter(|_| Some(n) != lead)) {
            (true, _) => None,
            (false, None) => plain.clone(),
            (false, matched) => look::table(matched, &cut.look, cube.as_ref()),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::look::Preset;

    fn clip(width: u32, height: u32, rate: &str, frames: u64) -> Media {
        let json = format!(
            r#"{{"streams":[{{"codec_type":"video","codec_name":"h264","width":{width},"height":{height},"pix_fmt":"yuv420p","avg_frame_rate":"{rate}","r_frame_rate":"{rate}","nb_frames":"{frames}"}}],"format":{{"format_name":"mov","duration":"{}"}}}}"#,
            frames as f64 / rate.split_once('/').map_or(1.0, |(n, d)| n.parse::<f64>().unwrap() / d.parse::<f64>().unwrap())
        );
        Media::parse(json.as_bytes()).unwrap()
    }

    #[test]
    fn frames_are_counted_so_that_none_is_shown_twice_or_missing() {
        let m = clip(848, 480, "16/1", 49);
        let p = Piece::default();
        assert_eq!(span(&p, &m, (16, 1)), Some(Span { from: 0, to: 49 }));
        assert_eq!(span(&Piece { follows: true, ..p.clone() }, &m, (16, 1)), Some(Span { from: 1, to: 49 }));
        // A trimmed start already leaves out the frame that was shown before.
        assert_eq!(span(&Piece { follows: true, off_start: 0.5, off_end: 1.0, ..p.clone() }, &m, (16, 1)), Some(Span { from: 8, to: 33 }));
        assert_eq!(span(&Piece { off_start: 2.0, off_end: 2.0, ..p }, &m, (16, 1)), None);
        // The sound's length follows the film's frames, without rounding that adds up.
        let rate = (24_000, 1001);
        assert_eq!((0..240).map(|n| sample(n + 1, rate) - sample(n, rate)).sum::<u64>(), sample(240, rate));
        assert_eq!(sample(24_000, rate), 48_000 * 1001);
    }

    #[test]
    fn made_clips_decide_the_rate_and_the_size() {
        let (a, b, own) = (clip(848, 480, "16/1", 49), clip(1280, 720, "24/1", 49), clip(3840, 2160, "60/1", 600));
        let (made, mine) = (Piece::default(), Piece { own: true, ..Default::default() });
        assert_eq!(common_rate(&[(&made, &a), (&made, &a), (&made, &b), (&mine, &own)]), (16, 1));
        assert_eq!(common_rate(&[(&made, &a), (&made, &b)]), (24, 1));
        assert_eq!(common_rate(&[(&mine, &own)]), (60, 1));
        let cut = Cut { shape: Shape::Wide, ..Default::default() };
        assert_eq!(film_size(&cut, &[(&mine, &own), (&made, &a), (&made, &b)]), (1280, 720));
        assert_eq!(film_size(&cut, &[(&mine, &own)]), animate::target_size(1600, 900, 480, 16));
        assert_eq!(shrunk((1280, 720)), (640, 360));
    }

    #[test]
    fn a_piece_is_fitted_coloured_and_cut_in_that_order() {
        let gpu = crate::gpu::Gpu::default();
        let own = clip(1080, 1920, "30/1", 3000);
        let p = Piece { file: "phone.mp4".into(), own: true, off_start: 60.0, ..Default::default() };
        let s = span(&p, &own, (16, 1)).unwrap();
        let a = piece_args(&p, &own, s, (16, 1), (848, 480), "bt709", Some("look-000.cube"), Output::Watch, &gpu, Path::new("out.mp4")).join(" ");
        let abs_phone = std::path::absolute("phone.mp4").unwrap_or_else(|_| PathBuf::from("phone.mp4"));
        assert!(a.contains(&format!("-ss 59 -i {}", abs_phone.display())) && a.contains("trim=start_frame=16:end_frame=656"), "{a}");
        // Bars stay black: they are added after the look.
        assert!(a.find("lut3d=file=look-000.cube").unwrap() < a.find("pad=848:480").unwrap(), "{a}");
        assert!(a.contains("force_original_aspect_ratio=decrease") && a.contains("in_color_matrix=bt709"), "{a}");
        let filled = piece_args(&Piece { fill: true, ..p }, &own, s, (16, 1), (848, 480), "bt709", None, Output::Draft, &gpu, Path::new("out.mp4")).join(" ");
        assert!(filled.contains("crop=848:480") && !filled.contains("lut3d") && filled.contains("ultrafast"), "{filled}");
        // As large as the film: not scaled at all. Nearly its shape: no slivers of black.
        let same = clip(848, 480, "16/1", 49);
        let p = Piece::default();
        let s = span(&p, &same, (16, 1)).unwrap();
        let a = piece_args(&p, &same, s, (16, 1), (848, 480), "bt709", None, Output::Watch, &gpu, Path::new("o")).join(" ");
        assert!(a.contains("scale=in_color_matrix=bt601:out_color_matrix=bt709") && !a.contains(",pad=") && !a.contains("crop="), "{a}");
        let a = piece_args(&p, &same, s, (16, 1), (848, 480), "bt601", None, Output::Watch, &gpu, Path::new("o")).join(" ");
        assert!(!a.contains("scale=") && a.contains("colorspace=smpte170m"), "{a}");
        let a = piece_args(&p, &clip(1920, 1080, "16/1", 49), s, (16, 1), (848, 480), "bt709", None, Output::Watch, &gpu, Path::new("o")).join(" ");
        assert!(a.contains("crop=848:480") && !a.contains(",pad="), "{a}");
        // Full-range ("pc") clips must NOT take the no-scale fast-path and get mis-tagged as tv.
        let mut full_range = same.clone();
        full_range.video.color.range = Some("pc".into());
        let a = piece_args(&p, &full_range, s, (16, 1), (848, 480), "bt601", None, Output::Watch, &gpu, Path::new("o")).join(" ");
        assert!(a.contains("scale=in_color_matrix=bt601:out_color_matrix=bt601:out_range=limited"), "{a}");

        // Pure-LGPL FFmpeg build without libx264 falls back to h264_mf instead of libx264.
        let lgpl_gpu = crate::gpu::Gpu { h264_mf: true, has_libx264: false, ..Default::default() };
        let mf = piece_args(&p, &same, s, (16, 1), (848, 480), "bt709", None, Output::Watch, &lgpl_gpu, Path::new("o")).join(" ");
        assert!(mf.contains("-c:v h264_mf") && !mf.contains("libx264"), "{mf}");
    }

    #[test]
    fn a_cut_comes_back_as_it_was() {
        let c = Cut { name: "Harbour".into(), pieces: vec![Piece { file: "a.mp4".into(), follows: true, ..Default::default() }], look: Look { preset: Preset::Film, ..Default::default() }, match_to: Some(0), ..Default::default() };
        assert_eq!(serde_json::from_str::<Cut>(&serde_json::to_string(&c).unwrap()).unwrap(), c);
    }

    #[test]
    fn phone_draft_cut_uses_720p_nvenc_faststart_and_oklab_lut() {
        assert_eq!(draft_720p_size((1920, 1080)), (1280, 720));
        assert_eq!(draft_720p_size((1080, 1920)), (720, 1280));
        assert_eq!(draft_720p_size((848, 480)), (848, 480));

        let m = clip(1920, 1080, "24/1", 72);
        let p = Piece { file: "shot1.mp4".into(), ..Default::default() };
        let nvenc = draft_cut_args(&p, &m, (24, 1), (1920, 1080), "bt709", Some("look-000.cube"), true, Path::new("draft.mp4")).unwrap().join(" ");
        assert!(nvenc.contains("-c:v h264_nvenc"), "{nvenc}");
        assert!(nvenc.contains("-movflags +faststart"), "{nvenc}");
        assert!(nvenc.contains("lut3d=file=look-000.cube"), "{nvenc}");
        assert!(nvenc.contains("1280:720"), "{nvenc}");

        let cpu = draft_cut_args(&p, &m, (24, 1), (1920, 1080), "bt709", None, false, Path::new("draft.mp4")).unwrap().join(" ");
        assert!(cpu.contains("-c:v libx264") && cpu.contains("-movflags +faststart"), "{cpu}");

        let lgpl_gpu = crate::gpu::Gpu { h264_mf: true, has_libx264: false, ..Default::default() };
        let mf = draft_cut_args_for_gpu(&p, &m, (24, 1), (1920, 1080), "bt709", None, false, &lgpl_gpu, Path::new("draft.mp4")).unwrap().join(" ");
        assert!(mf.contains("-c:v h264_mf") && mf.contains("-movflags +faststart") && !mf.contains("libx264"), "{mf}");
    }

    /// Real files, made here: `UPSCALER_RELEASE=<folder with ffmpeg.exe> cargo test --lib films_are -- --ignored`
    #[test]
    #[ignore]
    fn films_are_cut_to_the_frame_with_the_sound_in_step() {
        let release = PathBuf::from(std::env::var_os("UPSCALER_RELEASE").expect("UPSCALER_RELEASE isn't set"));
        let tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        let dir = std::env::temp_dir().join(format!("cubiculum-cut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ffmpeg = |args: &[&str], to: &Path| {
            let out = tools.ffmpeg().args(["-v", "error", "-y"]).args(args).arg(to).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        let file = |name: &str| dir.join(name);
        // Two clips whose brightness counts the frames, and an own one of 30 fps that beeps at 1 s.
        for (name, start) in [("a.mp4", 40), ("b.mp4", 120)] {
            ffmpeg(&["-f", "lavfi", "-i", &format!("color=black:s=320x192:r=16,format=gbrp,geq=r={start}+N:g={start}+N:b={start}+N"), "-frames:v", "33", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "4"], &file(name));
        }
        ffmpeg(&["-f", "lavfi", "-i", "color=0xa05030:s=640x480:r=30:d=3", "-f", "lavfi", "-i", "sine=f=1000:d=3:r=44100,volume='between(t,1,1.1)':eval=frame", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-c:a", "aac"], &file("own.mp4"));
        let grey = |f: &Path| -> Vec<i32> {
            let out = tools.ffmpeg().args(["-v", "error", "-i"]).arg(f).args(["-vf", "crop=2:2:160:96,format=yuv420p,extractplanes=y", "-f", "rawvideo", "-"]).output().unwrap();
            out.stdout.chunks(4).map(|c| ((f32::from(c[0]) - 16.0) * 255.0 / 219.0).round() as i32).collect()
        };
        let sound = |f: &Path| -> Vec<i16> {
            let out = tools.ffmpeg().args(["-v", "error", "-i"]).arg(f).args(["-ac", "1", "-ar", "48000", "-f", "s16le", "-"]).output().unwrap();
            out.stdout.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect()
        };
        let make = |cut: &Cut, draft| run(&tools, &dir, cut, draft, &Cancel::default(), &mut |_| {}).unwrap();

        let piece = |name: &str| Piece { file: file(name), ..Default::default() };
        let cut = Cut {
            name: "t".into(),
            pieces: vec![Piece { off_end: 0.5, ..piece("a.mp4") }, Piece { own: true, off_start: 0.5, off_end: 0.5, ..piece("own.mp4") }, Piece { follows: true, ..piece("b.mp4") }],
            ..Default::default()
        };
        let made = make(&cut, false);
        assert_eq!(made.warning, None);
        let m = Media::probe(&tools, &made.path).unwrap();
        assert_eq!((m.video.width, m.video.height, rate_of(&m), m.video.frames), (320, 192, Some((16, 1)), Some(25 + 32 + 32)));
        let g = grey(&made.path);
        assert_eq!(g.len(), 89);
        for (n, v) in g.iter().enumerate().filter(|(n, _)| !(25..57).contains(n)) {
            let want = if n < 25 { 40 + n } else { 121 + n - 57 } as i32;
            assert!((v - want).abs() <= 2, "frame {n} is {v} instead of {want}");
        }
        // The beep was half a second into the own clip, which starts at frame 25.
        let s = sound(&made.path);
        let first = s.iter().position(|v| v.unsigned_abs() > 1500).unwrap() as f64 / 48000.0;
        assert!((first - (25.0 / 16.0 + 0.5)).abs() < 0.03, "{first}");
        assert!((s.len() as f64 / 48000.0 - 89.0 / 16.0).abs() < 0.05, "{}", s.len());

        // The same for an editing program: its frames equally long, its sound uncompressed.
        for codec in Codec::EDITING {
            let made = make(&Cut { format: Some(codec), rate: Some(24), ..cut.clone() }, false);
            assert_eq!((made.warning, made.path.extension().unwrap().to_str()), (None, Some("mov")));
            let m = Media::probe(&tools, &made.path).unwrap();
            assert_eq!((m.video.pix_fmt.as_str(), m.video.color.space.as_deref(), m.audio[0].codec.as_str()), ("yuv422p10le", Some("bt709"), "pcm_s16le"));
            let g = grey(&made.path);
            assert_eq!((rate_of(&m), m.video.frames), (Some((24, 1)), Some(g.len() as u64)));
            assert!((g[0] - 40).abs() <= 2 && (g[g.len() - 1] - 152).abs() <= 2 && g[86..].is_sorted(), "{g:?}");
            let s = sound(&made.path);
            assert_eq!(s.len(), g.len() * 2000);
            let first = s.iter().position(|v| v.unsigned_abs() > 1500).unwrap() as f64 / 48000.0;
            let own = g.iter().position(|v| *v > 80).unwrap() as f64 / 24.0;
            assert!((first - (own + 0.5)).abs() < 0.03, "{first} {own}");
        }

        // A draft shows the same frames, and a picture may stand in for a clip.
        ffmpeg(&["-f", "lavfi", "-i", "color=0x808080:s=400x240", "-frames:v", "1"], &file("still.png"));
        let mut with_still = cut.clone();
        with_still.pieces[1] = Piece { seconds: 2.0, ..piece("still.png") };
        let draft = make(&with_still, true);
        let g = grey(&draft.path);
        assert!(g.len() == 25 + 32 + 32 && g[25..57].iter().all(|v| (v - 128).abs() <= 2), "{g:?}");

        // A neutral look changes nothing, and matching brings two clips closer.
        ffmpeg(&["-f", "lavfi", "-i", "gradients=s=320x192:c0=0x203050:c1=0xb0a080:x0=0:y0=0:x1=319:y1=191:r=16:d=1:speed=0.00001", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "4"], &file("warm.mp4"));
        ffmpeg(&["-i", &file("warm.mp4").display().to_string(), "-vf", "eq=brightness=-0.08:saturation=0.7,colorbalance=rm=-0.15:bm=0.2", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "4"], &file("cool.mp4"));
        let two = Cut { pieces: vec![piece("warm.mp4"), piece("cool.mp4")], ..Default::default() };
        let apart = |cut: &Cut| {
            let m = Media::probe(&tools, &make(cut, false).path).unwrap();
            Stats::measure(&tools, &m, 0.0, 0.9).unwrap().distance(&Stats::measure(&tools, &m, 1.05, 0.9).unwrap())
        };
        let (before, after) = (apart(&two), apart(&Cut { match_to: Some(0), ..two.clone() }));
        assert!(after < before * 0.4, "{before} then {after}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
