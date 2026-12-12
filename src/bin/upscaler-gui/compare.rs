//! Before/after viewer: the source frame on the left of a divider, the upscaled frame on the
//! right, both filling the same box so details line up.
//!
//! - Drag the divider to move it.
//! - Scroll to zoom in around the pointer; drag to move around when zoomed in.
//! - Double-click to switch between the whole picture and 1:1 pixels of the upscaled one.

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, Vec2};

use crate::theme;

#[derive(Debug, Clone, Copy)]
pub struct View {
    /// Divider position across the box, 0 to 1.
    pub split: f32,
    /// 1 shows the whole picture.
    pub zoom: f32,
    /// Centre of what is shown, in picture coordinates (0 to 1).
    pub center: Vec2,
    dragging_split: bool,
}

impl Default for View {
    fn default() -> Self {
        Self { split: 0.5, zoom: 1.0, center: Vec2::splat(0.5), dragging_split: false }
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

/// The two pictures to compare.
pub struct Pair<'a> {
    pub before: egui::TextureId,
    pub after: egui::TextureId,
    /// Width / height.
    pub aspect: f32,
    /// The upscaled picture's width, for the 1:1 zoom.
    pub after_px: u32,
    pub labels: (&'a str, &'a str),
}

/// Draws the viewer in a box as wide as the space, at most `max_height` tall.
pub fn show(ui: &mut egui::Ui, view: &mut View, pair: &Pair, max_height: f32) {
    let Pair { before, after, aspect, after_px, labels } = *pair;
    let width = ui.available_width();
    let height = (width / aspect.max(0.1)).min(max_height);
    let width = width.min(height * aspect);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    let to_picture = |p: Pos2, v: &View| {
        let vis = v.visible();
        vis.min + (p - rect.min) / rect.size() * vis.size()
    };

    // Divider or pan.
    let split_x = rect.left() + view.split * rect.width();
    if response.drag_started()
        && let Some(p) = response.interact_pointer_pos()
    {
        view.dragging_split = (p.x - split_x).abs() < 14.0 || view.zoom <= 1.0;
    }
    if response.dragged() {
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
    if response.double_clicked() {
        let one_to_one = after_px as f32 / (rect.width() * ui.ctx().pixels_per_point());
        if view.zoom > 1.01 {
            view.zoom = 1.0;
        } else if let Some(p) = response.interact_pointer_pos() {
            view.center = to_picture(p, view).to_vec2();
            view.zoom = one_to_one.max(2.0);
        }
    }
    view.clamp();

    let near_divider = response.hover_pos().is_some_and(|p| (p.x - split_x).abs() < 14.0);
    if response.hovered() {
        let icon = if near_divider || view.dragging_split {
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
    painter.rect_filled(rect, 10, Color32::BLACK);
    let left = Rect::from_min_max(rect.min, Pos2::new(split_x, rect.bottom()));
    let right = Rect::from_min_max(Pos2::new(split_x, rect.top()), rect.max);
    ui.painter_at(left).image(before, rect, uv, Color32::WHITE);
    ui.painter_at(right).image(after, rect, uv, Color32::WHITE);

    // Divider and handle.
    painter.line_segment([Pos2::new(split_x, rect.top()), Pos2::new(split_x, rect.bottom())], Stroke::new(2.0, Color32::WHITE));
    let handle = Pos2::new(split_x, rect.center().y);
    painter.circle_filled(handle, 14.0, Color32::WHITE);
    painter.text(handle, egui::Align2::CENTER_CENTER, "◀ ▶", egui::FontId::proportional(9.0), theme::BG);

    // Labels and zoom level.
    let label = |pos: Pos2, align: egui::Align2, text: &str| {
        let galley = painter.layout_no_wrap(text.to_string(), egui::FontId::proportional(12.5), Color32::WHITE);
        let r = align.anchor_size(pos, galley.size() + Vec2::new(16.0, 8.0));
        painter.rect_filled(r, 6, Color32::from_black_alpha(170));
        painter.galley(r.min + Vec2::new(8.0, 4.0), galley, Color32::WHITE);
    };
    label(rect.left_top() + Vec2::new(10.0, 10.0), egui::Align2::LEFT_TOP, labels.0);
    label(rect.right_top() + Vec2::new(-10.0, 10.0), egui::Align2::RIGHT_TOP, labels.1);
    if view.zoom > 1.01 {
        label(rect.left_bottom() + Vec2::new(10.0, -10.0), egui::Align2::LEFT_BOTTOM, &format!("{:.1}× · double-click to see it all", view.zoom));
    } else {
        label(rect.left_bottom() + Vec2::new(10.0, -10.0), egui::Align2::LEFT_BOTTOM, "Scroll or double-click to zoom");
    }
}
