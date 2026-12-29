//! Small copies of finished files: one that plays on any phone or TV, or one that fits under
//! a size limit for sending to someone. The original is never changed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::job::{self, Cancel, Progress, partial_path};
use crate::library::{self, Library, Record};
use crate::media::{Dynamic, Media};
use crate::tools::Tools;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
pub enum Preset {
    /// Plays anywhere: H.264 and AAC in MP4, up to 1080p and 60 fps.
    #[serde(rename = "phone")]
    #[value(name = "phone")]
    Phone,
    #[serde(rename = "25mb")]
    #[value(name = "25mb")]
    Mb25,
    #[serde(rename = "10mb")]
    #[value(name = "10mb")]
    Mb10,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::Phone, Preset::Mb25, Preset::Mb10];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Phone => "For phone and TV",
            Preset::Mb25 => "Under 25 MB",
            Preset::Mb10 => "Under 10 MB",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Preset::Phone => "small",
            Preset::Mb25 => "under 25 MB",
            Preset::Mb10 => "under 10 MB",
        }
    }

    pub fn limit(self) -> Option<u64> {
        match self {
            Preset::Phone => None,
            Preset::Mb25 => Some(25_000_000),
            Preset::Mb10 => Some(10_000_000),
        }
    }
}

/// What a copy will be.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub input: PathBuf,
    pub output: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Bits per second; none: by quality.
    pub video_bps: Option<u64>,
    pub audio_bps: Option<u64>,
    limit: Option<u64>,
    picture: bool,
    hdr: bool,
    dv_profile5: bool,
    interlaced: bool,
    frames: Option<u64>,
}

/// Bits for each pixel of each frame. Under this, H.264 turns to blocks.
const MIN_BITS_PER_PIXEL: f64 = 0.035;
/// A size is chosen that leaves this much, when one does.
const GOOD_BITS_PER_PIXEL: f64 = 0.06;
const SIZES: [u32; 5] = [1080, 720, 540, 480, 360];
/// Left for the container and for the encoder missing its target.
const PAYLOAD: f64 = 0.94;

/// `w` × `h` with the short side at most `short`, in even numbers, never bigger.
fn shrink(w: u32, h: u32, short: u32) -> (u32, u32) {
    let k = (f64::from(short) / f64::from(w.min(h).max(1))).min(1.0);
    let even = |v: u32| ((f64::from(v) * k / 2.0).round() as u32 * 2).max(2);
    (even(w), even(h))
}

pub fn plan(media: &Media, preset: Preset) -> Result<Plan> {
    let v = &media.video;
    let stem = media.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let output = media.path.with_file_name(format!("{stem} ({}).{}", preset.suffix(), if media.is_image() { "jpg" } else { "mp4" }));
    let base = Plan {
        input: media.path.clone(),
        output,
        width: v.width,
        height: v.height,
        fps: v.fps,
        video_bps: None,
        audio_bps: None,
        limit: preset.limit(),
        picture: media.is_image(),
        hdr: media.dynamic() != Dynamic::Sdr,
        dv_profile5: media.is_dv_profile5(),
        interlaced: v.interlaced,
        frames: None,
    };
    if media.is_image() {
        let (width, height) = shrink(v.width, v.height, 1600);
        return Ok(Plan { width, height, ..base });
    }
    let source_fps = if v.fps > 0.0 { v.fps } else { 30.0 };
    let has_audio = !media.audio.is_empty();
    let Some(limit) = preset.limit() else {
        let (width, height) = shrink(v.width, v.height, 1080);
        let fps = source_fps.min(60.0);
        return Ok(Plan { width, height, fps, audio_bps: has_audio.then_some(160_000), frames: media.duration.map(|d| (d * fps) as u64), ..base });
    };
    let seconds = media.duration.filter(|d| *d > 0.0).context("the length of the video is unknown")?;
    let fps = source_fps.min(30.0);
    let total = limit as f64 * 8.0 * PAYLOAD / seconds;
    // Sound takes at most a quarter, down to what still sounds fine for speech.
    let audio = if has_audio { (total / 4.0).clamp(48_000.0, 128_000.0) } else { 0.0 };
    let video = total - audio;
    let sizes: Vec<(u32, u32)> = SIZES.iter().map(|s| shrink(v.width, v.height, *s)).collect();
    let per_pixel = |(w, h): (u32, u32)| video / (f64::from(w) * f64::from(h) * fps);
    let smallest = *sizes.last().expect("there are sizes");
    if per_pixel(smallest) < MIN_BITS_PER_PIXEL {
        let least = f64::from(smallest.0) * f64::from(smallest.1) * fps * MIN_BITS_PER_PIXEL + if has_audio { 48_000.0 } else { 0.0 };
        let fits = limit as f64 * 8.0 * PAYLOAD / least;
        bail!("{} is too long for a copy under {} MB: it would look bad. Up to about {} fits.", crate::units::duration(seconds), limit / 1_000_000, crate::units::duration(fits));
    }
    let (width, height) = sizes.iter().copied().find(|s| per_pixel(*s) >= GOOD_BITS_PER_PIXEL).unwrap_or(smallest);
    // More than this is wasted on H.264 at these sizes.
    let video = video.min(f64::from(width) * f64::from(height) * fps * 0.2);
    Ok(Plan { width, height, fps, video_bps: Some(video as u64), audio_bps: has_audio.then_some(audio as u64), frames: Some((seconds * fps) as u64), ..base })
}

impl Plan {
    fn filter_with_placebo(&self, use_placebo: bool) -> Result<String> {
        let mut f = Vec::new();
        if self.interlaced {
            f.push("bwdif=mode=send_frame".to_string());
        }
        f.push(format!("scale={}:{}:flags=lanczos", self.width, self.height));
        if self.picture {
            return Ok(f.join(","));
        }
        if self.dv_profile5 {
            if !use_placebo {
                bail!(
                    "Dolby Vision Profile 5 (IPTPQc2) requires Vulkan libplacebo for SDR tone-mapping and cannot fall back to CPU zscale (FFmpeg error code 3074). Enable a Vulkan GPU driver and an FFmpeg build with libplacebo."
                );
            }
            f.push(crate::ingest::HDR_FILTER_PLACEBO_DV5.into());
            f.push(format!("fps={:.3}", self.fps));
            return Ok(f.join(","));
        }
        if self.hdr {
            if use_placebo {
                f.push("libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:color_trc=bt709:format=yuv420p".into());
                f.push(format!("fps={:.3}", self.fps));
                return Ok(f.join(","));
            }
            f.push("zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv".into());
        }
        f.push(format!("fps={:.3}", self.fps));
        f.push("format=yuv420p".into());
        Ok(f.join(","))
    }

    /// FFmpeg's arguments, choosing Vulkan `libplacebo` vs CPU `zscale` for HDR tone-mapping.
    /// Rejects CPU `zscale` fallback for Dolby Vision Profile 5 (`IPTPQc2`).
    pub fn args_with_placebo(&self, nvenc: bool, bps: Option<u64>, use_placebo: bool, out: &Path) -> Result<Vec<String>> {
        let filter = self.filter_with_placebo(use_placebo)?;
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let mut a = s(&["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
        if self.picture {
            a.extend(["-i".into(), self.input.display().to_string(), "-frames:v".into(), "1".into(), "-vf".into(), filter]);
            a.extend(s(&["-q:v", "3", "-pix_fmt", "yuvj420p", "-update", "1"]));
            a.push(out.display().to_string());
            return Ok(a);
        }
        a.extend(s(&["-progress", "pipe:1", "-stats_period", "0.5"]));
        // Avoid CUDA hwaccel when running Vulkan libplacebo so frames transfer cleanly to Vulkan.
        if nvenc && !(use_placebo && (self.hdr || self.dv_profile5)) {
            // Falls back to the CPU by itself for what the card can't decode.
            a.extend(s(&["-hwaccel", "cuda"]));
        }
        a.extend(["-i".into(), self.input.display().to_string()]);
        a.extend(s(&["-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn", "-map_metadata", "-1", "-vf"]));
        a.push(filter);
        let rate = |b: f64| (b as u64).to_string();
        a.extend(if nvenc { s(&["-c:v", "h264_nvenc", "-preset", "p6", "-tune", "hq", "-rc", "vbr", "-multipass", "fullres", "-spatial-aq", "1"]) } else { s(&["-c:v", "libx264", "-preset", "medium"]) });
        match bps {
            Some(b) => a.extend(["-b:v".into(), b.to_string(), "-maxrate".into(), rate(b as f64 * 1.5), "-bufsize".into(), rate(b as f64 * 2.0)]),
            None => {
                a.extend(if nvenc { s(&["-cq", "24", "-b:v", "0"]) } else { s(&["-crf", "21"]) });
                a.extend(s(&["-maxrate", "12M", "-bufsize", "24M"]));
            }
        }
        a.extend(s(&["-profile:v", "high", "-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"]));
        if let Some(b) = self.audio_bps {
            a.extend(["-c:a".into(), "aac".into(), "-b:a".into(), b.to_string(), "-ac".into(), "2".into()]);
        }
        // Playback can start before the whole file has arrived.
        a.extend(s(&["-movflags", "+faststart"]));
        a.push(out.display().to_string());
        Ok(a)
    }

    /// FFmpeg's arguments, with the card's encoder or the CPU's.
    pub fn args(&self, nvenc: bool, bps: Option<u64>, out: &Path) -> Vec<String> {
        self.args_with_placebo(nvenc, bps, self.hdr || self.dv_profile5, out).expect("valid share plan args")
    }
}

/// Makes the copy. It is written as `….partial.mp4` and renamed when complete.
pub fn run(tools: &Tools, plan: &Plan, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    let _awake = keepawake::Builder::default().idle(true).reason("Making a small copy").app_name(crate::APP_NAME).create();
    let partial = partial_path(&plan.output);
    let result = (|| {
        let mut nvenc = true;
        let mut use_placebo = plan.hdr || plan.dv_profile5;
        let mut bps = plan.video_bps;
        for _ in 0..6 {
            let args = plan.args_with_placebo(nvenc, bps, use_placebo, &partial)?;
            match job::ffmpeg(tools.ffmpeg().args(args), "Making a small copy", plan.frames, cancel, report) {
                Ok(()) => {}
                Err(e) if e.is::<job::Cancelled>() => return Err(e),
                Err(e) if use_placebo && !plan.picture => {
                    let lower = format!("{e:#}").to_ascii_lowercase();
                    if lower.contains("libplacebo") || lower.contains("vulkan") || lower.contains("no such filter") {
                        if plan.dv_profile5 {
                            bail!(
                                "Dolby Vision Profile 5 (IPTPQc2) requires Vulkan libplacebo for SDR tone-mapping and cannot fall back to CPU zscale (FFmpeg error code 3074). Enable a Vulkan GPU driver and an FFmpeg build with libplacebo. ({e:#})"
                            );
                        }
                        tracing::info!("small copy: Vulkan libplacebo unavailable, falling back to CPU zscale+hable: {e:#}");
                        use_placebo = false;
                        continue;
                    }
                    if nvenc {
                        tracing::info!("small copy: the card's encoder failed, using the CPU: {e:#}");
                        nvenc = false;
                        continue;
                    }
                    return Err(e);
                }
                Err(e) if nvenc && !plan.picture => {
                    tracing::info!("small copy: the card's encoder failed, using the CPU: {e:#}");
                    nvenc = false;
                    continue;
                }
                Err(e) => return Err(e),
            }
            let size = std::fs::metadata(&partial).context("the copy wasn't written")?.len();
            match (plan.limit, bps) {
                (Some(limit), Some(b)) if size > limit => bps = Some((b as f64 * limit as f64 / size as f64 * 0.95) as u64),
                (Some(limit), None) if size > limit => bail!("the picture is still over {} MB", limit / 1_000_000),
                _ => {
                    std::fs::rename(&partial, &plan.output).with_context(|| format!("renaming {} into place", partial.display()))?;
                    return Ok(plan.output.clone());
                }
            }
        }
        bail!("the copy kept coming out over the limit")
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

/// [`plan`] and [`run`], for a file that hasn't been read yet.
pub fn make(tools: &Tools, input: &Path, preset: Preset, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    run(tools, &plan(&Media::probe(tools, input)?, preset)?, cancel, report)
}

/// A copy a phone asked for, while it is made or after it failed. Finished ones are in the
/// phone's [`Library`].
#[derive(Debug, Clone)]
pub struct Making {
    pub phone: String,
    pub key: String,
    pub copy_of: String,
    pub preset: Preset,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fraction: Option<f32>,
    pub error: Option<String>,
    cancel: Cancel,
}

/// The copies phones asked for, made one at a time. They are light enough for the card to
/// make beside an upscale, so they don't wait for the queue.
#[derive(Default)]
pub struct Copies {
    making: Mutex<Vec<Making>>,
    turn: Mutex<()>,
}

impl Copies {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Making>> {
        self.making.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn of(&self, phone: &str) -> Vec<Making> {
        self.lock().iter().filter(|m| m.phone == phone).cloned().collect()
    }

    pub fn busy(&self) -> bool {
        self.lock().iter().any(|m| m.error.is_none())
    }

    /// Takes a copy off the list, stopping it if it is being made.
    pub fn remove(&self, phone: &str, key: &str) {
        self.lock().retain(|m| {
            let it = m.phone == phone && m.key == key;
            if it {
                m.cancel.cancel();
            }
            !it
        });
    }

    fn update(&self, key: &str, f: impl FnOnce(&mut Making)) {
        if let Some(m) = self.lock().iter_mut().find(|m| m.key == key) {
            f(m);
        }
    }

    /// Starts making a copy of `source` for its phone, or says why it can't be made.
    pub fn start(self: &Arc<Self>, tools: Tools, library: Library, source: &Record, preset: Preset) -> Result<Making> {
        if let Some(m) = self.lock().iter().find(|m| m.phone == source.phone && m.copy_of == source.key && m.preset == preset && m.error.is_none()) {
            return Ok(m.clone());
        }
        let plan = plan(&Media::probe(&tools, &source.file)?, preset)?;
        let m = Making {
            phone: source.phone.clone(),
            key: library::new_key(),
            copy_of: source.key.clone(),
            preset,
            name: plan.output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            width: plan.width,
            height: plan.height,
            fraction: None,
            error: None,
            cancel: Cancel::default(),
        };
        {
            let mut making = self.lock();
            making.retain(|o| !(o.phone == m.phone && o.copy_of == m.copy_of && o.preset == preset));
            making.push(m.clone());
        }
        let (me, job, source) = (Arc::clone(self), m.clone(), source.clone());
        std::thread::Builder::new().name("upscaler-copy".into()).spawn(move || {
            let _turn = me.turn.lock().unwrap_or_else(|e| e.into_inner());
            let result = run(&tools, &plan, &job.cancel, &mut |p| me.update(&job.key, |m| m.fraction = p.fraction));
            let result = result.and_then(|file| {
                library.add(Record {
                    phone: job.phone.clone(),
                    key: job.key.clone(),
                    name: job.name.clone(),
                    link: None,
                    bytes: std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0),
                    file,
                    kind: source.kind,
                    width: Some(plan.width),
                    height: Some(plan.height),
                    seconds: source.seconds,
                    finished_unix_ms: library::now_unix_ms(),
                    copy_of: Some(job.copy_of.clone()),
                    preset: Some(preset),
                })
            });
            match result {
                Ok(()) => me.lock().retain(|m| m.key != job.key),
                Err(e) => me.update(&job.key, |m| m.error = Some(format!("{e:#}"))),
            }
        })?;
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(w: u32, h: u32, fps: &str, seconds: f64) -> Media {
        let json = format!(
            r#"{{"streams":[{{"index":0,"codec_type":"video","codec_name":"av1","width":{w},"height":{h},"pix_fmt":"yuv420p","r_frame_rate":"{fps}","avg_frame_rate":"{fps}"}},{{"index":1,"codec_type":"audio","codec_name":"opus","channels":2,"sample_rate":"48000"}}],"format":{{"format_long_name":"Matroska / WebM","duration":"{seconds}","size":"1000"}}}}"#
        );
        let mut m = Media::parse(json.as_bytes()).unwrap();
        m.path = PathBuf::from("D:/v/clip.mkv");
        m
    }

    #[test]
    fn a_phone_copy_is_at_most_1080p_and_never_bigger() {
        let p = plan(&media(3840, 2160, "60/1", 60.0), Preset::Phone).unwrap();
        assert_eq!((p.width, p.height, p.video_bps), (1920, 1080, None));
        assert_eq!(p.output, PathBuf::from("D:/v/clip (small).mp4"));
        let p = plan(&media(720, 1280, "120/1", 60.0), Preset::Phone).unwrap();
        assert_eq!((p.width, p.height, p.fps), (720, 1280, 60.0));
    }

    #[test]
    fn a_size_limit_picks_the_size_that_still_looks_good() {
        let fit = |s, preset| plan(&media(3840, 2160, "60/1", s), preset);
        assert_eq!(fit(10.0, Preset::Mb25).unwrap().height, 1080);
        assert_eq!(fit(90.0, Preset::Mb25).unwrap().height, 720);
        assert_eq!(fit(80.0, Preset::Mb10).unwrap().height, 480);
        for s in [5.0, 30.0, 100.0, 200.0] {
            let p = fit(s, Preset::Mb25).unwrap();
            assert!((p.video_bps.unwrap() + p.audio_bps.unwrap()) as f64 * s / 8.0 < 25e6, "{s} s");
        }
        let why = fit(3600.0, Preset::Mb10).unwrap_err().to_string();
        assert!(why.contains("too long") && why.contains("10 MB"), "{why}");
    }

    #[test]
    fn dv_profile5_share_copy_uses_libplacebo_and_blocks_zscale_while_hdr10_keeps_fallback() {
        let mut dv5 = media(3840, 2160, "24000/1001", 30.0);
        dv5.video.dv_profile = Some(5);
        let p_dv5 = plan(&dv5, Preset::Mb25).unwrap();
        let dv5_args = p_dv5.args(true, p_dv5.video_bps, Path::new("out.mp4")).join(" ");
        assert!(dv5_args.contains(crate::ingest::HDR_FILTER_PLACEBO_DV5), "{dv5_args}");
        assert!(!dv5_args.contains("zscale"), "{dv5_args}");
        assert!(p_dv5.args_with_placebo(false, p_dv5.video_bps, false, Path::new("out.mp4")).is_err());

        // HDR10 keeps libplacebo primary AND zscale+hable fallback.
        let mut hdr10 = media(3840, 2160, "24000/1001", 30.0);
        hdr10.video.color.transfer = Some("smpte2084".into());
        let p_hdr10 = plan(&hdr10, Preset::Mb10).unwrap();
        let placebo = p_hdr10.args_with_placebo(true, p_hdr10.video_bps, true, Path::new("out.mp4")).unwrap().join(" ");
        assert!(placebo.contains("libplacebo=tonemapping=bt.2390"), "{placebo}");
        let zscale = p_hdr10.args_with_placebo(false, p_hdr10.video_bps, false, Path::new("out.mp4")).unwrap().join(" ");
        assert!(zscale.contains("zscale=t=linear:npl=100") && zscale.contains("tonemap=hable"), "{zscale}");
    }
}
