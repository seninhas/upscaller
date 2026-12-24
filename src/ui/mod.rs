//! What the windows of Upscaler and Cubiculum share: the look, and the before/after viewer.

pub mod compare;
pub mod ffmpeg;
pub mod news;
pub mod theme;

/// Says when other programs have filled the graphics card, for beside a start button.
pub fn crowded(ui: &mut eframe::egui::Ui, needs_mb: u64) {
    if ui.input(|i| i.focused) {
        ui.ctx().request_repaint_after(crate::vram::GLANCE);
    }
    if let Some(text) = crate::vram::glance().and_then(|c| c.warning(needs_mb)) {
        ui.add(eframe::egui::Label::new(eframe::egui::RichText::new(text).size(11.5).color(theme::WARN)).wrap());
    }
}

/// The window's and taskbar's icon, from a PNG in `assets/icons`.
pub fn icon(png: &[u8]) -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(png).unwrap_or_default()
}
