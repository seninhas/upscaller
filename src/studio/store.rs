//! A small file of Cubiculum's, changed safely: the window and the command line may both do it,
//! so each change reads it again and writes it whole, under a lock.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Nothing there yet reads as empty; something unreadable is an error, and stays as it is.
    pub fn read<T: DeserializeOwned + Default>(&self) -> Result<T> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("reading {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    pub fn change<T: DeserializeOwned + Default + Serialize, R>(&self, f: impl FnOnce(&mut T) -> R) -> Result<R> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock = File::options().create(true).truncate(false).write(true).open(&lock_path).with_context(|| format!("opening {}", lock_path.display()))?;
        lock.lock().with_context(|| format!("locking {}", lock_path.display()))?;
        let mut value: T = self.read()?;
        let result = f(&mut value);
        let part = self.path.with_extension("partial.json");
        std::fs::write(&part, serde_json::to_string_pretty(&value)?).with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, &self.path).with_context(|| format!("replacing {}", self.path.display()))?;
        Ok(result)
    }

    /// When it last changed, to notice what another program did.
    pub fn changed(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.path).and_then(|m| m.modified()).ok()
    }
}
