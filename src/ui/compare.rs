//! Before/after viewer: the source frame on the left of a divider, the upscaled frame on the
//! right, both filling the same box so details line up. Or one picture, without the divider.
//!
//! - Drag the divider to move it.
//! - Scroll to zoom in around the pointer; drag to move around when zoomed in.
//! - While a place is being marked, a drag draws a box instead; with a brush, it paints.
//! - Double-click or use the bottom-right quick zoom controls (`FIT`, `1:1`, `2×`) to inspect pixels.

use eframe::egui::{self, Color32, FontFamily, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use crate::ui::theme;

#[derive(Debug, Clone)]
pub struct View {
    /// Divider position across the box, 0 to 1.
    pub split: f32,
    /// 1 shows the whole picture.
    pub zoom: f32,
    /// Centre of what is shown, in picture coordinates (0 to 1).
    pub center: Vec2,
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
}

impl Default for View {
    fn default() -> Self {
        Self { split: 0.5, zoom: 1.0, center: Vec2::splat(0.5), dragging_split: false, marking: false, mark_from: None, marked: None, brush: None, painted: Vec::new() }
    }
}

impl View {
    fn visible(&self) -> Rect {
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

/// Draws the viewer centered inside the available canvas box, at most `max_height` tall.
/// True when the user has just marked a place (`view.marked`).
pub fn show(ui: &mut egui::Ui, view: &mut View, pair: &Pair, max_height: f32) -> bool {
    let Pair { before, after, aspect, after_px, labels, overlay } = *pair;
    let avail_w = ui.available_width().max(120.0);
    let max_h = max_height.max(160.0);
    let height = (avail_w / aspect.max(0.1)).min(max_h);
    let width = avail_w.min(height * aspect.max(0.1));
    let (outer, _) = ui.allocate_exact_size(Vec2::new(avail_w, max_h), Sense::hover());
    let rect = Rect::from_center_size(outer.center(), Vec2::new(width, height));
    let response = ui.interact(rect, ui.scope_id().with("compare-canvas"), Sense::click_and_drag());
    let one_to_one = (after_px as f32 / (rect.width() * ui.ctx().pixels_per_point()).max(1.0)).max(1.0);

    // Paint matte framing canvas behind letterboxed media.
    let bg_painter = ui.painter_at(outer);
    bg_painter.rect_filled(outer, theme::RADIUS, Color32::from_rgb(10, 11, 13));
    bg_painter.rect_stroke(outer, theme::RADIUS, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);

    // Reserve a compact bottom-right toolbar for FIT / 1:1 / 2x buttons.
    let toolbar_h = 24.0;
    let toolbar_w = 126.0;
    let toolbar_rect = Rect::from_min_size(rect.right_bottom() - Vec2::new(toolbar_w + 8.0, toolbar_h + 8.0), Vec2::new(toolbar_w, toolbar_h));
    let over_toolbar = response.hover_pos().is_some_and(|p| toolbar_rect.contains(p))
        || response.interact_pointer_pos().is_some_and(|p| toolbar_rect.contains(p));

    let to_picture = |p: Pos2, v: &View| {
        let vis = v.visible();
        vis.min + (p - rect.min) / rect.size() * vis.size()
    };

    // Marking a place: the drag draws a box, from where the button went down.
    let mut just_marked = false;
    if view.marking {
        let at = |p: Pos2, v: &View| to_picture(p, v).clamp(Pos2::ZERO, Pos2::new(1.0, 1.0));
        if response.drag_started() && !over_toolbar {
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
        if pressed && !over_toolbar {
            if let Some(p) = response.interact_pointer_pos() {
                view.painted.push((to(p, view), true));
            }
        } else if response.dragged_by(egui::PointerButton::Primary)
            && let Some(p) = response.interact_pointer_pos()
        {
            view.painted.push((to(p, view), false));
        }
    }

    // Divider or pan. With a brush, the right button moves around.
    let split_x = rect.left() + view.split * rect.width();
    let free = !over_toolbar && !view.marking && !just_marked && (view.brush.is_none() || response.dragged_by(egui::PointerButton::Secondary));
    if free
        && response.drag_started()
        && let Some(p) = response.interact_pointer_pos()
    {
        view.dragging_split = before.is_some() && view.brush.is_none() && ((p.x - split_x).abs() < 16.0 || view.zoom <= 1.0);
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
    if response.drag_stopped() {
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

    let near_divider = before.is_some() && free && response.hover_pos().is_some_and(|p| (p.x - split_x).abs() < 16.0);
    if response.hovered() && !over_toolbar {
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

    // Pictures, each clipped to its side of the divider.
    let uv = view.visible();
    let split_x = rect.left() + view.split * rect.width();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0, Color32::BLACK);
    if let Some(before) = before {
        let left = Rect::from_min_max(rect.min, Pos2::new(split_x, rect.bottom()));
        let right = Rect::from_min_max(Pos2::new(split_x, rect.top()), rect.max);
        ui.painter_at(left).image(before, rect, uv, Color32::WHITE);
        ui.painter_at(right).image(after, rect, uv, Color32::WHITE);
    } else {
        painter.image(after, rect, uv, Color32::WHITE);
    }
    if let Some(overlay) = overlay {
        painter.image(overlay, rect, uv, Color32::WHITE);
    }

    // High-contrast divider with dark halo + Signal Red handle.
    if before.is_some() {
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

    // Sharp monospace telemetry badges.
    let badge = |pos: Pos2, align: egui::Align2, text: &str, accent: bool| {
        let galley = painter.layout_no_wrap(text.to_uppercase(), FontId::new(11.0, FontFamily::Monospace), Color32::WHITE);
        let r = align.anchor_size(pos, galley.size() + Vec2::new(12.0, 6.0));
        painter.rect_filled(r, theme::RADIUS, Color32::from_rgba_unmultiplied(15, 16, 18, 215));
        painter.rect_stroke(r, theme::RADIUS, Stroke::new(1.0, if accent { theme::ACCENT } else { theme::BORDER }), egui::StrokeKind::Inside);
        painter.galley(r.min + Vec2::new(6.0, 3.0), galley, Color32::WHITE);
    };
    if before.is_some() {
        badge(rect.left_top() + Vec2::new(8.0, 8.0), egui::Align2::LEFT_TOP, labels.0, false);
    }
    badge(rect.right_top() + Vec2::new(-8.0, 8.0), egui::Align2::RIGHT_TOP, labels.1, true);
    if view.zoom > 1.01 {
        badge(rect.left_bottom() + Vec2::new(8.0, -8.0), egui::Align2::LEFT_BOTTOM, &format!("{:.1}×", view.zoom), false);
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

    if let (Some(radius), Some(p), false) = (view.brush, response.hover_pos().or(response.interact_pointer_pos()), over_toolbar || view.marking) {
        let r = radius * rect.width() * view.zoom;
        painter.circle_stroke(p, r, Stroke::new(3.0, Color32::from_black_alpha(140)));
        painter.circle_stroke(p, r, Stroke::new(1.5, Color32::WHITE));
    }

    // Bottom-right quick zoom strip (FIT | 1:1 | 2x).
    if rect.width() >= 200.0 && rect.height() >= 90.0 {
        let btns = [
            ("FIT", 1.0_f32, view.zoom <= 1.02),
            ("1:1", one_to_one, (view.zoom - one_to_one).abs() < 0.08 && one_to_one > 1.05),
            ("2×", 2.0_f32, (view.zoom - 2.0).abs() < 0.08),
        ];
        painter.rect_filled(toolbar_rect, theme::RADIUS, Color32::from_rgba_unmultiplied(15, 16, 18, 220));
        painter.rect_stroke(toolbar_rect, theme::RADIUS, Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
        let seg_w = (toolbar_rect.width() - 4.0) / 3.0;
        for (idx, (lbl, target_zoom, is_active)) in btns.into_iter().enumerate() {
            let b_rect = Rect::from_min_size(
                Pos2::new(toolbar_rect.left() + 2.0 + idx as f32 * seg_w, toolbar_rect.top() + 2.0),
                Vec2::new(seg_w, toolbar_rect.height() - 4.0),
            );
            let b_resp = ui.interact(b_rect, ui.scope_id().with(("zoom-btn", idx)), Sense::click());
            let fill = if is_active {
                theme::ACCENT
            } else if b_resp.hovered() {
                theme::HOVER
            } else {
                Color32::TRANSPARENT
            };
            if fill != Color32::TRANSPARENT {
                painter.rect_filled(b_rect, theme::RADIUS.saturating_sub(1), fill);
            }
            painter.text(
                b_rect.center(),
                egui::Align2::CENTER_CENTER,
                lbl,
                FontId::new(11.0, FontFamily::Monospace),
                if is_active { Color32::WHITE } else { theme::TEXT },
            );
            if b_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if b_resp.clicked() {
                view.zoom = target_zoom;
                if target_zoom <= 1.01 {
                    view.center = Vec2::splat(0.5);
                }
                view.clamp();
            }
        }
    }
    just_marked
}
