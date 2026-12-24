//! `upscaler watch`: the "automated" part. Scan a folder, upscale whatever new video settles
//! there, one job at a time, forever.
//!
//! Why polling and not file-change notifications: a file is announced the moment a copy
//! *starts*, and a half-copied video is exactly what must not be picked up. Polling with a
//! "same size and modification time on two scans in a row" rule handles copies, downloads and
//! renders uniformly, needs no extra dependency, and costs one directory listing every few
//! seconds.
//!
//! One job at a time on purpose: two encodes on one GPU share NVENC/NVDEC and VRAM, and are
//! slower together than one after the other.
//!
//! A file is done when its output exists (outputs only appear by rename, see `job.rs`), so
//! restarting the watcher never redoes work. A failed file is remembered and skipped until
//! the watcher restarts or the file changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

/// What the last scan saw of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub struct Watcher {
    last: HashMap<PathBuf, Seen>,
    failed: HashMap<PathBuf, Seen>,
}

impl Watcher {
    /// Files in `dir` with one of `extensions` that have not changed since the previous call,
    /// sorted by name so the order is predictable.
    pub fn settled(&mut self, dir: &Path, extensions: &[String]) -> Result<Vec<PathBuf>> {
        let mut now = HashMap::new();
        for entry in std::fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let wanted = path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .is_some_and(|e| extensions.iter().any(|x| x.eq_ignore_ascii_case(&e)));
            if !wanted || !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let meta = entry.metadata()?;
            now.insert(path, Seen { len: meta.len(), modified: meta.modified().ok() });
        }
        Ok(self.update(now))
    }

    /// The decision, separate from the file system so it can be tested.
    pub fn update(&mut self, now: HashMap<PathBuf, Seen>) -> Vec<PathBuf> {
        let mut ready: Vec<PathBuf> = now
            .iter()
            .filter(|(p, s)| self.last.get(*p) == Some(s) && s.len > 0 && self.failed.get(*p) != Some(s))
            .map(|(p, _)| p.clone())
            .collect();
        ready.sort();
        self.last = now;
        ready
    }

    /// What the last call saw.
    pub fn seen(&self) -> impl Iterator<Item = (&PathBuf, &Seen)> {
        self.last.iter()
    }

    pub fn mark_failed(&mut self, path: &Path) {
        if let Some(seen) = self.last.get(path) {
            self.failed.insert(path.to_path_buf(), *seen);
        }
    }
}

pub fn sleep(seconds: u64) {
    std::thread::sleep(Duration::from_secs(seconds.max(1)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(len: u64, t: u64) -> Seen {
        Seen { len, modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(t)) }
    }

    #[test]
    fn a_file_must_hold_still_for_one_scan() {
        let mut w = Watcher::default();
        let p = PathBuf::from("a.mp4");
        assert!(w.update(HashMap::from([(p.clone(), at(10, 1))])).is_empty());
        assert!(w.update(HashMap::from([(p.clone(), at(20, 2))])).is_empty(), "still growing");
        assert_eq!(w.update(HashMap::from([(p.clone(), at(20, 2))])), vec![p]);
    }

    #[test]
    fn failures_are_skipped_until_the_file_changes() {
        let mut w = Watcher::default();
        let p = PathBuf::from("a.mp4");
        w.update(HashMap::from([(p.clone(), at(10, 1))]));
        assert_eq!(w.update(HashMap::from([(p.clone(), at(10, 1))])).len(), 1);
        w.mark_failed(&p);
        assert!(w.update(HashMap::from([(p.clone(), at(10, 1))])).is_empty());
        w.update(HashMap::from([(p.clone(), at(11, 3))]));
        assert_eq!(w.update(HashMap::from([(p.clone(), at(11, 3))])).len(), 1, "a replaced file is tried again");
    }

    #[test]
    fn empty_files_are_never_ready() {
        let mut w = Watcher::default();
        let p = PathBuf::from("a.mp4");
        w.update(HashMap::from([(p.clone(), at(0, 1))]));
        assert!(w.update(HashMap::from([(p, at(0, 1))])).is_empty());
    }
}
