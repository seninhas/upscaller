//! Followed channels and playlists: looked at every few hours, and their new videos added to
//! the queue. What was there when the following began counts as seen, so that it never
//! downloads a whole back catalogue.
//!
//! Kept in `%APPDATA%\Upscaler\follows.toml`, which the window and the background server
//! share. One of them checks at a time (see `chores.rs`).

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::fetch::{self, PlaylistEntry};
use crate::options::Wish;
use crate::queue::{CompanionBackend, IngestMode};

/// How often to look for new videos.
pub const EVERY: Duration = Duration::from_secs(6 * 3600);
/// At most this many new videos from one check; the rest come with the next ones.
pub const MOST_NEW: usize = 10;
/// With less free space than this, new videos wait.
pub const MIN_FREE: u64 = 20_000_000_000;
/// A channel lists its newest videos first, so a few are enough. A playlist may add at its end.
const LOOK_CHANNEL: usize = 30;
const LOOK_PLAYLIST: usize = 1000;
/// Ids remembered per channel.
const KEEP_SEEN: usize = 3000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Follow {
    pub id: String,
    pub url: String,
    pub title: String,
    /// What to do with its new videos, and how.
    pub mode: IngestMode,
    #[serde(skip_serializing_if = "Wish::is_none")]
    pub wish: Wish,
    /// When it was last looked at, in Unix seconds.
    pub checked: u64,
    /// What went wrong the last time, if anything.
    pub error: Option<String>,
    /// How many videos it has brought so far.
    pub added: u64,
    pub seen: Vec<String>,
}

/// What a phone or the window shows of one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    pub id: String,
    pub url: String,
    pub title: String,
    pub mode: IngestMode,
    #[serde(flatten)]
    pub wish: Wish,
    pub checked: u64,
    pub error: Option<String>,
    pub added: u64,
}

impl From<Follow> for Shown {
    fn from(f: Follow) -> Self {
        Self { id: f.id, url: f.url, title: f.title, mode: f.mode, wish: f.wish, checked: f.checked, error: f.error, added: f.added }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    follows: Vec<Follow>,
}

/// The file they are kept in.
#[derive(Debug, Clone)]
pub struct Follows {
    path: PathBuf,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Follows {
    pub fn open() -> Option<Self> {
        std::env::var_os("APPDATA").map(|a| Self::at(&PathBuf::from(a).join(crate::APP_NAME).join("follows.toml")))
    }

    pub fn at(path: &Path) -> Self {
        Self { path: path.to_path_buf() }
    }

    /// Reads the list, lets `change` alter it, and writes it back if it did, all under a lock.
    fn with<T>(&self, change: impl FnOnce(&mut Vec<Follow>) -> T) -> Result<T> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock = File::options().create(true).truncate(false).write(true).open(&lock_path).with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock().with_context(|| format!("locking {}", lock_path.display()))?;
        let mut kept: Kept = match std::fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", self.path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Kept::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let before = kept.follows.clone();
        let answer = change(&mut kept.follows);
        if kept.follows != before {
            let text = toml::to_string_pretty(&kept)?;
            crate::prefs::atomic_write(&self.path, text).with_context(|| format!("writing {}", self.path.display()))?;
        }
        Ok(answer)
    }

    pub fn list(&self) -> Result<Vec<Follow>> {
        self.with(|f| f.clone())
    }

    pub fn shown(&self) -> Result<Vec<Shown>> {
        Ok(self.list()?.into_iter().map(Shown::from).collect())
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        self.with(|f| {
            let before = f.len();
            f.retain(|x| x.id != id);
            f.len() != before
        })
    }

    pub fn set_mode(&self, id: &str, mode: IngestMode) -> Result<()> {
        self.with(|f| {
            if let Some(x) = f.iter_mut().find(|x| x.id == id) {
                x.mode = mode;
            }
        })
    }

    /// The preset for its new videos; none: the usual settings. The last one to choose counts:
    /// this, or what a phone wished for before.
    pub fn set_preset(&self, id: &str, preset: Option<String>) -> Result<()> {
        self.with(|f| {
            if let Some(x) = f.iter_mut().find(|x| x.id == id) {
                x.wish = Wish { preset, ..Wish::default() };
            }
        })
    }

    /// Follows the channel or playlist at `url`. Everything in it now counts as seen. One that
    /// is followed already only gets the new mode and wish.
    pub fn add(&self, backend: &dyn CompanionBackend, url: &str, mode: IngestMode, wish: Wish) -> Result<Shown> {
        let url = fetch::channel_videos(url.trim());
        if !fetch::is_collection_link(&url) {
            bail!("Only a channel or a playlist can be followed.");
        }
        let updated = self.with(|f| {
            let x = f.iter_mut().find(|x| x.url == url)?;
            x.mode = mode;
            if !wish.is_none() {
                x.wish = wish.clone();
            }
            Some(Shown::from(x.clone()))
        })?;
        if let Some(shown) = updated {
            return Ok(shown);
        }
        let list = backend.playlist(&url, look(&url))?;
        let new = Follow {
            id: crate::library::new_key(),
            title: if list.title.is_empty() { url.clone() } else { list.title },
            url,
            mode,
            wish,
            checked: now(),
            seen: list.entries.iter().map(|e| e.id.clone()).collect(),
            ..Follow::default()
        };
        self.with(|f| {
            if !f.iter().any(|x| x.url == new.url) {
                f.push(new.clone());
            }
        })?;
        Ok(new.into())
    }

    /// Looks at every one that is due (or at all with `anyway`) and hands the new videos to
    /// `backend`. Returns how many there were.
    pub fn check(&self, backend: &dyn CompanionBackend, anyway: bool) -> Result<usize> {
        let mut total = 0;
        for f in self.list()? {
            if !anyway && now().saturating_sub(f.checked) < EVERY.as_secs() {
                continue;
            }
            let free = crate::job::free_space(&backend.download_dir());
            let (added, error) = if free.is_some_and(|b| b < MIN_FREE) {
                (Vec::new(), Some("Less than 20 GB is free, so nothing was downloaded.".to_string()))
            } else {
                match backend.playlist(&f.url, look(&f.url)) {
                    Err(e) => (Vec::new(), Some(format!("{e:#}"))),
                    Ok(list) => hand_over(backend, &f, &list.entries),
                }
            };
            total += added.len();
            if !added.is_empty() {
                tracing::info!(new = added.len(), "new videos from a followed channel");
            }
            self.with(|all| {
                // Gone meanwhile if it was removed.
                if let Some(x) = all.iter_mut().find(|x| x.id == f.id) {
                    x.checked = now();
                    x.error = error;
                    x.added += added.len() as u64;
                    x.seen.extend(added);
                    let extra = x.seen.len().saturating_sub(KEEP_SEEN);
                    x.seen.drain(..extra);
                }
            })?;
        }
        Ok(total)
    }
}

fn look(url: &str) -> usize {
    if fetch::is_channel_link(url) { LOOK_CHANNEL } else { LOOK_PLAYLIST }
}

/// Adds the new ones to the queue. A video that can't be added stays new for the next check.
fn hand_over(backend: &dyn CompanionBackend, f: &Follow, entries: &[PlaylistEntry]) -> (Vec<String>, Option<String>) {
    let (mut added, mut error) = (Vec::new(), None);
    for e in new_ones(&f.seen, entries, fetch::is_channel_link(&f.url)) {
        let url = match fetch::companion_link(&e.url) {
            Ok(u) => u,
            Err(err) => {
                tracing::warn!(follow = %f.id, url = %e.url, "skipped unsafe followed playlist entry: {err:#}");
                error = Some(format!("{err:#}"));
                continue;
            }
        };
        match backend.ingest_link(url, f.mode, f.wish.clone(), None) {
            Ok(_) => added.push(e.id.clone()),
            Err(e) => error = Some(format!("{e:#}")),
        }
    }
    (added, error)
}

/// The videos not seen yet, oldest first, at most [`MOST_NEW`]. Ones that are live or haven't
/// begun yet wait until they are over.
fn new_ones<'a>(seen: &[String], entries: &'a [PlaylistEntry], newest_first: bool) -> Vec<&'a PlaylistEntry> {
    let seen: HashSet<&str> = seen.iter().map(String::as_str).collect();
    let mut new: Vec<_> = entries.iter().filter(|e| !e.live && !seen.contains(e.id.as_str())).collect();
    if newest_first {
        new.reverse();
    }
    new.truncate(MOST_NEW);
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, live: bool) -> PlaylistEntry {
        PlaylistEntry { id: id.into(), url: format!("https://e.com/{id}"), title: id.into(), seconds: None, live }
    }

    #[test]
    fn only_unseen_finished_videos_come_oldest_first_and_ten_at_most() {
        let e = [entry("5", true), entry("4", false), entry("3", false), entry("2", false), entry("1", false)];
        let ids = |v: Vec<&PlaylistEntry>| v.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(new_ones(&["1".into(), "2".into()], &e, true)), ["3", "4"]);
        assert_eq!(ids(new_ones(&["1".into(), "2".into()], &e, false)), ["4", "3"]);
        let many: Vec<_> = (0..30).map(|k| entry(&format!("v{k}"), false)).collect();
        let got = ids(new_ones(&[], &many, true));
        assert_eq!((got.len(), got[0].as_str()), (MOST_NEW, "v29"));
    }

    #[test]
    fn following_brings_only_what_comes_after_and_retries_what_was_refused() {
        let dir = std::env::temp_dir().join(format!("upscaler-follow-check-{}", std::process::id()));
        let f = Follows::at(&dir.join("follows.toml"));
        let backend = crate::queue::tests::Fake::default();
        let set = |ids: &[&str]| *backend.playlist.lock().unwrap() = fetch::Playlist { title: "Name".into(), entries: ids.iter().map(|i| entry(i, false)).collect() };
        set(&["b", "a"]);
        let shown = f.add(&backend, "https://www.youtube.com/@name", IngestMode::DownloadOnly, Wish::default()).unwrap();
        assert_eq!((shown.title.as_str(), shown.url.as_str()), ("Name", "https://www.youtube.com/@name/videos"));
        let wish = Wish::parse(Some("natural"), Some("4k"));
        assert_eq!(f.add(&backend, "https://www.youtube.com/@name/", IngestMode::Upscale, wish.clone()).unwrap().id, shown.id);
        assert!(f.add(&backend, "https://www.youtube.com/watch?v=a", IngestMode::Queue, wish.clone()).is_err());
        assert_eq!(f.check(&backend, true).unwrap(), 0);
        set(&["refused", "c", "b", "a"]);
        assert_eq!(f.check(&backend, false).unwrap(), 0, "not due yet");
        assert_eq!(f.check(&backend, true).unwrap(), 1);
        assert_eq!(*backend.links.lock().unwrap(), [("https://e.com/c".to_string(), IngestMode::Upscale, wish)]);
        let now = &f.list().unwrap()[0];
        assert_eq!((now.added, now.error.as_deref()), (1, Some("no")));
        assert!(!now.seen.contains(&"refused".to_string()));
        assert_eq!(f.check(&backend, true).unwrap(), 0);
        // A preset chosen here takes the place of what the phone wished for.
        f.set_preset(&shown.id, Some("TV".into())).unwrap();
        set(&["d", "c", "b", "a"]);
        assert_eq!(f.check(&backend, true).unwrap(), 1);
        assert_eq!(backend.links.lock().unwrap().last().unwrap().2, Wish { preset: Some("TV".into()), ..Wish::default() });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_list_survives_and_changes_under_its_lock() {
        let dir = std::env::temp_dir().join(format!("upscaler-follow-{}", std::process::id()));
        let f = Follows::at(&dir.join("follows.toml"));
        assert!(f.list().unwrap().is_empty());
        f.with(|v| v.push(Follow { id: "a".into(), url: "u".into(), ..Follow::default() })).unwrap();
        f.set_mode("a", IngestMode::Upscale).unwrap();
        assert_eq!(Follows::at(&dir.join("follows.toml")).list().unwrap()[0].mode, IngestMode::Upscale);
        assert!(f.remove("a").unwrap() && !f.remove("a").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mode_update_without_wish_preserves_desktop_preset() {
        let dir = std::env::temp_dir().join(format!("upscaler-follow-preset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let f = Follows::at(&dir.join("follows.toml"));
        let backend = crate::queue::tests::Fake::default();
        let shown = f.add(&backend, "https://www.youtube.com/@cinema", IngestMode::Queue, Wish::default()).unwrap();
        f.set_preset(&shown.id, Some("Film 4K".into())).unwrap();

        // Phone toggles mode to Upscale without sending style/size (empty Wish): desktop preset survives.
        let updated = f.add(&backend, "https://www.youtube.com/@cinema", IngestMode::Upscale, Wish::default()).unwrap();
        assert_eq!(updated.mode, IngestMode::Upscale);
        assert_eq!(updated.wish, Wish { preset: Some("Film 4K".into()), ..Wish::default() });
        assert_eq!(f.list().unwrap()[0].wish.preset.as_deref(), Some("Film 4K"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hand_over_rejects_loopback_and_link_local_playlist_entries() {
        let backend = crate::queue::tests::Fake::default();
        let follow = Follow {
            id: "f1".into(),
            url: "https://www.youtube.com/playlist?list=PL123".into(),
            mode: IngestMode::Upscale,
            ..Follow::default()
        };
        let entries = vec![
            PlaylistEntry { id: "bad1".into(), url: "http://127.0.0.1:7865/api/v1/health".into(), title: "local".into(), seconds: None, live: false },
            PlaylistEntry { id: "bad2".into(), url: "http://169.254.169.254/latest/meta-data/".into(), title: "meta".into(), seconds: None, live: false },
            entry("good1", false),
        ];
        let (added, err) = hand_over(&backend, &follow, &entries);
        assert_eq!(added, ["good1"]);
        assert!(err.is_some(), "rejected SSRF entries should record an error");
        let ingested: Vec<_> = backend.links.lock().unwrap().iter().map(|(u, _, _)| u.clone()).collect();
        assert_eq!(ingested, ["https://e.com/good1"]);
    }
}
