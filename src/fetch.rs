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

use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::job::{Cancel, Cancelled, Progress};
use crate::media::Media;
use crate::tools::{self, Tools};

/// Where yt-dlp comes from.
pub const YTDLP_DOWNLOAD: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest";
/// Where QuickJS comes from.
pub const QJS_DOWNLOAD: &str = "https://github.com/quickjs-ng/quickjs/releases/latest";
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

/// Guidance shown for auth-gated web links on Windows 11.
pub const BROWSER_AUTH_GUIDANCE: &str = "Use Firefox or an exported Netscape cookies.txt file first. Chrome, Edge, and Brave on Windows 11 are frequently locked by v20 App-Bound Encryption.";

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

    /// Plain-language reliability note for Windows 11 sign-in cookie extraction.
    pub fn auth_hint(self) -> &'static str {
        match self {
            Browser::Firefox => "Recommended on Windows 11: yt-dlp reads Firefox cookies directly without Chromium v20 App-Bound Encryption.",
            Browser::Edge => "On Windows 11, Edge is frequently locked by v20 App-Bound Encryption; prefer Firefox or an exported cookies.txt file.",
            Browser::Chrome => "On Windows 11, Chrome is frequently locked by v20 App-Bound Encryption; prefer Firefox or an exported cookies.txt file.",
            Browser::Brave => "On Windows 11, Brave is frequently locked by v20 App-Bound Encryption; prefer Firefox or an exported cookies.txt file.",
        }
    }

    /// Whether this browser is recommended first for direct cookie extraction on Windows 11.
    pub fn is_recommended_on_windows(self) -> bool {
        matches!(self, Browser::Firefox)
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

/// Rejects loopback (`127.0.0.0/8`, `::1`, `localhost`, `0.0.0.0`, `::`), link-local
/// (`169.254.0.0/16`, `fe80::/10`), and this host PC's own local LAN IP submitted through the
/// LAN companion API to prevent SSRF.
pub fn check_companion_url(url: &str) -> Result<()> {
    let own_v4 = crate::server::local_lan_ip()
        .parse::<std::net::Ipv4Addr>()
        .ok()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
    check_companion_url_against(url, own_v4)
}

fn check_companion_url_against(url: &str, own_v4: Option<std::net::Ipv4Addr>) -> Result<()> {
    let trimmed = url.trim();
    if !is_link(trimmed) {
        bail!("That is not a web link.");
    }
    let after_scheme = trimmed.split_once("://").map_or("", |(_, r)| r);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        bail!("That is not a web link.");
    }
    if host == "localhost" || host.ends_with(".localhost") {
        bail!("Localhost links are not allowed over the LAN companion API.");
    }
    let blocked_v4 = |v4: std::net::Ipv4Addr| {
        v4.is_loopback() || v4.is_unspecified() || v4.is_link_local() || own_v4 == Some(v4)
    };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => blocked_v4(v4),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
                    || v6.to_ipv4_mapped().is_some_and(blocked_v4)
            }
        };
        if blocked {
            bail!("Loopback, link-local, and host LAN addresses are not allowed over the LAN companion API.");
        }
    } else if let Some(v4) = parse_nonstandard_ipv4(&host)
        && blocked_v4(v4)
    {
        bail!("Loopback, link-local, and host LAN addresses are not allowed over the LAN companion API.");
    }
    Ok(())
}

/// A link from a phone, checked by [`check_companion_url`]. The name and page that
/// [`named_link`] put on it when the phone listed a gallery page stay, if the page passes too.
pub fn companion_link(url: &str) -> Result<String> {
    let (link, named) = unname(url.trim());
    check_companion_url(link)?;
    let Some((name, page)) = named else { return Ok(link.to_string()) };
    let name: String = name.chars().filter(|c| !c.is_control()).take(200).collect();
    let page = if check_companion_url(&page).is_ok() { page } else { String::new() };
    Ok(if name.trim().is_empty() && page.is_empty() { link.to_string() } else { named_link(link, &name, &page) })
}

/// Parses shorthand or numeric IPv4 hostnames (`127.1`, `0`, `2130706433`, `0x7f000001`).
fn parse_nonstandard_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let parse_part = |s: &str| -> Option<u32> {
        if let Some(hex) = s.strip_prefix("0x") {
            u32::from_str_radix(hex, 16).ok()
        } else if s.starts_with('0') && s.len() > 1 {
            u32::from_str_radix(s, 8).ok()
        } else {
            s.parse().ok()
        }
    };
    let parts: Vec<u32> = host.split('.').map(parse_part).collect::<Option<_>>()?;
    let ip = match parts.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0xff_ffff => (a << 24) | b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (a << 24) | (b << 16) | c,
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => (a << 24) | (b << 16) | (c << 8) | d,
        _ => return None,
    };
    Some(std::net::Ipv4Addr::from(ip))
}

/// Whether `name` begins with a Windows reserved DOS device name (even before multiple dots,
/// e.g. `NUL.tar.gz`, `COM9`, `CONIN$`).
pub(crate) fn is_windows_reserved(name: &str) -> bool {
    let head = name.split('.').next().unwrap_or(name).trim_end();
    matches!(
        head.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Marks what [`named_link`] adds to a link.
const NAMED: &str = "#upscaler-name=";

/// `url` with the file name to save it under, and the page it is on, after a `#`, which stays
/// on this PC. Links from [`crate::gallery_page`] often say neither.
pub fn named_link(url: &str, name: &str, page: &str) -> String {
    let quote = |text: &str| text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    format!("{}{NAMED}{}&on={}", url.split('#').next().unwrap_or(""), quote(name), quote(page))
}

/// The link itself, and the file name and page [`named_link`] added to it.
fn unname(url: &str) -> (&str, Option<(String, String)>) {
    let Some((link, rest)) = url.split_once(NAMED) else { return (url, None) };
    let (name, page) = rest.split_once("&on=").unwrap_or((rest, ""));
    (link, Some((unquote(name), unquote(page))))
}

fn unquote(text: &str) -> String {
    let (b, mut out, mut k) = (text.as_bytes(), Vec::new(), 0);
    while k < b.len() {
        let hex = (b[k] == b'%').then(|| text.get(k + 1..k + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[k]));
        k += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What to ask the site for: `url` without what [`named_link`] added.
pub fn plain_link(url: &str) -> &str {
    unname(url).0
}

/// What to call a link that isn't downloaded yet: its file's name if that is known.
pub fn link_label(url: &str) -> String {
    unname(url).1.map_or_else(|| url.to_string(), |(name, _)| name)
}

/// FFmpeg's input arguments for a direct link. Some sites give a picture only to those who come
/// from the page it is on.
fn input_args(url: &str) -> Vec<String> {
    let (link, named) = unname(url);
    let mut a = Vec::new();
    if let Some((_, page)) = named.filter(|(_, page)| is_link(page)) {
        a.extend(["-referer".into(), page]);
    }
    a.extend(["-i".into(), link.into()]);
    a
}

/// The file extension at the end of a link's path, lower case ("" for none).
pub(crate) fn link_ext(url: &str) -> String {
    if let (_, Some((name, _))) = unname(url) {
        return name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    let after_host = path.splitn(4, '/').nth(3).unwrap_or("");
    let last = after_host.rsplit('/').next().unwrap_or("");
    last.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default()
}

/// A link straight to a video file or stream, or to a picture, by its file ending: FFmpeg
/// fetches these.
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

/// What comes after the site's name in `url`, as path segments, and the site's name.
fn site_and_path(url: &str) -> Option<(String, Vec<String>)> {
    let rest = url.trim().split_once("://")?.1;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let mut parts = rest.split('/');
    let host = parts.next()?.to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.").to_string();
    Some((host, parts.filter(|p| !p.is_empty()).map(String::from).collect()))
}

/// Whether `url` is somebody's channel or page of videos on a site whose newest come first.
pub fn is_channel_link(url: &str) -> bool {
    if !is_link(url) || is_direct(url) {
        return false;
    }
    let Some((host, path)) = site_and_path(url) else { return false };
    let first = path.first().map_or("", String::as_str);
    match host.as_str() {
        "youtube.com" => (first.starts_with('@') && first.len() > 1) || (matches!(first, "channel" | "c" | "user") && path.len() > 1),
        "tiktok.com" => first.starts_with('@') && path.len() == 1,
        "twitch.tv" => path.len() == 2 && path[1] == "videos",
        "vimeo.com" => path.len() == 2 && path[1] == "videos",
        _ => false,
    }
}

/// A channel or a playlist: something with several videos, that can be followed.
pub fn is_collection_link(url: &str) -> bool {
    is_playlist_link(url) || is_channel_link(url)
}

/// Whether `url` also names one video, as YouTube's do while a playlist plays.
pub fn names_one_video(url: &str) -> bool {
    if is_channel_link(url) {
        return false;
    }
    let query = url.split('#').next().unwrap_or("").split_once('?').map_or("", |(_, q)| q);
    let in_query = query.split('&').any(|p| p.strip_prefix("v=").is_some_and(|v| !v.is_empty()));
    in_query || !is_playlist_link(url) || site_and_path(url).is_some_and(|(host, path)| host == "youtu.be" && !path.is_empty())
}

/// A YouTube channel's list of videos: the channel itself lists its tabs instead.
pub fn channel_videos(url: &str) -> String {
    let url = url.trim();
    if let Some((host, path)) = site_and_path(url)
        && host == "youtube.com"
        && is_channel_link(url)
        && path.len() == if path[0].starts_with('@') { 1 } else { 2 }
    {
        return format!("https://www.youtube.com/{}/videos", path.join("/"));
    }
    url.to_string()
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
    if !is_direct(url) {
        let first = site(tools, url.trim(), dir, sign_in, cancel, report);
        // Sites change often, and mostly a newer yt-dlp already knows how.
        if let Err(e) = &first
            && worth_updating(&format!("{e:#}"))
            && update_after_failure(tools, report)
        {
            return site(tools, url.trim(), dir, sign_in, cancel, report);
        }
        return first;
    }
    let file = if is_picture_link(url) { direct_picture(tools, url.trim(), dir, cancel, report) } else { direct(tools, url.trim(), dir, cancel, report) }?;
    // Some servers send a page or half a file, and FFmpeg is content with that.
    if let Err(e) = Media::probe(tools, &file) {
        tracing::warn!("{}: {e:#}", file.display());
        let _ = std::fs::remove_file(&file);
        bail!("The link didn't give a complete video or picture. Try again, or open it in a browser to see what is there.");
    }
    Ok(file)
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
    pub(crate) fn check(sign_in: Option<&SignIn>) -> Result<()> {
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
    if let Some(qjs) = &tools.qjs {
        a.extend(["--js-runtimes".into(), format!("quickjs:{}", qjs.display())]);
    } else if let Some(deno) = &tools.deno {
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
            Browser::Firefox => "Close Firefox and try again, or export a Netscape cookies.txt file from your browser.".to_string(),
            _ => format!("{} keeps its sign-ins locked while it is open, and on Windows 11 newer versions use v20 App-Bound Encryption so other programs can't decrypt them. Sign in to the site in Firefox (recommended) or export a cookies.txt file instead, or close {} completely and try again.", b.label(), b.label()),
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
            None => format!("{what} If it plays for you in your browser, pick Firefox or a cookies.txt file under \"Use my sign-in from\" and try again (Chrome, Edge, and Brave on Windows 11 are frequently locked by v20 App-Bound Encryption; command line: sign_in_browser in officina.toml). ({error})"),
            Some(s) => format!("{what} The sign-in from {} didn't get it either: check that you are signed in to the site there, or try Firefox / an exported cookies.txt file. ({error})", s.label()),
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

/// Whether a failure (as [`explain_error`] tells it) might go away with a newer yt-dlp: one
/// without a clear reason, that isn't about the connection or a video that is gone.
fn worth_updating(why: &str) -> bool {
    let lower = why.to_lowercase();
    lower.starts_with("yt-dlp could not download it")
        && !["timed out", "getaddrinfo", "unable to connect", "connection", "network", "http error 404", "http error 410", "http error 429", "http error 5", "unavailable", "removed", "not available", "no space", "copyright", "live event", "premieres"]
            .iter()
            .any(|s| lower.contains(s))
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

/// The videos of a playlist or channel.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Playlist {
    pub title: String,
    pub entries: Vec<PlaylistEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlaylistEntry {
    /// The video's id on its site, or its address where the site has none.
    pub id: String,
    pub url: String,
    pub title: String,
    pub seconds: Option<f64>,
    /// Live now, or not begun yet: there is no finished video to download.
    pub live: bool,
}

/// Expands a playlist link into up to `max` individual video URLs using `yt-dlp --flat-playlist -J`.
pub fn expand_playlist(tools: &Tools, url: &str, sign_in: Option<&SignIn>, max: usize) -> Result<Vec<String>> {
    if let Some(why) = why_not(tools, url) {
        bail!("{why}");
    }
    if is_direct(url) {
        return Ok(if max == 0 { Vec::new() } else { vec![url.trim().to_string()] });
    }
    Ok(playlist(tools, url, sign_in, max)?.entries.into_iter().map(|e| e.url).collect())
}

/// Lists up to `max` videos of a playlist or channel, or pictures of a gallery page, without
/// downloading anything.
pub fn playlist(tools: &Tools, url: &str, sign_in: Option<&SignIn>, max: usize) -> Result<Playlist> {
    if let Some(why) = why_not(tools, url) {
        bail!("{why}");
    }
    if crate::gallery_page::is_one(tools, url) {
        return crate::gallery_page::list(tools, url, sign_in, max);
    }
    let ytdlp = tools.ytdlp.as_ref().context("yt-dlp is not installed")?;
    SignIn::check(sign_in)?;
    let mut a = common_args(tools, sign_in);
    a.extend(["--flat-playlist", "-J", "--no-warnings"].map(String::from));
    if max > 0 {
        a.extend(["--playlist-end".into(), max.to_string()]);
    }
    a.push("--".into());
    a.push(channel_videos(url));
    let out = tools::command(ytdlp).args(a).env("PYTHONIOENCODING", "utf-8").output().with_context(|| format!("starting {}", ytdlp.display()))?;
    if !out.status.success() {
        bail!("{}", explain_error(&String::from_utf8_lossy(&out.stderr), sign_in));
    }
    parse_playlist(&String::from_utf8_lossy(&out.stdout), max)
}

/// Reads up to `max` videos from `yt-dlp --flat-playlist -J` JSON output.
pub fn parse_playlist(json: &str, max: usize) -> Result<Playlist> {
    let v: serde_json::Value = serde_json::from_str(json).context("reading yt-dlp's playlist answer")?;
    let text = |v: &serde_json::Value, key: &str| v.get(key).and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    let title = Some(text(&v, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| text(&v, "channel"));
    let mut list = Playlist { title, entries: Vec::new() };
    if max == 0 {
        return Ok(list);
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

    let one = std::slice::from_ref(&v);
    let entries = v.get("entries").and_then(serde_json::Value::as_array).map_or(one, Vec::as_slice);
    let mut there = std::collections::HashSet::new();
    for entry in entries {
        if list.entries.len() >= max {
            break;
        }
        let Some(url) = extract_url(entry).filter(|u| there.insert(u.clone())) else { continue };
        let id = Some(text(entry, "id")).filter(|i| !i.is_empty()).unwrap_or_else(|| url.clone());
        let title = Some(text(entry, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| url.clone());
        let live = matches!(text(entry, "live_status").as_str(), "is_live" | "is_upcoming" | "post_live");
        list.entries.push(PlaylistEntry { id, url, title, seconds: entry.get("duration").and_then(serde_json::Value::as_f64), live });
    }
    Ok(list)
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
    let _in_use = in_use(cancel, report)?;
    let mut child = tools::command(ytdlp)
        .args(ytdlp_args(tools, url, dir, sign_in))
        .env("PYTHONIOENCODING", "utf-8")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", ytdlp.display()))?;
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
    let (mut title, mut streams, mut stream, mut file, mut id) = (String::new(), 1usize, 0usize, None, None);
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
                Line::Info { streams: n, title: t, .. } => {
                    (title, streams, stream) = (t, n.max(1), 0);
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

/// How often yt-dlp is updated by itself, and how soon after that a failure may do it again.
const UPDATE_EVERY: Duration = Duration::from_secs(24 * 3600);
const UPDATE_AGAIN: Duration = Duration::from_secs(3600);

fn data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME))
}

/// Locked by every download while yt-dlp runs, and alone by an update, which swaps the program.
/// Shared between the window, the background server and the command line.
fn in_use_file() -> Option<File> {
    let dir = data_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    File::options().create(true).truncate(false).read(true).write(true).open(dir.join("yt-dlp.lock")).ok()
}

/// Keeps yt-dlp from being swapped until the answer is dropped; waits if it is right now.
fn in_use(cancel: &Cancel, report: &mut dyn FnMut(Progress)) -> Result<Option<File>> {
    let Some(file) = in_use_file() else { return Ok(None) };
    while matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)) {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        report(stage("Updating yt-dlp", None, None, None));
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(Some(file))
}

/// When yt-dlp last updated itself, or tried to, in Unix seconds.
fn last_update() -> Option<u64> {
    std::fs::read_to_string(data_dir()?.join("yt-dlp-checked.txt")).ok()?.trim().parse().ok()
}

fn update_due(last: Option<u64>, now: u64, every: Duration) -> bool {
    // A time in the future is a clock that was wrong.
    last.is_none_or(|l| l > now || now - l >= every.as_secs())
}

/// Updates yt-dlp if the last time is `every` ago, nothing is downloading and the user hasn't
/// turned it off. Returns whether there is a newer one now.
fn update_if_due(tools: &Tools, every: Duration) -> bool {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if tools.ytdlp.is_none() || !update_due(last_update(), now, every) || crate::prefs::Prefs::load().no_ytdlp_updates {
        return false;
    }
    let (Some(lock), Some(dir)) = (in_use_file(), data_dir()) else { return false };
    if lock.try_lock().is_err() {
        return false;
    }
    let _ = std::fs::write(dir.join("yt-dlp-checked.txt"), now.to_string());
    match update_ytdlp(tools) {
        Ok(said) => {
            tracing::info!("{said}");
            said.to_lowercase().starts_with("updated")
        }
        // Installed by a package manager, or offline.
        Err(e) => {
            tracing::info!("{e:#}");
            false
        }
    }
}

/// The daily update, asked for by `chores.rs`.
pub fn update_daily(tools: &Tools) {
    update_if_due(tools, UPDATE_EVERY);
}

fn update_after_failure(tools: &Tools, report: &mut dyn FnMut(Progress)) -> bool {
    report(stage("Updating yt-dlp", None, None, None));
    update_if_due(tools, UPDATE_AGAIN)
}

/// Stops yt-dlp (or gallery-dl, made the same way) and what it started. The official
/// `yt-dlp.exe` is a small launcher that runs
/// the real program as a second process, which killing the launcher alone leaves running.
pub(crate) fn kill_tree(child: &mut Child) {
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
    let safe = |name: &str| {
        let safe: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
        let safe = safe.trim().trim_end_matches('.').chars().take(150).collect::<String>();
        if safe.is_empty() {
            "video".to_string()
        } else if is_windows_reserved(&safe) {
            format!("file_{safe}")
        } else {
            safe
        }
    };
    if let (_, Some((name, _))) = unname(url) {
        return safe(name.rsplit_once('.').map_or(&name, |(stem, _)| stem));
    }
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
    safe(&name.replace("%20", " "))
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
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .args(input_args(url))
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
        .args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-progress", "pipe:1", "-nostats"])
        .args(input_args(url))
        .args(["-c", "copy", "-dn"])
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

/// The FFmpeg arguments that copy a linked picture to `out`, byte for byte. Read as plain data:
/// FFmpeg's picture reader gets nothing from servers that don't say how long the file is.
pub fn picture_copy_args(url: &str, out: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-f", "data"].map(String::from).into();
    a.extend(input_args(url));
    a.extend(["-map", "0", "-c", "copy", "-f", "data"].map(String::from));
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
    let result = tools.ffmpeg().args(picture_copy_args(url, &partial)).stdout(Stdio::null()).stderr(Stdio::piped()).output().context("starting FFmpeg")?;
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

// ---------------------------------------------------------------------------------------------
// Universal ingest fetch (direct media via curl, gallery-dl pages, and yt-dlp video/social links)

/// Maximum size accepted for a single direct media download during ingest (512 MB).
pub const INGEST_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// File extensions treated as direct media URLs for universal ingest.
const INGEST_DIRECT_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "jfif", "webp", "avif", "heic", "heif", "jxr", "wdp", "hdp", "bmp", "tif", "tiff", "gif", "mp4", "m4v", "mov", "mkv", "webm", "avi",
];

/// Checks whether a URL looks like a direct image or video file by its path extension or
/// common CDN query parameter (`?format=jpg`, etc.).
pub(crate) fn is_ingest_direct_url(url: &str) -> bool {
    let ext = link_ext(url);
    if INGEST_DIRECT_EXTS.contains(&ext.as_str()) {
        return true;
    }
    let query = plain_link(url).split('#').next().unwrap_or("").split_once('?').map_or("", |(_, q)| q);
    query.split('&').any(|pair| {
        pair.split_once('=')
            .filter(|(k, _)| k.eq_ignore_ascii_case("format") || k.eq_ignore_ascii_case("ext"))
            .is_some_and(|(_, v)| INGEST_DIRECT_EXTS.contains(&v.to_ascii_lowercase().as_str()))
    })
}

/// Identifies common image and video formats from their leading magic bytes so HTML error
/// pages are never accepted as media.
pub fn sniff_media_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" {
        if &bytes[8..12] == b"WEBP" {
            return Some("webp");
        }
        if &bytes[8..12] == b"AVI " {
            return Some("avi");
        }
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    // JPEG XR Annex-A container (`II\xBC` + version 0/1) or raw T.832 codestream (`WMPHOTO\0`).
    if (bytes.len() >= 4 && bytes[0] == 0x49 && bytes[1] == 0x49 && bytes[2] == 0xBC && bytes[3] <= 1)
        || (bytes.len() >= 8 && &bytes[..8] == b"WMPHOTO\0")
    {
        return Some("jxr");
    }
    // TIFF (little-endian or big-endian).
    if bytes.len() >= 4 && (&bytes[..4] == b"II*\0" || &bytes[..4] == b"MM\0*") {
        return Some("tiff");
    }
    // BMP (`BM` + 4 reserved zero bytes at offset 6..10).
    if bytes.len() >= 14 && &bytes[..2] == b"BM" && bytes[6..10] == [0, 0, 0, 0] {
        return Some("bmp");
    }
    // EBML container (Matroska / WebM).
    if bytes.len() >= 4 && bytes[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        if bytes.windows(4).any(|w| w == b"webm") {
            return Some("webm");
        }
        return Some("mkv");
    }
    // ISO Base Media File Format (`....ftyp<brand>`): HEIC/HEIF, AVIF, MOV, MP4.
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let major = &bytes[8..12];
        if matches!(major, b"avif" | b"avis") {
            return Some("avif");
        }
        if matches!(major, b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"heim" | b"heis" | b"hevm" | b"hevs") {
            // Check compatible brands in case a `mif1` container is actually AVIF.
            if major == b"mif1" && bytes.len() >= 20 && bytes[16..].as_chunks::<4>().0.iter().any(|b| matches!(b, b"avif" | b"avis")) {
                return Some("avif");
            }
            return Some("heic");
        }
        if major == b"qt  " {
            return Some("mov");
        }
        return Some("mp4");
    }
    None
}

enum DirectFetch {
    Saved(PathBuf),
    NotMedia(String),
}

static CURL_SEQ: AtomicU64 = AtomicU64::new(0);

fn curl_download_direct(url: &str, dir: &Path, cancel: &Cancel, report: &mut dyn FnMut(String)) -> Result<DirectFetch> {
    const MAX_REDIRECTS: usize = 5;
    let (plain, named) = unname(url);
    check_companion_url(plain)?;
    let referer = named.and_then(|(_, page)| check_companion_url(&page).ok().map(|()| page));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;

    let mut current = plain.to_string();
    for hop in 0..=MAX_REDIRECTS {
        cancel.check()?;
        check_companion_url(&current)?;
        let seq = CURL_SEQ.fetch_add(1, Ordering::Relaxed);
        let partial_name = format!("ingest-dl-{}-{seq}.partial", std::process::id());
        let partial_path = dir.join(&partial_name);
        report(if hop == 0 { "Downloading media".into() } else { format!("Following redirect ({hop}/{MAX_REDIRECTS})") });

        let mut cmd = {
            #[cfg(windows)]
            {
                let mut c = crate::ffmpeg::windows_tool("curl.exe", dir);
                c.stdout(Stdio::piped());
                c
            }
            #[cfg(not(windows))]
            {
                let mut c = tools::command(Path::new("curl"));
                c.current_dir(dir).stdout(Stdio::piped()).stderr(Stdio::piped());
                c
            }
        };
        cmd.args([
            "-q",
            "--silent",
            "--show-error",
            "--proto",
            "=http,https",
            "--ssl-revoke-best-effort",
            "--connect-timeout",
            "20",
            "--max-time",
            "300",
            "--speed-limit",
            "1000",
            "--speed-time",
            "30",
            "--max-filesize",
            &INGEST_MAX_BYTES.to_string(),
            "--write-out",
            "%{http_code}\t%{redirect_url}",
            "--output",
            &partial_name,
        ]);
        if let Some(ref r) = referer {
            cmd.args(["--referer", r]);
        }
        cmd.args(["--", &current]);

        let mut child = cmd.spawn().context("starting curl")?;
        let stdout = child.stdout.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));
        let stderr = child.stderr.take().map(|e| std::thread::spawn(move || std::io::read_to_string(e).unwrap_or_default()));

        let status = loop {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&partial_path);
                return Err(Cancelled.into());
            }
            if let Ok(meta) = std::fs::metadata(&partial_path)
                && meta.len() > INGEST_MAX_BYTES
            {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&partial_path);
                bail!("Download exceeded the {} size limit.", crate::units::bytes(INGEST_MAX_BYTES));
            }
            if let Some(s) = child.try_wait()? {
                break s;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let out = stdout.and_then(|t| t.join().ok()).unwrap_or_default();
        let err = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
        if cancel.is_cancelled() {
            let _ = std::fs::remove_file(&partial_path);
            return Err(Cancelled.into());
        }

        let (code_str, redirect) = out.trim().split_once('\t').unwrap_or((out.trim(), ""));
        let http_code: u16 = code_str.parse().unwrap_or(0);
        if matches!(http_code, 301 | 302 | 303 | 307 | 308) && !redirect.trim().is_empty() {
            let _ = std::fs::remove_file(&partial_path);
            if hop == MAX_REDIRECTS {
                return Ok(DirectFetch::NotMedia("Too many HTTP redirects.".into()));
            }
            current = redirect.trim().to_string();
            continue;
        }
        if !status.success() || http_code >= 400 || !partial_path.is_file() {
            let _ = std::fs::remove_file(&partial_path);
            let reason = if !err.trim().is_empty() { err.trim().to_string() } else { format!("HTTP {http_code}") };
            return Ok(DirectFetch::NotMedia(reason));
        }

        let len = std::fs::metadata(&partial_path).map_or(0, |m| m.len());
        if len == 0 {
            let _ = std::fs::remove_file(&partial_path);
            return Ok(DirectFetch::NotMedia("The link returned an empty response.".into()));
        }
        if len > INGEST_MAX_BYTES {
            let _ = std::fs::remove_file(&partial_path);
            bail!("Download exceeded the {} size limit.", crate::units::bytes(INGEST_MAX_BYTES));
        }

        let mut head = [0u8; 64];
        let n = File::open(&partial_path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
        let Some(ext) = sniff_media_magic(&head[..n]) else {
            let _ = std::fs::remove_file(&partial_path);
            return Ok(DirectFetch::NotMedia("The URL did not return a supported image or video file.".into()));
        };

        let digest = hash_file_prefix(&partial_path, cancel)?;
        let target = dir.join(format!("{digest}.{ext}"));
        if target.is_file() {
            let _ = std::fs::remove_file(&partial_path);
        } else {
            std::fs::rename(&partial_path, &target).with_context(|| format!("moving downloaded media to {}", target.display()))?;
        }
        return Ok(DirectFetch::Saved(target));
    }
    Ok(DirectFetch::NotMedia("Too many HTTP redirects.".into()))
}

fn hash_file_prefix(path: &Path, cancel: &Cancel) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        cancel.check()?;
        let n = file.read(&mut buf).with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sum = hasher.finalize();
    Ok(sum[..8].iter().map(|b| format!("{b:02x}")).collect())
}

fn try_gallery_dl_ingest(tools: &Tools, url: &str, dir: &Path, sign_in: Option<&SignIn>, cancel: &Cancel, report: &mut dyn FnMut(String)) -> Result<Option<PathBuf>> {
    if tools.gallery_dl.is_none() {
        return Ok(None);
    }
    cancel.check()?;
    report("Inspecting gallery page".into());
    let list = match crate::gallery_page::list(tools, url, sign_in, 1) {
        Ok(list) => list,
        Err(e) => {
            tracing::debug!("gallery-dl could not inspect {url}: {e:#}");
            return Ok(None);
        }
    };
    let Some(first) = list.entries.into_iter().next() else {
        return Ok(None);
    };
    check_companion_url(plain_link(&first.url))?;
    if (is_ingest_direct_url(&first.url) || is_picture_link(&first.url))
        && let DirectFetch::Saved(path) = curl_download_direct(&first.url, dir, cancel, report)?
    {
        return Ok(Some(path));
    }
    if tools.ytdlp.is_some() || is_direct(&first.url) {
        let saved = download(tools, &first.url, dir, sign_in, cancel, &mut |p| report(p.stage))?;
        return Ok(Some(saved));
    }
    Ok(None)
}

/// Fetches a web URL for universal ingest into `dir`:
/// 1. Always enforces [`check_companion_url`] SSRF protection.
/// 2. Direct image/media links download via `curl.exe` with magic-byte validation and a 512 MB cap.
/// 3. Gallery/image post pages fall back to `gallery-dl` when installed.
/// 4. Video and social links download via `yt-dlp` (preferring QuickJS, falling back to Deno).
pub fn fetch_for_ingest(tools: &Tools, url: &str, dir: &Path, sign_in: Option<&SignIn>, cancel: &Cancel, report: &mut dyn FnMut(String)) -> Result<PathBuf> {
    let url = url.trim();
    check_companion_url(plain_link(url))?;
    cancel.check()?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;

    // 1. Direct media URLs (by extension or ?format= parameter): fetch with curl and verify magic bytes.
    if is_ingest_direct_url(url) {
        match curl_download_direct(url, dir, cancel, report)? {
            DirectFetch::Saved(path) => return Ok(path),
            DirectFetch::NotMedia(reason) => {
                tracing::debug!("direct ingest fetch fell back for {url}: {reason}");
                if let Some(path) = try_gallery_dl_ingest(tools, url, dir, sign_in, cancel, report)? {
                    return Ok(path);
                }
                if tools.ytdlp.is_some() {
                    return download(tools, url, dir, sign_in, cancel, &mut |p| report(p.stage));
                }
                bail!("Could not download media from that link: {reason}");
            }
        }
    }

    // 2. Gallery/image post pages handled by gallery-dl (when yt-dlp does not claim the site).
    if crate::gallery_page::is_one(tools, url)
        && let Some(path) = try_gallery_dl_ingest(tools, url, dir, sign_in, cancel, report)?
    {
        return Ok(path);
    }

    // 3. Video/social links via yt-dlp (or FFmpeg for direct HLS/DASH streams like .m3u8/.mpd).
    if tools.ytdlp.is_some() || is_direct(url) {
        match download(tools, url, dir, sign_in, cancel, &mut |p| report(p.stage)) {
            Ok(path) => return Ok(path),
            Err(e) => {
                if e.is::<Cancelled>() {
                    return Err(e);
                }
                // Extensionless CDN image URLs (e.g. Twitter/Imgur/Discord proxies) fail yt-dlp;
                // try direct curl with magic-byte validation, then gallery-dl.
                if let DirectFetch::Saved(path) = curl_download_direct(url, dir, cancel, report)? {
                    return Ok(path);
                }
                if let Some(path) = try_gallery_dl_ingest(tools, url, dir, sign_in, cancel, report)? {
                    return Ok(path);
                }
                return Err(e);
            }
        }
    }

    // 4. yt-dlp is absent: still allow extensionless direct media URLs or gallery-dl pages.
    match curl_download_direct(url, dir, cancel, report)? {
        DirectFetch::Saved(path) => Ok(path),
        DirectFetch::NotMedia(reason) => {
            if let Some(path) = try_gallery_dl_ingest(tools, url, dir, sign_in, cancel, report)? {
                return Ok(path);
            }
            if let Some(why) = why_not(tools, url) {
                bail!("{why}");
            }
            bail!("Could not download media from that link: {reason}");
        }
    }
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
            picture_copy_args("https://e.org/a.avif", Path::new("a.partial.avif")).join(" "),
            "-hide_banner -nostdin -y -loglevel error -f data -i https://e.org/a.avif -map 0 -c copy -f data a.partial.avif"
        );
        assert!(!is_direct("https://www.youtube.com/watch?v=YE7VzlLtp-4"));
        assert!(!is_direct("https://vimeo.com/1084537"));
        // A site whose name ends like a file type is still a page.
        assert!(!is_direct("https://example.ts/"));
    }

    #[test]
    fn links_from_a_gallery_page_say_what_and_where_they_are() {
        let url = named_link("https://e.org/f/12?token=1#x", "Baía: 50% off.JPG", "https://example.org/album/1");
        assert_eq!(url, "https://e.org/f/12?token=1#upscaler-name=Ba%C3%ADa%3A%2050%25%20off.JPG&on=https%3A%2F%2Fexample.org%2Falbum%2F1");
        assert!(is_link(&url) && is_picture_link(&url) && plain_link(&url) == "https://e.org/f/12?token=1");
        assert_eq!((link_label(&url), link_label("https://e.org/v")), ("Baía: 50% off.JPG".into(), "https://e.org/v".into()));
        assert_eq!(direct_name(&url), "Baía_ 50% off");
        assert_eq!(input_args(&url), ["-referer", "https://example.org/album/1", "-i", "https://e.org/f/12?token=1"]);
        // Through a phone and back it is the same, unless its page is on this PC.
        assert_eq!(companion_link(&url).unwrap(), url);
        let inside = companion_link("https://e.org/a.jpg#upscaler-name=b.jpg&on=http%3A%2F%2F127.0.0.1%2F").unwrap();
        assert_eq!((direct_name(&inside), input_args(&inside)), ("b".to_string(), vec!["-i".to_string(), "https://e.org/a.jpg".into()]));
        assert!(companion_link("http://127.0.0.1/a.jpg#upscaler-name=b.jpg&on=https%3A%2F%2Fe.org%2F").is_err());
        assert_eq!(companion_link("https://e.org/a#upscaler-name=&on=").unwrap(), "https://e.org/a");
        // Such a link can come from anybody: neither a folder nor a header gets in.
        let odd = "https://e.org/a#upscaler-name=..%2F..%2Fx.png&on=https%3A%2F%2Fe.org%2F%0D%0ACookie%3A1";
        assert_eq!((direct_name(odd), input_args(odd)), (".._.._x".to_string(), vec!["-i".to_string(), "https://e.org/a".into()]));
        assert_eq!(unquote("%zz%4"), "%zz%4");
    }

    #[test]
    fn direct_links_get_readable_names() {
        assert_eq!(direct_name("https://example.com/films/Big%20Buck%20Bunny.mp4?x=1"), "Big Buck Bunny");
        assert_eq!(direct_name("https://cdn.example.com/show/ep1/index.m3u8"), "cdn.example.com ep1 index");
        assert_eq!(direct_name("https://www.example.com/a:b*c.mp4"), "a_b_c");
        assert_eq!(direct_name("https://example.com/COM9.mp4"), "file_COM9");
        assert_eq!(direct_name("https://example.com/NUL.tar.gz"), "file_NUL.tar");
        assert_eq!(direct_name("https://example.com/CONIN$.png"), "file_CONIN$");
    }

    #[test]
    fn companion_ssrf_urls_are_rejected() {
        for bad in [
            "http://127.0.0.1:7865/api/v1/health",
            "http://127.0.1.2/clip.mp4",
            "http://[::1]:8080/video.mp4",
            "http://localhost/video.mp4",
            "https://sub.localhost/video.mp4",
            "http://0.0.0.0/video.mp4",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/video.mp4",
            "http://[::ffff:127.0.0.1]/video.mp4",
            "http://127.1/video.mp4",
            "http://2130706433/video.mp4",
        ] {
            assert!(check_companion_url(bad).is_err(), "expected SSRF rejection for {bad}");
        }
        for good in [
            "https://www.youtube.com/watch?v=YE7VzlLtp-4",
            "https://example.com/films/clip.mp4",
            "http://192.168.1.20/clip.mp4",
        ] {
            assert!(check_companion_url_against(good, Some(std::net::Ipv4Addr::new(192, 168, 1, 50))).is_ok(), "expected allowed URL {good}");
        }
        // Rejects the host PC's own LAN IP (plain, IPv4-mapped IPv6, and integer form).
        let host_lan = Some(std::net::Ipv4Addr::new(192, 168, 1, 50));
        for own in [
            "http://192.168.1.50:7865/api/v1/health",
            "http://[::ffff:192.168.1.50]:7865/api/v1/health",
            "http://3232235826:7865/api/v1/health",
        ] {
            assert!(check_companion_url_against(own, host_lan).is_err(), "expected host LAN SSRF rejection for {own}");
        }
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
            ytdlp: Some(PathBuf::from(r"C:\app\yt-dlp.exe")),
            deno: Some(PathBuf::from(r"C:\app\deno.exe")),
            ..Tools::none()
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
        let edge_msg = explain_error(locked, Some(&SignIn::Browser(Browser::Edge)));
        assert!(edge_msg.starts_with("Couldn't read the sign-in from Edge. Edge keeps"), "{edge_msg}");
        assert!(edge_msg.contains("v20 App-Bound Encryption") && edge_msg.contains("Firefox") && edge_msg.contains("cookies.txt"), "{edge_msg}");
        assert!(Browser::Firefox.is_recommended_on_windows());
        assert!(!Browser::Chrome.is_recommended_on_windows() && Browser::Chrome.auth_hint().contains("v20 App-Bound Encryption"));
        assert!(!Browser::Brave.is_recommended_on_windows() && Browser::Brave.auth_hint().contains("cookies.txt"));
        let sign_in_prompt = explain_error("ERROR: [youtube] x: Sign in to confirm your age", None);
        assert!(sign_in_prompt.contains("Firefox") && sign_in_prompt.contains("cookies.txt") && sign_in_prompt.contains("v20 App-Bound Encryption"), "{sign_in_prompt}");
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
        let urls = |json: &str, max| parse_playlist(json, max).unwrap().entries.into_iter().map(|e| e.url).collect::<Vec<_>>();
        assert_eq!(
            urls(json, 10),
            vec![
                "https://www.youtube.com/watch?v=aaa",
                "https://www.youtube.com/watch?v=bbb",
                "https://vimeo.com/12345",
                "https://www.youtube.com/watch?v=ccc",
            ]
        );
        // Cap enforced.
        assert_eq!(urls(json, 2).len(), 2);
        assert!(urls(json, 0).is_empty());
        // Single video JSON falls back to its own URL.
        let single = r#"{"webpage_url":"https://www.youtube.com/watch?v=solo"}"#;
        assert_eq!(urls(single, 50), vec!["https://www.youtube.com/watch?v=solo"]);
        // Invalid JSON fails.
        assert!(parse_playlist("not json", 50).is_err());
    }

    #[test]
    fn a_playlist_has_titles_and_marks_what_is_still_live() {
        let json = r#"{"title": "Mine", "extractor_key": "YoutubeTab", "entries": [
            {"id": "aaa", "url": "https://www.youtube.com/watch?v=aaa", "title": "First", "duration": 61.0, "live_status": "was_live"},
            {"id": "bbb", "url": "https://www.youtube.com/watch?v=bbb", "live_status": "is_upcoming"}
        ]}"#;
        let p = parse_playlist(json, 10).unwrap();
        assert_eq!((p.title.as_str(), p.entries.len()), ("Mine", 2));
        assert_eq!((p.entries[0].id.as_str(), p.entries[0].title.as_str(), p.entries[0].seconds, p.entries[0].live), ("aaa", "First", Some(61.0), false));
        assert_eq!((p.entries[1].title.as_str(), p.entries[1].live), ("https://www.youtube.com/watch?v=bbb", true));
    }

    #[test]
    fn channels_are_told_from_videos_and_playlists() {
        for u in ["https://www.youtube.com/@name", "https://m.youtube.com/@name/shorts", "https://youtube.com/channel/UC123", "https://www.tiktok.com/@name", "https://www.twitch.tv/name/videos"] {
            assert!(is_channel_link(u) && is_collection_link(u) && !names_one_video(u), "{u}");
        }
        for u in ["https://www.youtube.com/watch?v=abc", "https://youtu.be/abc", "https://www.tiktok.com/@name/video/1", "https://www.youtube.com/@", "https://x.com/name/status/1", "https://e.com/@a.mp4"] {
            assert!(!is_collection_link(u) && names_one_video(u), "{u}");
        }
        assert!(names_one_video("https://www.youtube.com/watch?v=abc&list=PL1") && names_one_video("https://youtu.be/abc?list=PL1"));
        assert!(!names_one_video("https://www.youtube.com/playlist?list=PL1"));
        assert_eq!(channel_videos("https://m.youtube.com/@name/"), "https://www.youtube.com/@name/videos");
        assert_eq!(channel_videos("https://www.youtube.com/channel/UC1?x=1"), "https://www.youtube.com/channel/UC1/videos");
        for same in ["https://www.youtube.com/@name/shorts", "https://www.youtube.com/playlist?list=PL1", "https://www.tiktok.com/@name"] {
            assert_eq!(channel_videos(same), same);
        }
    }

    #[test]
    fn only_unclear_failures_are_worth_an_update() {
        let why = |s: &str| explain_error(s, None);
        assert!(worth_updating(&why("ERROR: [youtube] abc: Unable to extract player response")));
        assert!(worth_updating(&why("ERROR: [youtube] abc: Requested format is not available. Use --list-formats").replace("not available", "missing")));
        for clear in ["ERROR: [youtube] abc: Video unavailable", "ERROR: Unable to download webpage: timed out", "ERROR: [x] Sign in to confirm", "ERROR: Unsupported URL: https://e.com", "ERROR: HTTP Error 404: Not Found"] {
            assert!(!worth_updating(&why(clear)), "{clear}");
        }
        assert!(update_due(None, 100, UPDATE_AGAIN) && update_due(Some(200), 100, UPDATE_AGAIN));
        assert!(!update_due(Some(1000), 1100, UPDATE_AGAIN) && update_due(Some(1000), 4600, UPDATE_AGAIN));
    }

    #[test]
    fn quickjs_is_preferred_over_deno_with_automatic_fallback() {
        let mut tools = test_tools();
        // Only Deno present -> uses deno:<path>.
        let deno_only = ytdlp_args(&tools, "https://www.youtube.com/watch?v=x", Path::new(r"D:\dl"), None);
        fn after<'a>(a: &'a [String], flag: &str) -> Option<&'a str> {
            a.iter().position(|x| x == flag).map(|i| a[i + 1].as_str())
        }
        assert_eq!(after(&deno_only, "--js-runtimes"), Some(r"deno:C:\app\deno.exe"));

        // Both QuickJS and Deno present -> prefers quickjs:<path>.
        tools.qjs = Some(PathBuf::from(r"C:\app\qjs.exe"));
        let both = ytdlp_args(&tools, "https://www.youtube.com/watch?v=x", Path::new(r"D:\dl"), None);
        assert_eq!(after(&both, "--js-runtimes"), Some(r"quickjs:C:\app\qjs.exe"));

        // QuickJS only -> uses quickjs:<path>.
        tools.deno = None;
        let qjs_only = ytdlp_args(&tools, "https://www.youtube.com/watch?v=x", Path::new(r"D:\dl"), None);
        assert_eq!(after(&qjs_only, "--js-runtimes"), Some(r"quickjs:C:\app\qjs.exe"));

        // Neither present -> omits --js-runtimes.
        tools.qjs = None;
        let neither = ytdlp_args(&tools, "https://www.youtube.com/watch?v=x", Path::new(r"D:\dl"), None);
        assert_eq!(after(&neither, "--js-runtimes"), None);
    }

    #[test]
    fn sniff_media_magic_identifies_formats_and_rejects_html() {
        assert_eq!(sniff_media_magic(b"\x89PNG\r\n\x1a\nxxxx"), Some("png"));
        assert_eq!(sniff_media_magic(b"\xFF\xD8\xFF\xE0xxxx"), Some("jpg"));
        assert_eq!(sniff_media_magic(b"RIFF\x00\x00\x00\x00WEBP"), Some("webp"));
        assert_eq!(sniff_media_magic(b"GIF89a\x01\x00"), Some("gif"));
        assert_eq!(sniff_media_magic(&[0x49, 0x49, 0xBC, 0x01, 0, 0, 0, 0]), Some("jxr"));
        assert_eq!(sniff_media_magic(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"), Some("heic"));
        assert_eq!(sniff_media_magic(b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00"), Some("mp4"));
        assert_eq!(sniff_media_magic(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, b'w', b'e', b'b', b'm']), Some("webm"));
        assert_eq!(sniff_media_magic(&[0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42]), Some("mkv"));
        assert_eq!(sniff_media_magic(b"<!DOCTYPE html><html><body>404</body></html>"), None);
        assert_eq!(sniff_media_magic(b"{\"error\":\"not found\"}"), None);
    }

    #[test]
    fn fetch_for_ingest_rejects_ssrf_urls() {
        let tools = Tools::none();
        let dir = std::env::temp_dir().join(format!("upscaler-fetch-ssrf-{}", std::process::id()));
        let err = fetch_for_ingest(&tools, "http://127.0.0.1:8188/prompt", &dir, None, &Cancel::default(), &mut |_| {}).unwrap_err();
        assert!(err.to_string().contains("Loopback"), "{err:#}");
    }
}
