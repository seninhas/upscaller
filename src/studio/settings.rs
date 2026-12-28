//! Cubiculum's own settings, `%APPDATA%\Cubiculum\settings.json`. Where FFmpeg and ComfyUI are
//! comes from `upscaler.toml`, like for Upscaler.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::finish::Finish;
use super::store::Store;
use super::storyboard::StoryboardChoices;
use crate::{animate, create, edit, video_edit};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The user said they are 18 or over and wants adult content. See [`super::content`].
    pub adult: bool,
    /// Where works go, if not `Pictures\Cubiculum`.
    pub folder: Option<PathBuf>,
    /// The choices made last, without the words and files.
    pub picture: create::PictureChoices,
    pub clip: create::ClipChoices,
    pub storyboard: StoryboardChoices,
    pub edit: edit::Choices,
    pub animate: animate::Choices,
    pub edit_video: video_edit::Choices,
    pub finish: Finish,
    /// Prefer the fast text-only prompt rewriter (`Qwen3 4B`) over the deep vision rewriter.
    pub rewrite_fast: bool,
    /// Optional selected camera motion preset for the current clip prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_motion: Option<String>,
}

impl Settings {
    fn store() -> Option<Store> {
        super::data_dir().map(|d| Store::at(d.join("settings.json")))
    }

    pub fn load() -> Result<Self> {
        Self::store().map_or_else(|| Ok(Self::default()), |s| s.read())
    }

    pub fn change(f: impl FnOnce(&mut Self)) -> Result<()> {
        Self::store().map_or(Ok(()), |s| s.change(f))
    }

    pub fn folder(&self) -> PathBuf {
        self.folder.clone().unwrap_or_else(super::default_folder)
    }

    /// Prompts and files belong to one piece of work, not to the next.
    pub fn without_content(mut self) -> Self {
        self.picture.prompt.clear();
        self.picture.refs.clear();
        self.clip.prompt.clear();
        self.storyboard = StoryboardChoices { shots: Vec::new(), prepend_clip: None, ..self.storyboard };
        self.edit = edit::Choices { prompt: String::new(), mask: None, area: None, refs: Vec::new(), ..self.edit };
        self.animate = animate::Choices { prompt: String::new(), end_frame: None, ..self.animate };
        self.edit_video = video_edit::Choices { prompt: String::new(), ref_image: None, mask: None, start: 0.0, ..self.edit_video };
        self.camera_motion = None;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adult_content_starts_off_and_words_are_not_kept() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(!s.adult && s == Settings::default());
        let mut used = Settings { adult: true, ..Default::default() };
        used.edit.prompt = "sky".into();
        used.edit.side = 1536;
        used.edit.refs = vec!["me.png".into()];
        used.animate.end_frame = Some("me.png".into());
        let kept = used.without_content();
        assert!(kept.adult && kept.edit.side == 1536 && kept.edit.prompt.is_empty() && kept.edit.refs.is_empty() && kept.animate.end_frame.is_none());
    }
}
