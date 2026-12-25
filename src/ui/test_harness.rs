//! Headless `egui` window test runner shared by `upscaler-gui` and `cubiculum` integration tests.

use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, Rect, Vec2};

use super::theme;

/// Drives an [`eframe::App`] offscreen frame by frame, recording rendered text rects and viewport
/// commands so UI tests can assert on visible labels and simulate pointer clicks/drags.
pub struct Screen<A> {
    pub app: A,
    pub ctx: egui::Context,
    pub texts: Vec<(String, Rect)>,
    pub commands: Vec<egui::ViewportCommand>,
    at: Instant,
    size: Vec2,
}

impl<A: eframe::App> Screen<A> {
    pub fn new(size: Vec2, build: impl FnOnce(&egui::Context) -> A) -> Self {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let app = build(&ctx);
        Self { app, ctx, texts: Vec::new(), commands: Vec::new(), at: Instant::now(), size }
    }

    pub fn frame(&mut self, events: Vec<egui::Event>, close: bool) {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.at.elapsed().as_secs_f64()),
            max_texture_side: Some(16384),
            events,
            ..Default::default()
        };
        if close {
            input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        }
        let app = &mut self.app;
        let mut out = self.ctx.run_ui(input, |ui| {
            let mut frame = eframe::Frame::_new_kittest();
            eframe::App::logic(app, ui.ctx(), &mut frame);
            eframe::App::ui(app, ui, &mut frame);
        });
        fn walk(s: &egui::Shape, clip: Rect, texts: &mut Vec<(String, Rect)>) {
            match s {
                egui::Shape::Text(t) if clip.intersects(t.visual_bounding_rect()) => texts.push((t.galley.text().to_string(), t.visual_bounding_rect())),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, texts)),
                _ => {}
            }
        }
        out.textures_delta.clear();
        self.texts.clear();
        out.shapes.iter().for_each(|s| walk(&s.shape, s.clip_rect, &mut self.texts));
        self.commands = out.viewport_output.into_values().flat_map(|v| v.commands).collect();
    }

    pub fn shows(&self, text: &str) -> bool {
        self.texts.iter().any(|(t, _)| t.contains(text))
    }

    pub fn until(&mut self, what: &str, seconds: u64, done: impl Fn(&Self) -> bool, diag: impl Fn(&Self) -> String) {
        let since = Instant::now();
        while !done(self) {
            assert!(
                since.elapsed() < Duration::from_secs(seconds),
                "timed out waiting for {what:?}; {}; on screen: {:?}",
                diag(self),
                self.texts.iter().map(|t| &t.0).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(20));
            self.frame(Vec::new(), false);
        }
    }

    pub fn wait(&mut self, text: &str) {
        self.until(text, 25, |s| s.shows(text), |_| String::new());
    }

    /// Clicks the last (topmost) rendered label matching `text` exactly.
    pub fn click(&mut self, text: &str) {
        self.wait(text);
        // Allow newly opened modals/panels to settle into their final layout rect.
        for _ in 0..4 {
            self.frame(Vec::new(), false);
        }
        let pos = self.texts.iter().rfind(|(t, _)| t == text).unwrap_or_else(|| panic!("no {text:?} to click")).1.center();
        self.press(pos, pos);
    }

    pub fn press(&mut self, from: Pos2, to: Pos2) {
        let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        self.frame(vec![egui::Event::PointerMoved(from)], false);
        self.frame(vec![button(from, true)], false);
        if from != to {
            for k in 1..=4 {
                self.frame(vec![egui::Event::PointerMoved(from + (to - from) * (k as f32 / 4.0))], false);
            }
        }
        self.frame(vec![button(to, false)], false);
        self.frame(Vec::new(), false);
        self.frame(Vec::new(), false);
    }
}
