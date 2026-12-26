//! Web pages with many pictures (albums, galleries, categories), listed with gallery-dl so that
//! the user can choose from them. The pictures themselves are then ordinary direct links.
//!
//! A page that yt-dlp has a reader for stays with yt-dlp, even when gallery-dl knows it too.
//! Nothing here gets around a paywall or a copy protection.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::fetch::{self, Playlist, PlaylistEntry, SignIn};
use crate::tools::{self, Tools};

pub const DOWNLOAD: &str = "https://codeberg.org/mikf/gallery-dl/releases";
/// gallery-dl waits by itself when a site asks it to slow down, for up to minutes.
const PATIENCE: Duration = Duration::from_secs(90);
/// Sites that only have videos: no need to start two programs to find that out.
const VIDEOS_ONLY: &[&str] = &["youtube.com", "youtu.be", "music.youtube.com", "vimeo.com", "twitch.tv", "dailymotion.com", "tiktok.com"];

/// Whether `url` could be a page with pictures, without asking anybody.
pub fn may_be_one(tools: &Tools, url: &str) -> bool {
    let host = url.trim().split_once("://").map_or("", |(_, r)| r).split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    tools.gallery_dl.is_some() && fetch::is_link(url) && !fetch::is_direct(url) && !fetch::is_collection_link(url) && !VIDEOS_ONLY.contains(&host)
}

/// Whether `url` is a page with pictures that gallery-dl can list and yt-dlp has no reader for.
/// Takes a second or two, but asks no website: both programs only look at the address.
pub fn is_one(tools: &Tools, url: &str) -> bool {
    static KNOWN: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    if !may_be_one(tools, url) {
        return false;
    }
    let url = url.trim();
    let known = KNOWN.get_or_init(Default::default);
    if let Some(k) = known.lock().unwrap_or_else(|e| e.into_inner()).get(url) {
        return *k;
    }
    let Some(exe) = &tools.gallery_dl else { return false };
    let knows = tools::command(exe).args(["--no-input", "-E", "--", url]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let is = knows && !tools.ytdlp.as_deref().is_some_and(|y| ytdlp_reads(y, url));
    let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
    if known.len() > 500 {
        known.clear();
    }
    known.insert(url.to_string(), is);
    is
}

/// Whether yt-dlp has a reader of its own for `url`: its first line names it. It is stopped
/// there, and its way to the network leads nowhere until then.
fn ytdlp_reads(ytdlp: &Path, url: &str) -> bool {
    let child = tools::command(ytdlp)
        .args(["--ignore-config", "--ies", "all,-generic", "--proxy", "http://127.0.0.1:9", "--simulate", "--no-warnings", "--", url])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return false };
    let mut line = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = BufReader::new(out).read_line(&mut line);
    }
    fetch::kill_tree(&mut child);
    line.starts_with('[') && !line.starts_with("[UnsupportedURL]")
}

/// Lists up to `max` pictures and videos of the page, without downloading any.
pub fn list(tools: &Tools, url: &str, sign_in: Option<&SignIn>, max: usize) -> Result<Playlist> {
    list_with(url, max, |page| ask(tools, page, sign_in, max))
}

fn list_with(url: &str, max: usize, mut fetch_page: impl FnMut(&str) -> Result<String>) -> Result<Playlist> {
    let mut page = url.trim().to_string();
    // Somebody's profile often only leads on to their gallery.
    for _ in 0..3 {
        match read(&fetch_page(&page)?, url.trim(), max)? {
            Page::Pictures(p) => return Ok(p),
            Page::LeadsTo(next) => {
                fetch::check_companion_url(&next)?;
                page = next;
            }
            Page::Albums(names) => bail!("This page has {} albums and no pictures of its own{}. Open one of them and use its link.", names.len(), example(&names)),
        }
    }
    bail!("This page only leads on to others. Open the album you want and use its link.")
}

fn example(names: &[String]) -> String {
    names.iter().find(|n| !n.is_empty()).map(|n| format!(" (such as “{n}”)")).unwrap_or_default()
}

/// What gallery-dl says about the page, as JSON.
fn ask(tools: &Tools, url: &str, sign_in: Option<&SignIn>, max: usize) -> Result<String> {
    let exe = tools.gallery_dl.as_ref().context("gallery-dl is not installed")?;
    SignIn::check(sign_in)?;
    let mut child = tools::command(exe)
        .args(args(url, sign_in, max))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    fn all(mut from: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = from.read_to_end(&mut all);
            all
        })
    }
    let (out, err) = (child.stdout.take().map(all), child.stderr.take().map(all));
    let since = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if since.elapsed() > PATIENCE {
            fetch::kill_tree(&mut child);
            bail!("The site took too long to answer. It may be asking for fewer requests: try again in a few minutes.");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = |t: Option<std::thread::JoinHandle<Vec<u8>>>| t.and_then(|t| t.join().ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let (out, err) = (text(out), text(err));
    // It also fails when only some of the pictures couldn't be read.
    if !status.success() && !out.contains("http") {
        bail!("{}", explain(&err, sign_in));
    }
    Ok(out)
}

fn args(url: &str, sign_in: Option<&SignIn>, max: usize) -> Vec<String> {
    let mut a: Vec<String> = ["--no-input", "--no-colors", "-j", "-o", "output.jsonl=false", "-o", "cookies-update=false"].map(String::from).into();
    if max > 0 {
        a.extend(["--range".into(), format!("1-{max}")]);
    }
    match sign_in {
        Some(SignIn::Browser(b)) => a.extend(["--cookies-from-browser".into(), b.ytdlp_name().into()]),
        Some(SignIn::Cookies(file)) => a.extend(["--cookies".into(), file.display().to_string()]),
        None => {}
    }
    a.extend(["--".into(), url.into()]);
    a
}

/// A clearer message for why gallery-dl couldn't list a page.
fn explain(stderr: &str, sign_in: Option<&SignIn>) -> String {
    let error = stderr.lines().rev().find_map(|l| l.split_once("[error]")).map_or_else(|| stderr.trim(), |(_, e)| e.trim());
    let lower = error.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&["login", "log in", "sign in", "authenti", "authoriz", "401", "cookies"]) {
        match sign_in {
            None => format!("This page needs a sign-in. If you can see it in your browser, pick that browser (or a cookies file) under \"Use my sign-in from\" and try again. ({error})"),
            Some(s) => format!("This page needs a sign-in, and the one from {} didn't do. Check that you are signed in to the site there. ({error})", s.label()),
        }
    } else if has(&["404", "not found", "could not be found", "no longer"]) {
        format!("There is no such page any more. ({error})")
    } else if error.is_empty() {
        "The pictures on this page couldn't be listed.".into()
    } else {
        format!("The pictures on this page couldn't be listed: {error}. If this keeps happening, get a newer gallery-dl from {DOWNLOAD}.")
    }
}

#[derive(Debug, PartialEq)]
enum Page {
    Pictures(Playlist),
    LeadsTo(String),
    Albums(Vec<String>),
}

/// Reads `gallery-dl -j`: a list of `[2, about the album]`, `[3, link, about the picture]` and
/// `[6, link to another page, about it]`.
fn read(json: &str, page: &str, max: usize) -> Result<Page> {
    let all: Vec<Value> = if json.trim().is_empty() { Vec::new() } else { serde_json::from_str(json).context("reading gallery-dl's answer")? };
    let kind = |m: &Value| m.get(0).and_then(Value::as_i64);
    let link = |m: &Value| m.get(1).and_then(Value::as_str).map(str::to_string);
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();

    let files: Vec<(String, &Value)> = all.iter().filter(|m| kind(m) == Some(3)).filter_map(|m| Some((link(m)?, m.get(2)?))).collect();
    if files.is_empty() {
        let pages: Vec<(String, String)> = all.iter().filter(|m| kind(m) == Some(6)).filter_map(|m| Some((link(m)?, m.get(2).map(|a| text(a, "title")).unwrap_or_default()))).collect();
        return Ok(match pages.as_slice() {
            [] => Page::Pictures(Playlist { title: String::new(), entries: Vec::new() }),
            [(one, _)] if fetch::is_link(one) => {
                fetch::check_companion_url(one)?;
                Page::LeadsTo(one.clone())
            }
            _ => Page::Albums(pages.into_iter().map(|(_, title)| title).collect()),
        });
    }

    let titles: Vec<String> = files.iter().map(|(_, about)| text(about, "title")).collect();
    let same = titles.len() > 1 && titles.iter().all(|t| *t == titles[0]);
    let mut there = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for (k, (url, about)) in files.iter().enumerate() {
        if max > 0 && entries.len() >= max {
            break;
        }
        // One that it would leave to yt-dlp.
        if let Some(video) = url.strip_prefix("ytdl:") {
            if fetch::is_link(video) && there.insert(video.to_string()) {
                let title = Some(titles[k].clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| video.to_string());
                entries.push(PlaylistEntry { id: video.into(), url: video.into(), title, seconds: about.get("duration").and_then(Value::as_f64), live: false });
            }
            continue;
        }
        let ext = Some(text(about, "extension").to_ascii_lowercase()).filter(|e| !e.is_empty()).unwrap_or_else(|| fetch::link_ext(url));
        let mut name = if same || titles[k].is_empty() { text(about, "filename") } else { titles[k].clone() };
        name = name.strip_prefix("File:").unwrap_or(&name).to_string();
        if name.to_lowercase().ends_with(&format!(".{ext}")) {
            name.truncate(name.len() - ext.len() - 1);
        }
        if name.is_empty() {
            name = format!("picture {}", k + 1);
        }
        let url = fetch::named_link(url, &format!("{name}.{ext}"), page);
        if fetch::is_link(&url) && fetch::is_direct(&url) && there.insert(url.clone()) {
            entries.push(PlaylistEntry { id: url.clone(), url, title: name, seconds: None, live: false });
        }
    }

    let about = files[0].1;
    let album = about.get("album").or_else(|| about.get("gallery"));
    let title = [
        album.map(|a| a.as_str().map(|t| t.trim().to_string()).unwrap_or_else(|| text(a, "title"))).unwrap_or_default(),
        if same { titles[0].clone() } else { String::new() },
        text(about, "page").trim_start_matches("Category:").replace('_', " "),
    ];
    Ok(Page::Pictures(Playlist { title: title.into_iter().find(|t| !t.is_empty()).unwrap_or_default(), entries }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_read() {
        let album = r#"[[2, {"album": {"title": "Apollo 16"}}],
            [3, "https://live.example.com/1/15_b.jpg", {"filename": "15_b", "extension": "jpg", "title": "Rover", "album": {"title": "Apollo 16"}}],
            [3, "https://live.example.com/1/16?format=png", {"filename": "16", "extension": "png", "title": "", "album": {"title": "Apollo 16"}}],
            [3, "https://live.example.com/1/15_b.jpg", {"filename": "15_b", "extension": "jpg", "title": "Rover"}],
            [3, "https://live.example.com/1/notes.zip", {"filename": "notes", "extension": "zip", "title": "Notes"}],
            [3, "ytdl:https://video.example.com/7", {"title": "Landing"}]]"#;
        let Page::Pictures(p) = read(album, "https://example.com/album/1", 200).unwrap() else { panic!() };
        assert_eq!(p.title, "Apollo 16");
        assert_eq!(p.entries.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["Rover", "16", "Landing"], "each once, and only what can be used");
        assert_eq!(p.entries[2].url, "https://video.example.com/7");
        assert!(fetch::is_picture_link(&p.entries[1].url) && p.entries[1].url.starts_with("https://live.example.com/1/16?format=png#"));
        let Page::Pictures(two) = read(album, "https://example.com/album/1", 1).unwrap() else { panic!() };
        assert_eq!(two.entries.len(), 1);

        let commons = r#"[[3, "https://upload.example.org/B%C3%ADa.jpg?utm=1", {"filename": "B\u00eda", "extension": "jpg", "title": "File:B\u00eda.jpg", "page": "Category:Bays_of_Spain"}], [6, "https://example.org/sub", {}]]"#;
        let Page::Pictures(p) = read(commons, "https://example.org/c", 200).unwrap() else { panic!() };
        assert_eq!((p.title.as_str(), p.entries[0].title.as_str()), ("Bays of Spain", "Bía"));
        // Every picture has the album's title: their own names tell them apart.
        let post = r#"[[3, "https://e.org/a.jpg", {"filename": "a", "extension": "jpg", "title": "Trip"}], [3, "https://e.org/b.jpg", {"filename": "b", "extension": "jpg", "title": "Trip"}]]"#;
        let Page::Pictures(p) = read(post, "https://e.org/c", 200).unwrap() else { panic!() };
        assert_eq!((p.title.as_str(), p.entries[1].title.as_str()), ("Trip", "b"));

        assert_eq!(read(r#"[[6, "https://e.org/me/gallery", {}]]"#, "https://e.org/me", 9).unwrap(), Page::LeadsTo("https://e.org/me/gallery".into()));
        assert_eq!(read(r#"[[6, "https://e.org/1", {"title": "One"}], [6, "https://e.org/2", {}]]"#, "https://e.org/me", 9).unwrap(), Page::Albums(vec!["One".into(), String::new()]));
        assert_eq!(read("", "https://e.org", 9).unwrap(), Page::Pictures(Playlist { title: String::new(), entries: Vec::new() }));
    }

    #[test]
    fn only_plain_pages_are_asked_about() {
        let mut tools = Tools::none();
        assert!(!may_be_one(&tools, "https://example.com/album/1"), "no gallery-dl");
        tools.gallery_dl = Some("gallery-dl.exe".into());
        assert!(may_be_one(&tools, " https://example.com/gallery/1 "));
        for not in ["https://www.youtube.com/watch?v=YE7VzlLtp-4", "https://youtu.be/YE7VzlLtp-4", "https://example.com/a.jpg", "https://example.com/playlist/1", "C:\\a.jpg"] {
            assert!(!may_be_one(&tools, not), "{not}");
        }
    }

    #[test]
    fn failures_are_explained() {
        let e = "[site][warning] slow\n[site][error] AuthRequired: 'authenticated cookies' needed\n";
        assert!(explain(e, None).starts_with("This page needs a sign-in. If you"));
        assert!(explain(e, Some(&SignIn::Browser(fetch::Browser::Firefox))).contains("Firefox"));
        assert!(explain("[site][error] NotFoundError: Requested gallery could not be found", None).starts_with("There is no such page"));
        assert_eq!(args("https://e.org/x", None, 200).join(" "), "--no-input --no-colors -j -o output.jsonl=false -o cookies-update=false --range 1-200 -- https://e.org/x");
    }

    #[test]
    fn leads_to_rejects_loopback_and_link_local_redirects() {
        for bad in [
            "http://127.0.0.1:7865/api/v1/health",
            "http://localhost:8188/prompt",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:7865/secret",
        ] {
            let json = format!(r#"[[6, "{bad}", {{}}]]"#);
            assert!(read(&json, "https://e.org/me", 9).is_err(), "read should reject {bad}");
            let mut visited = Vec::new();
            let res = list_with("https://e.org/me", 9, |p| {
                visited.push(p.to_string());
                Ok(json.clone())
            });
            assert!(res.is_err(), "list should reject redirect to {bad}");
            assert_eq!(visited, ["https://e.org/me"], "must never fetch the blocked target {bad}");
        }
    }
}
