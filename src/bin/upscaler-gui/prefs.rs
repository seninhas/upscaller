//! What the window app remembers between runs: the last choices, carried over to the next
//! video where they fit it, and the folder videos were last chosen from.
//!
//! Kept in `%APPDATA%\Video Upscaler\settings.toml`, apart from `upscaler.toml` (which is
//! written by hand and never touched by the app).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use upscaler::fetch::Browser;
use upscaler::options::Preferred;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub choices: Preferred,
    pub last_dir: Option<PathBuf>,
    /// The browser whose sign-ins yt-dlp uses for videos from web pages; none: as a guest.
    pub sign_in: Option<Browser>,
}

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Video Upscaler").join("settings.toml"))
}

impl Prefs {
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
        let result = p
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| toml::to_string_pretty(self).map_err(std::io::Error::other))
            .and_then(|text| std::fs::write(&p, text));
        if let Err(e) = result {
            tracing::warn!("could not save {}: {e}", p.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use upscaler::options::{Codec, Quality};

    #[test]
    fn prefs_round_trip_and_tolerate_missing_keys() {
        let p = Prefs { choices: Preferred { resolution: Some(2160), codec: Some(Codec::Hevc), quality: Some(Quality::Maximum), container: None, smaller: Some(true) }, last_dir: Some("D:\\Videos".into()), sign_in: Some(Browser::Edge) };
        let back: Prefs = toml::from_str(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        assert_eq!(toml::from_str::<Prefs>("").unwrap(), Prefs::default());
    }
}
