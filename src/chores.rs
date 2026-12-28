//! What goes on by itself beside the queue: looking at followed channels, upscaling what lands
//! in the watched folder, and keeping yt-dlp up to date.
//!
//! The window and the background server both run this, on their own queue. A lock file per
//! chore lets one of them do it at a time; when that one closes, the other takes over.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::fetch;
use crate::follow::Follows;
use crate::media::{IMAGE_EXTENSIONS, VIDEO_EXTENSIONS};
use crate::options::Wish;
use crate::prefs::{self, Prefs};
use crate::queue::{CompanionBackend, ItemState};
use crate::watch::{Seen, Watcher};

/// How often to look into the watched folder when enabled.
const LOOK: Duration = Duration::from_secs(5);
/// How often to see whether a followed channel, yt-dlp, or a newly enabled watched folder is due.
const DUE: Duration = Duration::from_secs(60);
/// Brief wait while the app is still locating tools on startup.
const STARTUP_WAIT: Duration = Duration::from_secs(1);

/// The thread doing the chores, until this is dropped.
pub struct Chores {
    signal: Arc<(Mutex<Signal>, Condvar)>,
}

#[derive(Default)]
struct Signal {
    stop: bool,
    /// The watched folder was changed: look at it now.
    look: bool,
}

impl Chores {
    /// Wakes the chores thread immediately (e.g. after watch folder settings change).
    pub fn wake(&self) {
        self.signal.0.lock().unwrap_or_else(|e| e.into_inner()).look = true;
        self.signal.1.notify_all();
    }
}

impl Drop for Chores {
    fn drop(&mut self) {
        self.signal.0.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        self.signal.1.notify_all();
    }
}

fn dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME))
}

/// The lock `name`, if no other program has it.
fn lock(name: &str) -> Option<File> {
    let dir = dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let f = File::options().create(true).truncate(false).write(true).open(dir.join(name)).ok()?;
    f.try_lock().ok().map(|()| f)
}

/// Starts doing the chores for `backend`'s queue on a single condvar-timed thread.
pub fn start(backend: Arc<dyn CompanionBackend>, prefs: fn() -> Prefs) -> Chores {
    let signal = Arc::new((Mutex::new(Signal::default()), Condvar::new()));
    let worker_signal = Arc::clone(&signal);
    let _ = std::thread::Builder::new().name("upscaler-chores".into()).spawn(move || {
        let mut next_follow = Instant::now();
        let mut next_watch = Instant::now();
        let mut folder: Option<Folder> = None;
        loop {
            let wait = {
                let Some(tools) = backend.tools() else {
                    let guard = worker_signal.0.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.stop {
                        return;
                    }
                    let (guard, _) = worker_signal.1.wait_timeout(guard, STARTUP_WAIT).unwrap_or_else(|e| e.into_inner());
                    if guard.stop {
                        return;
                    }
                    continue;
                };
                let now = Instant::now();
                if now >= next_watch {
                    let set = prefs().watch;
                    if folder.as_ref().is_some_and(|f| !set.on || set.folder.as_deref() != Some(&f.path)) {
                        folder = None;
                    }
                    if folder.is_none()
                        && let Some(watched) = crate::app_data_file("watched.toml")
                    {
                        folder = Folder::open(&set, &watched);
                    }
                    if let Some(f) = &mut folder {
                        f.look(&*backend, &set.output_dir().unwrap_or_default(), &set.preset);
                    }
                    next_watch = Instant::now() + if folder.is_some() { LOOK } else { DUE };
                }
                if Instant::now() >= next_follow {
                    if let Some(_alone) = lock("follows-check.lock")
                        && let Some(follows) = Follows::open()
                        && let Err(e) = follows.check(&*backend, false)
                    {
                        tracing::warn!("followed channels: {e:#}");
                    }
                    fetch::update_daily(&tools);
                    next_follow = Instant::now() + DUE;
                }
                next_watch.min(next_follow).saturating_duration_since(Instant::now())
            };
            let guard = worker_signal.0.lock().unwrap_or_else(|e| e.into_inner());
            let (mut guard, _) = worker_signal.1.wait_timeout_while(guard, wait, |s| !s.stop && !s.look).unwrap_or_else(|e| e.into_inner());
            if guard.stop {
                return;
            }
            if std::mem::take(&mut guard.look) {
                next_watch = Instant::now();
            }
        }
    });
    Chores { signal }
}

/// The watched folder, as set in the window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchPrefs {
    pub on: bool,
    pub folder: Option<PathBuf>,
    /// Where the upscaled files go; none: "Upscaled" inside the folder.
    pub output: Option<PathBuf>,
    /// The preset for them; none: the usual settings.
    pub preset: Option<String>,
}

impl WatchPrefs {
    pub fn output_dir(&self) -> Option<PathBuf> {
        self.output.clone().or_else(|| self.folder.as_ref().map(|f| f.join("Upscaled")))
    }
}

/// A file that needs nothing more, unless it changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Settled {
    name: String,
    len: u64,
    modified: u64,
}

impl Settled {
    fn of(path: &Path) -> Option<Self> {
        let m = std::fs::metadata(path).ok()?;
        let modified = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        Some(Self { name: path.file_name()?.to_string_lossy().into_owned(), len: m.len(), modified })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    folder: PathBuf,
    settled: Vec<Settled>,
}

struct Folder {
    path: PathBuf,
    file: PathBuf,
    kept: Kept,
    watcher: Watcher,
    /// Handed to the queue: when, and whether the queue has shown it since.
    going: HashMap<PathBuf, (Instant, bool)>,
    /// Files that failed (e.g. missing `.cube` LUT or transient GPU/config error) in this session,
    /// keyed with their file metadata and the active preset so they don't loop-retry, yet are NOT
    /// permanently poisoned in `watched.toml` once the user fixes the preset or restarts.
    failed: HashMap<PathBuf, (Settled, Option<String>)>,
    _alone: File,
}

fn load(file: &Path) -> Kept {
    std::fs::read_to_string(file).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
}

impl Folder {
    /// Begins watching if it is turned on and no other program does it. What is in a folder
    /// when it is chosen stays as it is: only what comes later is upscaled.
    fn open(set: &WatchPrefs, file: &Path) -> Option<Self> {
        if !file.exists() && !set.on {
            return None;
        }
        let path = set.folder.clone().filter(|p| p.is_dir());
        let alone = lock("watched.lock")?;
        let Some(path) = path.filter(|_| set.on) else {
            // Turned off: what lands there from now on isn't meant for it.
            if !set.on {
                let _ = std::fs::remove_file(file);
            }
            return None;
        };
        Some(Self::begin(path, file, alone))
    }

    fn begin(path: PathBuf, file: &Path, alone: File) -> Self {
        let kept = load(file);
        let mut f = Self { path, file: file.to_path_buf(), kept, watcher: Watcher::default(), going: HashMap::new(), failed: HashMap::new(), _alone: alone };
        if f.kept.folder != f.path {
            let there = std::fs::read_dir(&f.path).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| crate::media::is_media_file(p));
            f.kept = Kept { folder: f.path.clone(), settled: there.filter_map(|p| Settled::of(&p)).collect() };
            f.save();
        }
        tracing::info!(folder = %f.path.display(), "watching for new files");
        f
    }

    fn save(&self) {
        let done = toml::to_string_pretty(&self.kept).map_err(std::io::Error::other).and_then(|t| prefs::atomic_write(&self.file, t));
        if let Err(e) = done {
            tracing::warn!("could not save {}: {e}", self.file.display());
        }
    }

    fn settle(&mut self, path: &Path) {
        if let Some(s) = Settled::of(path) {
            self.kept.settled.retain(|x| x.name != s.name);
            self.kept.settled.push(s);
            self.save();
        }
    }

    /// Hands files that have finished arriving to the queue, and remembers those it is done with.
    fn look(&mut self, backend: &dyn CompanionBackend, output: &Path, preset: &Option<String>) {
        let items = backend.items();
        let mut done = Vec::new();
        let mut failed = Vec::new();
        for (path, (since, shown)) in &mut self.going {
            match items.iter().rfind(|i| i.path.as_deref() == Some(path)) {
                Some(i) => {
                    *shown = true;
                    if matches!(i.state, ItemState::Done | ItemState::Unusable) {
                        done.push(path.clone());
                    } else if i.state == ItemState::Failed {
                        failed.push(path.clone());
                    }
                }
                // Taken off the list by the user, or never taken up.
                None if *shown || since.elapsed() > Duration::from_secs(60) => done.push(path.clone()),
                None => {}
            }
        }
        for p in done {
            self.going.remove(&p);
            self.failed.remove(&p);
            self.settle(&p);
        }
        for p in failed {
            self.going.remove(&p);
            if let Some(s) = Settled::of(&p) {
                self.failed.insert(p, (s, preset.clone()));
            }
        }
        let known: Vec<String> = VIDEO_EXTENSIONS.iter().chain(IMAGE_EXTENSIONS).map(|e| (*e).to_string()).collect();
        let ready = match self.watcher.settled(&self.path, &known) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("{e:#}");
                return;
            }
        };
        // Names gone from the folder needn't be remembered.
        let there: std::collections::HashSet<String> = self.watcher.names().collect();
        let before = self.kept.settled.len();
        self.kept.settled.retain(|s| there.contains(&s.name));
        self.failed.retain(|_, (s, _)| there.contains(&s.name));
        if self.kept.settled.len() != before {
            self.save();
        }
        for path in ready {
            let Some(meta) = Settled::of(&path) else { continue };
            if self.going.contains_key(&path)
                || path.to_string_lossy().contains(".partial.")
                || self.kept.settled.contains(&meta)
                || self.failed.get(&path).is_some_and(|(s, p)| *s == meta && p == preset)
            {
                continue;
            }
            match backend.ingest_watched(path.clone(), output.to_path_buf(), Wish { preset: preset.clone(), ..Wish::default() }) {
                Ok(()) => {
                    self.failed.remove(&path);
                    self.going.insert(path, (Instant::now(), false));
                }
                Err(e) => {
                    tracing::warn!("{}: {e:#}", path.display());
                    self.failed.insert(path, (meta, preset.clone()));
                }
            }
        }
    }
}

impl Watcher {
    /// The names seen by the last look.
    fn names(&self) -> impl Iterator<Item = String> + '_ {
        self.seen().filter_map(|(p, _): (&PathBuf, &Seen)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{IngestMode, ItemSnapshot, tests::Fake};

    #[test]
    fn only_new_files_are_upscaled_once_even_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("upscaler-watched-{}", std::process::id()));
        let (folder, file, out) = (dir.join("in"), dir.join("watched.toml"), dir.join("out"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("old.mp4"), b"old").unwrap();
        let alone = || File::options().create(true).truncate(false).write(true).open(dir.join("l")).unwrap();
        let backend = Fake::default();
        let mut f = Folder::begin(folder.clone(), &file, alone());
        std::fs::write(folder.join("new.mp4"), b"new").unwrap();
        std::fs::write(folder.join("notes.txt"), b"x").unwrap();
        f.look(&backend, &out, &Some("TV".into()));
        assert!(backend.watched.lock().unwrap().is_empty(), "still arriving, for all it knows");
        f.look(&backend, &out, &Some("TV".into()));
        f.look(&backend, &out, &Some("TV".into()));
        assert_eq!(*backend.watched.lock().unwrap(), [(folder.join("new.mp4"), out.clone(), Wish { preset: Some("TV".into()), ..Wish::default() })]);
        // Restarted before it was finished: again. After: not again.
        for (state, times) in [(ItemState::Working, 2), (ItemState::Done, 2)] {
            let mut item = ItemSnapshot::placeholder(1, "new.mp4".into(), IngestMode::Upscale);
            (item.state, item.path) = (state, Some(folder.join("new.mp4")));
            *backend.items.lock().unwrap() = vec![item];
            f.look(&backend, &out, &Some("TV".into()));
            f = Folder::begin(folder.clone(), &file, alone());
            f.look(&backend, &out, &Some("TV".into()));
            f.look(&backend, &out, &Some("TV".into()));
            assert_eq!(backend.watched.lock().unwrap().len(), times, "{state:?}");
        }
        // Replaced by another file of the same name: that one is new.
        std::fs::write(folder.join("new.mp4"), b"different").unwrap();
        f.look(&backend, &out, &Some("TV".into()));
        f.look(&backend, &out, &Some("TV".into()));
        assert_eq!(backend.watched.lock().unwrap().len(), 3);
        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_watched_files_do_not_poison_watched_toml_and_retry_on_preset_change_or_restart() {
        let dir = std::env::temp_dir().join(format!("upscaler-watched-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (folder, file, out) = (dir.join("in"), dir.join("watched.toml"), dir.join("out"));
        std::fs::create_dir_all(&folder).unwrap();
        let alone = || File::options().create(true).truncate(false).write(true).open(dir.join("l")).unwrap();
        let backend = Fake::default();
        let mut f = Folder::begin(folder.clone(), &file, alone());

        let clip = folder.join("clip.mp4");
        std::fs::write(&clip, b"video").unwrap();
        f.look(&backend, &out, &Some("BrokenCube".into()));
        f.look(&backend, &out, &Some("BrokenCube".into()));
        assert_eq!(backend.watched.lock().unwrap().len(), 1);

        // Simulate missing .cube failure in queue: must NOT settle in watched.toml, nor loop-retry under same preset.
        let mut item = ItemSnapshot::placeholder(1, "clip.mp4".into(), IngestMode::Upscale);
        (item.state, item.path, item.error) = (ItemState::Failed, Some(clip.clone()), Some("missing .cube".into()));
        *backend.items.lock().unwrap() = vec![item];
        f.look(&backend, &out, &Some("BrokenCube".into()));
        f.look(&backend, &out, &Some("BrokenCube".into()));
        assert_eq!(backend.watched.lock().unwrap().len(), 1, "does not tight-loop under same broken preset");
        assert!(load(&file).settled.is_empty(), "failed item must not be persisted as settled");

        // Changing preset retries the file cleanly.
        f.look(&backend, &out, &Some("FixedPreset".into()));
        assert_eq!(backend.watched.lock().unwrap().len(), 2, "preset fix retries previously failed file");

        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
