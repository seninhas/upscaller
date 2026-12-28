//! Everything made in Cubiculum: where it is, how it was made, and what it was made from.
//!
//! The list is `%APPDATA%\Cubiculum\gallery.json`; the files are in `Pictures\Cubiculum`.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Task;
use super::film::Spot;
use super::finish::Finish;
use super::store::Store;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Work {
    pub id: String,
    pub file: PathBuf,
    /// Its contents when it was made. A file that no longer matches counts as imported.
    pub sha256: String,
    pub made_unix: u64,
    pub task: Task,
    pub source: Option<PathBuf>,
    /// Takes of the same request share this.
    #[serde(default)]
    pub group: Option<String>,
    /// The works it was made from.
    #[serde(default)]
    pub parents: Vec<String>,
    /// An imported file was part of it, directly or some steps back.
    pub imported: bool,
    #[serde(default)]
    pub adult: bool,
    /// Built from a minor subject, directly or some steps back.
    #[serde(default)]
    pub minor: bool,
    #[serde(default)]
    pub favourite: bool,
    pub width: u32,
    pub height: u32,
    /// Clips only.
    #[serde(default)]
    pub seconds: Option<f64>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub warning: Option<String>,
    /// An edited piece of a longer video: where it goes (start and length in seconds).
    #[serde(default)]
    pub span: Option<(f64, f64)>,
    /// The place an edit followed through the piece, as a video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<PathBuf>,
    /// The finishing that was asked for. None in works from before 0.6.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<Finish>,
    /// The film and the shot it was made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film: Option<Spot>,
}

impl AsRef<Work> for Work {
    fn as_ref(&self) -> &Work {
        self
    }
}

impl Work {
    /// Where an edit was allowed to change something: the place it followed, or the mask it had.
    pub fn changed_in(&self) -> Option<&Path> {
        self.place.as_deref().or(self.task.mask())
    }

    /// The finishing that was asked for, or what an older work's model says about it.
    pub fn finishing(&self) -> Finish {
        self.finish.unwrap_or_else(|| Finish::from_model_label(&self.model))
    }

    pub fn is_clip(&self) -> bool {
        self.seconds.is_some()
    }

    pub fn matches(&self, search: &str) -> bool {
        let text = format!("{} {} {}", self.task.all_prompts(), self.task.label(), self.file.file_name().unwrap_or_default().to_string_lossy()).to_lowercase();
        search.to_lowercase().split_whitespace().all(|w| text.contains(w))
    }
}

/// Minimum file size cached by `(path, size, mtime)`. Small files hash in microseconds, and
/// skipping the cache below this threshold avoids coarse filesystem timestamp collisions when
/// tiny files are overwritten with identical byte lengths within the same clock tick.
const FINGERPRINT_CACHE_MIN_BYTES: u64 = 64 * 1024;

type FingerprintCache = HashMap<(PathBuf, u64, SystemTime), String>;

pub fn fingerprint(file: &Path) -> Result<String> {
    static CACHE: Mutex<Option<FingerprintCache>> = Mutex::new(None);
    let key = std::fs::metadata(file)
        .ok()
        .filter(|m| m.len() >= FINGERPRINT_CACHE_MIN_BYTES)
        .and_then(|m| Some((file.to_path_buf(), m.len(), m.modified().ok()?)));
    if let Some(k) = &key
        && let Ok(guard) = CACHE.lock()
        && let Some(hit) = guard.as_ref().and_then(|m| m.get(k))
    {
        return Ok(hit.clone());
    }
    let mut f = std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let (mut hash, mut buffer) = (Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        let n = f.read(&mut buffer).with_context(|| format!("reading {}", file.display()))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if let Some(k) = key
        && let Ok(mut guard) = CACHE.lock()
    {
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() >= 256 {
            map.clear();
        }
        map.insert(k, digest.clone());
    }
    Ok(digest)
}

#[derive(Debug, Clone)]
pub struct Gallery {
    store: Store,
}

impl Gallery {
    pub fn at(path: PathBuf) -> Self {
        Self { store: Store::at(path) }
    }

    /// Where its list is.
    pub fn folder(&self) -> &Path {
        self.store.path().parent().unwrap_or(Path::new(""))
    }

    pub fn open() -> Option<Self> {
        super::data_dir().map(|d| Self::at(d.join("gallery.json")))
    }

    /// Oldest first.
    pub fn all(&self) -> Result<Vec<Work>> {
        self.store.read()
    }

    pub fn changed(&self) -> Option<std::time::SystemTime> {
        self.store.changed()
    }

    pub fn add(&self, work: Work) -> Result<()> {
        self.store.change(|all: &mut Vec<Work>| all.push(work))
    }

    pub fn update(&self, id: &str, f: impl FnOnce(&mut Work)) -> Result<()> {
        self.store.change(|all: &mut Vec<Work>| {
            if let Some(w) = all.iter_mut().find(|w| w.id == id) {
                f(w);
            }
        })
    }

    /// Path to the cached LAN thumbnail for a work id, if `id` is a safe single-segment key.
    fn thumb_path(&self, id: &str) -> Option<PathBuf> {
        crate::library::is_id(id).then(|| self.folder().join("thumbs").join(format!("{id}.png")))
    }

    /// Takes it off the list and removes any cached thumbnail; the file is up to the caller.
    pub fn forget(&self, id: &str) -> Result<()> {
        self.store.change(|all: &mut Vec<Work>| all.retain(|w| w.id != id))?;
        if let Some(thumb) = self.thumb_path(id) {
            let _ = std::fs::remove_file(thumb);
        }
        Ok(())
    }

    /// Removes cached thumbnails whose works are no longer in the gallery.
    pub fn sweep_thumbs(&self) {
        let dir = self.folder().join("thumbs");
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        let Ok(all) = self.all() else { return };
        let live: std::collections::HashSet<&str> = all.iter().map(|w| w.id.as_str()).collect();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && !live.contains(stem)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// The work a file is, if it was made here and is still what it was then.
pub fn made_here<'a>(all: &'a [Work], file: &Path) -> Option<&'a Work> {
    made_here_in(all, file, &crate::ingest::ingest_dir())
}

/// Testable variant of [`made_here`] checking universal ingest provenance against `ingest_dir`.
pub(crate) fn made_here_in<'a, W: AsRef<Work>>(all: &'a [W], file: &Path, ingest_dir: &Path) -> Option<&'a Work> {
    // Anything coming from the universal ingest scratch directory or manifest is always imported,
    // even if a gallery work happens to share identical bytes or live nearby.
    if crate::ingest::is_ingested_in(file, ingest_dir) {
        return None;
    }
    // A copy elsewhere is the same picture, so the contents decide and not the place.
    let bytes = std::fs::metadata(file).ok()?.len();
    if !all.iter().map(AsRef::as_ref).any(|w| w.bytes == bytes) {
        return None;
    }
    let print = fingerprint(file).ok()?;
    all.iter().map(AsRef::as_ref).find(|w| w.sha256 == print)
}

/// A name for a new file from what was asked, free in `dir`. Adult ones say nothing.
pub fn file_name(dir: &Path, prompt: &str, label: &str, adult: bool, extension: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let about = if adult { String::new() } else { short(prompt) };
    let base = if about.is_empty() { label.to_string() } else { about };
    (1u32..).map(|n| dir.join(if n == 1 { format!("{base}.{extension}") } else { format!("{base} {n}.{extension}") })).find(|p| !taken(p)).unwrap_or_default()
}

fn short(prompt: &str) -> String {
    let mut out = String::new();
    for w in prompt.split(|c: char| !(c.is_alphanumeric() || c == '-')).filter(|w| !w.is_empty()) {
        if out.chars().count() + w.chars().count() > 48 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    // Names Windows keeps for itself.
    let reserved = ["con", "prn", "aux", "nul"].contains(&out.to_lowercase().as_str()) || (out.len() == 4 && ["com", "lpt"].iter().any(|r| out.to_lowercase().starts_with(r)));
    if reserved { format!("{out} picture") } else { out }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn work(id: &str, imported: bool, adult: bool) -> Work {
        Work {
            id: id.into(), file: format!("{id}.png").into(), sha256: String::new(), made_unix: 1, task: Task::Edit(crate::edit::Choices { prompt: "Stormy sky".into(), ..Default::default() }), source: None, group: None, parents: vec![], imported, adult, minor: false,
            favourite: false, width: 64, height: 64, seconds: None, bytes: 0, model: String::new(), warning: None, span: None, place: None, finish: None, film: None,
        }
    }

    #[test]
    fn works_are_kept_changed_and_forgotten() {
        let dir = std::env::temp_dir().join(format!("cubiculum-gallery-{}", std::process::id()));
        let g = Gallery::at(dir.join("a").join("gallery.json"));
        assert!(g.all().unwrap().is_empty());
        g.add(work("a", true, false)).unwrap();
        g.add(work("b", false, false)).unwrap();
        g.update("a", |w| w.favourite = true).unwrap();
        let all = Gallery::at(dir.join("a").join("gallery.json")).all().unwrap();
        assert!(all.len() == 2 && all[0].favourite && all[0].matches("sky STORMY") && !all[0].matches("rain"));
        g.forget("a").unwrap();
        assert_eq!(g.all().unwrap().len(), 1);
        // One that can't be read is left for the user to look at.
        std::fs::write(dir.join("a").join("gallery.json"), "{oops").unwrap();
        assert!(g.add(work("c", false, false)).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("a").join("gallery.json")).unwrap(), "{oops");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_swapped_file_is_no_longer_ours() {
        let dir = std::env::temp_dir().join(format!("cubiculum-prints-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (file, copy) = (dir.join("a.png"), dir.join("copy.png"));
        std::fs::write(&file, b"made here").unwrap();
        let all = [Work { file: file.clone(), sha256: fingerprint(&file).unwrap(), bytes: 9, ..work("a", false, false) }];
        std::fs::copy(&file, &copy).unwrap();
        assert!(made_here(&all, &file).is_some() && made_here(&all, &copy).is_some());
        std::fs::write(&file, b"my photo!").unwrap();
        assert!(made_here(&all, &file).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_are_short_free_and_discreet() {
        let d = Path::new("d");
        assert_eq!(file_name(d, "A stormy sky: over / the sea?", "edit", false, "png", |_| false), d.join("A stormy sky over the sea.png"));
        assert_eq!(file_name(d, "sky", "edit", false, "png", |p| p.ends_with("sky.png")), d.join("sky 2.png"));
        assert_eq!(file_name(d, "something private", "picture", true, "png", |_| false), d.join("picture.png"));
        assert_eq!(file_name(d, "con", "picture", false, "png", |_| false), d.join("con picture.png"));
        assert!(file_name(d, &"long ".repeat(50), "x", false, "png", |_| false).to_string_lossy().len() < 60);
    }

    #[test]
    fn fingerprint_caches_large_files_and_invalidates_on_size_change() {
        let dir = std::env::temp_dir().join(format!("cubiculum-fp-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big.bin");
        std::fs::write(&file, vec![0xABu8; 70 * 1024]).unwrap();
        let h1 = fingerprint(&file).unwrap();
        let h2 = fingerprint(&file).unwrap();
        assert_eq!(h1, h2);
        std::fs::write(&file, vec![0xABu8; 70 * 1024 + 1]).unwrap();
        let h3 = fingerprint(&file).unwrap();
        assert_ne!(h1, h3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn forget_and_sweep_remove_cached_thumbnails() {
        let dir = std::env::temp_dir().join(format!("cubiculum-thumbs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let g = Gallery::at(dir.join("gallery.json"));
        let thumbs = dir.join("thumbs");
        std::fs::create_dir_all(&thumbs).unwrap();
        g.add(work("keepwork00000001", false, false)).unwrap();
        g.add(work("privwork00000002", false, true)).unwrap();
        let keep_thumb = thumbs.join("keepwork00000001.png");
        let priv_thumb = thumbs.join("privwork00000002.png");
        let orphan_thumb = thumbs.join("orphan0000000003.png");
        std::fs::write(&keep_thumb, b"png").unwrap();
        std::fs::write(&priv_thumb, b"png").unwrap();
        std::fs::write(&orphan_thumb, b"png").unwrap();

        g.forget("privwork00000002").unwrap();
        assert!(!priv_thumb.exists(), "forgetting a work must delete its cached thumbnail");
        assert!(keep_thumb.exists());

        g.sweep_thumbs();
        assert!(!orphan_thumb.exists(), "sweep_thumbs must remove orphaned thumbnails");
        assert!(keep_thumb.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
