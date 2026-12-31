//! Pictures and videos a phone keeps a copy of on this PC, in `Pictures\From phone\2026-12`.
//!
//! Each file is known by its checksum, so none is taken twice, whatever phone or app version it
//! comes from. Nothing here ever deletes a finished file, and nothing is upscaled by itself.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::job::{Cancel, free_space};
use crate::server::unique_path;

/// Space on the drive that a backup never touches.
pub const LEFT_FREE: u64 = 20_000_000_000;

pub struct Backup {
    folder: PathBuf,
    list: PathBuf,
    /// What must stay free; less in tests.
    left_free: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub folder: PathBuf,
    pub files: u64,
    pub bytes: u64,
    /// Why nothing more is taken for now, if so.
    pub full: Option<String>,
}

/// A finished file that came from the phone.
pub struct Arrived<'a> {
    pub sum: &'a str,
    pub name: &'a str,
    /// "2026-12", in the phone's own time.
    pub month: Option<&'a str>,
    /// When it was taken.
    pub taken_unix_ms: Option<u64>,
    pub phone: &'a str,
}

pub fn is_sum(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_month(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 7 && b[4] == b'-' && b[..4].iter().chain(&b[5..]).all(u8::is_ascii_digit) && ("01"..="12").contains(&&s[5..]) && s >= "1970"
}

/// Held while a file gets its name and its place on the list.
static TAKING: Mutex<()> = Mutex::new(());

impl Backup {
    /// `configured` is the folder from `officina.toml`; empty for the usual one.
    pub fn open(configured: &Path) -> Option<Self> {
        let folder = if configured.as_os_str().is_empty() { crate::studio::default_folder().with_file_name("From phone") } else { configured.to_path_buf() };
        Some(Self::at(folder, crate::app_data_file("phone-backup.db")?))
    }

    pub fn at(folder: PathBuf, list: PathBuf) -> Self {
        Self { folder, list, left_free: LEFT_FREE }
    }

    #[doc(hidden)]
    pub fn leaving(mut self, bytes: u64) -> Self {
        self.left_free = bytes;
        self
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    fn list(&self) -> Result<Connection> {
        if let Some(dir) = self.list.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let db = Connection::open(&self.list).with_context(|| format!("opening {}", self.list.display()))?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS files(sum TEXT PRIMARY KEY, path TEXT NOT NULL, bytes INTEGER NOT NULL, phone TEXT NOT NULL, at INTEGER NOT NULL) WITHOUT ROWID;")?;
        Ok(db)
    }

    /// Whether this file came before. That it was moved or deleted here since then changes
    /// nothing: it was your decision, and it isn't sent again.
    pub fn has(&self, sum: &str) -> Result<bool> {
        if !self.list.exists() {
            return Ok(false);
        }
        Ok(self.list()?.query_row("SELECT 1 FROM files WHERE sum = ?1", [sum], |_| Ok(())).optional()?.is_some())
    }

    /// Why there is no room for `more` bytes, if so.
    pub fn full(&self, more: u64) -> Option<String> {
        let free = free_space(&self.folder)?;
        (free < self.left_free.saturating_add(more)).then(|| format!("The PC's drive has only {} free. The backup leaves {} of it alone.", crate::units::bytes(free), crate::units::bytes(self.left_free)))
    }

    pub fn summary(&self) -> Result<Summary> {
        let (files, bytes) = if self.list.exists() { self.list()?.query_row("SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM files", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? } else { (0, 0) };
        Ok(Summary { folder: self.folder.clone(), files: files.unsigned_abs(), bytes: bytes.unsigned_abs(), full: self.full(0) })
    }

    /// Checks the whole file at `part` and gives it its place. A damaged one is thrown away.
    pub fn take(&self, part: &Path, a: &Arrived) -> Result<()> {
        let sum = crate::ffmpeg::checksum(part, &Cancel::default())?;
        if sum != a.sum {
            std::fs::remove_file(part).context("removing a damaged upload")?;
            bail!("The file arrived damaged. It will be sent again.");
        }
        let _guard = TAKING.lock().unwrap_or_else(|e| e.into_inner());
        let mut db = self.list()?;
        let t = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if t.query_row("SELECT 1 FROM files WHERE sum = ?1", [a.sum], |_| Ok(())).optional()?.is_some() {
            std::fs::remove_file(part).context("removing a second copy")?;
            return Ok(());
        }
        let dir = self.folder.join(a.month.filter(|m| is_month(m)).unwrap_or("undated"));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let target = unique_path(&dir, a.name);
        let file = std::fs::File::options().write(true).open(part)?;
        if let Some(taken) = a.taken_unix_ms.and_then(|ms| SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(ms))) {
            // Sorts like on the phone. Not worth failing for.
            let _ = file.set_modified(taken);
        }
        let bytes = file.metadata()?.len();
        drop(file);
        t.execute(
            "INSERT INTO files(sum, path, bytes, phone, at) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![a.sum, target.to_string_lossy(), bytes.cast_signed(), a.phone, crate::library::now_unix_ms().cast_signed()],
        )?;
        std::fs::rename(part, &target).with_context(|| format!("moving a file to {}", target.display()))?;
        t.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn takes_each_file_once_and_only_whole() {
        let dir = std::env::temp_dir().join(format!("upscaler-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let b = Backup::at(dir.join("From phone"), dir.join("data").join("list.db")).leaving(0);
        let part = dir.join("part.bin");
        let a = Arrived { sum: SUM, name: "../IMG 1.jpg", month: Some("2024-02"), taken_unix_ms: Some(1_707_000_000_000), phone: "tag" };
        assert!(!b.has(SUM).unwrap());
        std::fs::write(&part, "abd").unwrap();
        assert!(b.take(&part, &a).unwrap_err().to_string().contains("damaged"));
        assert!(!part.exists() && !b.has(SUM).unwrap() && !b.folder().exists());

        std::fs::write(&part, "abc").unwrap();
        b.take(&part, &a).unwrap();
        let file = b.folder().join("2024-02").join("IMG 1.jpg");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "abc");
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), SystemTime::UNIX_EPOCH + Duration::from_millis(1_707_000_000_000));
        // Once more, also after you removed it here: it stays as you left it.
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&part, "abc").unwrap();
        b.take(&part, &Arrived { name: "other.jpg", ..a }).unwrap();
        assert!(b.has(SUM).unwrap() && !part.exists() && std::fs::read_dir(b.folder().join("2024-02")).unwrap().count() == 0);

        // Another picture with the same name, and a month that is none.
        std::fs::write(&file, "yours").unwrap();
        for (text, month) in [("x", "2024-02"), ("y", "../../2024")] {
            std::fs::write(&part, text).unwrap();
            let sum = crate::ffmpeg::checksum(&part, &Cancel::default()).unwrap();
            b.take(&part, &Arrived { sum: &sum, month: Some(month), ..a }).unwrap();
        }
        assert_eq!(std::fs::read_to_string(b.folder().join("2024-02").join("IMG 1 (2).jpg")).unwrap(), "x");
        assert_eq!(std::fs::read_to_string(b.folder().join("undated").join("IMG 1.jpg")).unwrap(), "y");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "yours");
        let s = b.summary().unwrap();
        assert_eq!((s.files, s.bytes, s.full), (3, 5, None));
        assert!(b.leaving(u64::MAX / 2).full(1).unwrap().contains("free"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sums_and_months_are_checked() {
        assert!(is_sum(SUM) && !is_sum(&SUM.to_uppercase()) && !is_sum("abc"));
        assert!(is_month("2026-12") && !is_month("2026-13") && !is_month("2026/12") && !is_month("0000-01") && !is_month("20é6-1"));
    }
}
