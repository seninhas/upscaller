//! Uploads from a phone that go on after a lost connection.
//!
//! The phone sends a file in pieces, each with the offset it starts at, which must be exactly
//! what is here already. The unfinished file lies in the download folder under a name made from
//! a hash of the phone and the item's key, so nothing the phone says chooses a place on disk.
//! Only the finished file gets its real name.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::library::Origin;
use crate::queue::ItemSnapshot;
use crate::server::Receiving;

/// An unfinished file that got nothing new for this long is given up.
pub const KEPT: Duration = Duration::from_secs(3 * 24 * 3600);
/// How long a finished item is remembered here, for a phone that missed the answer. By then the
/// queue or the library knows it.
const REMEMBERED: Duration = Duration::from_secs(600);
const NAME: &str = "phone-upload-";
const END: &str = ".partial.bin";

fn part_path(dir: &Path, from: &Origin) -> PathBuf {
    let hash = Sha256::digest(format!("{}/{}", from.phone, from.key));
    let hash: String = hash.iter().take(16).map(|b| format!("{b:02x}")).collect();
    dir.join(format!("{NAME}{hash}{END}"))
}

/// Whether [`part_path`] made this name.
fn is_part(name: &str) -> bool {
    name.strip_prefix(NAME).and_then(|n| n.strip_suffix(END)).is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Removes the unfinished files in `dir` that nobody came back for.
pub fn sweep(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !is_part(&e.file_name().to_string_lossy()) {
            continue;
        }
        // Not `e.metadata()`: for a file being written, the folder's own record of it is old.
        let changed = std::fs::metadata(e.path()).and_then(|m| m.modified());
        let age = changed.ok().and_then(|t| SystemTime::now().duration_since(t).ok());
        if age.is_some_and(|a| a > KEPT) && std::fs::remove_file(e.path()).is_ok() {
            tracing::info!("removed an unfinished upload from a phone that didn't come back");
        }
    }
}

#[derive(Default)]
struct Upload {
    /// Whose turn it is. A lost connection can take minutes to show, so an old one may still be
    /// read when the phone is back on a new one; it mustn't write any more then.
    turn: u64,
    file: Option<File>,
    receiving: Option<Receiving>,
    done: Option<(Instant, ItemSnapshot)>,
}

impl Upload {
    fn take_over(&mut self) {
        self.turn += 1;
        (self.file, self.receiving) = (None, None);
    }
}

fn lock(slot: &Mutex<Upload>) -> MutexGuard<'_, Upload> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// The uploads this server knows of.
#[derive(Default)]
pub struct Uploads(Mutex<HashMap<PathBuf, Arc<Mutex<Upload>>>>);

/// What comes of a phone's wish to go on at an offset.
pub enum Begun {
    Piece(Piece),
    /// The phone has to go on here instead.
    At(u64),
    /// All of it arrived before, and only the answer got lost.
    Taken(Box<ItemSnapshot>),
}

impl Uploads {
    fn slot(&self, part: &Path) -> Arc<Mutex<Upload>> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // One that no connection holds needs no memory: what has arrived is on disk.
        all.retain(|_, u| Arc::strong_count(u) > 1 || lock(u).done.as_ref().is_some_and(|(at, _)| at.elapsed() < REMEMBERED));
        Arc::clone(all.entry(part.to_path_buf()).or_default())
    }

    /// How much of the item is here. An older connection writes nothing more after this, so it
    /// stays true.
    pub fn arrived(&self, dir: &Path, from: &Origin) -> u64 {
        let part = part_path(dir, from);
        let slot = self.slot(&part);
        lock(&slot).take_over();
        size_of(&part)
    }

    /// The phone changed its mind: what arrived of the item goes, and any connection still
    /// sending it writes nothing more.
    pub fn forget(&self, dir: &Path, from: &Origin) {
        let part = part_path(dir, from);
        let slot = self.slot(&part);
        let mut up = lock(&slot);
        up.take_over();
        let _ = std::fs::remove_file(&part);
    }

    /// Takes the item over from any older connection, to write at `offset`; 0 starts over.
    pub fn begin(&self, dir: &Path, from: &Origin, offset: u64) -> Result<Begun> {
        let part = part_path(dir, from);
        let slot = self.slot(&part);
        let mut up = lock(&slot);
        if let Some((_, item)) = &up.done {
            return Ok(Begun::Taken(Box::new(item.clone())));
        }
        up.take_over();
        let have = size_of(&part);
        if offset != 0 && offset != have {
            return Ok(Begun::At(have));
        }
        let mut file = File::options().create(true).truncate(false).write(true).open(&part).context("creating partial upload")?;
        // The window and the background server take turns at the port, and the other one may
        // not be through with an old connection.
        file.try_lock().context("another Officina is still receiving this file")?;
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        (up.file, up.receiving) = (Some(file), Some(Receiving::begin()));
        let turn = up.turn;
        drop(up);
        Ok(Begun::Piece(Piece { slot, turn, part }))
    }
}

fn size_of(part: &Path) -> u64 {
    std::fs::metadata(part).map_or(0, |m| m.len())
}

/// A piece of a file while it arrives. What has arrived stays, however this ends.
pub struct Piece {
    slot: Arc<Mutex<Upload>>,
    turn: u64,
    part: PathBuf,
}

impl Piece {
    fn mine(&self) -> Option<MutexGuard<'_, Upload>> {
        Some(lock(&self.slot)).filter(|up| up.turn == self.turn)
    }

    /// False when a newer connection has taken over.
    pub fn write(&self, bytes: &[u8]) -> Result<bool> {
        let Some(mut up) = self.mine() else { return Ok(false) };
        up.file.as_mut().context("the upload has ended")?.write_all(bytes)?;
        Ok(true)
    }

    /// How much is here now, safely on disk; `None` when a newer connection has taken over.
    pub fn end(&self) -> Result<Option<u64>> {
        let Some(mut up) = self.mine() else { return Ok(None) };
        if let Some(file) = up.file.take() {
            file.sync_data()?;
        }
        Ok(Some(size_of(&self.part)))
    }

    /// Hands the whole file to `take`, which moves it and says what became of it. `None` when a
    /// newer connection has taken over.
    pub fn finish(&self, take: impl FnOnce(&Path) -> Result<ItemSnapshot>) -> Option<Result<ItemSnapshot>> {
        let mut up = self.mine()?;
        up.file = None;
        let taken = take(&self.part);
        if let Ok(item) = &taken {
            up.done = Some((Instant::now(), item.clone()));
        }
        Some(taken)
    }

    /// Like [`Self::finish`], for a file that isn't an item of the queue.
    pub fn hand_over(&self, take: impl FnOnce(&Path) -> Result<()>) -> Option<Result<()>> {
        let mut up = self.mine()?;
        up.file = None;
        Some(take(&self.part))
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        if let Some(mut up) = self.mine() {
            (up.file, up.receiving) = (None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_its_own_old_files_are_swept() {
        let dir = std::env::temp_dir().join(format!("upscaler-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let from = |k: &str| Origin::parse("phone-aaaaaaaaaaaa", k).unwrap();
        let (old, new) = (part_path(&dir, &from("key-1111111111111111")), part_path(&dir, &from("key-2222222222222222")));
        assert_ne!(old, new);
        assert!(!old.to_string_lossy().contains("aaaa-"), "the phone's id is not shown");
        // Looks alike, but isn't one of these.
        let (other, film) = (dir.join("phone-upload-notes.partial.bin"), dir.join("film.partial.mkv"));
        for p in [&old, &new, &other, &film] {
            let f = File::create(p).unwrap();
            if p != &new {
                f.set_modified(SystemTime::now() - KEPT - Duration::from_secs(60)).unwrap();
            }
        }
        sweep(&dir);
        assert_eq!([&old, &new, &other, &film].map(|p| p.exists()), [false, true, true, true]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
