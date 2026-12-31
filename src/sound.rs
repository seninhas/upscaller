//! Better sound: less hiss and hum, clearer speech, and an even loudness.
//!
//! Without any of it a video's sound is copied as it is. With it every track is measured first
//! ([`measure`]): how loud its noise is, whether the mains hum in it, and how loud it is as a
//! whole. The filters are then set to that. The result has to be compressed again, so formats
//! that hold more than channels, such as Dolby Atmos, lose that ([`losses`]).
//!
//! Everything here is FFmpeg's own, on the processor, and none of it needs a GPL build.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::job::{Cancel, Progress};
use crate::media::Audio;
use crate::options::Plan;
use crate::tools::Tools;

/// What to do with a video's sound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    /// Takes out hiss, and hum from the mains.
    pub hiss: bool,
    /// Brings voices forward.
    pub speech: bool,
    /// The same loudness for every video, with less between its quiet and loud parts.
    pub loudness: bool,
}

impl Sound {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// In a few words, e.g. "less hiss, even loudness".
    pub fn describe(&self) -> String {
        [(self.hiss, "less hiss"), (self.speech, "clearer speech"), (self.loudness, "even loudness")].into_iter().filter_map(|(on, what)| on.then_some(what)).collect::<Vec<_>>().join(", ")
    }
}

/// How loud a video is to be, in LUFS: comfortable on a phone as on a TV, and with room for loud
/// moments.
pub const LOUDNESS: f64 = -16.0;
/// Sound is worked on, and stored, at this rate: what video uses.
const RATE: u32 = 48_000;

/// What was measured of one track.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Track {
    /// How loud its noise is, in dB below the loudest there can be. None: there is none to hear.
    pub noise: Option<f64>,
    /// The mains it hums with, in Hz.
    pub hum: Option<u32>,
    /// What `loudnorm` measured after the other filters; None for silence.
    pub loud: Option<Loud>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loud {
    pub i: f64,
    pub tp: f64,
    pub lra: f64,
    pub thresh: f64,
    pub offset: f64,
    /// What is still missing after `loudnorm`, in dB: it stays below the target rather than
    /// letting single loud moments through.
    pub more: f64,
}

impl Track {
    /// The filters before the loudness is set.
    fn cleaning(&self, sound: &Sound, channels: u32) -> Vec<String> {
        let mut f = Vec::new();
        if sound.hiss {
            if let Some(hum) = self.hum {
                f.extend((1..=4).map(|n| format!("bandreject=f={}:width_type=q:w=20", hum * n)));
            }
            if let Some(noise) = self.noise {
                // `afftdn` gives everything back 25 ms late, at every sample rate, and doesn't
                // say so: lips would be ahead of the voice.
                let late = RATE / 40;
                f.push(format!("aresample={RATE}"));
                f.push(format!("afftdn=nr=20:nf={noise:.0}"));
                f.push(format!("atrim=start_sample={late}"));
                f.push(format!("asetpts=PTS-{late}"));
            }
        }
        if sound.speech {
            f.push("highpass=f=80".into());
            // Films have their voices in the centre.
            let centre = if channels > 2 { ":c=FC" } else { "" };
            f.push(format!("equalizer=f=250:width_type=o:w=1.5:g=-2{centre}"));
            f.push(format!("equalizer=f=3000:width_type=o:w=2:g=4{centre}"));
            f.push("acompressor=threshold=-24dB:ratio=2.5:attack=20:release=250:makeup=1.6".into());
        }
        f
    }

    /// The whole chain for a track; None when nothing is done to it.
    fn filter(&self, sound: &Sound, channels: u32) -> Option<String> {
        let mut f = self.cleaning(sound, channels);
        if sound.loudness
            && let Some(l) = self.loud
        {
            f.push(format!(
                "{}:measured_I={:.2}:measured_TP={:.2}:measured_LRA={:.2}:measured_thresh={:.2}:offset={:.2}:linear=true",
                loudnorm(),
                l.i,
                l.tp,
                l.lra,
                l.thresh,
                l.offset
            ));
            // It works at four times the rate, and gives that back.
            f.push(format!("aresample={RATE}"));
            if l.more.abs() >= 0.2 {
                f.push(format!("volume={:.2}dB", l.more));
                f.push("alimiter=limit=0.84:attack=5:release=50:level=false:latency=true".into());
            }
        }
        (!f.is_empty()).then(|| f.join(","))
    }
}

fn loudnorm() -> String {
    format!("loudnorm=I={LOUDNESS}:TP=-1.5:LRA=11")
}

impl Plan {
    /// The filters for audio track `i`. Before it was measured, those that need no measuring.
    pub(crate) fn sound_filter(&self, i: usize) -> Option<String> {
        let sound = &self.choices.sound;
        if sound.is_none() {
            return None;
        }
        self.sounds.get(i).copied().unwrap_or_default().filter(sound, self.media.audio.get(i)?.channels)
    }
}

/// What better sound costs these tracks, in plain words.
pub fn losses(sound: &Sound, tracks: &[Audio]) -> Vec<String> {
    if sound.is_none() || tracks.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["The sound is changed, so it is compressed again (AAC).".to_string()];
    let has = |names: &[&str]| tracks.iter().any(|a| names.contains(&a.codec.as_str()));
    let spatial = match (has(&["truehd", "eac3"]), has(&["dts"])) {
        (true, true) => Some("Dolby Atmos and DTS:X"),
        (true, false) => Some("Dolby Atmos"),
        (false, true) => Some("DTS:X"),
        (false, false) => None,
    };
    out.extend(spatial.map(|s| format!("If it has {s}, the sound from above is lost; its other channels stay.")));
    out
}

/// Rough time to measure the sound. Measured on this PC: `loudnorm` goes through a stereo track at
/// about 75 times its speed, and that is done twice.
pub fn time(plan: &Plan) -> Duration {
    if plan.choices.sound.is_none() {
        return Duration::ZERO;
    }
    let seconds = plan.trimmed_duration().unwrap_or(0.0) * plan.media.audio.iter().map(|a| f64::from(a.channels.max(2)) / 2.0).sum::<f64>();
    Duration::from_secs_f64(if plan.choices.sound.loudness { seconds / 37.0 } else { 0.0 } + if plan.choices.sound.hiss { 2.0 } else { 0.0 })
}

/// Listens to every track of the video, as far as `plan`'s sound settings need it.
pub fn measure(tools: &Tools, plan: &Plan, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Vec<Track>> {
    let sound = &plan.choices.sound;
    let tracks = plan.media.audio.len();
    if sound.is_none() || !(sound.hiss || sound.loudness) {
        return Ok(vec![Track::default(); tracks]);
    }
    let mut out = Vec::new();
    for i in 0..tracks {
        cancel.check()?;
        let part = |done: f32| Progress { stage: "Listening to the sound".into(), fraction: Some((i as f32 + done) / tracks as f32), ..Progress::default() };
        report(part(0.0));
        let mut track = if sound.hiss { listen(tools, plan, i, cancel)? } else { Track::default() };
        if sound.loudness {
            let channels = plan.media.audio[i].channels;
            track.loud = loudness(tools, plan, i, track.cleaning(sound, channels), cancel, &mut |f| report(part(f * 0.5)))?;
            // Once more through all of it, to hear what it comes to.
            if let Some(all) = track.loud.and_then(|_| track.filter(sound, channels)) {
                let comes_to = loudness(tools, plan, i, vec![all], cancel, &mut |f| report(part(0.5 + f * 0.5)))?;
                if let (Some(l), Some(got)) = (&mut track.loud, comes_to) {
                    l.more = (LOUDNESS - got.i).clamp(-6.0, 6.0);
                }
            }
        }
        tracing::info!(track = i, ?track, "measured");
        out.push(track);
    }
    Ok(out)
}

/// FFmpeg reading `seconds` of the video from `at` on, on the clock of its trim.
fn reading(tools: &Tools, plan: &Plan, at: f64, seconds: Option<f64>) -> std::process::Command {
    let start = plan.choices.trim_start.unwrap_or(0.0).max(0.0) + at;
    let left = plan.trimmed_duration().map(|d| (d - at).max(0.0));
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-nostats"]);
    if start > 0.0 {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    // Without a trim at the end the file's own end is the better one.
    if let Some(t) = seconds.or(left.filter(|_| plan.choices.trim_end.is_some())) {
        cmd.args(["-t", &format!("{t:.3}")]);
    }
    cmd.arg("-i").arg(&plan.input);
    cmd
}

/// How long one piece is that noise is looked for in, and how many there are at most.
const PIECE_SECONDS: f64 = 4.0;
const PIECES: u32 = 24;

/// Finds the noise and the hum of a track in pieces from all over it.
fn listen(tools: &Tools, plan: &Plan, i: usize, cancel: &Cancel) -> Result<Track> {
    let channels = plan.media.audio[i].channels.max(1) as usize;
    let length = plan.trimmed_duration().unwrap_or(PIECE_SECONDS);
    let n = ((length / PIECE_SECONDS).ceil() as u32).clamp(1, PIECES);
    let starts: Vec<f64> = (0..n).map(|k| (length - PIECE_SECONDS).max(0.0) * f64::from(k) / f64::from((n - 1).max(1))).collect();
    let mut windows = Vec::new();
    for some in starts.chunks(4) {
        cancel.check()?;
        let read: Vec<Result<Vec<f32>>> = std::thread::scope(|s| {
            let running: Vec<_> = some.iter().map(|&at| s.spawn(move || samples(tools, plan, i, at))).collect();
            running.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("listening failed")))).collect()
        });
        for piece in read {
            windows.extend(Window::all(&piece?, channels));
        }
    }
    let hum = hum(&windows);
    Ok(Track { noise: noise(&windows, hum), hum, loud: None })
}

fn samples(tools: &Tools, plan: &Plan, i: usize, at: f64) -> Result<Vec<f32>> {
    let mut cmd = reading(tools, plan, at, Some(PIECE_SECONDS));
    cmd.args(["-map", &format!("0:a:{i}"), "-ar", &RATE.to_string(), "-f", "f32le", "pipe:1"]);
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("could not start FFmpeg")?;
    let mut raw = Vec::new();
    child.stdout.take().context("FFmpeg's output")?.read_to_end(&mut raw)?;
    child.wait()?;
    Ok(raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect())
}

/// Half a second of one channel: how strong it is, and how strong at and beside the tones that
/// mains hum is made of.
struct Window {
    power: f64,
    /// The power of the steps from one sample to the next: as much as the sound itself, or more,
    /// in hiss; next to nothing in voices and music.
    steps: f64,
    /// At 50 Hz and 60 Hz: the power of the first four multiples, and of what is next to them.
    mains: [(f64, f64); 2],
}

const MAINS: [u32; 2] = [50, 60];

impl Window {
    fn all(samples: &[f32], channels: usize) -> Vec<Window> {
        let long = RATE as usize / 2;
        let mut out = Vec::new();
        for c in 0..channels {
            let one: Vec<f64> = samples.iter().skip(c).step_by(channels).map(|&v| f64::from(v)).collect();
            out.extend(one.chunks_exact(long).map(Window::of));
        }
        out
    }

    fn of(x: &[f64]) -> Window {
        let power = x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64;
        let steps = x.windows(2).map(|p| (p[1] - p[0]).powi(2)).sum::<f64>() / x.len() as f64;
        // Lower rates hold those tones as well, and are quicker to go through.
        let low: Vec<f64> = x.as_chunks::<24>().0.iter().map(|c| c.iter().sum::<f64>() / 24.0).collect();
        let mains = MAINS.map(|m| {
            (1..=4).map(|n| f64::from(m * n)).fold((0.0, 0.0), |(on, beside), f| {
                (on + tone(&low, f), beside + (tone(&low, f - 8.0) + tone(&low, f + 8.0)) / 2.0)
            })
        });
        Window { power, steps, mains }
    }
}

/// The power of one tone in `x`, which has 2,000 samples a second.
fn tone(x: &[f64], f: f64) -> f64 {
    let w = std::f64::consts::TAU * f / f64::from(RATE / 24);
    let n = x.len() as f64;
    // A window without sharp ends keeps the loud tones out of the others.
    let (re, im) = x.iter().enumerate().fold((0.0, 0.0), |(re, im), (k, v)| {
        let v = v * (1.0 - (std::f64::consts::TAU * k as f64 / n).cos());
        (re + v * (w * k as f64).cos(), im - v * (w * k as f64).sin())
    });
    2.0 * (re * re + im * im) / (n * n)
}

fn db(power: f64) -> f64 {
    10.0 * power.max(1e-12).log10()
}

/// Quieter than this there is nothing to hear.
const SILENT: f64 = -75.0;

/// The windows that aren't silent, from quiet to loud.
fn heard(windows: &[Window]) -> Vec<&Window> {
    let mut w: Vec<&Window> = windows.iter().filter(|w| db(w.power) > SILENT).collect();
    w.sort_by(|a, b| a.power.total_cmp(&b.power));
    w
}

/// The mains frequency, when the quiet quarter hums with it.
fn hum(windows: &[Window]) -> Option<u32> {
    let heard = heard(windows);
    let quiet = &heard[..heard.len().div_ceil(4)];
    let over = |k: usize| {
        let mut o: Vec<f64> = quiet.iter().map(|w| db(w.mains[k].0) - db(w.mains[k].1)).collect();
        o.sort_by(f64::total_cmp);
        let loud = quiet.iter().map(|w| w.mains[k].0).sum::<f64>() / quiet.len().max(1) as f64;
        // A bass plays such notes too, but not in most of the quiet moments.
        if db(loud) > SILENT { o.get(o.len() / 4).copied().unwrap_or(0.0) } else { 0.0 }
    };
    let (fifty, sixty) = (over(0), over(1));
    let (which, by) = if fifty >= sixty { (MAINS[0], fifty) } else { (MAINS[1], sixty) };
    (by > 12.0).then_some(which)
}

/// How loud the noise is: what the quietest moments are, without the hum. Where even those aren't
/// hiss, as in music that never stops, it is taken as far below the loud parts, so that it leaves
/// the music.
fn noise(windows: &[Window], hum: Option<u32>) -> Option<f64> {
    let at = MAINS.iter().position(|m| Some(*m) == hum);
    let rest = |w: &Window| w.power - at.map_or(0.0, |k| w.mains[k].0).min(w.power * 0.999);
    let mut levels: Vec<(f64, bool)> = windows.iter().filter(|w| db(w.power) > SILENT).map(|w| (db(rest(w)), w.steps > 0.25 * rest(w))).collect();
    levels.sort_by(|a, b| a.0.total_cmp(&b.0));
    let at = |part: f64| levels.get(((levels.len() as f64 - 1.0) * part).round() as usize).copied();
    let quiet = &levels[..levels.len().div_ceil(10)];
    let hiss = quiet.iter().filter(|(_, hiss)| *hiss).count() * 2 > quiet.len();
    let level = at(0.05)?.0.min(at(0.9)?.0 - if hiss { 4.0 } else { 15.0 });
    (level > SILENT).then(|| level.min(-24.0))
}

/// Measures the loudness of a track behind the filters in `chain`.
fn loudness(tools: &Tools, plan: &Plan, i: usize, mut chain: Vec<String>, cancel: &Cancel, done: &mut dyn FnMut(f32)) -> Result<Option<Loud>> {
    chain.push(format!("{}:print_format=json", loudnorm()));
    let mut cmd = reading(tools, plan, 0.0, None);
    cmd.args(["-progress", "pipe:1", "-map", &format!("0:a:{i}"), "-af", &chain.join(","), "-f", "null", "-"]);
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("could not start FFmpeg")?;
    let said = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    let length = plan.trimmed_duration().unwrap_or(0.0);
    if let Some(out) = child.stdout.take() {
        use std::io::BufRead;
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(crate::job::Cancelled.into());
            }
            if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok())
                && length > 0.0
            {
                done((us / 1e6 / length).clamp(0.0, 1.0) as f32);
            }
        }
    }
    let status = child.wait()?;
    let said = said.and_then(|t| t.join().ok()).unwrap_or_default();
    if !status.success() {
        bail!("FFmpeg could not listen to the sound: {}", said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no reason given").trim());
    }
    Ok(parse_loudness(&said))
}

/// The numbers at the end of what `loudnorm` says. Silence is infinitely quiet, which there is
/// nothing to do about.
fn parse_loudness(said: &str) -> Option<Loud> {
    let json = &said[said.rfind('{')?..=said.rfind('}')?];
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let n = |name: &str| v.get(name)?.as_str()?.trim().parse::<f64>().ok().filter(|n| n.is_finite());
    let l = Loud { i: n("input_i")?, tp: n("input_tp")?, lra: n("input_lra")?, thresh: n("input_thresh")?, offset: n("target_offset")?, more: 0.0 };
    // What the filter takes back.
    (l.i > -70.0).then(|| Loud { i: l.i.clamp(-99.0, 0.0), tp: l.tp.clamp(-99.0, 99.0), lra: l.lra.clamp(0.0, 99.0), thresh: l.thresh.clamp(-99.0, 0.0), offset: l.offset.clamp(-99.0, 99.0), more: 0.0 })
}

/// How long a sample is, in seconds.
pub const SAMPLE_SECONDS: f64 = 10.0;

/// The first track's sound from `at` on, as it is and as it will be, as two files in `folder`.
/// The measuring looks a few minutes around it, so the finished video can differ a little.
pub fn sample(tools: &Tools, plan: &Plan, at: f64, folder: &Path, cancel: &Cancel) -> Result<(PathBuf, PathBuf)> {
    if plan.media.audio.is_empty() {
        bail!("this video has no sound");
    }
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let (first, last) = (plan.choices.trim_start.unwrap_or(0.0).max(0.0), plan.choices.trim_end.or(plan.media.duration).unwrap_or(f64::MAX));
    let at = at.min(last - SAMPLE_SECONDS).max(first);
    let mut around = plan.clone();
    around.media.audio.truncate(1);
    let from = (at - 90.0).max(first);
    (around.choices.trim_start, around.choices.trim_end) = (Some(from), Some((from + 190.0).min(last)));
    around.sounds = measure(tools, &around, cancel, &mut |_| {})?;
    let write = |name: &str, filter: Option<String>| -> Result<PathBuf> {
        cancel.check()?;
        let out = folder.join(name);
        // From a little before, as the filters need to hear the noise first.
        let lead = (at - from).min(3.0);
        let cut = format!("atrim=start={lead:.3}:duration={SAMPLE_SECONDS},asetpts=PTS-STARTPTS");
        let mut cmd = reading(tools, &around, at - from - lead, Some(SAMPLE_SECONDS + lead + 1.0));
        cmd.args(["-y", "-map", "0:a:0", "-ac", "2", "-af", &filter.into_iter().chain([cut]).collect::<Vec<_>>().join(","), "-ar", &RATE.to_string()]).arg(&out);
        let ran = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("could not start FFmpeg")?;
        if !ran.status.success() {
            bail!("FFmpeg could not make the sample: {}", String::from_utf8_lossy(&ran.stderr).lines().last().unwrap_or("").trim());
        }
        Ok(out)
    };
    Ok((write("before.wav", None)?, write("after.wav", around.sound_filter(0))?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::tests::{media, rtx};
    use crate::options::{Choices, Codec, Container, Method, Offer};

    const ALL: Sound = Sound { hiss: true, speech: true, loudness: true };

    fn plan(sound: Sound, container: Container, codec: Codec) -> Plan {
        let gpu = crate::gpu::Gpu { editing: vec![Codec::ProRes], ..rtx() };
        let o = Offer::new(&media(1920, 1080), &gpu, None).unwrap();
        o.plan(&Choices { sound, container, codec, method: Method::Fast, ..o.recommended }, PathBuf::from("o")).unwrap()
    }

    #[test]
    fn sound_is_copied_unless_it_is_changed() {
        let args = |p: &Plan| p.fast_args(Path::new("o")).join(" ");
        let as_is = args(&plan(Sound::default(), Container::Mkv, Codec::Hevc));
        assert!(as_is.contains("-c:a copy") && !as_is.contains("aac") && !as_is.contains("filter:a"), "{as_is}");
        let mut p = plan(ALL, Container::Mkv, Codec::Hevc);
        let loud = Some(Loud { i: -30.0, tp: -9.5, lra: 7.0, thresh: -40.0, offset: 0.3, more: 1.5 });
        p.sounds = vec![Track { noise: Some(-44.4), hum: Some(50), loud }, Track::default()];
        let a = args(&p);
        // The first track, with six channels, has its voices in the centre.
        assert!(a.contains("-filter:a:0 bandreject=f=50:width_type=q:w=20,bandreject=f=100:"), "{a}");
        assert!(a.contains("afftdn=nr=20:nf=-44,atrim=start_sample=1200,asetpts=PTS-1200,") && a.contains(":g=4:c=FC,"), "{a}");
        assert!(a.contains("loudnorm=I=-16:TP=-1.5:LRA=11:measured_I=-30.00:") && a.contains("linear=true,aresample=48000,volume=1.50dB,alimiter="), "{a}");
        assert!(a.contains("-c:a:0 aac -b:a:0 640k") && a.contains("-c:a:1 aac -b:a:1 256k"), "{a}");
        // Nothing was found in the second, which leaves the speech.
        let second = a.split("-filter:a:1 ").nth(1).unwrap().split(' ').next().unwrap();
        assert!(second.starts_with("highpass=") && !second.contains("afftdn") && !second.contains("loudnorm") && !second.contains("FC"), "{second}");
        // Editing programs get it uncompressed, from the very start on.
        p = Plan { sounds: p.sounds, ..plan(ALL, Container::Mkv, Codec::ProRes) };
        let a = args(&p);
        assert!(a.contains("-c:a pcm_s24le") && !a.contains("aac") && a.contains("latency=true,aresample=async=1:first_pts=0"), "{a}");
    }

    #[test]
    fn what_better_sound_costs_is_said() {
        let track = |codec: &str| Audio { codec: codec.into(), channels: 8, bit_rate: None, language: None, title: None };
        assert!(losses(&Sound::default(), &[track("truehd")]).is_empty() && losses(&ALL, &[]).is_empty());
        assert_eq!(losses(&ALL, &[track("aac")]).len(), 1);
        assert!(losses(&ALL, &[track("truehd"), track("dts")])[1].contains("Dolby Atmos and DTS:X"));
        assert_eq!(ALL.describe(), "less hiss, clearer speech, even loudness");
    }

    #[test]
    fn a_copy_to_work_from_keeps_the_sound_as_it_is() {
        let mut p = plan(ALL, Container::Mp4, Codec::Hevc);
        p.sounds = vec![Track { noise: Some(-40.0), ..Track::default() }; 2];
        let kept = p.kept_streams().join(" ");
        assert!(kept.contains("-c:a copy") && !kept.contains("afftdn") && !kept.contains("aac"), "{kept}");
    }

    #[test]
    fn noise_and_hum_are_heard() {
        // A made-up voice, half of the time, over hiss at -45 dB and maybe hum.
        let mut seed = 7u32;
        let mut hiss = || {
            let mut sum = 0.0;
            for _ in 0..12 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                sum += f64::from(seed) / f64::from(u32::MAX) - 0.5;
            }
            sum * 10f64.powf(-45.0 / 20.0)
        };
        let mut make = |mains: Option<f64>, voice: bool| -> Vec<f32> {
            (0..RATE * 4)
                .map(|k| {
                    let t = f64::from(k) / f64::from(RATE);
                    let hum = mains.map_or(0.0, |f| 0.012 * (std::f64::consts::TAU * f * t).sin() + 0.006 * (std::f64::consts::TAU * f * 2.0 * t).sin());
                    let voice = if voice && t.fract() > 0.5 { 0.2 * (std::f64::consts::TAU * 220.0 * t).sin() } else { 0.0 };
                    (hiss() + hum + voice) as f32
                })
                .collect()
        };
        for (mains, want) in [(None, None), (Some(50.0), Some(50)), (Some(60.0), Some(60))] {
            let w = Window::all(&make(mains, true), 1);
            assert_eq!(hum(&w), want);
            let level = noise(&w, want).unwrap();
            assert!((level + 45.0).abs() < 1.5, "{mains:?}: {level}");
        }
        // A tone that never stops is no noise, and stays.
        let music: Vec<f32> = (0..RATE * 4).map(|k| (0.1 * (std::f64::consts::TAU * 330.0 * f64::from(k) / f64::from(RATE)).sin()) as f32).collect();
        assert!(noise(&Window::all(&music, 1), None).unwrap() < -37.0);
        assert_eq!((noise(&Window::all(&vec![0.0; RATE as usize * 4], 2), None), hum(&[])), (None, None));
    }

    #[test]
    fn reads_what_loudnorm_measured() {
        let said = "x\n[Parsed_loudnorm_0 @ 1]\n{\n\t\"input_i\" : \"-27.61\",\n\t\"input_tp\" : \"-4.47\",\n\t\"input_lra\" : \"18.06\",\n\t\"input_thresh\" : \"-39.20\",\n\t\"output_i\" : \"-16.58\",\n\t\"target_offset\" : \"0.58\"\n}\nend";
        assert_eq!(parse_loudness(said), Some(Loud { i: -27.61, tp: -4.47, lra: 18.06, thresh: -39.2, offset: 0.58, more: 0.0 }));
        assert_eq!(parse_loudness(&said.replace("-27.61", "-inf")), None);
        assert_eq!(parse_loudness("nothing"), None);
    }

    /// Runs on the processor alone, with the FFmpeg of this PC if there is one.
    #[test]
    fn a_noisy_quiet_track_comes_out_even_and_in_step() {
        let Ok(tools) = Tools::find(&crate::config::Config::default()) else { return };
        let dir = std::env::temp_dir().join(format!("officina-sound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mkv");
        // Bursts of a tone from the third second on, over hiss.
        let sound = "aevalsrc='if(gt(t,3)*lt(mod(t,1),0.5),0.05*sin(2*PI*440*t),0)+0.004*(random(0)-0.5)':d=20:s=44100:c=stereo";
        let made = tools.ffmpeg().args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=s=320x240:r=10:d=20", "-f", "lavfi", "-i", sound, "-c:v", "mpeg4", "-c:a", "flac"]).arg(&input).status();
        assert!(made.unwrap().success());
        let m = crate::media::Media::probe(&tools, &input).unwrap();
        let gpu = crate::gpu::Gpu { software: vec![Codec::H264], ..Default::default() };
        let o = Offer::new(&m, &gpu, None).unwrap();
        let mut p = o.plan(&Choices { sound: ALL, ..o.recommended }, dir.join("o.mkv")).unwrap();
        p.sounds = measure(&tools, &p, &Cancel::default(), &mut |_| {}).unwrap();
        assert!(p.sounds[0].noise.is_some() && p.sounds[0].hum.is_none(), "{:?}", p.sounds);
        let out = dir.join("out.mka");
        let ran = tools.ffmpeg().args(["-v", "error", "-y", "-i"]).arg(&input).args(["-map", "0:a", "-filter:a:0", &p.sound_filter(0).unwrap(), "-c:a", "aac", "-b:a", "256k"]).arg(&out).status();
        assert!(ran.unwrap().success());
        let said = tools.ffmpeg().args(["-hide_banner", "-nostats", "-i"]).arg(&out).args(["-af", "loudnorm=print_format=json", "-f", "null", "-"]).output().unwrap();
        let got = parse_loudness(&String::from_utf8_lossy(&said.stderr)).unwrap();
        assert!((got.i - LOUDNESS).abs() < 1.0, "{got:?}");
        let said = tools.ffmpeg().args(["-hide_banner", "-nostats", "-i"]).arg(&out).args(["-af", "silencedetect=n=-32dB:d=1", "-f", "null", "-"]).output().unwrap();
        let said = String::from_utf8_lossy(&said.stderr).into_owned();
        let starts: f64 = said.split("silence_end: ").nth(1).unwrap().split_whitespace().next().unwrap().parse().unwrap();
        assert!((starts - 3.0).abs() < 0.012, "the first tone is at {starts}");
        let (before, after) = sample(&tools, &p, 9.0, &dir.join("s"), &Cancel::default()).unwrap();
        for f in [before, after] {
            let d = crate::media::Media::probe(&tools, &f);
            assert!(d.is_err() || d.unwrap().duration.is_none_or(|d| (d - SAMPLE_SECONDS).abs() < 0.1));
            assert!(std::fs::metadata(&f).unwrap().len() > 1_900_000);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
