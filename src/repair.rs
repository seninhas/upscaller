//! Repairing old videos: noise and grain, black bars, a shaky picture, and film that was
//! converted for American and Japanese TV.
//!
//! Noise and bars are filters like any other and run as part of the job. The other two need more
//! than the frame at hand: steadying follows the camera through the whole video first, and taking
//! out the frames TV added changes how many there are. So [`run`] makes a repaired copy at the
//! source's size, and the upscaling starts from that. A job that is stopped keeps the steps that
//! were finished.
//!
//! Every filter here is offered only where the installed FFmpeg has it ([`FILTERS`]).

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::estimate;
use crate::job::{self, Cancel, Progress, RemoveOnDrop, Settings};
use crate::media::{Dynamic, Media};
use crate::options::{Area, Plan};
use crate::tools::Tools;
use crate::units;

/// The filters repairing needs, as [`crate::gpu::Gpu::filters`] looks for them.
pub const FILTERS: [&str; 6] = ["fftdnoiz", "cropdetect", "vidstabdetect", "vidstabtransform", "fieldmatch", "decimate"];

/// What to repair in one video.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Repair {
    pub noise: Noise,
    /// The part of the picture inside black bars; the bars go.
    pub bars: Option<Area>,
    /// Steadies a shaky picture.
    pub steady: bool,
    /// Gives film that was converted for TV (24 pictures a second as 30) its own frames back.
    pub film: bool,
}

impl Repair {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// Whether a repaired copy has to be made before the upscaling.
    pub fn first(&self) -> bool {
        self.steady || self.film
    }
}

/// How much noise and grain to take out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Noise {
    #[default]
    Off,
    Light,
    Medium,
    Strong,
}

impl Noise {
    pub const ALL: [Noise; 4] = [Noise::Off, Noise::Light, Noise::Medium, Noise::Strong];

    pub fn label(self) -> &'static str {
        match self {
            Noise::Off => "Off",
            Noise::Light => "Light",
            Noise::Medium => "Medium",
            Noise::Strong => "Strong",
        }
    }

    /// The filter, without one for [`Noise::Off`].
    ///
    /// Measured on a clean clip with noise added (`noise=alls=6`, `12` and `22`): at these levels
    /// each brings its amount from 38, 32 and 26 dB to 48, 43 and 34 dB of the clean one, better
    /// than `hqdn3d` (42, 38, 33) and `vaguedenoiser` (46, 42, 33). `nlmeans` does better on the
    /// strongest, at a seventh of the speed. Looking at the frames before and after gained
    /// 0.3 dB at a quarter of the speed, so each frame is cleaned by itself.
    fn filter(self) -> Option<String> {
        let sigma = match self {
            Noise::Off => return None,
            Noise::Light => 6,
            Noise::Medium => 14,
            Noise::Strong => 30,
        };
        Some(format!("fftdnoiz=sigma={sigma}:overlap=0.5"))
    }
}

/// Undoes 3:2 pulldown: matches the fields that belong together, blends what is still combed (a
/// cut in between), and drops the one frame in five that is there twice.
const FILM: &str = "fieldmatch=order=auto:combmatch=full,bwdif=mode=send_frame:deint=interlaced,decimate";

impl Plan {
    /// Taking off the bars and the noise, with a comma after it; empty without either. It comes
    /// after deinterlacing, as the lines of a frame belong to two moments before that.
    pub fn repair_filter(&self) -> String {
        let r = &self.choices.repair;
        let bars = r.bars.map(|a| format!("crop={}:{}:{}:{}", a.w, a.h, a.x, a.y));
        bars.into_iter().chain(r.noise.filter()).map(|f| f + ",").collect()
    }

    /// Whether the picture is repaired in the same pass as it is upscaled.
    pub(crate) fn repairs_inline(&self) -> bool {
        self.choices.repair.bars.is_some() || self.choices.repair.noise != Noise::Off
    }

    /// Whether a repaired copy has to be made first (see [`run`]).
    pub fn repairs_first(&self) -> bool {
        self.choices.repair.first()
    }

    /// What the repaired copy will be like, before there is one.
    pub fn repaired_media(&self) -> Media {
        let mut m = self.media.clone();
        let rate = self.out_frame_rate();
        m.video.fps = units::rate(&rate);
        m.video.frame_rate = rate;
        m.video.frames = self.out_frames();
        (m.duration, m.start_time) = (self.trimmed_duration(), 0.0);
        (m.video.interlaced, m.video.rotated) = (false, false);
        m
    }

    /// The upscaling that is left once `media`, the repaired copy, is there.
    pub fn repaired(&self, media: Media) -> Plan {
        let mut choices = self.choices;
        (choices.deinterlace, choices.trim_start, choices.trim_end, choices.clean) = (false, None, None, None);
        (choices.repair.bars, choices.repair.steady, choices.repair.film) = (None, false, false);
        let gpu_decode = self.engine == crate::options::Engine::Nvidia && choices.repair.noise == Noise::Off && choices.colours.is_neutral();
        Plan { input: media.path.clone(), media, choices, gpu_decode, ..self.clone() }
    }

    /// From the source's frames to the ones that are repaired: whole frames, without bars.
    fn whole_frames(&self) -> String {
        let fields = if self.choices.repair.film {
            format!("{FILM},")
        } else if self.choices.deinterlace {
            "bwdif=mode=send_field,".into()
        } else {
            String::new()
        };
        // Bars don't move with the picture, and would hold the steadying back.
        let bars = self.choices.repair.bars.map_or_else(String::new, |a| format!("crop={}:{}:{}:{},", a.w, a.h, a.x, a.y));
        format!("{}{fields}{bars}", self.clean_filter())
    }

    /// Follows the camera through the video and writes its path to `path`.
    fn follow_args(&self, path: &Path) -> Vec<String> {
        let mut a = self.repair_input();
        a.extend(["-map".into(), "0:v:0".into(), "-vf".into()]);
        a.push(format!("{}format=yuv420p,vidstabdetect=shakiness=6:accuracy=12:result={}", self.whole_frames(), crate::look::filter_path(path)));
        a.extend(["-fps_mode", "passthrough", "-f", "null", "-"].map(String::from));
        a
    }

    /// Writes the repaired copy, with the source's sound and subtitles as they are.
    fn repair_args(&self, camera: Option<&Path>, output: &Path) -> Vec<String> {
        let mut a = self.repair_input();
        a.extend(self.kept_streams());
        // Movement slower than about half a second is meant; the picture is enlarged once, by as
        // much as it takes to never show an edge.
        let steady = camera.map_or_else(String::new, |path| {
            let frames = (units::rate(&self.out_frame_rate()) * 0.6).round().clamp(5.0, 60.0);
            format!("format=yuv420p,vidstabtransform=input={}:smoothing={frames}:optalgo=gauss:optzoom=1:interpol=bicubic,", crate::look::filter_path(path))
        });
        a.push("-vf".into());
        a.push(format!("{}{steady}{}", self.whole_frames(), self.copy_format()));
        a.extend(["-fps_mode", "passthrough"].map(String::from));
        a.extend(self.copy_encoder());
        a.extend(self.color_args(false));
        a.push(output.display().to_string());
        a
    }
}

/// Rough time to make the repaired copy. Measured at 1080p on the processor: following the camera
/// ran at about 190 fps, and applying it at about 100.
pub fn time(plan: &Plan) -> Duration {
    let v = &plan.media.video;
    let px = f64::from(v.width) * f64::from(v.height);
    let r = &plan.choices.repair;
    let per_px = 2e-9 + if r.steady { 7e-9 } else { 0.0 } + if r.film { 3e-9 } else { 0.0 };
    Duration::from_secs_f64(1.0 + plan.ai_frame_slots() as f64 * px * per_px)
}

/// Rough size of the copy: a quarter of a bit per pixel.
fn bytes(plan: &Plan) -> u64 {
    let v = &plan.media.video;
    plan.ai_frame_slots() * u64::from(v.width) * u64::from(v.height) / 32
}

/// A repaired copy, ready to upscale. Its folder stays when the upscaling is stopped, and goes
/// when [`Repaired::finish`] says it worked.
pub struct Repaired {
    pub media: Media,
    cleanup: RemoveOnDrop,
}

impl Repaired {
    pub fn finish(mut self) {
        self.cleanup.finish();
    }
}

/// Names the work folder, by what the copy depends on and nothing else.
fn key(plan: &Plan) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    plan.media.file_size.hash(&mut h);
    std::fs::metadata(&plan.input).and_then(|m| m.modified()).ok().hash(&mut h);
    let camera = plan.choices.repair.steady.then_some(Path::new("camera"));
    plan.repair_args(camera, Path::new("out")).hash(&mut h);
    h.finish()
}

/// Makes the repaired copy, or finds the one an earlier try left.
pub fn run(settings: &Settings, plan: &Plan, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Repaired> {
    let base = job::ai_work_base(settings.work_dir, plan);
    let name = format!("{}repair-{:016x}", job::SEGMENTS_PREFIX, key(plan));
    let work = base.join(&name);
    let made = work.join("repaired.mkv");
    if !made.is_file() {
        let need = bytes(plan) + if job::same_drive(&base, &plan.output) { estimate::estimate(plan).map_or(0, |e| e.bytes) } else { 0 };
        if let Some(free) = job::free_space(&base).filter(|&f| !job::scratch_fits(need, f)) {
            bail!(
                "Repairing this video needs about {} of temporary space, but only {} is free in {}. Free some space, or set work_dir in officina.toml to a bigger drive.",
                units::bytes(need),
                units::bytes(free),
                base.display()
            );
        }
    }
    job::remove_stale_work_dirs(&base, &name);
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;
    let cleanup = RemoveOnDrop::resumable(work.clone());
    if !made.is_file() {
        make(settings.tools, plan, &work, &made, cancel, report)?;
    }
    Ok(Repaired { media: probe(settings.tools, plan, &made)?, cleanup })
}

fn make(tools: &Tools, plan: &Plan, work: &Path, made: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<()> {
    let frames = plan.out_frames();
    let camera = plan.choices.repair.steady.then(|| work.join("camera.trf"));
    // Following the camera takes about a third of the time.
    let follow = if camera.is_some() { 0.35 } else { 0.0 };
    let mut step = |args: Vec<String>, stage: &str, from: f32, to: f32| {
        job::ffmpeg(tools.ffmpeg().args(args), stage, frames, cancel, &mut |p| report(Progress { fraction: p.fraction.map(|f| from + f * (to - from)), ..p }))
    };
    if let Some(path) = camera.as_deref().filter(|p| !p.is_file()) {
        let part = work.join("camera.partial.trf");
        step(plan.follow_args(&part), "Following the camera", 0.0, follow)?;
        std::fs::rename(&part, path).with_context(|| format!("renaming {}", part.display()))?;
    }
    let part = job::partial_path(made);
    step(plan.repair_args(camera.as_deref(), &part), "Repairing", follow, 1.0)?;
    std::fs::rename(&part, made).with_context(|| format!("renaming {}", part.display()))
}

fn probe(tools: &Tools, plan: &Plan, made: &Path) -> Result<Media> {
    let mut media = Media::probe(tools, made)?;
    // Matroska rounds times to milliseconds, so the rate read back is a little off.
    let exact = plan.repaired_media().video;
    (media.video.frame_rate, media.video.fps) = (exact.frame_rate, exact.fps);
    media.video.frames = media.video.frames.or(exact.frames);
    Ok(media)
}

/// How long a sample is, in seconds.
pub const SAMPLE_SECONDS: f64 = 5.0;

/// A few seconds of the repaired copy from `at` on, to look at before the whole video is done.
/// Steadying shows only in motion. `output` is an `.mkv`; the folder it is in holds the work.
pub fn sample(tools: &Tools, plan: &Plan, at: f64, output: &Path, cancel: &Cancel) -> Result<PathBuf> {
    if !plan.repairs_first() {
        bail!("there is nothing in this repair that needs a sample");
    }
    let work = output.parent().filter(|d| !d.as_os_str().is_empty()).context("a sample needs a folder")?;
    let mut plan = plan.clone();
    let end = plan.media.duration.unwrap_or(f64::MAX);
    let start = at.min(end - SAMPLE_SECONDS).max(0.0);
    (plan.choices.trim_start, plan.choices.trim_end) = (Some(start), Some(start + SAMPLE_SECONDS));
    let _ = std::fs::remove_file(work.join("camera.trf"));
    make(tools, &plan, work, output, cancel, &mut |_| {})?;
    Ok(output.to_path_buf())
}

/// What a look at a video found to repair.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Found {
    /// The picture inside black bars, if there are any.
    pub bars: Option<Area>,
    /// Film converted for TV.
    pub film: bool,
}

/// Looks at moments throughout the video for black bars, and for the pattern that converting film
/// for TV leaves. Takes a second or so. What this FFmpeg can't look for is not found.
pub fn look(tools: &Tools, media: &Media, filters: &[String]) -> Found {
    let has = |f: &str| filters.iter().any(|x| x == f);
    if media.dynamic() != Dynamic::Sdr {
        return Found::default();
    }
    std::thread::scope(|s| {
        let bars = has("cropdetect").then(|| s.spawn(|| find_bars(tools, media)));
        let film = (has("fieldmatch") && has("decimate") && tv_rate(media)).then(|| s.spawn(|| is_converted_film(tools, media)));
        Found { bars: bars.and_then(|t| t.join().ok()).flatten(), film: film.is_some_and(|t| t.join().unwrap_or(false)) }
    })
}

/// 30 frames a second, less a thousandth: what film was converted to.
pub(crate) fn tv_rate(media: &Media) -> bool {
    (media.video.fps - 30.0).abs() < 0.1
}

/// Runs `filter` over some frames at `at` and returns what FFmpeg said.
fn watch(tools: &Tools, media: &Media, at: f64, frames: u32, filter: &str) -> String {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-nostats", "-threads", "2"]);
    if at > 0.0 {
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    cmd.arg("-i").arg(&media.path).args(["-map", "0:v:0", "-frames:v", &frames.to_string(), "-vf", filter, "-f", "null", "-"]);
    cmd.stdout(Stdio::null()).stderr(Stdio::piped()).output().map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default()
}

/// Runs `look` for each of `n` moments spread over the video, a few at a time.
fn at_moments<T: Send>(media: &Media, n: u32, look: impl Fn(f64) -> T + Sync) -> Vec<T> {
    let length = media.duration.unwrap_or(0.0);
    let moments: Vec<f64> = (0..n).map(|i| length * (f64::from(i) + 0.5) / f64::from(n)).collect();
    let mut out = Vec::new();
    for some in moments.chunks(4) {
        std::thread::scope(|s| {
            let look = &look;
            let running: Vec<_> = some.iter().map(|&at| s.spawn(move || look(at))).collect();
            out.extend(running.into_iter().filter_map(|t| t.join().ok()));
        });
    }
    out
}

fn find_bars(tools: &Tools, media: &Media) -> Option<Area> {
    let seen = at_moments(media, 12, |at| parse_crop(&watch(tools, media, at, 6, "cropdetect=limit=0.094:round=2:reset=0")));
    inside_bars(&seen.into_iter().flatten().collect::<Vec<_>>(), (media.video.width, media.video.height))
}

/// The last `crop=w:h:x:y` in what `cropdetect` said. An all black picture gives none.
fn parse_crop(said: &str) -> Option<Area> {
    let last = said.lines().rev().find_map(|l| l.rsplit_once("crop=")).map(|(_, v)| v.trim())?;
    let n: Vec<u32> = last.split(':').map(|v| v.parse().ok()).collect::<Option<_>>()?;
    let [w, h, x, y] = n[..] else { return None };
    (w > 0 && h > 0).then_some(Area { x, y, w, h })
}

/// The smallest box that holds the picture at every moment, where it leaves enough out to be bars.
/// A dark scene can look smaller than it is, so what any other moment shows counts.
fn inside_bars(seen: &[Area], (width, height): (u32, u32)) -> Option<Area> {
    let left = seen.iter().map(|a| a.x).min()?.next_multiple_of(2);
    let top = seen.iter().map(|a| a.y).min()?.next_multiple_of(2);
    let right = seen.iter().map(|a| a.x + a.w).max()?.min(width) & !1;
    let bottom = seen.iter().map(|a| a.y + a.h).max()?.min(height) & !1;
    let a = Area { x: left, y: top, w: right.checked_sub(left)?, h: bottom.checked_sub(top)? };
    // Up to 1% is how old tapes and TV end at the edges; half the picture gone is no bar.
    let bars = (width - a.w) * 100 > width || (height - a.h) * 100 > height;
    (bars && a.w * 2 >= width && a.h * 2 >= height && fits(a, (width, height)).is_ok()).then_some(a)
}

/// Whether `bars` can be cut out of a picture of that size.
pub(crate) fn fits(bars: Area, (width, height): (u32, u32)) -> Result<()> {
    let one = |at: u32, len: u32, size: u32| len >= 64 && at.checked_add(len).is_some_and(|end| end <= size);
    if !one(bars.x, bars.w, width) || !one(bars.y, bars.h, height) {
        bail!("the picture without its bars must lie inside the video, and be at least 64 pixels each way");
    }
    if [bars.x, bars.y, bars.w, bars.h].iter().any(|v| v % 2 != 0) {
        bail!("the picture without its bars needs even numbers");
    }
    Ok(())
}

/// The threshold is lower than usual, as noise hides that lines are the same: a noisy DVD of
/// converted film gave 40% at 1.6 and 10% at the usual 3, and TV pictures under 14% at both.
fn is_converted_film(tools: &Tools, media: &Media) -> bool {
    let seen = at_moments(media, 4, |at| parse_repeats(&watch(tools, media, at, 100, "idet=rep_thres=1.6")));
    has_film_pattern(&seen.into_iter().flatten().collect::<Vec<_>>())
}

/// Frames in which neither, the upper, and the lower lines were shown before, as `idet` says.
fn parse_repeats(said: &str) -> Option<[u32; 3]> {
    let line = said.lines().rev().find(|l| l.contains("Repeated Fields:"))?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let after = |name: &str| words.iter().position(|w| *w == name).and_then(|i| words.get(i + 1)?.parse().ok());
    Some([after("Neither:")?, after("Top:")?, after("Bottom:")?])
}

/// In converted film two of every five frames show half their lines again, upper and lower in
/// turn. TV pictures repeat none; a still scene can look like anything, so most moments count.
fn has_film_pattern(seen: &[[u32; 3]]) -> bool {
    let film = seen.iter().filter(|&&[neither, top, bottom]| {
        let all = f64::from(neither + top + bottom);
        all >= 30.0 && f64::from(top + bottom) / all > 0.3 && f64::from(top + bottom) / all < 0.5 && f64::from(top.min(bottom)) / all > 0.12
    });
    let film = film.count();
    film > 0 && film * 2 >= seen.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::tests::{media, rtx};
    use crate::options::{AiEngine, Choices, Codec, Engine, Method, Offer, Provider};

    fn offer(m: &Media) -> Offer {
        let gpu = crate::gpu::Gpu { filters: FILTERS.map(String::from).to_vec(), ..rtx() };
        Offer::new(m, &gpu, Some(AiEngine::Span(Provider::DirectMl))).unwrap()
    }

    fn plan(o: &Offer, repair: Repair, method: Method) -> Plan {
        o.plan(&Choices { repair, method, ..o.recommended }, PathBuf::from("o.mkv")).unwrap()
    }

    #[test]
    fn noise_and_bars_go_in_the_same_pass() {
        let o = offer(&media(1920, 1080));
        let bars = Some(Area { x: 0, y: 140, w: 1920, h: 800 });
        let fast = plan(&o, Repair { noise: Noise::Medium, bars, ..Default::default() }, Method::Fast);
        // The picture is as much bigger as it would have been with its bars.
        assert_eq!((fast.width, fast.height, fast.media.video.height), (3840, 1600, 800));
        assert!(!fast.gpu_decode && !fast.repairs_first());
        assert!(fast.filter().starts_with("crop=1920:800:0:140,fftdnoiz=sigma=14:overlap=0.5,format=nv12,hwupload,scale_cuda=w=3840:h=1600"), "{}", fast.filter());
        let ai = plan(&o, Repair { noise: Noise::Light, bars, ..Default::default() }, Method::Ai);
        assert!(ai.pipe_read_args(0, 9).join(" ").contains("-vf crop=1920:800:0:140,fftdnoiz=sigma=6:overlap=0.5,fps="));
        // Lines of two moments are parted first.
        let c = Choices { deinterlace: true, repair: Repair { noise: Noise::Strong, ..Default::default() }, method: Method::Fast, ..o.recommended };
        let f = o.plan(&c, PathBuf::from("o.mkv")).unwrap().filter();
        assert!(f.starts_with("bwdif=mode=send_field,fftdnoiz=sigma=30") && !f.contains("bwdif_cuda"), "{f}");
        // Without any of it everything is as before.
        assert_eq!(plan(&o, Repair::default(), Method::Fast).filter(), o.plan(&Choices { method: Method::Fast, ..o.recommended }, PathBuf::from("o.mkv")).unwrap().filter());
    }

    #[test]
    fn colours_stay_those_of_the_whole_picture_without_its_bars() {
        let mut m = media(1280, 720);
        m.video.color = Default::default();
        let o = offer(&m);
        let p = plan(&o, Repair { bars: Some(Area { x: 0, y: 88, w: 1280, h: 544 }), ..Default::default() }, Method::Ai);
        assert_eq!((p.source_matrix(), p.media.short_side()), ("bt709", 544));
        assert!(p.color_args(false).is_empty());
    }

    #[test]
    fn steadying_and_undoing_tv_come_first() {
        let mut m = media(720, 480);
        (m.video.frame_rate, m.video.fps, m.video.frames, m.video.interlaced) = ("30000/1001".into(), 29.97, Some(300), true);
        let o = offer(&m);
        assert!(o.can_film().is_ok() && o.recommended.deinterlace);
        let repair = Repair { noise: Noise::Medium, bars: Some(Area { x: 0, y: 60, w: 720, h: 360 }), steady: true, film: true };
        let c = Choices { repair, clean: Some(Area { x: 9, y: 70, w: 20, h: 20 }), trim_start: Some(1.0), trim_end: Some(6.0), ..o.recommended };
        let p = o.plan(&c, PathBuf::from("o.mkv")).unwrap();
        // Undoing it takes the place of deinterlacing.
        assert!(p.repairs_first() && !p.choices.deinterlace);
        assert_eq!((p.out_frame_rate().as_str(), p.out_frames()), ("24000/1001", Some(120)));
        let whole = p.whole_frames();
        assert!(whole.starts_with("split[clean_bg]") && whole.ends_with(&format!("{FILM},crop=720:360:0:60,")), "{whole}");
        let follow = p.follow_args(Path::new("C:/a b/camera.trf")).join(" ");
        assert!(follow.contains("-ss 1.000 -to 6.000 -i") && follow.contains("vidstabdetect=") && follow.contains("result='C\\:/a b/camera.trf'"), "{follow}");
        let made = p.repair_args(Some(Path::new("camera.trf")), Path::new("r.mkv")).join(" ");
        assert!(made.contains("smoothing=14:") && made.contains("-c:a copy") && !made.contains("fftdnoiz"), "{made}");
        // What is left: the noise, from the copy's first frame on.
        let after = p.repaired(p.repaired_media());
        assert_eq!(after.choices.repair, Repair { noise: Noise::Medium, ..Default::default() });
        assert_eq!((after.choices.trim_start, after.choices.clean, after.width, after.height), (None, None, p.width, p.height));
        assert_eq!((after.media.video.fps * 100.0).round(), 2398.0);
        assert!(!after.repairs_first() && !after.media.video.interlaced);
        assert!(estimate::estimate(&p).unwrap().time > estimate::estimate(&after).unwrap().time);
    }

    #[test]
    fn only_what_is_possible_is_offered() {
        let m = media(1920, 1080);
        let none = Offer::new(&m, &rtx(), None).unwrap();
        assert!(none.can_noise().is_err() && none.can_steady().is_err() && none.can_film().is_err());
        for repair in [Repair { noise: Noise::Light, ..Default::default() }, Repair { steady: true, ..Default::default() }, Repair { film: true, ..Default::default() }] {
            assert!(none.plan(&Choices { repair, ..none.recommended }, PathBuf::from("o.mkv")).is_err());
            // Set before, with another FFmpeg: the rest still holds.
            assert_eq!(none.choices_again(&Choices { repair, ..none.recommended }), Some(none.recommended));
        }
        // 24 frames a second were never converted.
        let o = offer(&m);
        assert!(o.can_noise().is_ok() && o.can_steady().is_ok() && o.can_film().is_err());
        for bars in [Area { x: 0, y: 1, w: 1920, h: 800 }, Area { x: 0, y: 400, w: 1920, h: 800 }, Area { x: 0, y: 0, w: 32, h: 800 }, Area { x: 2, y: 0, w: u32::MAX - 1, h: 800 }] {
            assert!(o.plan(&Choices { repair: Repair { bars: Some(bars), ..Default::default() }, ..o.recommended }, PathBuf::from("o.mkv")).is_err(), "{bars:?}");
        }
        let mut hdr = media(1280, 720);
        hdr.video.color.transfer = Some("smpte2084".into());
        assert!(offer(&hdr).can_noise().is_err());
        assert_eq!(look(&Tools::none(), &hdr, &FILTERS.map(String::from)), Found::default());
    }

    #[test]
    fn a_preset_keeps_the_noise_and_nothing_about_one_video() {
        let o = offer(&media(1280, 720));
        let set = Choices { repair: Repair { noise: Noise::Light, bars: Some(Area { x: 0, y: 88, w: 1280, h: 544 }), steady: true, film: false }, ..o.recommended };
        let saved = o.to_save(&set);
        assert!(saved.describe().ends_with("less noise (light)"), "{}", saved.describe());
        let again = o.choices_saved(&saved);
        assert_eq!(again.repair, Repair { noise: Noise::Light, ..Default::default() });
        assert_eq!(again.keeping(&set), set);
        let without = Offer::new(&media(1280, 720), &rtx(), None).unwrap();
        assert!(saved.missed(&without.choices_saved(&saved)).contains(&"less noise"));
    }

    #[test]
    fn bars_are_what_no_moment_shows() {
        let seen = [Area { x: 0, y: 140, w: 1920, h: 800 }, Area { x: 300, y: 200, w: 900, h: 500 }];
        assert_eq!(inside_bars(&seen, (1920, 1080)), Some(seen[0]));
        assert_eq!(inside_bars(&[Area { x: 0, y: 0, w: 1920, h: 1080 }, seen[0]], (1920, 1080)), None);
        assert_eq!(inside_bars(&[Area { x: 0, y: 4, w: 1920, h: 1072 }], (1920, 1080)), None);
        assert_eq!(inside_bars(&[Area { x: 800, y: 400, w: 200, h: 200 }], (1920, 1080)), None);
        assert_eq!(inside_bars(&[], (1920, 1080)), None);
        assert_eq!(parse_crop("[x] crop=1920:816:0:132\n[x] t:1 limit:24 crop=1920:800:0:140\nend"), Some(seen[0]));
        assert_eq!(parse_crop("[x] crop=-638:-478:640:480"), None);
    }

    #[test]
    fn converted_film_is_told_from_tv_pictures() {
        let said = "[a] Repeated Fields: Neither:     0 Top:     0 Bottom:     0\n[a] Repeated Fields: Neither:    60 Top:    20 Bottom:    20\nx";
        assert_eq!(parse_repeats(said), Some([60, 20, 20]));
        assert!(has_film_pattern(&[[60, 20, 20], [58, 22, 20], [100, 0, 0], [61, 19, 20]]));
        assert!(!has_film_pattern(&[[100, 0, 0], [98, 1, 1], [60, 20, 20]]) && !has_film_pattern(&[]));
        assert!(!has_film_pattern(&[[60, 40, 0], [0, 50, 50]]));
    }

    /// Runs on the processor alone, with the FFmpeg of this PC if there is one.
    #[test]
    fn generated_faults_are_found_and_repaired() {
        let Ok(tools) = Tools::find(&crate::config::Config::default()) else { return };
        let tools = Tools { ai: None, ..tools };
        let gpu = crate::gpu::Gpu { filters: crate::gpu::filters(&tools), software: vec![Codec::H264], has_libx264: true, ..Default::default() };
        if !FILTERS.iter().all(|f| gpu.filters.iter().any(|g| g == f)) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("officina-repair-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, filter: &str| {
            let out = dir.join(name);
            let run = tools.ffmpeg().args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=s=640x480:r=24000/1001:d=6,{filter}")]).args(["-f", "lavfi", "-i", "sine=d=6", "-c:v", "libx264", "-preset", "ultrafast", "-crf", "12", "-flags", "+ilme+ildct", "-c:a", "aac"]).arg(&out).status();
            assert!(run.is_ok_and(|s| s.success()), "{name}");
            Media::probe(&tools, &out).unwrap()
        };
        let tv = make("tv.mkv", "scale=640:360,pad=640:480:0:60,telecine=pattern=23,setparams=field_mode=tff");
        let found = look(&tools, &tv, &gpu.filters);
        assert_eq!(found, Found { bars: Some(Area { x: 0, y: 60, w: 640, h: 360 }), film: true });
        let plain = make("plain.mkv", "fps=30000/1001");
        assert_eq!(look(&tools, &plain, &gpu.filters), Found::default());

        let o = Offer::new(&tv, &gpu, None).unwrap();
        assert_eq!(o.engine, Engine::Cpu);
        let work = dir.join("work");
        let settings = Settings { tools: &tools, work_dir: &work };
        let c = Choices { repair: Repair { bars: found.bars, film: true, steady: true, noise: Noise::Light }, ..o.recommended };
        let p = o.plan(&c, dir.join("done.mkv")).unwrap();
        let copy = run(&settings, &p, &Cancel::default(), &mut |_| {}).unwrap();
        let v = &copy.media.video;
        assert_eq!((v.width, v.height, v.frame_rate.as_str(), copy.media.audio.len()), (640, 360, "24000/1001", 1));
        // A second try finds it; when it is no longer needed it goes.
        let at = std::fs::metadata(&copy.media.path).unwrap().modified().unwrap();
        drop(copy);
        let copy = run(&settings, &p, &Cancel::default(), &mut |_| {}).unwrap();
        assert_eq!(std::fs::metadata(&copy.media.path).unwrap().modified().unwrap(), at);
        let folder = copy.media.path.parent().unwrap().to_path_buf();
        copy.finish();
        assert!(!folder.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
