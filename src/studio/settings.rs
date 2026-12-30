//! Cubiculum's own settings, `%APPDATA%\Cubiculum\settings.json`. Where FFmpeg and ComfyUI are
//! comes from `upscaler.toml`, like for Upscaler.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::finish::Finish;
use super::store::Store;
use super::storyboard::StoryboardChoices;
use crate::{animate, create, edit, video_edit};

/// Default, minimum, and maximum logical window dimensions for Cubiculum.
pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [1380.0, 900.0];
pub const MIN_WINDOW_SIZE: [f32; 2] = [1040.0, 660.0];
pub const MAX_WINDOW_SIZE: [f32; 2] = [7680.0, 4320.0];

/// Clamps a persisted window size to `[1040..=7680, 660..=4320]`, replacing NaN or infinite values with defaults.
pub fn clamp_window_size([w, h]: [f32; 2]) -> [f32; 2] {
    let cw = if w.is_finite() { w.clamp(MIN_WINDOW_SIZE[0], MAX_WINDOW_SIZE[0]) } else { DEFAULT_WINDOW_SIZE[0] };
    let ch = if h.is_finite() { h.clamp(MIN_WINDOW_SIZE[1], MAX_WINDOW_SIZE[1]) } else { DEFAULT_WINDOW_SIZE[1] };
    [cw, ch]
}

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
    /// Persisted window inner size `[width, height]` when not maximized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_size: Option<[f32; 2]>,
    /// Whether the window was maximized on last exit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub window_maximized: bool,
    /// Last active top-level room (`"studio" | "film" | "gallery"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_mode: Option<String>,
    /// Optional ComfyUI root directory fallback when `comfyui` is unset in `officina.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comfyui_dir: Option<PathBuf>,
    /// Optional ComfyUI models directory fallback when `comfyui_models` is unset in `officina.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comfyui_models_dir: Option<PathBuf>,
}

/// Resolves effective `(comfyui_root, comfyui_models)` paths, preferring explicit non-empty
/// paths in `officina.toml` (`cfg`) and falling back to Cubiculum `settings.json` (`s`).
pub fn effective_comfy_paths(cfg: &crate::config::Config, s: &Settings) -> (PathBuf, PathBuf) {
    let pick = |primary: &PathBuf, fallback: &Option<PathBuf>| -> PathBuf {
        if !primary.as_os_str().is_empty() {
            primary.clone()
        } else {
            fallback.as_ref().filter(|p| !p.as_os_str().is_empty()).cloned().unwrap_or_default()
        }
    };
    (pick(&cfg.comfyui, &s.comfyui_dir), pick(&cfg.comfyui_models, &s.comfyui_models_dir))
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

    #[test]
    fn window_layout_and_last_mode_persist_and_survive_without_content() {
        let mut s = Settings {
            window_size: Some([1600.0, 980.0]),
            window_maximized: true,
            last_mode: Some("gallery".into()),
            ..Default::default()
        };
        s.picture.prompt = "temporary prompt".into();

        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("window_size") && json.contains("window_maximized") && json.contains("last_mode"), "{json}");
        let round: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(round, s);

        let kept = round.without_content();
        assert!(kept.picture.prompt.is_empty());
        assert_eq!(kept.window_size, Some([1600.0, 980.0]));
        assert!(kept.window_maximized);
        assert_eq!(kept.last_mode.as_deref(), Some("gallery"));

        // Default omits the optional layout fields when serialized.
        let def_json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!def_json.contains("window_size") && !def_json.contains("window_maximized") && !def_json.contains("last_mode"), "{def_json}");
    }

    #[test]
    fn clamp_window_size_clamps_bounds_and_rejects_non_finite() {
        assert_eq!(clamp_window_size([500.0, 400.0]), MIN_WINDOW_SIZE);
        assert_eq!(clamp_window_size([9999.0, 9999.0]), MAX_WINDOW_SIZE);
        assert_eq!(clamp_window_size([1600.0, 1000.0]), [1600.0, 1000.0]);
        assert_eq!(clamp_window_size([f32::NAN, f32::INFINITY]), DEFAULT_WINDOW_SIZE);
        assert_eq!(clamp_window_size([f32::NEG_INFINITY, 800.0]), [DEFAULT_WINDOW_SIZE[0], 800.0]);
    }

    #[test]
    fn comfy_paths_fallback_persists_and_prefers_config() {
        let mut s = Settings {
            comfyui_dir: Some(PathBuf::from("D:/ComfyUI")),
            comfyui_models_dir: Some(PathBuf::from("D:/ComfyModels")),
            ..Default::default()
        };
        s.picture.prompt = "temporary".into();
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("comfyui_dir") && json.contains("comfyui_models_dir"), "{json}");
        let kept = serde_json::from_str::<Settings>(&json).unwrap().without_content();
        assert_eq!(kept.comfyui_dir, Some(PathBuf::from("D:/ComfyUI")));
        assert_eq!(kept.comfyui_models_dir, Some(PathBuf::from("D:/ComfyModels")));

        // Default omits optional comfyui fields.
        let def_json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!def_json.contains("comfyui_dir") && !def_json.contains("comfyui_models_dir"), "{def_json}");

        // Empty Config falls back to Settings; non-empty Config wins per field.
        let empty_cfg = crate::config::Config::default();
        assert_eq!(effective_comfy_paths(&empty_cfg, &kept), (PathBuf::from("D:/ComfyUI"), PathBuf::from("D:/ComfyModels")));

        let partial_cfg = crate::config::Config { comfyui: PathBuf::from("C:/OverrideComfy"), ..Default::default() };
        assert_eq!(effective_comfy_paths(&partial_cfg, &kept), (PathBuf::from("C:/OverrideComfy"), PathBuf::from("D:/ComfyModels")));

        let full_cfg = crate::config::Config {
            comfyui: PathBuf::from("C:/OverrideComfy"),
            comfyui_models: PathBuf::from("C:/OverrideModels"),
            ..Default::default()
        };
        assert_eq!(effective_comfy_paths(&full_cfg, &kept), (PathBuf::from("C:/OverrideComfy"), PathBuf::from("C:/OverrideModels")));
    }
}
