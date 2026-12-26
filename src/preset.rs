//! Presets: settings saved under a name, for one file, several, the watched folder, a followed
//! channel or `upscaler run --preset`. One preset can hold settings for videos, for pictures,
//! or for both. Each file takes what fits it (see [`crate::options::Offer::choices_saved`]).
//!
//! Kept in `%APPDATA%\Upscaler\presets.json`, which the window, the background server and the
//! command line share.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::options::{self, Wish};
use crate::picture;
use crate::prefs::Prefs;
use crate::studio::store::Store;

/// The longest name, in characters.
pub const MAX_NAME: usize = 40;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preset {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<options::Saved>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<picture::Saved>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    presets: Vec<Preset>,
}

/// The file they are kept in.
#[derive(Debug, Clone)]
pub struct Presets(Store);

fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// The preset called `name`, whatever its capitals.
pub fn named<'a>(all: &'a [Preset], name: &str) -> Option<&'a Preset> {
    all.iter().find(|p| same(&p.name, name))
}

/// What a file sent with `wish` starts from: its preset where that says something about such
/// files, else the usual settings.
pub fn settings(prefs: &Prefs, all: &[Preset], wish: &Wish) -> (options::Saved, picture::Saved) {
    let preset = wish.preset.as_deref().and_then(|name| {
        let found = named(all, name);
        if found.is_none() {
            tracing::warn!("there is no preset {name:?} any more; using the usual settings");
        }
        found
    });
    (
        preset.and_then(|p| p.video).unwrap_or_else(|| prefs.choices.into()),
        preset.and_then(|p| p.picture).unwrap_or_else(|| prefs.picture.into()),
    )
}

impl Presets {
    pub fn open() -> Option<Self> {
        crate::prefs::data_dir().map(|d| Self::at(d.join("presets.json")))
    }

    pub fn at(path: PathBuf) -> Self {
        Self(Store::at(path))
    }

    /// All of them, by name.
    pub fn list(&self) -> Result<Vec<Preset>> {
        Ok(self.0.read::<Kept>()?.presets)
    }

    /// Saves one. Under a name there is already, it takes the place of what that says about the
    /// same kind of file; the rest stays.
    pub fn save(&self, new: Preset) -> Result<()> {
        let name = new.name.trim().to_string();
        if name.is_empty() {
            bail!("Give the preset a name.");
        }
        if name.chars().count() > MAX_NAME {
            bail!("That name is too long: up to {MAX_NAME} characters.");
        }
        self.0.change(|k: &mut Kept| {
            match k.presets.iter_mut().find(|p| same(&p.name, &name)) {
                Some(p) => *p = Preset { name, video: new.video.or(p.video), picture: new.picture.or(p.picture) },
                None => k.presets.push(Preset { name, ..new }),
            }
            k.presets.sort_by_key(|p| p.name.to_lowercase());
        })
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        self.0.change(|k: &mut Kept| k.presets.retain(|p| !same(&p.name, name)))
    }
}

/// All presets, or none if they can't be read: for work that has to go on without anyone there.
pub fn all() -> Vec<Preset> {
    Presets::open().map(|p| p.list()).transpose().unwrap_or_else(|e| {
        tracing::warn!("{e:#}");
        None
    }).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{Codec, Method, Preferred};

    #[test]
    fn presets_are_kept_by_name_and_say_something_about_videos_pictures_or_both() {
        let dir = std::env::temp_dir().join(format!("upscaler-presets-{}", std::process::id()));
        let p = Presets::at(dir.join("presets.json"));
        assert_eq!(p.list().unwrap(), []);
        let video = options::Saved { preferred: Preferred { codec: Some(Codec::Hevc), ..Default::default() }, method: Some(Method::Ai), smooth: true, faces: Some(0.5), ..Default::default() };
        let picture = picture::Saved { sharp: Some(false), ..Default::default() };
        p.save(Preset { name: " TV ".into(), video: Some(video), picture: None }).unwrap();
        p.save(Preset { name: "archive".into(), video: Some(Default::default()), picture: None }).unwrap();
        // The same name, for pictures: what it says about videos stays.
        p.save(Preset { name: "tv".into(), video: None, picture: Some(picture) }).unwrap();
        let all = p.list().unwrap();
        assert_eq!(all.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["archive", "tv"]);
        assert_eq!(all[1], Preset { name: "tv".into(), video: Some(video), picture: Some(picture) });
        for bad in ["", "  ", &"x".repeat(MAX_NAME + 1)] {
            assert!(p.save(Preset { name: bad.into(), ..Default::default() }).is_err(), "{bad:?}");
        }

        // What a file starts from: the preset, or the usual where that says nothing or is gone.
        let prefs = Prefs { choices: Preferred { resolution: Some(1440), ..Default::default() }, ..Default::default() };
        let usual = (prefs.choices.into(), prefs.picture.into());
        let with = |name: &str| settings(&prefs, &all, &Wish { preset: Some(name.into()), ..Default::default() });
        assert_eq!(with("TV"), (video, picture));
        assert_eq!(with("archive"), (Default::default(), usual.1));
        assert_eq!(with("gone"), usual);
        assert_eq!(settings(&prefs, &all, &Wish::default()), usual);

        p.remove("TV").unwrap();
        assert_eq!(p.list().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
