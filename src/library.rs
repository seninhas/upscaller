//! What each phone sent and got back: the finished items of its Library page.
//!
//! Kept in `%APPDATA%\Upscaler\phone-library.toml`, where the window and the background server
//! both add to it. It holds no media, only where each finished file is: taking an item off the
//! list leaves the file alone.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::media::{Kind, Media};
use crate::tools::Tools;

/// Who sent an item, and the name it keeps for good (an item's number is only good for one
/// run of the program that has it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Origin {
    /// The random id of the phone's installation. Knowing it is what opens that phone's
    /// library, so it isn't passed on to other phones; they see [`Origin::tag`].
    pub phone: String,
    pub key: String,
}

impl Origin {
    /// From what a phone says about itself, if both parts look right. They end up in file names.
    pub fn parse(phone: &str, key: &str) -> Option<Self> {
        (is_id(phone) && is_id(key)).then(|| Self { phone: phone.into(), key: key.into() })
    }

    /// A public name for the phone, by which it recognises its own items among all.
    pub fn tag(&self) -> String {
        phone_tag(&self.phone)
    }
}

pub fn phone_tag(phone: &str) -> String {
    Sha256::digest(phone.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// A UUID or similar: letters, digits and dashes.
pub fn is_id(s: &str) -> bool {
    (16..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A new random key, for an item made here.
pub fn new_key() -> String {
    let mut b = [0u8; 16];
    // Without the system's random numbers there would be no pairing token either.
    let _ = getrandom::fill(&mut b);
    b.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub phone: String,
    pub key: String,
    pub name: String,
    pub link: Option<String>,
    pub file: PathBuf,
    pub kind: Option<Kind>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub seconds: Option<f64>,
    pub bytes: u64,
    pub finished_unix_ms: u64,
    /// For a small copy: the item it was made from, and for what.
    pub copy_of: Option<String>,
    pub preset: Option<crate::share::Preset>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Records {
    items: Vec<Record>,
}

/// Older ones fall off the list.
const MAX_PER_PHONE: usize = 500;

#[derive(Debug, Clone)]
pub struct Library {
    path: PathBuf,
}

impl Library {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME).join("phone-library.toml"))
    }

    pub fn open() -> Option<Self> {
        Self::default_path().map(Self::at)
    }

    /// Changes the list on disk. Two programs may do this at once, so it is read and written
    /// again under a lock each time.
    fn change(&self, f: impl FnOnce(&mut Vec<Record>)) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock = File::options().create(true).truncate(false).write(true).open(&lock_path).with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock().with_context(|| format!("locking {}", lock_path.display()))?;
        let mut all = self.read()?;
        f(&mut all.items);
        let part = self.path.with_extension("partial.toml");
        std::fs::write(&part, toml::to_string_pretty(&all)?).with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, &self.path).with_context(|| format!("replacing {}", self.path.display()))
    }

    fn read(&self) -> Result<Records> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Records::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    pub fn add(&self, r: Record) -> Result<()> {
        self.change(|items| {
            items.retain(|i| !(i.phone == r.phone && i.key == r.key));
            let phone = r.phone.clone();
            items.push(r);
            let mut excess = items.iter().filter(|i| i.phone == phone).count().saturating_sub(MAX_PER_PHONE);
            items.retain(|i| {
                let drop = excess > 0 && i.phone == phone;
                excess -= usize::from(drop);
                !drop
            });
        })
    }

    pub fn remove(&self, phone: &str, key: &str) -> Result<()> {
        self.change(|items| items.retain(|i| !(i.phone == phone && i.key == key)))
    }

    /// The phone's items whose files are still there, newest first.
    pub fn of(&self, phone: &str) -> Result<Vec<Record>> {
        let mut mine: Vec<Record> = self.read()?.items.into_iter().filter(|i| i.phone == phone && i.file.is_file()).collect();
        mine.reverse();
        Ok(mine)
    }

    pub fn get(&self, phone: &str, key: &str) -> Result<Option<Record>> {
        Ok(self.of(phone)?.into_iter().find(|i| i.key == key))
    }

    /// Where the item's thumbnail is kept once made.
    pub fn thumb_path(&self, r: &Record) -> PathBuf {
        self.path.with_extension("thumbs").join(format!("{}-{}.png", phone_tag(&r.phone), r.key))
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Adds a finished file to the library of the phone that sent the item. Reads the file for its
/// size and length, so this goes on by itself.
pub fn record(origin: &Origin, link: Option<String>, file: &Path, tools: &Tools) {
    let Some(lib) = Library::open() else { return };
    let (origin, file, tools) = (origin.clone(), file.to_path_buf(), tools.clone());
    let spawned = std::thread::Builder::new().name("upscaler-library".into()).spawn(move || {
        let media = Media::probe(&tools, &file).ok();
        let r = Record {
            phone: origin.phone,
            key: origin.key,
            name: file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            link: link.map(|l| crate::fetch::plain_link(&l).to_string()),
            kind: media.as_ref().map(|m| m.kind).or_else(|| Some(kind_of(&file))),
            width: media.as_ref().map(|m| m.video.width),
            height: media.as_ref().map(|m| m.video.height),
            seconds: media.as_ref().filter(|m| !m.is_image()).and_then(|m| m.duration),
            bytes: std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0),
            file,
            finished_unix_ms: now_unix_ms(),
            copy_of: None,
            preset: None,
        };
        if let Err(e) = lib.add(r) {
            tracing::warn!("the phone's library was not updated: {e:#}");
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("the phone's library was not updated: {e}");
    }
}

fn kind_of(file: &Path) -> Kind {
    let ext = file.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if crate::media::IMAGE_EXTENSIONS.contains(&ext.as_str()) { Kind::Image } else { Kind::Video }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbb";

    #[test]
    fn each_phone_sees_only_its_own_items() {
        let dir = std::env::temp_dir().join(format!("upscaler-lib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"x").unwrap();
        let lib = Library::at(dir.join("lib.toml"));
        let rec = |phone: &str, key: &str, file: &Path| Record { phone: phone.into(), key: key.into(), file: file.into(), ..Record::default() };
        assert!(lib.of(A).unwrap().is_empty());
        lib.add(rec(A, "key-1", &file)).unwrap();
        lib.add(rec(B, "key-2", &file)).unwrap();
        lib.add(rec(A, "key-3", &file)).unwrap();
        lib.add(rec(A, "key-4", &dir.join("deleted.mp4"))).unwrap();
        // Added again after it was done again: once in the list, as the newest.
        lib.add(rec(A, "key-1", &file)).unwrap();
        let keys = |p| lib.of(p).unwrap().into_iter().map(|r| r.key).collect::<Vec<_>>();
        assert_eq!(keys(A), ["key-1", "key-3"]);
        assert!(lib.get(A, "key-2").unwrap().is_none());
        lib.remove(A, "key-2").unwrap();
        assert_eq!(keys(B), ["key-2"], "a phone can't remove another's item");
        lib.remove(A, "key-1").unwrap();
        assert_eq!(keys(A), ["key-3"]);
        assert!(file.is_file());

        // Several at once lose nothing.
        std::thread::scope(|s| {
            for n in 0..8 {
                let (lib, file) = (&lib, &file);
                s.spawn(move || lib.add(rec(B, &format!("many-{n}"), file)).unwrap());
            }
        });
        assert_eq!(keys(B).len(), 9);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ids_are_safe_in_file_names() {
        assert!(Origin::parse("0f8fad5b-d9cb-469f-a165-70867728950e", &new_key()).is_some());
        for bad in ["", "short", "../../../../etc/passwd", "0f8fad5b d9cb 469f", "ключ-ключ-ключ-ключ"] {
            assert!(!is_id(bad), "{bad}");
        }
        // The same value is in the Android app's tests.
        assert_eq!(phone_tag("0f8fad5b-d9cb-469f-a165-70867728950e"), "c812e1edb64417d6");
    }
}
