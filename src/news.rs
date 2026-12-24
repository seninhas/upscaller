//! Says when a newer version is out. It never installs anything.
//!
//! At most once a day the window asks GitHub which release is the latest, with the `curl` that is
//! part of Windows. The question says nothing about the user or the PC. What was found is kept in
//! `%APPDATA%\Upscaler\news.json`, for Upscaler and Cubiculum together, with the switch to turn
//! it off.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::studio::store::Store;
use crate::{ffmpeg, prefs};

const LATEST: &str = "https://api.github.com/repos/seninhas/upscaller/releases/latest";
const PAGE: &str = "https://github.com/seninhas/upscaller/releases/tag/v";
const EVERY: Duration = Duration::from_secs(24 * 3600);

/// "0.4.0" in numbers. Nothing else counts as a version, so no other text reaches the window
/// or a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Version(u32, u32, u32);

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.').map(|p| p.parse().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit())));
        let v = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(v)
    }

    fn mine() -> Option<Self> {
        Self::parse(env!("CARGO_PKG_VERSION"))
    }

    /// Where it says what is new, and where to get it.
    pub fn page(self) -> String {
        format!("{PAGE}{self}")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct News {
    /// The user doesn't want to be told.
    pub off: bool,
    /// When GitHub was last asked, in seconds since 1970.
    checked: u64,
    latest: Option<Version>,
    /// The user has seen the line about this version, and closed it.
    hidden: Option<Version>,
}

fn store() -> Option<Store> {
    prefs::data_dir().map(|d| Store::at(d.join("news.json")))
}

impl News {
    pub fn load() -> Self {
        store().and_then(|s| s.read().ok()).unwrap_or_default()
    }

    fn change(f: impl FnOnce(&mut Self)) -> Self {
        let changed = store().context("no settings folder").and_then(|s| {
            s.change(|n: &mut Self| {
                f(n);
                n.clone()
            })
        });
        changed.unwrap_or_else(|e| {
            tracing::warn!("{e:#}");
            Self::load()
        })
    }

    pub fn turn(off: bool) -> Self {
        Self::change(|n| n.off = off)
    }

    pub fn hide(version: Version) -> Self {
        Self::change(|n| n.hidden = Some(version))
    }

    /// The version to tell about, if there is one.
    pub fn newer(&self) -> Option<Version> {
        self.newer_than(Version::mine()?)
    }

    fn newer_than(&self, mine: Version) -> Option<Version> {
        self.latest.filter(|&v| !self.off && v > mine && self.hidden.is_none_or(|h| v > h))
    }

    fn due(&self, now: u64) -> bool {
        // A clock that was set back doesn't stop it for long.
        !self.off && (now < self.checked || now - self.checked >= EVERY.as_secs())
    }
}

/// Asks GitHub if that wasn't done today, and says what is known.
pub fn look() -> News {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if !News::load().due(now) {
        return News::load();
    }
    // Written down first: offline, or with both windows open, it is still asked once.
    let mut mine = false;
    let news = News::change(|n| {
        mine = n.due(now);
        if mine {
            n.checked = now;
        }
    });
    if !mine {
        return news;
    }
    match ask() {
        Ok(v) => News::change(|n| n.latest = Some(v)),
        Err(e) => {
            tracing::info!("couldn't look for a new version: {e:#}");
            news
        }
    }
}

fn ask() -> Result<Version> {
    let out = ffmpeg::windows_tool("curl.exe", Path::new("."))
        .args(["-q", "--fail", "--silent", "--show-error", "--proto", "=https", "--ssl-revoke-best-effort", "--max-time", "20", "--max-filesize", "1000000", LATEST])
        .stdout(std::process::Stdio::piped())
        .output()
        .context("starting curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    latest_in(&out.stdout)
}

/// The version in GitHub's answer about its latest release.
fn latest_in(answer: &[u8]) -> Result<Version> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let release: Release = serde_json::from_slice(answer).context("GitHub's answer")?;
    Version::parse(&release.tag_name).context("the latest release has no version number")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(v("v0.10.0") > v("0.9.9") && v("1.0.0") > v("0.99.0"));
        assert_eq!(v("v0.4.0").page(), "https://github.com/seninhas/upscaller/releases/tag/v0.4.0");
        for no in ["", "v1", "1.2", "1.2.3.4", "1.2.3-beta", "1.2.+3", "1.2.x", "1.2.3/../x", "99999999999.0.0"] {
            assert_eq!(Version::parse(no), None, "{no}");
        }
        assert!(Version::mine().is_some());
    }

    #[test]
    fn only_a_newer_version_is_news_and_only_until_it_is_closed() {
        let mut n = News { latest: Some(v("0.5.0")), ..News::default() };
        assert_eq!(n.newer_than(v("0.4.0")), Some(v("0.5.0")));
        assert_eq!((n.newer_than(v("0.5.0")), n.newer_than(v("0.6.0"))), (None, None));
        n.hidden = Some(v("0.5.0"));
        assert_eq!(n.newer_than(v("0.4.0")), None);
        n.latest = Some(v("0.5.1"));
        assert_eq!(n.newer_than(v("0.4.0")), Some(v("0.5.1")));
        n.off = true;
        assert_eq!(n.newer_than(v("0.4.0")), None);
    }

    #[test]
    fn github_is_asked_once_a_day_at_most() {
        let day = EVERY.as_secs();
        let mut n = News { checked: 10 * day, ..News::default() };
        assert!(!n.due(10 * day) && !n.due(11 * day - 1) && n.due(11 * day));
        assert!(n.due(9 * day), "the clock was set back");
        n.off = true;
        assert!(!n.due(20 * day));
    }

    #[test]
    fn the_answer_is_read_for_its_version_only() {
        assert_eq!(latest_in(br#"{"tag_name":"v0.4.0","html_url":"https://elsewhere.example","body":"x"}"#).unwrap(), v("0.4.0"));
        assert!(latest_in(br#"{"tag_name":"nightly"}"#).is_err() && latest_in(b"<html>").is_err());
    }

    /// Asks GitHub for real.
    #[test]
    #[ignore]
    fn github_answers() {
        println!("{}", ask().unwrap());
    }
}
