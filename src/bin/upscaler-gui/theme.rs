//! The look: a dark theme with one accent colour, Segoe UI when Windows has it, and the few
//! custom widgets the screens are built from (cards, pills, segmented choices, option tiles).

use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Margin, RichText, Stroke, TextStyle, Vec2};

pub const BG: Color32 = Color32::from_rgb(13, 15, 20);
pub const SIDEBAR: Color32 = Color32::from_rgb(18, 20, 27);
pub const SURFACE: Color32 = Color32::from_rgb(23, 26, 35);
pub const RAISED: Color32 = Color32::from_rgb(31, 35, 46);
pub const HOVER: Color32 = Color32::from_rgb(40, 46, 60);
pub const BORDER: Color32 = Color32::from_rgb(43, 49, 64);
pub const BORDER_HI: Color32 = Color32::from_rgb(62, 70, 92);
pub const TEXT: Color32 = Color32::from_rgb(234, 236, 242);
pub const WEAK: Color32 = Color32::from_rgb(142, 151, 172);
pub const ACCENT: Color32 = Color32::from_rgb(124, 107, 255);
pub const ACCENT_HI: Color32 = Color32::from_rgb(154, 141, 255);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(38, 35, 76);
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
    v.window_stroke = Stroke::new(1.0, BORDER_HI);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.hyperlink_color = ACCENT_HI;
    v.warn_fg_color = WARN;
    v.error_fg_color = BAD;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.slider_trailing_fill = true;
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = SURFACE;
    w.noninteractive.weak_bg_fill = SURFACE;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    for (state, fill, stroke) in [
        (&mut w.inactive, RAISED, Stroke::new(1.0, BORDER)),
        (&mut w.hovered, HOVER, Stroke::new(1.0, BORDER_HI)),
        (&mut w.active, ACCENT_SOFT, Stroke::new(1.0, ACCENT)),
        (&mut w.open, HOVER, Stroke::new(1.0, BORDER_HI)),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = stroke;
        state.fg_stroke = Stroke::new(1.0, TEXT);
        state.corner_radius = CornerRadius::same(8);
        state.expansion = 0.0;
    }
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(14.0, 7.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.scroll.bar_width = 7.0;
        s.text_styles = [
            (TextStyle::Small, FontId::new(12.5, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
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

/// A small coloured label with a soft background and crisp hairline border.
pub fn pill(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.28)))
        .corner_radius(255)
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| ui.label(RichText::new(text).color(color).size(12.0)))
        .response
}

/// A status pill with a painted leading indicator dot.
pub fn pill_dot(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.30)))
        .corner_radius(255)
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.5, color);
                ui.label(RichText::new(text).color(color).size(12.0).family(FontFamily::Name(SEMIBOLD.into())));
            });
        })
        .response
}

/// Clickable status pill button with a painted leading dot.
pub fn pill_button(ui: &mut egui::Ui, text: impl Into<String>, color: Color32, active: bool) -> egui::Response {
    let fill = if active { color.gamma_multiply(0.16) } else { RAISED };
    let stroke = if active { color.gamma_multiply(0.45) } else { BORDER };
    let text_col = if active { color } else { TEXT };
    let inner = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(255)
        .inner_margin(Margin::symmetric(11, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.5, if active { color } else { WEAK });
                ui.label(RichText::new(text).color(text_col).size(12.5).family(FontFamily::Name(SEMIBOLD.into())));
            });
        });
    let r = inner.response.interact(egui::Sense::click());
    if r.hovered() {
        ui.painter().rect_stroke(r.rect, 255, Stroke::new(1.0, if active { color } else { BORDER_HI }), egui::StrokeKind::Inside);
    }
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A heading over a group of choices.
pub fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(12.0);
    section_first(ui, title);
}

/// A heading for the very first group inside a card (no extra top gap).
pub fn section_first(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title.to_uppercase()).color(WEAK).size(11.0).family(FontFamily::Name(SEMIBOLD.into())));
    ui.add_space(3.0);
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
                let mut text = RichText::new(&s.label).size(13.5);
                text = if selected { text.color(Color32::WHITE).family(FontFamily::Name(SEMIBOLD.into())) } else { text.color(TEXT) };
                let button = egui::Button::new(text)
                    .fill(if selected { ACCENT } else { Color32::TRANSPARENT })
                    .stroke(Stroke::NONE)
                    .corner_radius(7)
                    .min_size(Vec2::new(0.0, 30.0));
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
        (false, true) => (BG, Stroke::new(1.0, BORDER)),
        (false, false) => (BG, Stroke::new(1.0, BORDER.gamma_multiply(0.6))),
    };
    let inner = egui::Frame::new().fill(fill).stroke(stroke).corner_radius(10).inner_margin(Margin::same(12)).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width((width - 26.0).max(80.0));
            ui.set_min_height(78.0);
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
                if selected {
                    ui.painter().circle_filled(dot.center(), 5.5, ACCENT);
                    ui.painter().circle_filled(dot.center(), 2.3, Color32::WHITE);
                } else {
                    ui.painter().circle_stroke(dot.center(), 5.0, Stroke::new(1.3, if enabled { BORDER_HI } else { BORDER }));
                }
                let color = if enabled { TEXT } else { WEAK };
                ui.label(strong(title, 15.0).color(color));
                if let Some((text, c)) = badge {
                    pill(ui, text, c);
                }
            });
            ui.add_space(2.0);
            ui.add(egui::Label::new(RichText::new(blurb).color(WEAK).size(12.5)).wrap());
        });
    });
    let r = inner.response.interact(if enabled { egui::Sense::click() } else { egui::Sense::hover() });
    if enabled && r.hovered() && !selected {
        ui.painter().rect_stroke(r.rect, 10, Stroke::new(1.0, ACCENT_HI.gamma_multiply(0.7)), egui::StrokeKind::Inside);
    }
    if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r }
}

/// The main call to action.
pub fn primary(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let b = egui::Button::new(RichText::new(text).color(if enabled { Color32::WHITE } else { WEAK }).family(FontFamily::Name(SEMIBOLD.into())).size(14.5))
        .fill(if enabled { ACCENT } else { RAISED })
        .stroke(if enabled { Stroke::new(1.0, ACCENT_HI.gamma_multiply(0.5)) } else { Stroke::new(1.0, BORDER) })
        .corner_radius(10)
        .min_size(Vec2::new(140.0, 38.0));
    let r = ui.add_enabled(enabled, b);
    if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r }
}

/// A quieter button beside the main one.
pub fn secondary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).color(TEXT).size(14.0))
            .fill(RAISED)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(10)
            .min_size(Vec2::new(0.0, 38.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A destructive action button (soft red tint with crisp border).
pub fn danger(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).color(BAD).family(FontFamily::Name(SEMIBOLD.into())).size(14.0))
            .fill(BAD.gamma_multiply(0.14))
            .stroke(Stroke::new(1.0, BAD.gamma_multiply(0.45)))
            .corner_radius(10)
            .min_size(Vec2::new(0.0, 38.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A thin progress bar in the accent colour.
pub fn progress(ui: &mut egui::Ui, fraction: Option<f32>, height: f32) {
    let bar = match fraction {
        Some(f) => egui::ProgressBar::new(f),
        None => egui::ProgressBar::new(0.0).animate(true),
    };
    ui.add(bar.desired_height(height).fill(ACCENT).corner_radius(height / 2.0));
}
