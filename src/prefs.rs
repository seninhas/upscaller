//! What the window app remembers between runs: the last choices, carried over to the next
//! video where they fit it, and the folder videos were last chosen from. The background
//! server reads the choices and the sign-in too, so an item turns out the same in both.
//!
//! Kept in `%APPDATA%\Officina\settings.toml`, apart from `officina.toml` (which is
//! written by hand and never touched by the app). Settings saved under the app's old names,
//! `%APPDATA%\Upscaler` or `%APPDATA%\Video Upscaler`, are migrated automatically when the
//! new file doesn't exist yet.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::fetch::{Browser, SignIn};
use crate::options::Preferred;
use crate::picture;

/// Writes `bytes` to a sibling `.partial` file and renames it into place with retry on transient
/// Windows sharing/access errors, so concurrent readers never observe a half-written file.
pub(crate) fn atomic_write(path: &Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let part = path.with_file_name(format!("{name}.partial.{}.{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&part, bytes)?;
    let mut tries = 0;
    while let Err(e) = std::fs::rename(&part, path) {
        tries += 1;
        let transient = e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32));
        if !transient || tries >= 20 {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub choices: Preferred,
    /// The same for pictures.
    pub picture: picture::Preferred,
    pub last_dir: Option<PathBuf>,
    /// The browser whose sign-ins yt-dlp uses for videos from web pages; none: as a guest.
    pub sign_in: Option<Browser>,
    /// A cookies.txt file to sign in with instead of a browser.
    pub cookies_file: Option<PathBuf>,
    /// Whether the Phone Companion LAN server runs while the window is open.
    pub companion_enabled: bool,
    /// The user turned off yt-dlp's automatic updates.
    pub no_ytdlp_updates: bool,
    /// The watched folder.
    pub watch: crate::chores::WatchPrefs,
    /// Last window inner size in logical points (`[width, height]`).
    pub window_size: Option<[f32; 2]>,
    /// Whether the window was maximized when last closed.
    pub window_maximized: bool,
}

/// Officina's settings folder.
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(crate::APP_NAME))
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA").map(PathBuf::from)?;
    Some(crate::resolve_migrated_file(&base, "settings.toml", &[crate::LEGACY_APP_NAME, "Video Upscaler"]))
}

impl Prefs {
    /// The sign-in for downloads: the cookies file if one is set, else the browser.
    pub fn sign_in(&self) -> Option<SignIn> {
        self.cookies_file.clone().map(SignIn::Cookies).or(self.sign_in.map(SignIn::Browser))
    }

    pub fn load() -> Self {
        let Some(p) = path() else { return Self::default() };
        match std::fs::read_to_string(&p) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("{}: {e}; starting from the defaults", p.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        let result = toml::to_string_pretty(self).map_err(std::io::Error::other).and_then(|text| atomic_write(&p, text));
        if let Err(e) = result {
            tracing::warn!("could not save {}: {e}", p.display());
        }
    }
}

/// Unfinished items remembered between runs in `%APPDATA%\Officina\queue.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedQueue {
    pub items: Vec<SavedItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedItem {
    pub path: Option<PathBuf>,
    pub link: Option<String>,
    pub custom_output: Option<PathBuf>,
    /// Only the original is wanted.
    pub download_only: bool,
    /// How the phone wants it.
    #[serde(skip_serializing_if = "crate::options::Wish::is_none")]
    pub wish: crate::options::Wish,
    /// The phone that sent it.
    pub from: Option<crate::library::Origin>,
    /// What was set for it, as a video or as a picture.
    #[serde(deserialize_with = "if_readable", skip_serializing_if = "Option::is_none")]
    pub video: Option<crate::options::Choices>,
    #[serde(deserialize_with = "if_readable", skip_serializing_if = "Option::is_none")]
    pub picture: Option<picture::Choices>,
}

/// Settings another version wrote differently are left out, instead of losing the whole queue.
fn if_readable<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(from: D) -> Result<Option<T>, D::Error> {
    Ok(toml::Value::deserialize(from)?.try_into().ok())
}

fn queue_path() -> Option<PathBuf> {
    crate::app_data_file("queue.toml")
}

impl SavedQueue {
    pub fn load() -> Self {
        let Some(p) = queue_path() else { return Self::default() };
        match std::fs::read_to_string(&p) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let Some(p) = queue_path() else { return };
        if self.items.is_empty() {
            let _ = std::fs::remove_file(&p);
            return;
        }
        let result = toml::to_string_pretty(self).map_err(std::io::Error::other).and_then(|text| atomic_write(&p, text));
        if let Err(e) = result {
            tracing::warn!("could not save {}: {e}", p.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::look::{Cube, Grade};
    use crate::options::{Codec, Quality};

    #[test]
    fn prefs_round_trip_and_tolerate_missing_keys() {
        let p = Prefs {
            choices: Preferred { resolution: Some(2160), codec: Some(Codec::Hevc), quality: Some(Quality::Maximum), container: None, smaller: Some(true) },
            last_dir: Some("D:\\Videos".into()),
            sign_in: Some(Browser::Edge),
            picture: picture::Preferred { size: Some(picture::Size::Times(3)), format: None, strength: Some(60) },
            cookies_file: Some(PathBuf::from(r"D:\keys\cookies.txt")),
            companion_enabled: true,
            no_ytdlp_updates: true,
            watch: crate::chores::WatchPrefs { on: true, folder: Some("D:\\in".into()), output: None, preset: Some("TV".into()) },
            window_size: Some([1360.0, 900.0]),
            window_maximized: true,
        };
        let back: Prefs = toml::from_str(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        assert_eq!(toml::from_str::<Prefs>("").unwrap(), Prefs::default());
    }

    #[test]
    fn saved_queue_round_trips() {
        use crate::options::{Area, Choices, Container, Method};
        use crate::repair::{Noise, Repair};
        let video = Choices { resolution: 2160, method: Method::Ai, codec: Codec::Hevc, quality: Quality::High, container: Container::Mp4, deinterlace: true, smaller: false, sharp: true, trim_start: Some(1.5), trim_end: None, clean: Some(Area { x: 1, y: 2, w: 30, h: 40 }), smooth: true, faces: Some(0.5), colours: Grade { brightness: 20, cube: Some(Cube::at(Path::new("film.cube"))), ..Default::default() }, repair: Repair { noise: Noise::Medium, bars: Some(Area { x: 0, y: 60, w: 640, h: 360 }), steady: true, film: false }, sound: crate::sound::Sound { hiss: true, speech: false, loudness: true } };
        let picture = picture::Choices { size: picture::Size::Times(3), method: Method::Ai, sharp: true, strength: 40, format: picture::Format::Webp, faces: None, colours: Grade { saturation: -30, ..Default::default() }, old_photo: true };
        let q = SavedQueue {
            items: vec![
                SavedItem { path: Some(PathBuf::from(r"D:\Videos\clip.mp4")), link: None, custom_output: Some(PathBuf::from(r"D:\Out\clip.mkv")), download_only: false, wish: crate::options::Wish::parse(Some("natural"), None), video: Some(video), ..Default::default() },
                SavedItem { path: Some(PathBuf::from(r"D:\Pictures\a.png")), picture: Some(picture), ..Default::default() },
                SavedItem { path: None, link: Some("https://example.com/a.mp4".into()), custom_output: None, download_only: true, wish: Default::default(), from: crate::library::Origin::parse("0123456789abcdef", "fedcba9876543210"), ..Default::default() },
            ],
        };
        let text = toml::to_string_pretty(&q).unwrap();
        let back: SavedQueue = toml::from_str(&text).unwrap();
        assert_eq!(back, q);

        // Settings of another version don't cost the rest.
        let back: SavedQueue = toml::from_str(&text.replace("\"hevc\"", "\"vvc\"")).unwrap();
        assert_eq!((back.items.len(), back.items[0].video), (3, None));
        assert_eq!((back.items[0].path.as_ref(), back.items[1].picture), (q.items[0].path.as_ref(), Some(picture)));
    }
}
