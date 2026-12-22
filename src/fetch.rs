//! Videos from the web: a link in, a video file in the download folder out, which then goes
//! through the app like any other file.
//!
//! Two routes, by link (see `docs/web-download.md`):
//! - A direct link to a video file or stream (`.mp4`, `.m3u8`, …): FFmpeg copies it, without
//!   re-encoding. Nothing else is needed.
//! - Anything else (a page on YouTube, Vimeo, …): yt-dlp, which knows thousands of sites. It
//!   needs Deno for YouTube. Sites change often to stop downloaders, and yt-dlp is fixed within
//!   days, so an old yt-dlp is the usual reason a download fails: [`update_ytdlp`].
//!
//! Some videos are shown only to signed-in viewers (on X, posts marked sensitive). For those,
//! yt-dlp can use the sign-in from a browser on this PC ([`Browser`]): it reads that site's
//! cookies from the browser's profile and sends them only to the site.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::job::{Cancel, Cancelled, Progress};
use crate::tools::{self, Tools};

/// Where yt-dlp comes from.
pub const YTDLP_DOWNLOAD: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest";
/// Where Deno comes from.
pub const DENO_DOWNLOAD: &str = "https://github.com/denoland/deno/releases/latest";

/// A browser whose sign-ins yt-dlp can use (`--cookies-from-browser`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Browser {
    Firefox,
    Edge,
    Chrome,
    Brave,
}

impl Browser {
    pub const ALL: [Browser; 4] = [Browser::Firefox, Browser::Edge, Browser::Chrome, Browser::Brave];

    pub fn label(self) -> &'static str {
        match self {
            Browser::Firefox => "Firefox",
            Browser::Edge => "Edge",
            Browser::Chrome => "Chrome",
            Browser::Brave => "Brave",
        }
    }

    /// yt-dlp's name for it.
    pub fn ytdlp_name(self) -> &'static str {
        match self {
            Browser::Firefox => "firefox",
            Browser::Edge => "edge",
            Browser::Chrome => "chrome",
            Browser::Brave => "brave",
        }
    }

    /// From a name as typed in `upscaler.toml` or on the command line.
    pub fn parse(name: &str) -> Option<Browser> {
        Browser::ALL.into_iter().find(|b| b.ytdlp_name().eq_ignore_ascii_case(name.trim()))
    }

    /// The browsers with a profile on this PC, Firefox first (the one yt-dlp reads most
    /// reliably: Chromium browsers lock their cookies while open and encrypt them).
    pub fn installed() -> Vec<Browser> {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
        Browser::ALL
            .into_iter()
            .filter(|b| {
                let (base, rest) = match b {
                    Browser::Firefox => (&roaming, r"Mozilla\Firefox\Profiles"),
                    Browser::Edge => (&local, r"Microsoft\Edge\User Data"),
                    Browser::Chrome => (&local, r"Google\Chrome\User Data"),
                    Browser::Brave => (&local, r"BraveSoftware\Brave-Browser\User Data"),
                };
                base.as_ref().is_some_and(|d| d.join(rest).is_dir())
            })
            .collect()
    }
}

/// File endings of links FFmpeg can read by itself.
const DIRECT: &[&str] = &["mp4", "m4v", "mkv", "webm", "mov", "avi", "wmv", "flv", "ts", "m2ts", "mts", "mpg", "mpeg", "m3u8", "mpd"];

/// `text` is a web link (one, with nothing around it).
pub fn is_link(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with("https://") || t.starts_with("http://")) && t.len() > 10 && !t.contains(char::is_whitespace)
}

/// The link points straight at a video file or stream, by its file ending.
/// The file extension at the end of a link's path, lower case ("" for none).
fn link_ext(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let after_host = path.splitn(4, '/').nth(3).unwrap_or("");
    let last = after_host.rsplit('/').next().unwrap_or("");
    last.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default()
}

/// A link straight to a video file or stream, or to a picture: FFmpeg fetches these.
pub fn is_direct(url: &str) -> bool {
    let ext = link_ext(url);
    DIRECT.contains(&ext.as_str()) || is_picture_link(url)
}

/// A link straight to a picture file (by its extension).
pub fn is_picture_link(url: &str) -> bool {
    crate::media::IMAGE_EXTENSIONS.contains(&link_ext(url).as_str())
}

/// Default maximum number of videos expanded from a single playlist link.
pub const MAX_PLAYLIST_ENTRIES: usize = 50;

/// Whether `url` looks like a playlist/collection page (YouTube `?list=`, `/playlist`,
/// Vimeo `/showcase` or `/album`, SoundCloud `/sets`, Twitch `/collections`, etc.).
pub fn is_playlist_link(url: &str) -> bool {
    if !is_link(url) || is_direct(url) {
        return false;
    }
    let lower = url.trim().to_ascii_lowercase();
    let before_frag = lower.split('#').next().unwrap_or("");
    let (path_part, query) = before_frag.split_once('?').unwrap_or((before_frag, ""));
    if query.split('&').any(|p| p.strip_prefix("list=").is_some_and(|v| !v.is_empty())) {
        return true;
    }
    let after_host = path_part.splitn(4, '/').nth(3).unwrap_or("");
    after_host.split('/').any(|seg| matches!(seg, "playlist" | "playlists" | "sets" | "album" | "showcase" | "collections"))
}

/// The folder downloads go to: `download_dir` from the settings, else "Downloaded" in the
/// user's Videos folder.
pub fn download_dir(config: &Config) -> PathBuf {
    if !config.download_dir.as_os_str().is_empty() {
        return config.download_dir.clone();
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    home.join("Videos").join("Downloaded")
}

/// Why `url` can't be fetched on this PC, if it can't.
pub fn why_not(tools: &Tools, url: &str) -> Option<String> {
    if !is_link(url) {
        return Some("That is not a web link.".into());
    }
    if !is_direct(url) && tools.ytdlp.is_none() {
        return Some(format!(
            "Links to web pages need yt-dlp. Put yt-dlp.exe (from {YTDLP_DOWNLOAD}), and for YouTube deno.exe (from {DENO_DOWNLOAD}), next to this app. Direct links to video files and pictures work without it."
        ));
    }
    None
}

/// Downloads `url` into `dir` and returns the finished file. `report` gets progress; the
/// stage text names the video once its title is known. `sign_in` lets yt-dlp use that
/// browser's sign-in to the site.
pub fn download(tools: &Tools, url: &str, dir: &Path, sign_in: Option<&SignIn>, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    if let Some(why) = why_not(tools, url) {
        bail!("{why}");
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    if is_picture_link(url) {
        direct_picture(tools, url.trim(), dir, cancel, report)
    } else if is_direct(url) {
        direct(tools, url.trim(), dir, cancel, report)
    } else {
        site(tools, url.trim(), dir, sign_in, cancel, report)
    }
}

// ---------------------------------------------------------------------------------------------
// yt-dlp

/// Whose sign-in yt-dlp uses for sites that show a video only to signed-in viewers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    /// Cookies read from this browser's profile.
    Browser(Browser),
    /// A cookies.txt file (Netscape format), exported from a browser with an extension. Works
    /// when Chrome, Edge or Brave won't let their own cookies be read.
    Cookies(PathBuf),
}

impl SignIn {
    pub fn label(&self) -> String {
        match self {
            SignIn::Browser(b) => b.label().to_string(),
            SignIn::Cookies(p) => format!("cookies file {}", p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())),
        }
    }

    /// `sign_in_browser` from upscaler.toml: a browser's name, or the path of a cookies file.
    pub fn parse(text: &str) -> Result<Option<SignIn>> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if let Some(b) = Browser::parse(text) {
            return Ok(Some(SignIn::Browser(b)));
        }
        let path = PathBuf::from(text);
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("txt")) {
            return Ok(Some(SignIn::Cookies(path)));
        }
        bail!("sign_in_browser = \"{text}\" is not one of firefox, edge, chrome, brave, or a cookies .txt file")
    }

    /// Fails if a cookies file isn't there (yt-dlp would quietly make an empty one).
    fn check(sign_in: Option<&SignIn>) -> Result<()> {
        if let Some(SignIn::Cookies(file)) = sign_in
            && !file.is_file()
        {
            bail!("The cookies file {} isn't there. Export it again from your browser, or pick another sign-in.", file.display());
        }
        Ok(())
    }
}

/// The best original: YouTube also offers its own AI-upscaled copies ("-sr" formats, "1080p,
/// AI-upscaled"), which would be upscaling an upscale.
const FORMAT: &str = "bv*[format_id!$=-sr]+ba/b[format_id!$=-sr]";
/// Highest resolution, then frame rate, then bitrate: at the same size the copy with more bits
/// has less compression damage for the upscaler to work around.
const SORT: &str = "res,fps,br";

/// yt-dlp's arguments common to looking up and downloading: sign-in, YouTube's JavaScript
/// runtime and the text encoding.
fn common_args(tools: &Tools, sign_in: Option<&SignIn>) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    match sign_in {
        Some(SignIn::Browser(b)) => a.extend(["--cookies-from-browser".into(), b.ytdlp_name().into()]),
        Some(SignIn::Cookies(file)) => a.extend(["--cookies".into(), file.display().to_string()]),
        None => {}
    }
    if let Some(deno) = &tools.deno {
        a.extend(["--js-runtimes".into(), format!("deno:{}", deno.display())]);
    }
    a.extend(["--ffmpeg-location".into(), tools.ffmpeg.display().to_string()]);
    // Through a pipe yt-dlp would print in the console's code page, which can't hold titles
    // such as "𝐉𝐃" or emoji: the printed path would not be the file's.
    a.extend(["--encoding".into(), "utf-8".into()]);
    a
}

/// yt-dlp's arguments for `url`.
pub fn ytdlp_args(tools: &Tools, url: &str, dir: &Path, sign_in: Option<&SignIn>) -> Vec<String> {
    let mut a = common_args(tools, sign_in);
    a.extend(
        [
            "--no-playlist",
            "--newline",
            "--no-colors",
            "--no-warnings",
            "--progress",
            // The file's date is when it was downloaded, not when it was uploaded.
            "--no-mtime",
            "-f",
            FORMAT,
            "-S",
            SORT,
            "--merge-output-format",
            "mkv",
        ]
        .map(String::from),
    );
    a.extend(["-P".into(), dir.display().to_string(), "-o".into(), "%(title).150B [%(id)s].%(ext)s".into()]);
    a.extend(["--progress-template".into(), "download:dl %(progress.status)s %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s".into()]);
    a.extend(["--print".into(), "before_dl:info %(width)s %(height)s %(format_id)s %(title)s".into()]);
    a.extend(["--print".into(), "before_dl:id %(id)s".into()]);
    a.extend(["--print".into(), "after_move:done %(filepath)s".into()]);
    a.push("--".into());
    a.push(url.into());
    a
}

/// One line of yt-dlp's output, as asked for by [`ytdlp_args`].
#[derive(Debug, PartialEq)]
pub enum Line {
    /// The chosen copy, before downloading: size, how many streams ("137+251" is two), title.
    Info { width: Option<u32>, height: Option<u32>, streams: usize, title: String },
    /// Progress of the stream being downloaded.
    Bytes { finished: bool, done: u64, total: Option<u64>, speed: Option<f64> },
    /// The video's id on the site, which is in the file name as "[id]".
    Id(String),
    /// The finished file.
    Done(PathBuf),
    Other,
}

pub fn parse_line(line: &str) -> Line {
    let num = |s: Option<&str>| s.and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0);
    if let Some(rest) = line.strip_prefix("info ") {
        let mut it = rest.splitn(4, ' ');
        let width = num(it.next()).map(|v| v as u32);
        let height = num(it.next()).map(|v| v as u32);
        let streams = it.next().map_or(1, |f| f.split('+').count());
        return Line::Info { width, height, streams, title: it.next().unwrap_or("").trim().to_string() };
    }
    if let Some(rest) = line.strip_prefix("dl ") {
        let f: Vec<&str> = rest.split_whitespace().collect();
        let done = num(f.get(1).copied()).unwrap_or(0.0) as u64;
        let total = num(f.get(2).copied()).or(num(f.get(3).copied())).map(|v| v as u64).filter(|&t| t > 0);
        return Line::Bytes { finished: f.first() == Some(&"finished"), done, total, speed: num(f.get(4).copied()) };
    }
    if let Some(id) = line.strip_prefix("id ") {
        return Line::Id(id.trim().to_string());
    }
    if let Some(path) = line.strip_prefix("done ") {
        return Line::Done(PathBuf::from(path.trim()));
    }
    Line::Other
}

/// A clearer message for what yt-dlp said when it failed, given the browser whose sign-in
/// was used (if any).
pub fn explain_error(stderr: &str, sign_in: Option<&SignIn>) -> String {
    let error = stderr.lines().rev().find(|l| l.starts_with("ERROR:")).map(|l| l.trim_start_matches("ERROR:").trim()).unwrap_or_else(|| stderr.trim());
    let lower = error.to_lowercase();
    let cookie_trouble = lower.contains("cookie") || lower.contains("dpapi") || lower.contains("decrypt");
    if let (Some(SignIn::Cookies(file)), true) = (sign_in, cookie_trouble) {
        return format!("Couldn't use the cookies file {}: export it again from your browser (Netscape cookies.txt format) while signed in to the site. ({error})", file.display());
    }
    if let (Some(SignIn::Browser(b)), true) = (sign_in, cookie_trouble) {
        let b = *b;
        let hint = match b {
            Browser::Firefox => "Close Firefox and try again.".to_string(),
            _ => format!("{} keeps its sign-ins locked while it is open, and newer versions encrypt them so that other programs can't read them. Close {} completely and try again, or sign in to the site in Firefox and use that.", b.label(), b.label()),
        };
        return format!("Couldn't read the sign-in from {}. {hint} ({error})", b.label());
    }
    // X answers a guest with an empty post when its video is shown only to signed-in
    // viewers (posts marked sensitive), and says the same for deleted videos.
    let x_hidden = lower.contains("[twitter]") && (lower.contains("no video could be found") || lower.contains("is unavailable"));
    let needs_sign_in = x_hidden || lower.contains("sign in") || lower.contains("login") || lower.contains("log in") || lower.contains("members-only") || lower.contains("private video") || lower.contains("age-restricted") || lower.contains("nsfw");
    if needs_sign_in {
        let what = if x_hidden { "X shows this video only to signed-in viewers, or it was deleted." } else { "This video needs a sign-in." };
        return match sign_in {
            None => format!("{what} If it plays for you in your browser, pick that browser (or a cookies file) under \"Use my sign-in from\" and try again (command line: sign_in_browser in upscaler.toml). ({error})"),
            Some(s) => format!("{what} The sign-in from {} didn't get it either: check that you are signed in to the site there, and that the video still plays. ({error})", s.label()),
        };
    }
    if lower.contains("drm") {
        format!("This video is copy-protected (DRM) and can't be downloaded. ({error})")
    } else if lower.contains("unsupported url") {
        format!("No video was found at that link. ({error})")
    } else {
        format!("yt-dlp could not download it: {error}. If this keeps happening, update yt-dlp.")
    }
}

/// What a link holds, as yt-dlp sees it, for the copy a download would get.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkInfo {
    pub site: String,
    pub title: String,
    pub seconds: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    /// Bytes, exact or yt-dlp's estimate.
    pub size: Option<u64>,
}

/// Looks up a web page's video with yt-dlp, without downloading it.
pub fn link_info(tools: &Tools, url: &str, sign_in: Option<&SignIn>) -> Result<LinkInfo> {
    let ytdlp = tools.ytdlp.as_ref().context("yt-dlp is not installed")?;
    SignIn::check(sign_in)?;
    let mut a = common_args(tools, sign_in);
    a.extend(["-J", "--no-playlist", "--no-warnings", "-f", FORMAT, "-S", SORT, "--"].map(String::from));
    a.push(url.trim().into());
    let out = tools::command(ytdlp).args(a).env("PYTHONIOENCODING", "utf-8").output().with_context(|| format!("starting {}", ytdlp.display()))?;
    if !out.status.success() {
        bail!("{}", explain_error(&String::from_utf8_lossy(&out.stderr), sign_in));
    }
    parse_link_info(&String::from_utf8_lossy(&out.stdout))
}

/// Expands a playlist link into up to `max` individual video URLs using `yt-dlp --flat-playlist -J`.
pub fn expand_playlist(tools: &Tools, url: &str, sign_in: Option<&SignIn>, max: usize) -> Result<Vec<String>> {
    if let Some(why) = why_not(tools, url) {
        bail!("{why}");
    }
    if is_direct(url) {
        return Ok(if max == 0 { Vec::new() } else { vec![url.trim().to_string()] });
    }
    let ytdlp = tools.ytdlp.as_ref().context("yt-dlp is not installed")?;
    SignIn::check(sign_in)?;
    let mut a = common_args(tools, sign_in);
    a.extend(["--flat-playlist", "-J", "--no-warnings"].map(String::from));
    if max > 0 {
        a.extend(["--playlist-end".into(), max.to_string()]);
    }
    a.push("--".into());
    a.push(url.trim().into());
    let out = tools::command(ytdlp).args(a).env("PYTHONIOENCODING", "utf-8").output().with_context(|| format!("starting {}", ytdlp.display()))?;
    if !out.status.success() {
        bail!("{}", explain_error(&String::from_utf8_lossy(&out.stderr), sign_in));
    }
    parse_playlist_urls(&String::from_utf8_lossy(&out.stdout), max)
}

/// Extracts up to `max` video URLs from `yt-dlp --flat-playlist -J` JSON output.
pub fn parse_playlist_urls(json: &str, max: usize) -> Result<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(json).context("reading yt-dlp's playlist answer")?;
    if max == 0 {
        return Ok(Vec::new());
    }
    let top_extractor = v.get("extractor_key").and_then(serde_json::Value::as_str).unwrap_or("");
    let extract_url = |entry: &serde_json::Value| -> Option<String> {
        for key in ["webpage_url", "url", "original_url"] {
            if let Some(s) = entry.get(key).and_then(serde_json::Value::as_str).map(str::trim)
                && is_link(s)
            {
                return Some(s.to_string());
            }
        }
        let ie = entry.get("ie_key").and_then(serde_json::Value::as_str).unwrap_or(top_extractor);
        if ie.to_ascii_lowercase().starts_with("youtube") {
            let id = entry
                .get("id")
                .or_else(|| entry.get("url"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains(char::is_whitespace));
            if let Some(id) = id {
                return Some(format!("https://www.youtube.com/watch?v={id}"));
            }
        }
        None
    };

    let mut urls = Vec::new();
    if let Some(entries) = v.get("entries").and_then(serde_json::Value::as_array) {
        for entry in entries {
            if urls.len() >= max {
                break;
            }
            if let Some(u) = extract_url(entry)
                && !urls.contains(&u)
            {
                urls.push(u);
            }
        }
    } else if let Some(u) = extract_url(&v) {
        urls.push(u);
    }
    Ok(urls)
}

/// Reads `yt-dlp -J`: the chosen formats are in `requested_formats` (video and audio apart)
/// or, for a single file, at the top level.
pub fn parse_link_info(json: &str) -> Result<LinkInfo> {
    let v: serde_json::Value = serde_json::from_str(json).context("reading yt-dlp's answer")?;
    let text = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).filter(|s| !s.is_empty() && *s != "none").map(str::to_string);
    let num = |v: &serde_json::Value, k: &str| v.get(k).and_then(serde_json::Value::as_f64);
    let parts: Vec<&serde_json::Value> = v.get("requested_formats").and_then(|r| r.as_array()).map_or_else(|| vec![&v], |r| r.iter().collect());
    let video = parts.iter().find(|p| text(p, "vcodec").is_some()).copied().unwrap_or(&v);
    let audio = parts.iter().find(|p| text(p, "acodec").is_some()).copied();
    let seconds = num(&v, "duration");
    // Streamed formats (HLS) give only a bitrate, in kb/s.
    let size = |p: &serde_json::Value| num(p, "filesize").or_else(|| num(p, "filesize_approx")).or_else(|| Some(num(p, "tbr")? * 1000.0 / 8.0 * seconds?));
    // A part with no size makes the total unknown: half a total would mislead.
    let total: Option<f64> = parts.iter().map(|p| size(p)).sum();
    Ok(LinkInfo {
        site: text(&v, "extractor_key").unwrap_or_default(),
        title: text(&v, "title").unwrap_or_default(),
        seconds,
        width: num(video, "width").map(|w| w as u32),
        height: num(video, "height").map(|h| h as u32),
        fps: num(video, "fps"),
        video_codec: text(video, "vcodec"),
        audio_codec: audio.and_then(|a| text(a, "acodec")),
        size: total.map(|b| b as u64),
    })
}

fn site(tools: &Tools, url: &str, dir: &Path, sign_in: Option<&SignIn>, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    let ytdlp = tools.ytdlp.as_ref().context("yt-dlp is not installed")?;
    SignIn::check(sign_in)?;
    report(stage("Looking up the video", None, None, None));
    let mut child = tools::command(ytdlp)
        .args(ytdlp_args(tools, url, dir, sign_in))
        .env("PYTHONIOENCODING", "utf-8")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", ytdlp.display()))?;
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    let (mut title, mut streams, mut stream, mut file, mut id) = (String::new(), 1usize, 0usize, None, None);
    let mut too_big = None;
    if let Some(out) = child.stdout.take() {
        // Read as bytes: one line that isn't UTF-8 must not end the reading.
        for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches('\r');
            if cancel.is_cancelled() {
                kill_tree(&mut child);
                return Err(Cancelled.into());
            }
            match parse_line(line) {
                Line::Info { width, height, streams: n, title: t } => {
                    (title, streams, stream) = (t, n.max(1), 0);
                    // The app makes 4K at most, so a 4K original is as big as it gets.
                    if let (Some(w), Some(h)) = (width, height)
                        && w.min(h) >= 2160
                    {
                        too_big = Some(format!("“{title}” is already {w} × {h}, as big as the app makes videos, so there's nothing to upscale."));
                        kill_tree(&mut child);
                        break;
                    }
                    report(stage(&format!("Downloading “{title}”"), Some(0.0), None, None));
                }
                Line::Bytes { finished, done, total, speed } => {
                    let part = total.map_or(0.0, |t| (done as f64 / t as f64).min(1.0));
                    let fraction = (((stream as f64) + if finished { 1.0 } else { part }) / streams as f64).min(1.0);
                    let eta = match (total, speed) {
                        (Some(t), Some(s)) if s > 0.0 && t > done => Some(Duration::from_secs_f64((t - done) as f64 / s)),
                        _ => None,
                    };
                    let what = if title.is_empty() { "Downloading".to_string() } else { format!("Downloading “{title}”") };
                    report(stage(&what, Some(fraction as f32), speed, eta));
                    if finished {
                        stream = (stream + 1).min(streams);
                        if stream == streams && streams > 1 {
                            report(stage("Joining picture and sound", Some(1.0), None, None));
                        }
                    }
                }
                Line::Id(i) => id = Some(i),
                Line::Done(path) => file = Some(path),
                Line::Other => {}
            }
        }
    }
    let status = child.wait()?;
    let errors = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    if let Some(why) = too_big {
        bail!("{why}");
    }
    if !status.success() {
        bail!("{}", explain_error(&errors, sign_in));
    }
    match file {
        Some(f) if f.is_file() => Ok(f),
        // The printed path didn't come through as it is on disk: the file is named "… [id].ext".
        _ => match id.as_deref().and_then(|id| find_by_id(dir, id)) {
            Some(f) => Ok(f),
            None => bail!("yt-dlp finished but no video file came out. {}", errors.trim()),
        },
    }
}

/// The newest finished file in `dir` whose name has "[id]" in it.
fn find_by_id(dir: &Path, id: &str) -> Option<PathBuf> {
    let tag = format!("[{id}].");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.contains(&tag) && !name.ends_with(".part") && !name.ends_with(".ytdl") && e.path().is_file()
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

/// yt-dlp's version, if it runs.
pub fn ytdlp_version(tools: &Tools) -> Option<String> {
    let out = tools::command(tools.ytdlp.as_ref()?).arg("--version").stdout(Stdio::piped()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Updates yt-dlp to its latest release (`yt-dlp -U`) and says what happened.
pub fn update_ytdlp(tools: &Tools) -> Result<String> {
    let ytdlp = tools.ytdlp.as_ref().context("yt-dlp is not installed")?;
    let out = tools::command(ytdlp).args(["-U", "--no-colors"]).output().with_context(|| format!("starting {}", ytdlp.display()))?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let last = text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string();
    if !out.status.success() {
        bail!("yt-dlp could not update itself: {last}");
    }
    Ok(last)
}

/// Stops yt-dlp and what it started. The official `yt-dlp.exe` is a small launcher that runs
/// the real program as a second process, which killing the launcher alone leaves running.
fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = tools::command(Path::new("taskkill"))
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------------------------
// Direct links, with FFmpeg

/// A file name for a direct link: its own name ("clip.mp4" → "clip"), or for streams with
/// generic names ("index.m3u8") the site and the folder too, made safe for Windows.
pub fn direct_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let mut parts = path.split('/').filter(|p| !p.is_empty() && !p.ends_with(':'));
    let host = parts.next().unwrap_or("video").trim_start_matches("www.").to_string();
    let segs: Vec<&str> = parts.collect();
    let file = segs.last().copied().unwrap_or("video");
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let generic = ["index", "master", "playlist", "manifest", "stream", "video", "main"].contains(&stem.to_ascii_lowercase().as_str());
    let name = if generic {
        let folder = segs.len().checked_sub(2).and_then(|i| segs.get(i)).copied().unwrap_or("");
        [host.as_str(), folder, stem].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ")
    } else {
        stem.to_string()
    };
    let decoded = name.replace("%20", " ");
    let safe: String = decoded.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let safe = safe.trim().trim_end_matches('.').chars().take(150).collect::<String>();
    if safe.is_empty() { "video".into() } else { safe }
}

fn direct(tools: &Tools, url: &str, dir: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    report(stage("Looking up the video", None, None, None));
    let name = direct_name(url);
    let mut out = dir.join(format!("{name}.mkv"));
    for n in 2.. {
        if !out.exists() {
            break;
        }
        out = dir.join(format!("{name} ({n}).mkv"));
    }
    let partial = out.with_extension("partial.mkv");
    let duration = tools
        .ffprobe()
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", url])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok())
        .filter(|d| *d > 0.0);
    tracing::debug!(?duration, "length of the linked video");
    let title = out.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    // No -map: FFmpeg picks the biggest picture and the best sound, which for a stream with
    // several quality levels is the top one. Copied as they are, not re-encoded.
    let mut child = tools
        .ffmpeg()
        .args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-progress", "pipe:1", "-nostats", "-i", url, "-c", "copy", "-dn"])
        .arg(&partial)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting FFmpeg")?;
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    let started = Instant::now();
    if let Some(stdout) = child.stdout.take() {
        let mut bytes = 0u64;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&partial);
                return Err(Cancelled.into());
            }
            if let Some(v) = line.strip_prefix("total_size=") {
                bytes = v.trim().parse().unwrap_or(bytes);
            } else if let Some(v) = line.strip_prefix("out_time_us=") {
                let seconds = v.trim().parse::<f64>().unwrap_or(0.0) / 1e6;
                let elapsed = started.elapsed().as_secs_f64().max(0.001);
                let fraction = duration.map(|d| (seconds / d).clamp(0.0, 1.0) as f32);
                let eta = duration.filter(|_| seconds > 0.0).map(|d| Duration::from_secs_f64(((d - seconds) * elapsed / seconds).max(0.0)));
                report(stage(&format!("Downloading “{title}”"), fraction, Some(bytes as f64 / elapsed), eta));
            }
        }
    }
    let status = child.wait()?;
    let errors = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    if cancel.is_cancelled() {
        let _ = std::fs::remove_file(&partial);
        return Err(Cancelled.into());
    }
    if !status.success() || !partial.is_file() {
        let _ = std::fs::remove_file(&partial);
        bail!("FFmpeg could not download it: {}", errors.trim());
    }
    std::fs::rename(&partial, &out).with_context(|| format!("renaming {}", partial.display()))?;
    Ok(out)
}

/// The FFmpeg arguments that copy a linked picture to `out` unchanged: one packet of a
/// picture is the whole file, which FFmpeg's image writer stores as it is (checked for PNG,
/// JPEG, WebP, AVIF and GIF: byte for byte the same).
pub fn picture_copy_args(url: &str, ext: &str, out: &Path) -> Vec<String> {
    let muxer = if ext == "avif" { "avif" } else { "image2" };
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-i", url, "-map", "0:v:0", "-c", "copy", "-frames:v", "1", "-f", muxer, "-update", "1"].iter().map(|s| s.to_string()).collect();
    a.push(out.display().to_string());
    a
}

fn direct_picture(tools: &Tools, url: &str, dir: &Path, cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<PathBuf> {
    let ext = link_ext(url);
    let name = direct_name(url);
    let name = if name == "video" { "picture".to_string() } else { name };
    let mut out = dir.join(format!("{name}.{ext}"));
    for n in 2.. {
        if !out.exists() {
            break;
        }
        out = dir.join(format!("{name} ({n}).{ext}"));
    }
    let partial = crate::job::partial_path(&out);
    report(stage(&format!("Downloading “{name}”"), None, None, None));
    let result = tools.ffmpeg().args(picture_copy_args(url, &ext, &partial)).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
    if cancel.is_cancelled() {
        let _ = std::fs::remove_file(&partial);
        return Err(Cancelled.into());
    }
    if !result.status.success() || !partial.is_file() {
        let _ = std::fs::remove_file(&partial);
        bail!("FFmpeg could not download the picture: {}", String::from_utf8_lossy(&result.stderr).trim());
    }
    std::fs::rename(&partial, &out).with_context(|| format!("renaming {}", partial.display()))?;
    Ok(out)
}

/// Progress for a download; `speed` is in bytes per second and goes into the stage text, since
/// [`Progress::speed`] means times real time.
fn stage(what: &str, fraction: Option<f32>, speed: Option<f64>, eta: Option<Duration>) -> Progress {
    let text = match speed.filter(|s| *s > 0.0) {
        Some(s) => format!("{what} · {}/s", crate::units::bytes(s as u64)),
        None => what.to_string(),
    };
    Progress { stage: text, fraction, eta, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_told_apart() {
        assert!(is_link(" https://www.youtube.com/watch?v=YE7VzlLtp-4 "));
        assert!(!is_link("D:\\Videos\\clip.mp4"));
        assert!(!is_link("https://a b"));
        assert!(is_direct("https://example.com/films/clip.MP4?token=1"));
        assert!(is_direct("https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8"));
        assert!(is_direct("https://upload.example.org/photos/Cat.JPG?width=800") && is_picture_link("https://upload.example.org/photos/Cat.JPG?width=800"));
        assert!(!is_picture_link("https://example.com/films/clip.mp4"));
        assert_eq!(
            picture_copy_args("https://e.org/a.avif", "avif", Path::new("a.partial.avif")).join(" "),
            "-hide_banner -nostdin -y -loglevel error -i https://e.org/a.avif -map 0:v:0 -c copy -frames:v 1 -f avif -update 1 a.partial.avif"
        );
        assert!(!is_direct("https://www.youtube.com/watch?v=YE7VzlLtp-4"));
        assert!(!is_direct("https://vimeo.com/1084537"));
        // A site whose name ends like a file type is still a page.
        assert!(!is_direct("https://example.ts/"));
    }

    #[test]
    fn direct_links_get_readable_names() {
        assert_eq!(direct_name("https://example.com/films/Big%20Buck%20Bunny.mp4?x=1"), "Big Buck Bunny");
        assert_eq!(direct_name("https://cdn.example.com/show/ep1/index.m3u8"), "cdn.example.com ep1 index");
        assert_eq!(direct_name("https://www.example.com/a:b*c.mp4"), "a_b_c");
    }

    #[test]
    fn ytdlp_lines_are_read() {
        assert_eq!(
            parse_line("info 1280 720 232+258 Big Buck Bunny"),
            Line::Info { width: Some(1280), height: Some(720), streams: 2, title: "Big Buck Bunny".into() }
        );
        assert_eq!(parse_line("info NA NA 18 Song"), Line::Info { width: None, height: None, streams: 1, title: "Song".into() });
        // HLS formats have no exact size, only an estimate.
        assert_eq!(
            parse_line("dl downloading 16644768 NA 72091890.0 10953488.78"),
            Line::Bytes { finished: false, done: 16644768, total: Some(72091890), speed: Some(10953488.78) }
        );
        assert_eq!(parse_line("dl finished 28921366 28921366 NA NA"), Line::Bytes { finished: true, done: 28921366, total: Some(28921366), speed: None });
        assert_eq!(parse_line(r"done C:\Videos\Downloaded\Big Buck Bunny [YE7VzlLtp-4].mkv"), Line::Done(PathBuf::from(r"C:\Videos\Downloaded\Big Buck Bunny [YE7VzlLtp-4].mkv")));
        assert_eq!(parse_line("[youtube] Extracting URL"), Line::Other);
    }

    fn test_tools() -> Tools {
        Tools {
            ffmpeg: PathBuf::from(r"C:\app\ffmpeg.exe"),
            ffprobe: PathBuf::from(r"C:\app\ffprobe.exe"),
            realesrgan: None,
            tensorrt_rtx: None,
            x4plus: None,
            span2x: None,
            ai: None,
            ytdlp: Some(PathBuf::from(r"C:\app\yt-dlp.exe")),
            deno: Some(PathBuf::from(r"C:\app\deno.exe")),
        }
    }

    #[test]
    fn ytdlp_skips_youtubes_own_upscales_and_gets_the_best_original() {
        let tools = test_tools();
        let a = ytdlp_args(&tools, "https://www.youtube.com/watch?v=x", Path::new(r"D:\dl"), None);
        assert!(!a.iter().any(|v| v == "--cookies-from-browser"), "no sign-in unless asked");
        let after = |flag: &str| a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str());
        assert_eq!(after("-f"), Some("bv*[format_id!$=-sr]+ba/b[format_id!$=-sr]"));
        assert_eq!(after("-S"), Some("res,fps,br"));
        assert_eq!(after("--js-runtimes"), Some(r"deno:C:\app\deno.exe"));
        assert_eq!(after("--ffmpeg-location"), Some(r"C:\app\ffmpeg.exe"));
        assert!(a.contains(&"--no-playlist".to_string()));
        // The link comes last, after "--", so a link can never be read as an option.
        assert_eq!(&a[a.len() - 2..], ["--", "https://www.youtube.com/watch?v=x"]);
    }

    #[test]
    fn ytdlp_errors_are_explained() {
        assert!(explain_error("ERROR: [youtube] x: Sign in to confirm your age", None).starts_with("This video needs a sign-in. If it plays"));
        assert!(explain_error("ERROR: Unsupported URL: https://example.com", None).starts_with("No video was found"));
        assert!(explain_error("WARNING: a\nERROR: HTTP Error 403: Forbidden", None).contains("update yt-dlp"));
        // X's answer to a guest for a post whose video is for signed-in viewers only.
        let x = "ERROR: [twitter] 2131775495369072921: No video could be found in this tweet";
        assert!(explain_error(x, None).starts_with("X shows this video only to signed-in viewers") && explain_error(x, None).contains("Use my sign-in from"));
        assert!(explain_error("ERROR: [twitter] 1: Video #1 is unavailable", None).starts_with("X shows"));
        assert!(explain_error(x, Some(&SignIn::Browser(Browser::Firefox))).contains("The sign-in from Firefox didn't get it either"));
        let locked = "ERROR: Could not copy Chrome cookie database. See  https://github.com/yt-dlp/yt-dlp/issues/7271";
        assert!(explain_error(locked, Some(&SignIn::Browser(Browser::Edge))).starts_with("Couldn't read the sign-in from Edge. Edge keeps"));
    }

    #[test]
    fn a_file_is_found_by_its_id_when_the_printed_path_is_off() {
        let dir = std::env::temp_dir().join(format!("upscaler-find-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("𝐉𝐃 clip ✨ [1866].mp4"), b"x").unwrap();
        std::fs::write(dir.join("other [1866].mp4.part"), b"x").unwrap();
        std::fs::write(dir.join("other [99].mp4"), b"x").unwrap();
        assert_eq!(find_by_id(&dir, "1866").unwrap().file_name().unwrap().to_string_lossy(), "𝐉𝐃 clip ✨ [1866].mp4");
        assert!(find_by_id(&dir, "5").is_none());
        assert_eq!(parse_line("id 1866"), Line::Id("1866".into()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_browser_sign_in_is_passed_to_ytdlp() {
        let tools = test_tools();
        let a = ytdlp_args(&tools, "https://x.com/a/status/1", Path::new(r"D:\dl"), Some(&SignIn::Browser(Browser::Edge)));
        assert_eq!(a[..2], ["--cookies-from-browser", "edge"]);
        assert_eq!(Browser::parse(" Firefox "), Some(Browser::Firefox));
        assert_eq!(Browser::parse("safari"), None);
    }

    #[test]
    fn link_info_reads_the_chosen_formats() {
        let json = r#"{"extractor_key":"Youtube","title":"A film","duration":596.5,
            "requested_formats":[
              {"format_id":"401","vcodec":"av01.0.12M.08","acodec":"none","width":3840,"height":2160,"fps":30,"filesize":400000000},
              {"format_id":"251","vcodec":"none","acodec":"opus","filesize_approx":9000000}]}"#;
        let i = parse_link_info(json).unwrap();
        assert_eq!((i.site.as_str(), i.title.as_str()), ("Youtube", "A film"));
        assert_eq!((i.width, i.height, i.fps), (Some(3840), Some(2160), Some(30.0)));
        assert_eq!((i.video_codec.as_deref(), i.audio_codec.as_deref()), (Some("av01.0.12M.08"), Some("opus")));
        assert_eq!(i.size, Some(409_000_000));
        // One file with both, and no size given.
        let one = parse_link_info(r#"{"title":"B","vcodec":"h264","acodec":"aac","width":1280,"height":720}"#).unwrap();
        assert_eq!((one.height, one.audio_codec.as_deref(), one.size), (Some(720), Some("aac"), None));
        // A streamed part has only a bitrate (kb/s): 8000 kb/s for 100 s is 100 MB.
        let hls = parse_link_info(r#"{"duration":100,"filesize_approx":1000000,"requested_formats":[
              {"vcodec":"vp9","acodec":"none","tbr":8000},{"vcodec":"none","acodec":"aac","filesize":1000000}]}"#).unwrap();
        assert_eq!(hls.size, Some(101_000_000));
        // With neither, no size, rather than the audio's alone.
        let unknown = parse_link_info(r#"{"filesize_approx":1000000,"requested_formats":[
              {"vcodec":"vp9","acodec":"none"},{"vcodec":"none","acodec":"aac","filesize":1000000}]}"#).unwrap();
        assert_eq!(unknown.size, None);
    }

    #[test]
    fn a_cookies_file_is_passed_to_ytdlp() {
        let tools = test_tools();
        let file = SignIn::Cookies(PathBuf::from(r"D:\keys\cookies.txt"));
        let a = ytdlp_args(&tools, "https://x.com/a/status/1", Path::new(r"D:\dl"), Some(&file));
        assert_eq!(a[..2], ["--cookies", r"D:\keys\cookies.txt"]);
        assert_eq!(SignIn::parse(" firefox ").unwrap(), Some(SignIn::Browser(Browser::Firefox)));
        assert_eq!(SignIn::parse(r"D:\keys\cookies.txt").unwrap(), Some(file.clone()));
        assert_eq!(SignIn::parse("").unwrap(), None);
        assert!(SignIn::parse("safari").is_err());
        assert!(explain_error("ERROR: failed to load cookies", Some(&file)).contains("export it again"));
    }

    #[test]
    fn playlist_links_are_recognized() {
        assert!(is_playlist_link("https://www.youtube.com/playlist?list=PL12345"));
        assert!(is_playlist_link("https://www.youtube.com/watch?v=abc&list=PL12345&index=2"));
        assert!(is_playlist_link("https://music.youtube.com/playlist?list=OLAK5uy_abc"));
        assert!(is_playlist_link("https://vimeo.com/showcase/987654"));
        assert!(is_playlist_link("https://vimeo.com/album/987654"));
        assert!(is_playlist_link("https://soundcloud.com/artist/sets/tracks"));
        assert!(!is_playlist_link("https://www.youtube.com/watch?v=YE7VzlLtp-4"));
        assert!(!is_playlist_link("https://vimeo.com/1084537"));
        assert!(!is_playlist_link("https://cdn.example.com/playlist/index.m3u8"));
        assert!(!is_playlist_link("not a link"));
    }

    #[test]
    fn playlist_json_extracts_and_caps_urls() {
        let json = r#"{
            "_type": "playlist",
            "extractor_key": "YoutubeTab",
            "entries": [
                {"url": "https://www.youtube.com/watch?v=aaa", "id": "aaa"},
                null,
                {"ie_key": "Youtube", "id": "bbb", "url": "bbb"},
                {"webpage_url": "https://vimeo.com/12345"},
                {"url": "https://www.youtube.com/watch?v=aaa", "id": "aaa"},
                {"url": "https://www.youtube.com/watch?v=ccc", "id": "ccc"}
            ]
        }"#;
        assert_eq!(
            parse_playlist_urls(json, 10).unwrap(),
            vec![
                "https://www.youtube.com/watch?v=aaa",
                "https://www.youtube.com/watch?v=bbb",
                "https://vimeo.com/12345",
                "https://www.youtube.com/watch?v=ccc",
            ]
        );
        // Cap enforced.
        assert_eq!(parse_playlist_urls(json, 2).unwrap().len(), 2);
        assert!(parse_playlist_urls(json, 0).unwrap().is_empty());
        // Single video JSON falls back to its own URL.
        let single = r#"{"webpage_url":"https://www.youtube.com/watch?v=solo"}"#;
        assert_eq!(parse_playlist_urls(single, 50).unwrap(), vec!["https://www.youtube.com/watch?v=solo"]);
        // Invalid JSON fails.
        assert!(parse_playlist_urls("not json", 50).is_err());
    }
}
