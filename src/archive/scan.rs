//! Filling the index: listing the chosen folders, looking at what is new, and listening to it.
//!
//! This runs in a program of its own with low priority, started by the window, so that it is
//! never in the way. It waits while Officina or Cubiculum work.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::index::{Entry, Found, Index, Seen, seconds};
use super::sight::{Eyes, Look, PICTURE, SIDE};
use super::{Private, Settings, sight, speech, twins};
use crate::job::{Cancel, Cancelled};
use crate::media::{IMAGE_EXTENSIONS, Media, VIDEO_EXTENSIONS};
use crate::preview;
use crate::tools::Tools;

/// Seconds between two looks at a video.
const EVERY: f64 = 4.0;
/// Looks at one video at most; longer ones are looked at less often.
const LOOKS: f64 = 1500.0;
/// A moment that looks like the one before adds nothing.
const SAME: f32 = 0.97;

/// What the indexer says, a line of JSON at a time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum News {
    Listing,
    Looking { done: usize, of: usize },
    Listening { done: usize, of: usize },
    Comparing,
    /// Another program of the ecosystem is working.
    Waiting,
    /// A folder that isn't there, such as one on a drive that is unplugged.
    Missing(PathBuf),
    /// A model that has to be downloaded first.
    NeedsModels,
    Problem(String),
    Done,
}

/// Reads the pictures and videos in `root`, and the folders in it that couldn't be read.
fn list(root: &Path, private: &Private, cancel: &Cancel) -> Result<(Vec<Found>, Vec<PathBuf>)> {
    let (mut found, mut unread) = (Vec::new(), Vec::new());
    let mut folders = vec![root.to_path_buf()];
    while let Some(dir) = folders.pop() {
        cancel.check()?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if dir == root => return Err(e).with_context(|| format!("reading {}", dir.display())),
            Err(_) => {
                unread.push(dir);
                continue;
            }
        };
        for e in entries {
            let Ok(e) = e else {
                unread.push(dir.clone());
                break;
            };
            let path = e.path();
            // Links could lead in circles, or out of the chosen folder.
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_symlink() || private.has(&path) {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if !wanted(&meta, kind.is_dir()) {
                continue;
            }
            if kind.is_dir() {
                folders.push(path);
                continue;
            }
            let has = |list: &[&str]| path.extension().is_some_and(|x| list.iter().any(|l| x.eq_ignore_ascii_case(l)));
            let video = has(VIDEO_EXTENSIONS);
            if !video && !has(IMAGE_EXTENSIONS) {
                continue;
            }
            // A name that isn't text couldn't be found again.
            if let Some(path) = path.to_str() {
                found.push(Found { path: path.into(), size: meta.len(), modified: meta.modified().map_or(0, seconds), video });
            }
        }
    }
    Ok((found, unread))
}

/// Not hidden or part of Windows, and not only in the cloud: reading that would download it.
#[cfg(windows)]
fn wanted(meta: &std::fs::Metadata, dir: bool) -> bool {
    use std::os::windows::fs::MetadataExt;
    wanted_attributes(meta.file_attributes(), dir)
}

#[cfg(not(windows))]
fn wanted(_: &std::fs::Metadata, _: bool) -> bool {
    true
}

#[cfg_attr(not(windows), allow(dead_code))]
fn wanted_attributes(a: u32, dir: bool) -> bool {
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_READ: u32 = 0x40_0000;
    a & (HIDDEN | SYSTEM) == 0 && (dir || a & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_READ) == 0)
}

/// Every few seconds of a video, as rgb24 squares with their seconds. Only looks at the frames
/// that are stored whole, which is much faster, unless there are too few of them.
fn moments(tools: &Tools, media: &Media, cancel: &Cancel) -> Result<Vec<(f64, Vec<u8>)>> {
    let long = media.duration.unwrap_or(0.0);
    let every = EVERY.max(long / LOOKS);
    let quick = frames(tools, media, every, true, cancel)?;
    if quick.len() as f64 >= long / (every * 6.0) && !quick.is_empty() {
        return Ok(quick);
    }
    let all = frames(tools, media, every, false, cancel)?;
    Ok(if all.len() > quick.len() { all } else { quick })
}

fn frames(tools: &Tools, media: &Media, every: f64, whole_only: bool, cancel: &Cancel) -> Result<Vec<(f64, Vec<u8>)>> {
    let mut cmd = tools.ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "info"]);
    if whole_only {
        cmd.args(["-skip_frame", "nokey"]);
    }
    cmd.args(["-threads", "2", "-i"]).arg(&media.path);
    let vf = format!("select='isnan(prev_selected_t)+gte(t-prev_selected_t\\,{every:.3})',showinfo=checksum=0,{},format=rgb24", preview::screen_filter(media, SIDE, SIDE));
    cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &vf, "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"]);
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("starting FFmpeg")?;
    let err = child.stderr.take().context("FFmpeg's messages")?;
    let times = std::thread::spawn(move || {
        let (mut times, mut last) = (Vec::new(), String::new());
        for line in BufReader::new(err).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line).trim().to_string();
            match line.split_once("pts_time:").filter(|_| line.contains("showinfo")) {
                Some((_, t)) => times.push(t.split_whitespace().next().and_then(|t| t.parse::<f64>().ok()).unwrap_or(0.0).max(0.0)),
                None if !line.is_empty() => last = line,
                None => {}
            }
        }
        (times, last)
    });
    let mut out = child.stdout.take().context("FFmpeg's output")?;
    let mut pictures = Vec::new();
    loop {
        let mut p = vec![0u8; PICTURE];
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Cancelled.into());
        }
        if out.read_exact(&mut p).is_err() {
            break;
        }
        pictures.push(p);
    }
    drop(out);
    let status = child.wait().context("waiting for FFmpeg")?;
    let (times, last) = times.join().unwrap_or_default();
    // Damage at the end doesn't matter when there is something to look at.
    if pictures.is_empty() && !status.success() {
        bail!("{last}");
    }
    Ok(times.into_iter().zip(pictures).collect())
}

/// What is needed of a file before the model looks at it.
struct Opened {
    media: Media,
    pictures: Vec<(f64, Vec<u8>)>,
}

fn open(tools: &Tools, e: &Entry, cancel: &Cancel) -> Result<Opened> {
    let media = Media::probe(tools, &e.path)?;
    let pictures = if media.is_image() { vec![(0.0, preview::square(tools, &media, SIDE)?)] } else { moments(tools, &media, cancel)? };
    if pictures.is_empty() {
        bail!("there is no picture in it");
    }
    Ok(Opened { media, pictures })
}

fn look(eyes: &mut Eyes, o: &Opened) -> Result<Seen> {
    let mut looks: Vec<(f64, Look)> = Vec::new();
    for (at, rgb) in &o.pictures {
        let l = eyes.look(rgb)?.pop().context("the model gave no vector")?;
        if looks.last().is_none_or(|(_, last)| last.like(&l) < SAME) {
            looks.push((*at, l));
        }
    }
    // A video is recognised by its middle: beginnings are often black.
    let middle = &o.pictures[o.pictures.len() / 2].1;
    let v = &o.media.video;
    Ok(Seen { width: v.width, height: v.height, seconds: o.media.duration.unwrap_or(0.0), sound: !o.media.is_image() && !o.media.audio.is_empty(), print: twins::print(middle), looks })
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get())
}

/// Waits while another program of the ecosystem works. It looks at most every two seconds.
struct Courtesy {
    looked: Mutex<Option<Instant>>,
    busy: fn() -> bool,
}

impl Courtesy {
    fn wait(&self, cancel: &Cancel, tell: &dyn Fn(News)) -> Result<()> {
        cancel.check()?;
        let mut looked = self.looked.lock().unwrap_or_else(|e| e.into_inner());
        if looked.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return Ok(());
        }
        let mut told = false;
        while (self.busy)() {
            if !told {
                tell(News::Waiting);
                told = true;
            }
            for _ in 0..20 {
                cancel.check()?;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        *looked = Some(Instant::now());
        Ok(())
    }
}

/// What every step of one round needs.
#[derive(Clone, Copy)]
struct Round<'a> {
    tools: &'a Tools,
    private: &'a Private,
    /// The models folder from `officina.toml`, if one is set.
    models: &'a Path,
    courtesy: &'a Courtesy,
    cancel: &'a Cancel,
    tell: &'a (dyn Fn(News) + Sync),
}

/// The first line of FFmpeg's messages, without the names of its parts.
pub fn plain(why: &str) -> String {
    let line = why.lines().next().unwrap_or_default();
    match (line.find('['), line.rfind(" @ "), line.rfind("] ")) {
        (Some(from), Some(at), Some(to)) if from < at && at < to => format!("{}{}", &line[..from], &line[to + 2..]),
        _ => line.into(),
    }
}

/// The file is gone, or its drive is: that says nothing about the file.
fn is_there(e: &Entry) -> bool {
    e.path.is_file()
}

fn look_at_all(ix: &mut Index, round: &Round) -> Result<()> {
    let Round { tools, private, models, courtesy, cancel, tell } = *round;
    let todo: Vec<Entry> = ix.to_look()?.into_iter().filter(|e| !private.has(&e.path)).collect();
    if todo.is_empty() {
        return Ok(());
    }
    let Some([eyes, ..]) = sight::installed(models) else {
        tell(News::NeedsModels);
        return Ok(());
    };
    let of = todo.len();
    tell(News::Looking { done: 0, of });
    let mut eyes = Eyes::open(&eyes, (cores() / 4).clamp(1, 4))?;
    let next = AtomicUsize::new(0);
    let (todo, next) = (&todo, &next);
    std::thread::scope(|s| {
        let (tx, rx) = sync_channel::<(usize, Result<Opened>)>(4);
        for _ in 0..(cores() / 4).clamp(1, 4) {
            let tx = tx.clone();
            s.spawn(move || {
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    let Some(e) = todo.get(n) else { break };
                    if courtesy.wait(cancel, tell).is_err() || tx.send((n, open(tools, e, cancel))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let mut told = Instant::now();
        for (done, (n, opened)) in rx.iter().enumerate() {
            let e = &todo[n];
            match opened.and_then(|o| look(&mut eyes, &o)) {
                Ok(seen) => ix.looked(e, &seen)?,
                Err(err) if err.is::<Cancelled>() => return Err(err),
                Err(err) if is_there(e) => ix.failed(e, &plain(&format!("{err:#}")))?,
                Err(_) => {}
            }
            if told.elapsed() > Duration::from_millis(300) || done + 1 == of {
                told = Instant::now();
                tell(News::Looking { done: done + 1, of });
            }
        }
        cancel.check()
    })
}

fn listen_to_all(index: &Path, ix: &Index, round: &Round) -> Result<()> {
    let Round { tools, private, models, courtesy, cancel, tell } = *round;
    let todo: Vec<(Entry, f64)> = ix.to_hear()?.into_iter().filter(|(e, _)| !private.has(&e.path)).collect();
    if todo.is_empty() {
        return Ok(());
    }
    let Some(files) = speech::installed(models) else {
        tell(News::NeedsModels);
        return Ok(());
    };
    if !speech::possible(tools) {
        bail!("This FFmpeg can't write down what is said. Officina's SETTINGS has one that can.");
    }
    let of = todo.len();
    tell(News::Listening { done: 0, of });
    // Each one takes about 1 GB of memory.
    let by_memory = (crate::vram::available_ram_mb() / 3000) as usize;
    let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let one = || -> Result<()> {
        let mut ix = Index::open(index)?;
        while let Some((e, from)) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
            let mut from = *from;
            loop {
                courtesy.wait(cancel, tell)?;
                match speech::listen(tools, &files, &e.path, from, cancel) {
                    Ok(said) => {
                        let to = from + speech::PIECE;
                        let all = to >= e.seconds;
                        ix.heard(e, &said, to, all)?;
                        if all {
                            break;
                        }
                        from = to;
                    }
                    Err(err) if err.is::<Cancelled>() => return Err(err),
                    // It can still be found by what is in it.
                    Err(err) => {
                        if is_there(e) {
                            tracing::warn!("could not listen to a file: {err:#}");
                            ix.heard(e, &[], e.seconds + speech::PIECE, true)?;
                        }
                        break;
                    }
                }
            }
            tell(News::Listening { done: done.fetch_add(1, Ordering::Relaxed) + 1, of });
        }
        Ok(())
    };
    std::thread::scope(|s| {
        let all: Vec<_> = (0..(cores() / 6).clamp(1, 3).min(by_memory.max(1))).map(|_| s.spawn(one)).collect();
        all.into_iter().map(|t| t.join().unwrap_or_else(|_| bail!("listening stopped unexpectedly"))).collect::<Result<Vec<()>>>().map(drop)
    })
}

fn compare(ix: &Index, round: &Round) -> Result<()> {
    let Round { courtesy, cancel, tell, .. } = *round;
    let todo = ix.to_hash()?;
    if !todo.is_empty() {
        tell(News::Comparing);
    }
    for e in todo {
        courtesy.wait(cancel, tell)?;
        match crate::ffmpeg::checksum(&e.path, cancel) {
            Ok(h) => ix.hashed(&e, h.as_bytes())?,
            Err(err) if err.is::<Cancelled>() => return Err(err),
            Err(err) => tracing::debug!("no checksum of a file: {err:#}"),
        }
    }
    Ok(())
}

/// Brings the index up to date once. Only one program does this at a time; another one that
/// tries has nothing to do.
pub fn run(settings: &Settings, private: &Private, models: &Path, index: &Path, tools: &Tools, cancel: &Cancel, tell: &(dyn Fn(News) + Sync)) -> Result<()> {
    let courtesy = Courtesy { looked: Mutex::new(None), busy: crate::vram::is_busy };
    rounds(settings, index, &Round { tools, private, models, courtesy: &courtesy, cancel, tell })
}

fn rounds(settings: &Settings, index: &Path, round: &Round) -> Result<()> {
    let Round { private, cancel, tell, .. } = *round;
    let mut ix = Index::open(index)?;
    let lock = std::fs::File::options().create(true).truncate(false).write(true).open(index.with_extension("lock"))?;
    if lock.try_lock().is_err() {
        tell(News::Done);
        return Ok(());
    }
    tell(News::Listing);
    ix.keep_only(&settings.folders, &|p| private.has(p))?;
    for root in &settings.folders {
        match list(root, private, cancel) {
            Ok((found, unread)) => ix.take(root, &found, &unread)?,
            Err(e) if e.is::<Cancelled>() => return Err(e),
            // What is known about it stays, for when it is back.
            Err(_) => tell(News::Missing(root.clone())),
        }
    }
    look_at_all(&mut ix, round)?;
    compare(&ix, round)?;
    if settings.speech {
        listen_to_all(index, &ix, round)?;
    }
    tell(News::Done);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::index::tests::temp;
    use super::*;

    #[test]
    fn lists_media_and_leaves_out_what_is_private_or_elsewhere() {
        let dir = temp("list");
        let make = |p: &str| {
            let f = dir.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        };
        for p in ["a.JPG", "b/c.mkv", "b/notes.txt", "Cubiculum/Private/no.png", "Cubiculum/yes.png"] {
            make(p);
        }
        let private = Private { folders: vec![dir.join("Cubiculum").join("Private")], files: Default::default() };
        let (mut found, unread) = list(&dir, &private, &Cancel::default()).unwrap();
        found.sort_by(|a, b| a.path.cmp(&b.path));
        let names: Vec<String> = found.iter().map(|f| Path::new(&f.path).strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!((names, unread.len()), (vec!["Cubiculum/yes.png".to_string(), "a.JPG".into(), "b/c.mkv".into()], 0));
        assert!(found[2].video && !found[1].video && found[1].size == 1 && found[1].modified > 1_600_000_000);
        assert!(list(&dir.join("gone"), &private, &Cancel::default()).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reasons_are_readable() {
        assert_eq!(plain("FFmpeg could not read a frame: [mjpeg @ 00000184a84aa000] No JPEG data found in image\n[vf#0:0 @ 0184] more"), "FFmpeg could not read a frame: No JPEG data found in image");
        assert_eq!(plain("there is no picture in it"), "there is no picture in it");
    }

    #[test]
    fn files_that_are_only_in_the_cloud_are_not_downloaded() {
        assert!(wanted_attributes(0x20, false));
        // A folder in OneDrive is fine; a file in it that isn't on this PC is not.
        assert!(wanted_attributes(0x10 | 0x400, true) && wanted_attributes(0x20 | 0x400, false));
        assert!(!wanted_attributes(0x20 | 0x400 | 0x40_0000, false) && !wanted_attributes(0x1000, false));
        assert!(!wanted_attributes(0x12, true) && !wanted_attributes(0x24, false));
    }

    #[test]
    fn a_drive_that_is_gone_keeps_its_entries() {
        let dir = temp("gone");
        let index = dir.join("i.db");
        let root = dir.join("drive");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.jpg"), "not a picture").unwrap();
        let settings = Settings { folders: vec![root.clone()], speech: false, ..Default::default() };
        let news = Mutex::new(Vec::new());
        let go = || {
            news.lock().unwrap().clear();
            let courtesy = Courtesy { looked: Mutex::new(None), busy: || false };
            let round = Round { tools: &Tools::none(), private: &Private::default(), models: Path::new(""), courtesy: &courtesy, cancel: &Cancel::default(), tell: &|n| news.lock().unwrap().push(n) };
            rounds(&settings, &index, &round).unwrap();
        };
        go();
        std::fs::rename(&root, dir.join("unplugged")).unwrap();
        go();
        assert_eq!(*news.lock().unwrap().iter().find(|n| matches!(n, News::Missing(_))).unwrap(), News::Missing(root.clone()));
        assert_eq!(Index::open(&index).unwrap().counts().unwrap().files, 1);
        std::fs::rename(dir.join("unplugged"), &root).unwrap();
        std::fs::remove_file(root.join("a.jpg")).unwrap();
        go();
        assert_eq!(Index::open(&index).unwrap().counts().unwrap().files, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Processor only. The models in UPSCALER_TEST_MODELS under their own names, pictures in
    /// UPSCALER_TEST_PICTURES, a recording in UPSCALER_TEST_SPEECH (and UPSCALER_RELEASE).
    #[test]
    #[ignore = "needs FFmpeg, the models and test files; run with --ignored"]
    fn a_folder_can_be_searched_after_one_round() {
        use super::super::find::{By, Finder, Query};
        let var = |n: &str| PathBuf::from(std::env::var_os(n).unwrap_or_else(|| panic!("{n} isn't set")));
        let release = var("UPSCALER_RELEASE");
        let tools = Tools::find(&crate::config::Config { ffmpeg: release.join("ffmpeg.exe"), ffprobe: release.join("ffprobe.exe"), ..Default::default() }).unwrap();
        let dir = temp("round");
        let (models, root) = (dir.join("models"), dir.join("Bilder & más"));
        std::fs::create_dir_all(&models).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        for (from, to) in [("vision_fp16.onnx", sight::EYES), ("text_int8.onnx", sight::TEXT), ("tokenizer.json", sight::WORDS), ("whisper.bin", speech::LISTENER), ("vad.bin", speech::PAUSES)] {
            std::fs::hard_link(var("UPSCALER_TEST_MODELS").join(from), models.join(to.file)).unwrap();
        }
        let ffmpeg = |a: &[&str]| assert!(tools.ffmpeg().current_dir(&root).args(["-v", "error", "-y"]).args(a).status().unwrap().success(), "{a:?}");
        let picture = |n: &str| var("UPSCALER_TEST_PICTURES").join(n).display().to_string();
        let (fox, castle, cactus) = (picture("69702510.jpg"), picture("castle_germany.jpg"), picture("cactus.jpg"));
        // A film of three pictures, eight seconds each, with the recording.
        let speech = var("UPSCALER_TEST_SPEECH").display().to_string();
        let same = "scale=640:480,setsar=1,fps=25,format=yuv420p";
        ffmpeg(&[
            "-loop", "1", "-t", "8", "-i", &castle, "-loop", "1", "-t", "8", "-i", &fox, "-loop", "1", "-t", "8", "-i", &cactus, "-i", &speech,
            "-filter_complex", &format!("[0]{same}[a];[1]{same}[b];[2]{same}[c];[a][b][c]concat=n=3[v]"), "-map", "[v]", "-map", "3:a", "-g", "50", "-shortest", "film.mp4",
        ]);
        ffmpeg(&["-i", &fox, "a.png"]);
        std::fs::copy(root.join("a.png"), root.join("the same.png")).unwrap();
        ffmpeg(&["-i", &fox, "-vf", "scale=300:-2", "smaller.webp"]);
        ffmpeg(&["-i", &castle, "house.jpg"]);
        ffmpeg(&["-i", &picture("75270303.jpg"), "cake.jpg"]);
        std::fs::write(root.join("broken.jpg"), "no picture").unwrap();
        let index = dir.join("i.db");
        let news = Mutex::new(Vec::new());
        let settings = Settings { folders: vec![root.clone()], speech: true, ..Default::default() };
        let since = Instant::now();
        run(&settings, &Private::default(), &models, &index, &tools, &Cancel::default(), &|n| news.lock().unwrap().push(n)).unwrap();
        println!("one round took {:.1?}", since.elapsed());
        println!("{:?}", news.lock().unwrap());
        assert_eq!(news.lock().unwrap().last(), Some(&News::Done));

        let mut f = Finder::open(&index, &models, || Ok(Private::default())).unwrap();
        let c = f.index().counts().unwrap();
        assert_eq!((c.files, c.looked, c.sound, c.heard, c.problems), (7, 6, 1, 1, 1));
        assert!(f.index().problems().unwrap()[0].0.ends_with("broken.jpg"));
        let q = |text: &str, by| Query { text: text.into(), by, ..Default::default() };
        let name = |h: &super::super::find::Hit| h.entry.path.file_name().unwrap().to_string_lossy().into_owned();
        let hits = f.find(&q("a fox in the snow", By::Look)).unwrap();
        println!("{:#?}", hits.iter().map(|h| (name(h), h.at, h.fits)).collect::<Vec<_>>());
        let film = hits.iter().find(|h| h.entry.video).expect("the film");
        assert!((8.0..16.0).contains(&film.at), "{}", film.at);
        assert!(hits.len() == 4 && !hits.iter().any(|h| ["house.jpg", "cake.jpg"].contains(&name(h).as_str())), "nothing that doesn't fit");
        assert_eq!(name(&f.find(&q("Geburtstagstorte", By::Look)).unwrap()[0]), "cake.jpg");
        let said = f.find(&q("lighthouse 1872", By::Speech)).unwrap();
        assert!(name(&said[0]) == "film.mp4" && (4.0..18.0).contains(&said[0].at), "{said:?}");
        let twins: Vec<(bool, usize)> = f.twins().unwrap().iter().map(|t| (t.exact, t.files.len())).collect();
        assert_eq!(twins, [(true, 2), (false, 3)]);
        // Nothing to do the second time.
        news.lock().unwrap().clear();
        run(&settings, &Private::default(), &models, &index, &tools, &Cancel::default(), &|n| news.lock().unwrap().push(n)).unwrap();
        assert_eq!(*news.lock().unwrap(), [News::Listing, News::Done]);
        drop(f);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
