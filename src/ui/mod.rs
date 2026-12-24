//! What the windows of Upscaler and Cubiculum share: the look, and the before/after viewer.

pub mod compare;
pub mod ffmpeg;
pub mod theme;

/// The window's and taskbar's icon, from a PNG in `assets/icons`.
pub fn icon(png: &[u8]) -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(png).unwrap_or_default()
}
