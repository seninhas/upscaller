//! The look: a dark theme with one accent colour, Segoe UI when Windows has it, and the few
//! custom widgets the screens are built from (cards, pills, segmented choices, option tiles).

use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Margin, RichText, Stroke, TextStyle, Vec2};

pub const BG: Color32 = Color32::from_rgb(14, 16, 21);
pub const SIDEBAR: Color32 = Color32::from_rgb(19, 21, 28);
pub const SURFACE: Color32 = Color32::from_rgb(24, 27, 35);
pub const RAISED: Color32 = Color32::from_rgb(32, 36, 46);
pub const HOVER: Color32 = Color32::from_rgb(40, 45, 58);
pub const BORDER: Color32 = Color32::from_rgb(42, 47, 60);
pub const TEXT: Color32 = Color32::from_rgb(230, 232, 238);
pub const WEAK: Color32 = Color32::from_rgb(138, 146, 166);
pub const ACCENT: Color32 = Color32::from_rgb(124, 107, 255);
pub const ACCENT_HI: Color32 = Color32::from_rgb(150, 136, 255);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(40, 36, 78);
pub const GOOD: Color32 = Color32::from_rgb(63, 185, 122);
pub const WARN: Color32 = Color32::from_rgb(229, 164, 67);
pub const BAD: Color32 = Color32::from_rgb(239, 95, 95);

pub const SEMIBOLD: &str = "semibold";

/// Segoe UI from the Windows fonts folder, with egui's own fonts behind it for symbols.
fn fonts() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into()).join("Fonts");
    let load = |file: &str| std::fs::read(dir.join(file)).ok();
    if let Some(regular) = load("segoeui.ttf") {
        fonts.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(regular)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    // Arrows, ticks and crosses that Segoe UI itself lacks.
    if let Some(symbols) = load("seguisym.ttf") {
        fonts.font_data.insert("segoe-symbol".into(), Arc::new(egui::FontData::from_owned(symbols)));
        let family = fonts.families.entry(FontFamily::Proportional).or_default();
        let at = family.iter().position(|f| f == "segoe").map_or(0, |i| i + 1);
        family.insert(at, "segoe-symbol".into());
    }
    let semibold = match load("seguisb.ttf") {
        Some(bytes) => {
            fonts.font_data.insert("segoe-semibold".into(), Arc::new(egui::FontData::from_owned(bytes)));
            "segoe-semibold".to_string()
        }
        None => fonts.families.get(&FontFamily::Proportional).and_then(|f| f.first().cloned()).unwrap_or_default(),
    };
    let mut family = vec![semibold];
    family.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), family);
    fonts
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.extreme_bg_color = Color32::from_rgb(10, 11, 15);
    v.faint_bg_color = SURFACE;
    v.code_bg_color = RAISED;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(10);
    v.hyperlink_color = ACCENT_HI;
    v.warn_fg_color = WARN;
    v.error_fg_color = BAD;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = SURFACE;
    w.noninteractive.weak_bg_fill = SURFACE;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    for (state, fill) in [(&mut w.inactive, RAISED), (&mut w.hovered, HOVER), (&mut w.active, ACCENT_SOFT), (&mut w.open, HOVER)] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::NONE;
        state.fg_stroke = Stroke::new(1.0, TEXT);
        state.corner_radius = CornerRadius::same(8);
        state.expansion = 0.0;
    }
    w.hovered.bg_stroke = Stroke::new(1.0, BORDER);
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(14.0, 7.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.scroll.bar_width = 8.0;
        s.text_styles = [
            (TextStyle::Small, FontId::new(12.5, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(22.0, FontFamily::Name(SEMIBOLD.into()))),
            (TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace)),
        ]
        .into();
    });
}

pub fn strong(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).family(FontFamily::Name(SEMIBOLD.into())).size(size).color(TEXT)
}

pub fn weak(text: impl Into<String>) -> RichText {
    RichText::new(text).color(WEAK)
}

/// A rounded panel on the background.
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A small coloured label with a soft background.
pub fn pill(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.16))
        .corner_radius(255)
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| ui.label(RichText::new(text).color(color).size(12.5)))
        .response
}

/// A heading over a group of choices.
pub fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(title.to_uppercase()).color(WEAK).size(11.5).family(FontFamily::Name(SEMIBOLD.into())));
    ui.add_space(2.0);
}

pub struct Segment<T> {
    pub value: T,
    pub label: String,
    /// `Err(reason)` shows it greyed out, with the reason on hover.
    pub enabled: Result<(), String>,
    pub hover: String,
    /// A small dot marks the recommended choice.
    pub recommended: bool,
}

/// One-of-several buttons in a row, the chosen one filled with the accent. Returns whether
/// the choice changed.
pub fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, segments: &[Segment<T>]) -> bool {
    let mut changed = false;
    egui::Frame::new().fill(BG).corner_radius(10).inner_margin(Margin::same(3)).stroke(Stroke::new(1.0, BORDER)).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for s in segments {
                let selected = *value == s.value;
                let mut text = RichText::new(&s.label).size(14.0);
                text = if selected { text.color(Color32::WHITE).family(FontFamily::Name(SEMIBOLD.into())) } else { text.color(TEXT) };
                let button = egui::Button::new(text)
                    .fill(if selected { ACCENT } else { Color32::TRANSPARENT })
                    .corner_radius(8)
                    .min_size(Vec2::new(0.0, 32.0));
                let r = ui.add_enabled(s.enabled.is_ok(), button);
                if s.recommended {
                    let c = r.rect.right_top() + Vec2::new(-7.0, 7.0);
                    ui.painter().circle_filled(c, 3.0, if selected { Color32::WHITE } else { GOOD });
                }
                let r = match &s.enabled {
                    Err(why) => r.on_disabled_hover_text(why),
                    Ok(()) if !s.hover.is_empty() => r.on_hover_text(&s.hover),
                    Ok(()) => r,
                };
                if r.clicked() && !selected {
                    *value = s.value;
                    changed = true;
                }
            }
        });
    });
    changed
}

/// A wide choice with a title and a line of explanation, for the method.
pub fn tile(ui: &mut egui::Ui, selected: bool, enabled: bool, title: &str, badge: Option<(&str, Color32)>, blurb: &str, width: f32) -> egui::Response {
    let (fill, stroke) = match (selected, enabled) {
        (true, _) => (ACCENT_SOFT, Stroke::new(1.5, ACCENT)),
        (false, true) => (SURFACE, Stroke::new(1.0, BORDER)),
        (false, false) => (BG, Stroke::new(1.0, BORDER)),
    };
    let inner = egui::Frame::new().fill(fill).stroke(stroke).corner_radius(10).inner_margin(Margin::same(12)).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width(width - 26.0);
            ui.set_min_height(74.0);
            ui.horizontal(|ui| {
                let color = if enabled { TEXT } else { WEAK };
                ui.label(strong(title, 15.0).color(color));
                if let Some((text, c)) = badge {
                    pill(ui, text, c);
                }
            });
            ui.add(egui::Label::new(RichText::new(blurb).color(WEAK).size(12.5)).wrap());
        });
    });
    let r = inner.response.interact(if enabled { egui::Sense::click() } else { egui::Sense::hover() });
    if enabled && r.hovered() && !selected {
        ui.painter().rect_stroke(r.rect, 10, Stroke::new(1.0, ACCENT_HI.gamma_multiply(0.6)), egui::StrokeKind::Inside);
    }
    if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r }
}

/// The main call to action.
pub fn primary(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let b = egui::Button::new(RichText::new(text).color(Color32::WHITE).family(FontFamily::Name(SEMIBOLD.into())).size(15.0))
        .fill(if enabled { ACCENT } else { RAISED })
        .corner_radius(10)
        .min_size(Vec2::new(150.0, 38.0));
    ui.add_enabled(enabled, b)
}

/// A quieter button beside the main one.
pub fn secondary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).size(14.0)).corner_radius(10).min_size(Vec2::new(0.0, 38.0)))
}

/// A thin progress bar in the accent colour.
pub fn progress(ui: &mut egui::Ui, fraction: Option<f32>, height: f32) {
    let bar = match fraction {
        Some(f) => egui::ProgressBar::new(f),
        None => egui::ProgressBar::new(0.0).animate(true),
    };
    ui.add(bar.desired_height(height).fill(ACCENT).corner_radius(height / 2.0));
}
