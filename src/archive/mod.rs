//! The library behind Archivum: finds pictures and videos in folders the user chose, by what is
//! in them, by what is said in them, and by name; and finds files that are there twice.
//!
//! Everything runs on the processor. Nothing is read before a folder is chosen, what Cubiculum
//! keeps private is left out, and people are neither recognised nor named.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::studio;
use crate::studio::store::Store;

pub mod find;
pub mod index;
pub mod scan;
pub mod sight;
pub mod speech;
pub mod twins;
pub mod worker;

pub const APP_NAME: &str = "Archivum";

/// Settings, and the place of the one window.
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(APP_NAME))
}

/// The index, which can be large and is of no use on another PC.
pub fn index_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|a| PathBuf::from(a).join(APP_NAME).join("index.db"))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub folders: Vec<PathBuf>,
    /// Listen to what is said too, which takes about as long as the recordings do.
    pub speech: bool,
    /// Width and height of the window.
    pub window: Option<[f32; 2]>,
    pub maximized: bool,
}

impl Settings {
    fn store() -> Result<Store> {
        Ok(Store::at(data_dir().context("There is no settings folder.")?.join("settings.json")))
    }

    pub fn load() -> Result<Self> {
        Self::store()?.read()
    }

    pub fn change(f: impl FnOnce(&mut Self)) -> Result<Self> {
        Self::store()?.change(|s: &mut Self| {
            f(s);
            s.clone()
        })
    }

    /// Adds a folder. One inside it that was chosen before is part of it now, and one that is
    /// part of a chosen folder needs no adding.
    pub fn add_folder(&mut self, dir: &Path) {
        if self.folders.iter().any(|f| inside(dir, f)) {
            return;
        }
        self.folders.retain(|f| !inside(f, dir));
        self.folders.push(dir.to_path_buf());
    }
}

/// Whether `path` is `dir` or in it. Windows doesn't tell small and capital letters apart.
fn inside(path: &Path, dir: &Path) -> bool {
    let mut parts = path.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase());
    dir.components().all(|d| parts.next().is_some_and(|p| p == d.as_os_str().to_string_lossy().to_lowercase()))
}

/// What Archivum never looks at: Cubiculum's private works, wherever they are.
#[derive(Debug, Clone, Default)]
pub struct Private {
    folders: Vec<PathBuf>,
    files: HashSet<String>,
}

impl Private {
    /// An error if Cubiculum's list can't be read: then nothing may be looked at, since it isn't
    /// known what is private.
    pub fn read() -> Result<Self> {
        let settings = studio::settings::Settings::load().context("reading Cubiculum's settings, to know what is private")?;
        let folders = vec![settings.folder().join("Private"), studio::default_folder().join("Private")];
        let works = match studio::gallery::Gallery::open() {
            Some(g) => g.all().context("reading Cubiculum's list, to know what is private")?,
            None => Vec::new(),
        };
        let files = works.iter().filter(|w| w.adult).map(|w| w.file.to_string_lossy().to_lowercase()).collect();
        Ok(Self { folders, files })
    }

    pub fn has(&self, path: &Path) -> bool {
        self.folders.iter().any(|f| inside(path, f)) || self.files.contains(&path.to_string_lossy().to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_chosen_once() {
        let mut s = Settings::default();
        s.add_folder(Path::new("/p/Holiday"));
        s.add_folder(Path::new("/p/holiday/2020"));
        s.add_folder(Path::new("/p/Holidays"));
        assert_eq!(s.folders, [Path::new("/p/Holiday"), Path::new("/p/Holidays")]);
        s.add_folder(Path::new("/P"));
        assert_eq!(s.folders, [Path::new("/P")]);
    }

    #[test]
    fn private_works_are_left_out_wherever_they_are() {
        let p = Private { folders: vec!["/pics/Cubiculum/Private".into()], files: ["/pics/old one.png".to_string()].into() };
        for (path, private) in [("/pics/cubiculum/private/a.png", true), ("/pics/Cubiculum/Private/b/c.mp4", true), ("/pics/Old One.png", true), ("/pics/Cubiculum/a.png", false), ("/pics/Private/a.png", false)] {
            assert_eq!(p.has(Path::new(path)), private, "{path}");
        }
    }
}
