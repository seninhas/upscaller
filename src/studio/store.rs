//! A small file of Cubiculum's, changed safely: the window and the command line may both do it,
//! so each change reads it again and writes it whole, under a lock.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

fn rename_with_retry(from: &Path, to: &Path) -> Result<()> {
    let mut tries = 0;
    while let Err(e) = std::fs::rename(from, to) {
        tries += 1;
        let transient = e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32));
        if !transient || tries >= 20 {
            return Err(e).with_context(|| format!("replacing {}", to.display()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

impl Store {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_unlocked<T: DeserializeOwned + Default>(&self) -> Result<T> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("reading {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    /// Nothing there yet reads as empty; something unreadable is an error, and stays as it is.
    pub fn read<T: DeserializeOwned + Default>(&self) -> Result<T> {
        let lock_path = self.path.with_extension("lock");
        let _lock = match File::open(&lock_path) {
            Ok(f) => {
                f.lock_shared().with_context(|| format!("locking {}", lock_path.display()))?;
                Some(f)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("opening {}", lock_path.display())),
        };
        self.read_unlocked()
    }

    pub fn change<T: DeserializeOwned + Default + Serialize, R>(&self, f: impl FnOnce(&mut T) -> R) -> Result<R> {
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock = File::options().create(true).truncate(false).read(true).write(true).open(&lock_path).with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock().with_context(|| format!("locking {}", lock_path.display()))?;
        let mut value: T = self.read_unlocked()?;
        let result = f(&mut value);
        let part = self.path.with_extension("partial.json");
        std::fs::write(&part, serde_json::to_string_pretty(&value)?).with_context(|| format!("writing {}", part.display()))?;
        rename_with_retry(&part, &self.path)?;
        Ok(result)
    }

    /// When it last changed, to notice what another program did.
    pub fn changed(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.path).and_then(|m| m.modified()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_readers_and_writers_synchronize_via_lock() {
        let dir = std::env::temp_dir().join(format!("cubiculum-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::at(dir.join("items.json"));
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                for i in 0..20u32 {
                    store.change(|v: &mut Vec<u32>| v.push(i)).unwrap();
                }
            });
            let reader = s.spawn(|| {
                for _ in 0..40 {
                    let v: Vec<u32> = store.read().unwrap();
                    assert!(v.windows(2).all(|w| w[0] < w[1]));
                }
            });
            writer.join().unwrap();
            reader.join().unwrap();
        });
        assert_eq!(store.read::<Vec<u32>>().unwrap().len(), 20);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
