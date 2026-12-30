//! Industrial dark theme (`M3 · Cold Steel + Signal Red`):
//! matte cold-steel surfaces, crisp 1 px steel borders, sharp 4 px corners,
//! surgical Signal Red (`#EF4444`) accents, and terse monospace telemetry.

use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Margin, RichText, Stroke, TextStyle, Vec2};

pub const CANVAS: Color32 = Color32::from_rgb(10, 11, 13); // #0A0B0D matte media stage
pub const BG: Color32 = Color32::from_rgb(15, 16, 18); // #0F1012 canvas
pub const SIDEBAR: Color32 = Color32::from_rgb(22, 24, 27); // #16181B panels
pub const SURFACE: Color32 = Color32::from_rgb(22, 24, 27); // #16181B cards/panels
pub const RAISED: Color32 = Color32::from_rgb(30, 33, 37); // #1E2125 controls/inputs
pub const HOVER: Color32 = Color32::from_rgb(39, 43, 49); // #272B31 hover
pub const DIVIDER: Color32 = Color32::from_rgb(42, 46, 52); // #2A2E34 inner hairlines
pub const BORDER: Color32 = Color32::from_rgb(65, 71, 80); // #414750 crisp steel
pub const BORDER_HI: Color32 = Color32::from_rgb(92, 100, 112); // #5C6470 focus/hover steel
pub const TEXT: Color32 = Color32::from_rgb(240, 242, 245); // #F0F2F5 primary ink
pub const WEAK: Color32 = Color32::from_rgb(142, 149, 159); // #8E959F muted telemetry
pub const MUTED: Color32 = Color32::from_rgb(98, 104, 114); // #626872 subtle hints
pub const ACCENT: Color32 = Color32::from_rgb(239, 68, 68); // #EF4444 signal red
pub const ACCENT_HI: Color32 = Color32::from_rgb(248, 113, 113); // #F87171 bright signal
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(48, 25, 27); // subtle signal tint
pub const GOOD: Color32 = Color32::from_rgb(52, 211, 153); // #34D399 status LED
pub const GOOD_SOFT: Color32 = Color32::from_rgb(18, 44, 34); // subtle ready tint
pub const WARN: Color32 = Color32::from_rgb(245, 158, 11); // #F59E0B caution amber
pub const WARN_SOFT: Color32 = Color32::from_rgb(46, 34, 14); // subtle caution tint
pub const BAD: Color32 = Color32::from_rgb(251, 113, 133); // #FB7185 error coral

pub const RADIUS: u8 = 4;
pub const TOP_BAR_HEIGHT: f32 = 44.0;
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
    if let Some(symbols) = load("seguisym.ttf") {
        fonts.font_data.insert("segoe-symbol".into(), Arc::new(egui::FontData::from_owned(symbols)));
        let family = fonts.families.entry(FontFamily::Proportional).or_default();
        let at = family.iter().position(|f| f == "segoe").map_or(0, |i| i + 1);
        family.insert(at, "segoe-symbol".into());
        fonts.families.entry(FontFamily::Monospace).or_default().push("segoe-symbol".into());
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
    if let Some(mono) = load("consola.ttf") {
        fonts.font_data.insert("consolas".into(), Arc::new(egui::FontData::from_owned(mono)));
        fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "consolas".into());
    }
    fonts
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.extreme_bg_color = BG;
    v.faint_bg_color = SURFACE;
    v.code_bg_color = RAISED;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_corner_radius = CornerRadius::same(RADIUS + 2);
    v.menu_corner_radius = CornerRadius::same(RADIUS);
    v.hyperlink_color = ACCENT_HI;
    v.warn_fg_color = WARN;
    v.error_fg_color = BAD;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.slider_trailing_fill = true;
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = SURFACE;
    w.noninteractive.weak_bg_fill = SURFACE;
    w.noninteractive.bg_stroke = Stroke::new(1.0, DIVIDER);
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
        state.corner_radius = CornerRadius::same(RADIUS);
        state.expansion = 0.0;
    }
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(6.0, 6.0);
        s.spacing.button_padding = Vec2::new(10.0, 5.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.scroll.bar_width = 6.0;
        s.text_styles = [
            (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(18.0, FontFamily::Name(SEMIBOLD.into()))),
            (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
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

pub fn mono(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text).family(FontFamily::Monospace).size(size).color(color)
}

/// A flat crisp-steel industrial panel.
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(RADIUS)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A sharp 4 px industrial telemetry tag.
pub fn pill(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0, if color == TEXT || color == WEAK { BORDER } else { color.gamma_multiply(0.55) }))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| ui.label(mono(text, 11.0, color)))
        .response
}

/// A sharp status readout with a painted LED dot.
pub fn pill_dot(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(6.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.0, color);
                ui.label(mono(text, 11.5, TEXT));
            });
        })
        .response
}

/// Clickable status readout button with a painted LED dot.
pub fn pill_button(ui: &mut egui::Ui, text: impl Into<String>, color: Color32, active: bool) -> egui::Response {
    let stroke = if active { BORDER } else { DIVIDER };
    let inner = egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(RADIUS)
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(6.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.0, if active { color } else { WEAK });
                ui.label(mono(text, 11.5, if active { TEXT } else { WEAK }));
            });
        });
    let r = inner.response.interact(egui::Sense::click());
    if r.hovered() {
        ui.painter().rect_stroke(r.rect, RADIUS, Stroke::new(1.0, if active { color } else { BORDER_HI }), egui::StrokeKind::Inside);
    }
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A compact telemetry section header with optional right-aligned readout.
pub fn spec_header(ui: &mut egui::Ui, title: &str, right: &str) {
    ui.horizontal(|ui| {
        ui.label(mono(title.to_uppercase(), 10.5, WEAK));
        if !right.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(mono(right, 10.5, TEXT));
            });
        }
    });
}

pub struct Segment<T> {
    pub value: T,
    pub label: String,
    /// `Err(reason)` shows it greyed out, with the reason on hover.
    pub enabled: Result<(), String>,
    pub hover: String,
    /// A small LED dot marks the recommended choice.
    pub recommended: bool,
}

/// Full-width sharp industrial segmented selector. Returns whether the choice changed.
pub fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, segments: &[Segment<T>]) -> bool {
    let mut changed = false;
    let count = segments.len().max(1);
    egui::Frame::new()
        .fill(BG)
        .corner_radius(RADIUS)
        .inner_margin(Margin::same(2))
        .stroke(Stroke::new(1.0, BORDER))
        .show(ui, |ui| {
            let total_w = ui.available_width();
            let gap = 2.0;
            let seg_w = ((total_w - gap * (count - 1) as f32) / count as f32).max(28.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for s in segments {
                    let selected = *value == s.value;
                    let col = if selected { Color32::WHITE } else { TEXT };
                    let text = RichText::new(&s.label).family(FontFamily::Monospace).size(11.5).color(col);
                    let button = egui::Button::new(text)
                        .fill(if selected { ACCENT } else { Color32::TRANSPARENT })
                        .stroke(Stroke::NONE)
                        .corner_radius(RADIUS.saturating_sub(1))
                        .min_size(Vec2::new(seg_w, 26.0));
                    let r = ui.add_enabled(s.enabled.is_ok(), button);
                    if s.recommended && !selected {
                        let c = r.rect.right_top() + Vec2::new(-5.0, 5.0);
                        ui.painter().circle_filled(c, 2.2, GOOD);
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

/// Primary Signal Red call to action.
pub fn primary(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let b = egui::Button::new(mono(text.to_uppercase(), 12.0, if enabled { Color32::WHITE } else { WEAK }))
        .fill(if enabled { ACCENT } else { RAISED })
        .stroke(if enabled { Stroke::new(1.0, ACCENT_HI) } else { Stroke::new(1.0, BORDER) })
        .corner_radius(RADIUS)
        .min_size(Vec2::new(124.0, 32.0));
    let r = ui.add_enabled(enabled, b);
    if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r }
}

/// Compact ghost/steel secondary button.
pub fn secondary(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(mono(text.to_uppercase(), 11.5, TEXT))
            .fill(RAISED)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(RADIUS)
            .min_size(Vec2::new(0.0, 32.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Compact inline action button (24 px tall).
pub fn micro_btn(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(micro_button(text))
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Destructive button (outlined signal red).
pub fn danger(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(mono(text.to_uppercase(), 11.5, ACCENT_HI))
            .fill(ACCENT_SOFT)
            .stroke(Stroke::new(1.0, ACCENT))
            .corner_radius(RADIUS)
            .min_size(Vec2::new(0.0, 32.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Sharp industrial progress bar in Signal Red.
pub fn progress(ui: &mut egui::Ui, fraction: Option<f32>, height: f32) {
    let bar = match fraction {
        Some(f) => egui::ProgressBar::new(f),
        None => egui::ProgressBar::new(0.0).animate(true),
    };
    ui.add(bar.desired_height(height).fill(ACCENT).corner_radius(2.0));
}

pub fn micro_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(mono(text, 11.0, TEXT)).fill(RAISED).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).min_size(Vec2::new(0.0, 24.0))
}

/// Structural side/bottom panel frame using hairline `DIVIDER` borders (`BORDER` is reserved for controls/cards).
pub fn panel_frame(fill: Color32) -> egui::Frame {
    egui::Frame::new().fill(fill).stroke(Stroke::new(1.0, DIVIDER))
}

/// Standardized 44 px top header chrome shared by Officina and Cubiculum.
pub fn top_bar_frame() -> egui::Frame {
    egui::Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, DIVIDER)).inner_margin(Margin::symmetric(14, 6))
}

/// Painted 6 px diameter hardware status LED (DPI-crisp replacement for Unicode `"●"`).
pub fn led(ui: &mut egui::Ui, color: Color32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(6.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.0, color);
    response
}

/// Full-width Signal Red primary call to action (34 px tall).
pub fn primary_wide(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let w = ui.available_width().max(120.0);
    let b = egui::Button::new(mono(text.to_uppercase(), 12.0, if enabled { Color32::WHITE } else { WEAK }))
        .fill(if enabled { ACCENT } else { RAISED })
        .stroke(if enabled { Stroke::new(1.0, ACCENT_HI) } else { Stroke::new(1.0, BORDER) })
        .corner_radius(RADIUS)
        .min_size(Vec2::new(w, 34.0));
    let r = ui.add_enabled(enabled, b);
    if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r }
}

/// Compact Signal Red primary inline action button (24 px tall).
pub fn micro_primary(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let b = egui::Button::new(mono(text.to_uppercase(), 11.0, if enabled { Color32::WHITE } else { WEAK }))
        .fill(if enabled { ACCENT } else { RAISED })
        .stroke(if enabled { Stroke::new(1.0, ACCENT_HI) } else { Stroke::new(1.0, BORDER) })
        .corner_radius(RADIUS)
        .min_size(Vec2::new(0.0, 24.0));
    let r = ui.add_enabled(enabled, b);
    if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r }
}

/// Compact toggleable monospace chip (22 px tall) with `PointingHand` hover cursor.
pub fn chip(ui: &mut egui::Ui, text: impl Into<String>, active: bool, color: Color32) -> egui::Response {
    let fill = if active { color.gamma_multiply(0.22) } else { RAISED };
    let stroke = if active { color } else { BORDER };
    let ink = if active { TEXT } else { WEAK };
    ui.add(
        egui::Button::new(mono(text, 10.5, ink))
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(RADIUS)
            .min_size(Vec2::new(0.0, 22.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}
