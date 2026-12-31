//! Before/after compare canvas (`M3 · Cold Steel + Signal Red`):
//! - Split divider drag, scroll-to-zoom around pointer, drag-to-pan when zoomed.
//! - Hold Spacebar or Right-Click over the canvas (when no text field is focused) to blink
//!   100% Original full-frame.
//! - Zero-occlusion 28 px Canvas Control Strip directly below the matte media box holding
//!   `SPLIT | ORIGINAL | FAST | AI` mode buttons (in `show_with_modes`) and `FIT | 1:1 | 2×`
//!   zoom controls.
//! - While a place is being marked, a drag draws a box instead; with a brush, it paints.

use eframe::egui::{self, Color32, FontFamily, FontId, Margin, Pos2, Rect, Sense, Stroke, Vec2};

use crate::ui::theme;

/// Active view mode on the hero compare canvas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompareMode {
    #[default]
    Split,
    Original,
    Fast,
    Ai,
}

/// Mutually exclusive quick-zoom button states in the Canvas Control Strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomPreset {
    Fit,
    OneToOne,
    TwoX,
}

/// Resolves which quick-zoom button should highlight so `1:1` and `2×` never highlight together.
/// Prefers `1:1` when `one_to_one` is close to `2.0`.
pub fn active_zoom_preset(zoom: f32, one_to_one: f32) -> Option<ZoomPreset> {
    if zoom <= 1.02 {
        return Some(ZoomPreset::Fit);
    }
    let is_1to1 = one_to_one > 1.05 && (zoom - one_to_one).abs() < 0.08;
    let is_2x = (zoom - 2.0).abs() < 0.08;
    match (is_1to1, is_2x) {
        (true, _) => Some(ZoomPreset::OneToOne),
        (false, true) => Some(ZoomPreset::TwoX),
        (false, false) => None,
    }
}

#[derive(Debug, Clone)]
pub struct View {
    /// Divider position across the box, 0 to 1.
    pub split: f32,
    /// 1 shows the whole picture.
    pub zoom: f32,
    /// Centre of what is shown, in picture coordinates (0 to 1).
    pub center: Vec2,
    /// Compare mode (`Split`, `Original`, `Fast`, `Ai`).
    pub mode: CompareMode,
    dragging_split: bool,
    /// The next drag marks a place.
    pub marking: bool,
    /// Where that drag began, in picture coordinates.
    mark_from: Option<Pos2>,
    /// The marked place, in picture coordinates.
    pub marked: Option<Rect>,
    /// Drags paint with a brush this big: its radius as a part of the picture's width.
    pub brush: Option<f32>,
    /// Where it went since the caller last took them, in picture coordinates; true starts a
    /// new stroke.
    pub painted: Vec<(Pos2, bool)>,
    /// Where in the window the picture was drawn last.
    pub drawn: Rect,
}

impl Default for View {
    fn default() -> Self {
        Self {
            split: 0.5,
            zoom: 1.0,
            center: Vec2::splat(0.5),
            mode: CompareMode::Split,
            dragging_split: false,
            marking: false,
            mark_from: None,
            marked: None,
            brush: None,
            painted: Vec::new(),
            drawn: Rect::NOTHING,
        }
    }
}

impl View {
    /// Visible normalized UV rectangle `[0..1] × [0..1]` currently framed by zoom & pan.
    pub fn visible(&self) -> Rect {
        let half = 0.5 / self.zoom;
        Rect::from_center_size(self.center.to_pos2(), Vec2::splat(2.0 * half))
    }

    fn clamp(&mut self) {
        self.zoom = self.zoom.clamp(1.0, 32.0);
        let half = 0.5 / self.zoom;
        self.center.x = self.center.x.clamp(half, 1.0 - half);
        self.center.y = self.center.y.clamp(half, 1.0 - half);
    }
}

/// The two pictures to compare, or `after` alone.
pub struct Pair<'a> {
    pub before: Option<egui::TextureId>,
    pub after: egui::TextureId,
    /// Width / height.
    pub aspect: f32,
    /// The upscaled picture's width, for the 1:1 zoom.
    pub after_px: u32,
    pub labels: (&'a str, &'a str),
    /// Drawn over both, such as what is painted.
    pub overlay: Option<egui::TextureId>,
}

/// Extended compare input with optional `fast` (Lanczos) texture and AI flag for Officina's
/// 4-way `SPLIT | ORIGINAL | FAST | AI` strip and Space/RMB Original blink.
pub struct ModePair<'a> {
    pub before: Option<egui::TextureId>,
    pub fast: Option<egui::TextureId>,
    pub after: egui::TextureId,
    /// Width / height.
    pub aspect: f32,
    /// The upscaled picture's width, for the 1:1 zoom.
    pub after_px: u32,
    pub labels: (&'a str, &'a str),
    /// Drawn over both, such as what is painted.
    pub overlay: Option<egui::TextureId>,
    /// Whether `after` was rendered with an AI neural model (vs Fast Lanczos).
    pub is_ai: bool,
}

/// Whether Hold-Spacebar / Right-Click full-frame Original blink should be active.
pub fn blink_active(
    space_held: bool,
    secondary_held_over_canvas: bool,
    text_focused: bool,
    marking: bool,
    has_brush: bool,
    has_before: bool,
) -> bool {
    has_before && !text_focused && !marking && !has_brush && (space_held || secondary_held_over_canvas)
}

/// Resolves the effective render mode given the user's selected mode, active blink override,
/// and available textures.
pub fn resolved_render_mode(
    mode: CompareMode,
    blinking: bool,
    has_before: bool,
    has_fast: bool,
    is_ai: bool,
) -> CompareMode {
    if blinking && has_before {
        return CompareMode::Original;
    }
    if !has_before {
        return if is_ai { CompareMode::Ai } else { CompareMode::Fast };
    }
    match mode {
        CompareMode::Split => CompareMode::Split,
        CompareMode::Original => CompareMode::Original,
        CompareMode::Fast => {
            if has_fast || !is_ai {
                CompareMode::Fast
            } else {
                CompareMode::Ai
            }
        }
        CompareMode::Ai => {
            if is_ai {
                CompareMode::Ai
            } else {
                CompareMode::Fast
            }
        }
    }
}

/// Draws the viewer centered inside the available canvas box, at most `max_height` tall,
/// with a zero-occlusion 28 px control strip directly below the media box.
/// True when the user has just marked a place (`view.marked`).
pub fn show(ui: &mut egui::Ui, view: &mut View, pair: &Pair, max_height: f32) -> bool {
    let mp = ModePair {
        before: pair.before,
        fast: None,
        after: pair.after,
        aspect: pair.aspect,
        after_px: pair.after_px,
        labels: pair.labels,
        overlay: pair.overlay,
        is_ai: false,
    };
    show_inner(ui, view, &mp, max_height, false)
}

/// Draws the full Officina compare viewer with `SPLIT | ORIGINAL | FAST | AI` modes,
/// Hold-Space / Right-Click Original blink, and a zero-occlusion 28 px Canvas Control Strip
/// directly below the media box.
/// True when the user has just marked a place (`view.marked`).
pub fn show_with_modes(ui: &mut egui::Ui, view: &mut View, pair: &ModePair, max_height: f32) -> bool {
    show_inner(ui, view, pair, max_height, true)
}

const CONTROL_STRIP_H: f32 = 28.0;
const CONTROL_STRIP_GAP: f32 = 4.0;

fn show_inner(ui: &mut egui::Ui, view: &mut View, pair: &ModePair, max_height: f32, enable_modes: bool) -> bool {
    let ModePair { before, fast, after, aspect, after_px, labels, overlay, is_ai } = *pair;
    let avail_w = ui.available_width().max(120.0);
    let media_max_h = (max_height - CONTROL_STRIP_H - CONTROL_STRIP_GAP).max(120.0);
    let height = (avail_w / aspect.max(0.1)).min(media_max_h);
    let width = avail_w.min(height * aspect.max(0.1));
    let (outer, _) = ui.allocate_exact_size(Vec2::new(avail_w, media_max_h), Sense::hover());
    let rect = Rect::from_center_size(outer.center(), Vec2::new(width, height));
    view.drawn = rect;
    let response = ui.interact(rect, ui.scope_id().with("compare-canvas"), Sense::click_and_drag());
    let one_to_one = (after_px as f32 / (rect.width() * ui.ctx().pixels_per_point()).max(1.0)).max(1.0);

    // Paint matte framing canvas behind letterboxed media.
    let bg_painter = ui.painter_at(outer);
    bg_painter.rect_filled(outer, theme::RADIUS, theme::CANVAS);
    bg_painter.rect_stroke(outer, theme::RADIUS, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);

    // Hold-Spacebar or Right-Click full-frame Original blink (enabled in mode-aware viewer).
    let text_focused = ui.ctx().egui_wants_keyboard_input();
    let (space_held, secondary_down) = ui.input(|i| (i.key_down(egui::Key::Space), i.pointer.secondary_down()));
    let secondary_over = (response.hovered() || response.is_pointer_button_down_on()) && secondary_down;
    let blinking = enable_modes && blink_active(space_held, secondary_over, text_focused, view.marking, view.brush.is_some(), before.is_some());
    let effective_mode = if enable_modes {
        resolved_render_mode(view.mode, blinking, before.is_some(), fast.is_some(), is_ai)
    } else if before.is_some() {
        CompareMode::Split
    } else {
        CompareMode::Fast
    };

    let to_picture = |p: Pos2, v: &View| {
        let vis = v.visible();
        vis.min + (p - rect.min) / rect.size() * vis.size()
    };

    // Marking a place: the drag draws a box, from where the button went down.
    let mut just_marked = false;
    if view.marking {
        let at = |p: Pos2, v: &View| to_picture(p, v).clamp(Pos2::ZERO, Pos2::new(1.0, 1.0));
        if response.drag_started() {
            view.mark_from = ui.input(|i| i.pointer.press_origin()).map(|p| at(p, view));
        }
        if let (Some(from), Some(p)) = (view.mark_from, response.interact_pointer_pos()) {
            view.marked = Some(Rect::from_two_pos(from, at(p, view)));
        }
        if response.drag_stopped() {
            just_marked = view.mark_from.take().is_some();
            view.marking = !just_marked;
        }
    }

    // The brush: the first point of a drag is where the button went down.
    if let (Some(_), false) = (view.brush, view.marking) {
        let to = |p: Pos2, v: &View| to_picture(p, v);
        let pressed = response.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_pressed());
        if pressed {
            if let Some(p) = response.interact_pointer_pos() {
                view.painted.push((to(p, view), true));
            }
        } else if response.dragged_by(egui::PointerButton::Primary)
            && let Some(p) = response.interact_pointer_pos()
        {
            view.painted.push((to(p, view), false));
        }
    }

    // Divider or pan. With a brush, secondary button pans; in mode viewer without brush, secondary triggers blink.
    let split_x = rect.left() + view.split * rect.width();
    let allow_drag = if view.brush.is_some() {
        response.dragged_by(egui::PointerButton::Secondary)
    } else if enable_modes {
        !secondary_down
    } else {
        true
    };
    let free = !view.marking && !just_marked && allow_drag;
    let split_visible = effective_mode == CompareMode::Split && before.is_some();
    if free
        && response.drag_started()
        && let Some(p) = response.interact_pointer_pos()
    {
        view.dragging_split = split_visible && view.brush.is_none() && ((p.x - split_x).abs() < 16.0 || view.zoom <= 1.0);
    }
    if response.dragged() && free {
        if view.dragging_split {
            if let Some(p) = response.interact_pointer_pos() {
                view.split = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            }
        } else {
            view.center -= response.drag_delta() / rect.size() / view.zoom;
        }
    }
    if response.drag_stopped() || !split_visible {
        view.dragging_split = false;
    }

    // Zoom around the pointer.
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll != 0.0
            && let Some(p) = response.hover_pos()
        {
            let before_pt = to_picture(p, view);
            view.zoom *= (scroll * 0.003).exp();
            view.clamp();
            let after_pt = to_picture(p, view);
            view.center += before_pt - after_pt;
            ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
        }
    }
    if free && response.double_clicked() {
        if view.zoom > 1.01 {
            view.zoom = 1.0;
            view.center = Vec2::splat(0.5);
        } else if let Some(p) = response.interact_pointer_pos() {
            view.center = to_picture(p, view).to_vec2();
            view.zoom = one_to_one.max(2.0);
        }
    }
    view.clamp();

    let near_divider = split_visible && free && response.hover_pos().is_some_and(|p| (p.x - split_x).abs() < 16.0);
    if response.hovered() {
        let icon = if view.marking {
            egui::CursorIcon::Crosshair
        } else if view.brush.is_some() {
            egui::CursorIcon::None
        } else if near_divider || view.dragging_split {
            egui::CursorIcon::ResizeHorizontal
        } else if view.zoom > 1.0 {
            if response.dragged() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab }
        } else {
            egui::CursorIcon::Default
        };
        ui.ctx().set_cursor_icon(icon);
    }

    // Pictures rendered according to effective mode (or Original while blinking).
    let uv = view.visible();
    let split_x = rect.left() + view.split * rect.width();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0, Color32::BLACK);
    match effective_mode {
        CompareMode::Split => {
            if let Some(before) = before {
                let left = Rect::from_min_max(rect.min, Pos2::new(split_x, rect.bottom()));
                let right = Rect::from_min_max(Pos2::new(split_x, rect.top()), rect.max);
                ui.painter_at(left).image(before, rect, uv, Color32::WHITE);
                ui.painter_at(right).image(after, rect, uv, Color32::WHITE);
            } else {
                painter.image(after, rect, uv, Color32::WHITE);
            }
        }
        CompareMode::Original => {
            painter.image(before.unwrap_or(after), rect, uv, Color32::WHITE);
        }
        CompareMode::Fast => {
            painter.image(fast.unwrap_or(after), rect, uv, Color32::WHITE);
        }
        CompareMode::Ai => {
            painter.image(after, rect, uv, Color32::WHITE);
        }
    }
    if let Some(overlay) = overlay {
        painter.image(overlay, rect, uv, Color32::WHITE);
    }

    // High-contrast divider with dark halo + Signal Red handle (only in Split mode).
    if effective_mode == CompareMode::Split && before.is_some() {
        let top = Pos2::new(split_x, rect.top());
        let bot = Pos2::new(split_x, rect.bottom());
        painter.line_segment([top, bot], Stroke::new(3.5, Color32::from_black_alpha(150)));
        painter.line_segment([top, bot], Stroke::new(1.5, Color32::WHITE));

        let handle = Pos2::new(split_x, rect.center().y);
        let active_handle = near_divider || view.dragging_split;
        let handle_rect = Rect::from_center_size(handle, Vec2::splat(24.0));
        painter.rect_filled(handle_rect.expand(1.5), theme::RADIUS, Color32::from_black_alpha(150));
        painter.rect_filled(handle_rect, theme::RADIUS, if active_handle { theme::ACCENT } else { theme::SURFACE });
        painter.rect_stroke(handle_rect, theme::RADIUS, Stroke::new(1.0, if active_handle { Color32::WHITE } else { theme::BORDER_HI }), egui::StrokeKind::Inside);
        painter.text(handle, egui::Align2::CENTER_CENTER, "◀▶", FontId::new(9.0, FontFamily::Proportional), Color32::WHITE);
    }

    // Minimal corner telemetry tags only (no floating control bars over media pixels).
    let badge = |pos: Pos2, align: egui::Align2, text: &str, accent: bool| {
        if text.is_empty() {
            return;
        }
        let galley = painter.layout_no_wrap(text.to_uppercase(), FontId::new(10.5, FontFamily::Monospace), Color32::WHITE);
        let r = align.anchor_size(pos, galley.size() + Vec2::new(10.0, 5.0));
        painter.rect_filled(r, theme::RADIUS, Color32::from_rgba_unmultiplied(15, 16, 18, 210));
        painter.rect_stroke(r, theme::RADIUS, Stroke::new(1.0, if accent { theme::ACCENT } else { theme::BORDER }), egui::StrokeKind::Inside);
        painter.galley(r.min + Vec2::new(5.0, 2.5), galley, Color32::WHITE);
    };
    match effective_mode {
        CompareMode::Split => {
            if before.is_some() {
                badge(rect.left_top() + Vec2::new(8.0, 8.0), egui::Align2::LEFT_TOP, labels.0, false);
            }
            badge(rect.right_top() + Vec2::new(-8.0, 8.0), egui::Align2::RIGHT_TOP, labels.1, true);
        }
        CompareMode::Original => {
            badge(
                rect.left_top() + Vec2::new(8.0, 8.0),
                egui::Align2::LEFT_TOP,
                if blinking { "ORIGINAL · BLINK" } else { "ORIGINAL" },
                blinking,
            );
        }
        CompareMode::Fast => {
            badge(rect.right_top() + Vec2::new(-8.0, 8.0), egui::Align2::RIGHT_TOP, if is_ai { "FAST · LANCZOS" } else { labels.1 }, true);
        }
        CompareMode::Ai => {
            badge(rect.right_top() + Vec2::new(-8.0, 8.0), egui::Align2::RIGHT_TOP, labels.1, true);
        }
    }

    if let Some(m) = view.marked {
        let on_screen = |p: Pos2| rect.min + (p - uv.min) / uv.size() * rect.size();
        let r = Rect::from_min_max(on_screen(m.min), on_screen(m.max));
        painter.rect_stroke(r, 0, Stroke::new(3.5, Color32::from_black_alpha(150)), egui::StrokeKind::Outside);
        painter.rect_stroke(r, 0, Stroke::new(1.5, theme::ACCENT), egui::StrokeKind::Outside);
    }
    if view.marking {
        badge(rect.center_top() + Vec2::new(0.0, 8.0), egui::Align2::CENTER_TOP, "DRAW A BOX · ESC TO STOP", true);
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            view.marking = false;
            view.mark_from = None;
        }
    }

    if let (Some(radius), Some(p), false) = (view.brush, response.hover_pos().or(response.interact_pointer_pos()), view.marking) {
        let r = radius * rect.width() * view.zoom;
        painter.circle_stroke(p, r, Stroke::new(3.0, Color32::from_black_alpha(140)));
        painter.circle_stroke(p, r, Stroke::new(1.5, Color32::WHITE));
    }

    // Zero-occlusion 28 px Canvas Control Strip directly below the matte media box.
    ui.add_space(CONTROL_STRIP_GAP);
    let strip_frame = egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, theme::DIVIDER))
        .corner_radius(theme::RADIUS)
        .inner_margin(Margin::symmetric(6, 2));
    strip_frame.show(ui, |ui| {
        ui.set_width((avail_w - 14.0).max(100.0));
        ui.set_min_height(CONTROL_STRIP_H - 6.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if enable_modes && before.is_some() {
                let fast_ok = fast.is_some() || !is_ai;
                let modes: [(&str, CompareMode, bool, &str); 4] = [
                    ("SPLIT", CompareMode::Split, true, "Side-by-side split divider"),
                    ("ORIGINAL", CompareMode::Original, true, "Full-frame source image (or hold Space / Right-Click)"),
                    (
                        "FAST",
                        CompareMode::Fast,
                        fast_ok,
                        if fast_ok {
                            "Fast Lanczos upscale comparison"
                        } else {
                            "Fast Lanczos comparison is not available for this frame"
                        },
                    ),
                    (
                        "AI",
                        CompareMode::Ai,
                        is_ai,
                        if is_ai {
                            "Full-frame AI neural upscale"
                        } else {
                            "Switch Engine to AI to inspect the neural result"
                        },
                    ),
                ];
                for (lbl, target_mode, enabled, tip) in modes {
                    let active = effective_mode == target_mode;
                    let fill = if active { theme::ACCENT } else { theme::RAISED };
                    let stroke = if active { theme::ACCENT_HI } else if enabled { theme::BORDER } else { theme::DIVIDER };
                    let ink = if active { Color32::WHITE } else if enabled { theme::TEXT } else { theme::MUTED };
                    let btn = egui::Button::new(theme::mono(lbl, 10.5, ink))
                        .fill(fill)
                        .stroke(Stroke::new(1.0, stroke))
                        .corner_radius(theme::RADIUS)
                        .min_size(Vec2::new(0.0, 22.0));
                    let r = ui.add_enabled(enabled, btn).on_hover_text(tip).on_disabled_hover_text(tip);
                    let r = if enabled { r.on_hover_cursor(egui::CursorIcon::PointingHand) } else { r };
                    if enabled && r.clicked() {
                        view.mode = target_mode;
                    }
                }
                if ui.available_width() >= 250.0 {
                    ui.add_space(4.0);
                    let (hint, col) = if blinking {
                        ("ORIGINAL · BLINK", theme::ACCENT_HI)
                    } else {
                        ("HOLD SPACE / RMB: BLINK", theme::MUTED)
                    };
                    ui.label(theme::mono(hint, 10.0, col));
                }
            } else if view.zoom > 1.01 {
                ui.label(theme::mono(format!("{:.1}×", view.zoom), 10.5, theme::WEAK));
            }

            // Right-aligned quick zoom controls (`FIT | 1:1 | 2×`) + live zoom indicator when custom.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let active_preset = active_zoom_preset(view.zoom, one_to_one);
                let zoom_btns: [(&str, f32, ZoomPreset, &str); 3] = [
                    ("2×", 2.0_f32, ZoomPreset::TwoX, "Zoom to 2× viewport scale"),
                    (
                        "1:1",
                        one_to_one,
                        ZoomPreset::OneToOne,
                        if one_to_one > 1.05 {
                            "Inspect actual output pixels (1:1)"
                        } else {
                            "Output already fits at 1:1 or larger"
                        },
                    ),
                    ("FIT", 1.0_f32, ZoomPreset::Fit, "Fit entire frame inside canvas"),
                ];
                for (lbl, target_zoom, preset, tip) in zoom_btns {
                    let is_active = active_preset == Some(preset);
                    let fill = if is_active { theme::ACCENT } else { theme::RAISED };
                    let stroke = if is_active { theme::ACCENT_HI } else { theme::BORDER };
                    let ink = if is_active { Color32::WHITE } else { theme::TEXT };
                    let r = ui
                        .add(
                            egui::Button::new(theme::mono(lbl, 10.5, ink))
                                .fill(fill)
                                .stroke(Stroke::new(1.0, stroke))
                                .corner_radius(theme::RADIUS)
                                .min_size(Vec2::new(34.0, 22.0)),
                        )
                        .on_hover_text(tip)
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if r.clicked() {
                        view.zoom = target_zoom;
                        if target_zoom <= 1.01 {
                            view.center = Vec2::splat(0.5);
                        }
                        view.clamp();
                    }
                }
                if enable_modes && view.zoom > 1.01 {
                    ui.label(theme::mono(format!("{:.1}×", view.zoom), 10.5, theme::WEAK));
                }
            });
        });
    });

    just_marked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blink_requires_no_text_focus_and_supports_spacebar_or_right_click() {
        // Spacebar held over canvas with before frame -> blink active.
        assert!(blink_active(true, false, false, false, false, true));
        // Right-click held over canvas -> blink active.
        assert!(blink_active(false, true, false, false, false, true));
        // Focused text field suppresses Spacebar blink so typing works.
        assert!(!blink_active(true, false, true, false, false, true));
        // Marking or brush suppresses blink.
        assert!(!blink_active(true, false, false, true, false, true));
        assert!(!blink_active(false, true, false, false, true, true));
        // No before frame -> cannot blink Original.
        assert!(!blink_active(true, true, false, false, false, false));
    }

    #[test]
    fn resolved_render_mode_honors_blink_override_and_fast_ai_availability() {
        // Blink overrides Split, Fast, and Ai into Original.
        assert_eq!(resolved_render_mode(CompareMode::Split, true, true, true, true), CompareMode::Original);
        assert_eq!(resolved_render_mode(CompareMode::Ai, true, true, true, true), CompareMode::Original);
        assert_eq!(resolved_render_mode(CompareMode::Fast, true, true, true, true), CompareMode::Original);

        // 3-way ORIGINAL | FAST | AI works cleanly when AI + fast textures are present.
        assert_eq!(resolved_render_mode(CompareMode::Original, false, true, true, true), CompareMode::Original);
        assert_eq!(resolved_render_mode(CompareMode::Fast, false, true, true, true), CompareMode::Fast);
        assert_eq!(resolved_render_mode(CompareMode::Ai, false, true, true, true), CompareMode::Ai);
        assert_eq!(resolved_render_mode(CompareMode::Split, false, true, true, true), CompareMode::Split);

        // When engine is Fast (is_ai=false), selecting Ai gracefully shows Fast.
        assert_eq!(resolved_render_mode(CompareMode::Ai, false, true, false, false), CompareMode::Fast);
        // When no separate fast texture exists for an AI preview, Fast falls back to Ai.
        assert_eq!(resolved_render_mode(CompareMode::Fast, false, true, false, true), CompareMode::Ai);
    }

    #[test]
    fn zoom_presets_are_mutually_exclusive_when_one_to_one_near_two() {
        assert_eq!(active_zoom_preset(1.0, 2.0), Some(ZoomPreset::Fit));
        // When one_to_one == 2.0, zoom == 2.0 selects ONLY 1:1 (never both 1:1 and 2×).
        assert_eq!(active_zoom_preset(2.0, 2.0), Some(ZoomPreset::OneToOne));
        assert_eq!(active_zoom_preset(2.0, 2.04), Some(ZoomPreset::OneToOne));
        // When one_to_one is distinct (e.g. 3.5), 2.0 selects 2× and 3.5 selects 1:1.
        assert_eq!(active_zoom_preset(2.0, 3.5), Some(ZoomPreset::TwoX));
        assert_eq!(active_zoom_preset(3.5, 3.5), Some(ZoomPreset::OneToOne));
        assert_eq!(active_zoom_preset(2.7, 3.5), None);
        // Small images (one_to_one == 1.0) only activate Fit at 1.0 and 2× at 2.0.
        assert_eq!(active_zoom_preset(1.0, 1.0), Some(ZoomPreset::Fit));
        assert_eq!(active_zoom_preset(2.0, 1.0), Some(ZoomPreset::TwoX));
    }
}
