//! Headless `egui` window test runner shared by `upscaler-gui` and `cubiculum` integration tests.

use std::collections::HashMap;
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
    textures: HashMap<egui::TextureId, egui::ColorImage>,
    shapes: Vec<egui::epaint::ClippedShape>,
}

impl<A: eframe::App> Screen<A> {
    pub fn new(size: Vec2, build: impl FnOnce(&egui::Context) -> A) -> Self {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let app = build(&ctx);
        Self { app, ctx, texts: Vec::new(), commands: Vec::new(), at: Instant::now(), size, textures: HashMap::new(), shapes: Vec::new() }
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
        for (id, deltas) in out.textures_delta.set.drain() {
            for delta in deltas {
                let egui::ImageData::Color(new) = &delta.image;
                match (delta.pos, self.textures.get_mut(&id)) {
                    (Some([x, y]), Some(old)) => {
                        for row in 0..new.height() {
                            let (from, to) = (row * new.width(), (y + row) * old.width() + x);
                            old.pixels[to..to + new.width()].copy_from_slice(&new.pixels[from..from + new.width()]);
                        }
                    }
                    _ => drop(self.textures.insert(id, new.as_ref().clone())),
                }
            }
        }
        for id in out.textures_delta.free.drain() {
            self.textures.remove(&id);
        }
        self.texts.clear();
        out.shapes.iter().for_each(|s| walk(&s.shape, s.clip_rect, &mut self.texts));
        self.shapes = out.shapes;
        self.commands = out.viewport_output.into_values().flat_map(|v| v.commands).collect();
    }

    /// Draws the last frame without a graphics card, as a PNG at `path`, to look at.
    pub fn picture(&self, path: &std::path::Path) {
        let (w, h) = (self.size.x as usize, self.size.y as usize);
        let mut to = vec![[0.0f32; 3]; w * h];
        for p in self.ctx.tessellate(self.shapes.clone(), 1.0) {
            let egui::epaint::Primitive::Mesh(mesh) = &p.primitive else { continue };
            let Some(texture) = self.textures.get(&mesh.texture_id) else { continue };
            let clip = p.clip_rect.intersect(Rect::from_min_size(Pos2::ZERO, self.size));
            for t in mesh.indices.as_chunks::<3>().0 {
                let v = t.map(|i| mesh.vertices[i as usize]);
                let around = Rect::from_points(&v.map(|v| v.pos)).intersect(clip);
                let cross = |a: Pos2, b: Pos2, c: Pos2| (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
                let area = cross(v[0].pos, v[1].pos, v[2].pos);
                if area == 0.0 || !around.is_positive() {
                    continue;
                }
                for y in (around.min.y - 0.5).ceil().max(0.0) as usize..((around.max.y - 0.5).ceil().max(0.0) as usize).min(h) {
                    for x in (around.min.x - 0.5).ceil().max(0.0) as usize..((around.max.x - 0.5).ceil().max(0.0) as usize).min(w) {
                        let at = Pos2::new(x as f32 + 0.5, y as f32 + 0.5);
                        let k = [cross(v[1].pos, v[2].pos, at) / area, cross(v[2].pos, v[0].pos, at) / area, cross(v[0].pos, v[1].pos, at) / area];
                        if k.iter().any(|k| *k < 0.0) {
                            continue;
                        }
                        let mix = |f: &dyn Fn(usize) -> f32| (0..3).map(|i| f(i) * k[i]).sum::<f32>();
                        let (tx, ty) = (mix(&|i| v[i].uv.x) * texture.width() as f32, mix(&|i| v[i].uv.y) * texture.height() as f32);
                        let texel = texture.pixels[(ty as usize).min(texture.height() - 1) * texture.width() + (tx as usize).min(texture.width() - 1)].to_array();
                        let c = |n: usize| mix(&|i| f32::from(v[i].color.to_array()[n])) * f32::from(texel[n]) / 255.0;
                        let see = 1.0 - c(3) / 255.0;
                        for (n, out) in to[y * w + x].iter_mut().enumerate() {
                            *out = *out * see + c(n);
                        }
                    }
                }
            }
        }
        let rgba: Vec<u8> = to.iter().flat_map(|p| [p[0] as u8, p[1] as u8, p[2] as u8, 255]).collect();
        let png = super::encode_png_rgba(w as u32, h as u32, &rgba).expect("a PNG");
        std::fs::write(path, png).expect("writing the picture");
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
