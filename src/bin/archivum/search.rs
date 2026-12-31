//! Searching, and one result up close.

use std::time::Instant;

use eframe::egui::{self, Color32, Margin, Rect, RichText, Sense, Stroke, Vec2};

use upscaler::archive::find::{By, SHOWN};
use upscaler::outbox::Outbox;
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, BORDER, CANVAS, RADIUS, SIDEBAR, TEXT, WEAK};
use upscaler::{shell, units};

use crate::pictures::{Shown, Want};
use crate::{App, Page, name_of, shorten, small};

/// Draws a picture into `rect`, all of it visible or filling the space.
pub fn picture(app: &mut App, ui: &egui::Ui, rect: Rect, want: &Want, fill: bool) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, RADIUS, CANVAS);
    let now = ui.input(|i| i.time);
    match app.pictures.get(want, now) {
        Shown::Ready(t) => {
            let size = t.size_vec2();
            let k = (rect.width() / size.x, rect.height() / size.y);
            let k = if fill { k.0.max(k.1) } else { k.0.min(k.1) };
            painter.image(t.id(), Rect::from_center_size(rect.center(), size * k), Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
        }
        Shown::Loading => {
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, "…", egui::FontId::monospace(16.0), WEAK);
        }
        Shown::Failed(why) => {
            let galley = painter.layout(shorten(&why, 160), egui::FontId::proportional(10.5), WEAK, rect.width() - 12.0);
            painter.galley(rect.center() - galley.size() / 2.0, galley, WEAK);
        }
    }
}

fn badge(painter: &egui::Painter, corner: egui::Pos2, text: String) {
    let galley = painter.layout_no_wrap(text, egui::FontId::monospace(10.0), Color32::WHITE);
    let r = Rect::from_min_size(corner - Vec2::new(galley.size().x + 10.0, galley.size().y + 4.0), galley.size() + Vec2::new(10.0, 4.0));
    painter.rect_filled(r, RADIUS, Color32::from_rgba_unmultiplied(15, 16, 18, 215));
    painter.galley(r.min + Vec2::new(5.0, 2.0), galley, Color32::WHITE);
}

impl App {
    pub fn search_page(&mut self, ui: &mut egui::Ui) {
        if self.open.is_some() {
            let width = (ui.available_width() * 0.42).clamp(340.0, 760.0);
            egui::Panel::right("detail").exact_size(width).frame(theme::panel_frame(SIDEBAR).inner_margin(Margin::same(14))).show(ui, |ui| self.detail(ui));
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(14))).show(ui, |ui| {
            self.search_bar(ui);
            ui.add_space(10.0);
            self.results(ui);
        });
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let hint = match self.query.by {
            By::Look => "Describe it: a red boat in the fog, Hund am Strand…",
            By::Speech => "Words that are said: happy birthday",
            By::Name => "Part of the file's name or folder",
        };
        let r = ui.add(egui::TextEdit::singleline(&mut self.query.text).hint_text(hint).font(egui::FontId::proportional(17.0)).margin(Margin::symmetric(12, 9)).desired_width(f32::INFINITY));
        if r.changed() {
            self.query.like = None;
            self.typed = Some(Instant::now());
        }
        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            self.search();
            r.request_focus();
        }
        ui.add_space(8.0);
        let before = self.query.clone();
        ui.horizontal(|ui| {
            for (by, name, hover) in [
                (By::Look, "WHAT IT SHOWS", "Describe the picture in your own words, in many languages"),
                (By::Speech, "WHAT IS SAID", "Words that are said in a video"),
                (By::Name, "NAME", "The name of the file or its folder"),
            ] {
                if theme::chip(ui, name, self.query.by == by, ACCENT).on_hover_text(hover).clicked() {
                    self.query.by = by;
                    self.query.like = None;
                }
            }
            ui.add_space(12.0);
            for (video, name) in [(None, "ALL"), (Some(false), "PICTURES"), (Some(true), "VIDEOS")] {
                if theme::chip(ui, name, self.query.video == video, WEAK).clicked() {
                    self.query.video = video;
                }
            }
            if self.query.like.is_some() && theme::chip(ui, "LOOKS LIKE THE ONE YOU PICKED  ×", true, ACCENT_HI).on_hover_text("Back to the search").clicked() {
                self.query.like = None;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.finding {
                    ui.spinner();
                } else {
                    let n = self.hits.len();
                    let what = if self.query.text.trim().is_empty() && self.query.like.is_none() { "NEWEST" } else { "FOUND" };
                    ui.label(theme::mono(format!("{what} {n}{}", if n >= SHOWN { "+" } else { "" }), 11.0, WEAK));
                }
            });
        });
        if self.query != before {
            self.search();
        }
    }

    /// Why there is nothing to show, if there is nothing.
    fn nothing(&mut self, ui: &mut egui::Ui) {
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            let words = !self.query.text.trim().is_empty();
            if self.settings.folders.is_empty() {
                ui.label(theme::strong("Which folders shall Archivum look through?", 17.0));
                ui.add_space(6.0);
                ui.label(small("Nothing is read before you choose one."));
                ui.add_space(12.0);
                if theme::primary(ui, "CHOOSE FOLDERS", true).clicked() {
                    self.page = Page::Folders;
                }
            } else if words && self.query.by == By::Look && !self.eyes {
                ui.label(theme::strong("Searching by description needs a download first.", 16.0));
                ui.add_space(12.0);
                if theme::primary(ui, "SHOW ME", true).clicked() {
                    self.page = Page::Folders;
                }
            } else if words && self.query.by == By::Speech && !self.settings.speech {
                ui.label(theme::strong("Archivum isn't listening to your videos yet.", 16.0));
                ui.add_space(6.0);
                ui.label(small("It is a switch of its own, because it takes about as long as the recordings do."));
                ui.add_space(12.0);
                if theme::primary(ui, "SHOW ME", true).clicked() {
                    self.page = Page::Folders;
                }
            } else if let Some(e) = &self.find_error {
                ui.label(RichText::new(e).color(theme::BAD));
            } else if !self.finding {
                ui.label(theme::strong(if words { "Nothing fits these words." } else { "Nothing here yet." }, 16.0));
                if self.is_working() {
                    ui.add_space(6.0);
                    ui.label(small("Your folders are still being looked through."));
                }
            }
        });
    }

    fn results(&mut self, ui: &mut egui::Ui) {
        if self.hits.is_empty() {
            return self.nothing(ui);
        }
        let gap = 10.0;
        let columns = ((ui.available_width() + gap) / (190.0 + gap)).floor().max(2.0);
        let side = (ui.available_width() - gap * columns - 4.0) / columns;
        let size = Vec2::new(side, side * 0.72 + if self.query.by == By::Speech { 58.0 } else { 22.0 });
        ui.spacing_mut().item_spacing = Vec2::splat(gap);
        let columns = columns as usize;
        let searched = !self.query.text.trim().is_empty() && self.query.by != By::Name;
        let mut picked = None;
        egui::ScrollArea::vertical().id_salt(self.asked).auto_shrink([false, false]).show_rows(ui, size.y, self.hits.len().div_ceil(columns), |ui, rows| {
            for row in rows {
                ui.horizontal(|ui| {
                    for n in row * columns..((row + 1) * columns).min(self.hits.len()) {
                        let hit = self.hits[n].clone();
                        let (rect, r) = ui.allocate_exact_size(size, Sense::click());
                        let chosen = self.open.as_ref().is_some_and(|o| o.entry.id == hit.entry.id && o.at == hit.at);
                        let top = Rect::from_min_size(rect.min, Vec2::new(size.x, size.x * 0.72));
                        // Beginnings are often black.
                        let at = if hit.at > 0.0 || searched { hit.at } else { hit.entry.seconds / 10.0 };
                        picture(self, ui, top, &Want::small(&hit.entry.path, at), true);
                        if hit.entry.video {
                            let text = if hit.at > 0.0 { format!("▶ {} / {}", units::duration(hit.at), units::duration(hit.entry.seconds)) } else { format!("▶ {}", units::duration(hit.entry.seconds)) };
                            badge(ui.painter(), top.max - Vec2::splat(5.0), text);
                        }
                        let edge = if chosen { ACCENT } else if r.hovered() { theme::BORDER_HI } else { BORDER };
                        ui.painter().rect_stroke(top, RADIUS, Stroke::new(if chosen { 2.0 } else { 1.0 }, edge), egui::StrokeKind::Inside);
                        let below = Rect::from_min_max(top.left_bottom() + Vec2::new(2.0, 4.0), rect.max);
                        let text = ui.painter_at(below);
                        let line = |text: String, color| {
                            let mut job = egui::text::LayoutJob::simple(text, egui::FontId::proportional(11.5), color, below.width());
                            job.wrap.max_rows = if hit.words.is_some() { 3 } else { 1 };
                            job.wrap.break_anywhere = hit.words.is_none();
                            job
                        };
                        let job = match &hit.words {
                            Some(w) => line(format!("“{w}”"), TEXT),
                            None => line(name_of(&hit.entry.path), WEAK),
                        };
                        let galley = text.layout_job(job);
                        text.galley(below.min, galley, WEAK);
                        if r.on_hover_text(hit.entry.path.display().to_string()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            picked = Some(hit);
                        }
                    }
                });
            }
        });
        if let Some(hit) = picked {
            self.playing = false;
            self.open = Some(hit);
        }
    }

    fn detail(&mut self, ui: &mut egui::Ui) {
        let Some(mut hit) = self.open.clone() else { return };
        let e = hit.entry.clone();
        let mut close = ui.input(|i| i.key_pressed(egui::Key::Escape));
        ui.horizontal(|ui| {
            ui.label(theme::strong(shorten(&name_of(&e.path), 46), 14.0)).on_hover_text(e.path.display().to_string());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| close |= theme::micro_btn(ui, "×").on_hover_text("Close (Esc)").clicked());
        });
        ui.add_space(8.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let w = ui.available_width();
            let shape = if e.width > 0 { e.height as f32 / e.width as f32 } else { 0.6 };
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, (w * shape).clamp(120.0, 520.0)), Sense::hover());
            let want = if self.playing { Want::moving(&e.path, hit.at) } else { Want::large(&e.path, hit.at) };
            picture(self, ui, rect, &want, false);
            if e.video {
                ui.add_space(6.0);
                ui.spacing_mut().slider_width = w - 64.0;
                ui.horizontal(|ui| {
                    if ui.add(egui::Slider::new(&mut hit.at, 0.0..=e.seconds.max(0.1)).show_value(false)).changed() {
                        self.playing = false;
                    }
                    ui.label(theme::mono(units::duration(hit.at), 11.0, TEXT));
                });
                ui.horizontal_wrapped(|ui| {
                    if theme::micro_btn(ui, if self.playing { "STOP" } else { "LOOK AT IT MOVING" }).on_hover_text("Six seconds from here, without sound").clicked() {
                        self.playing = !self.playing;
                    }
                    if let Some(p) = self.player.clone()
                        && theme::micro_btn(ui, &format!("PLAY FROM HERE IN {}", p.name.to_uppercase())).clicked()
                        && let Err(e) = p.play(&e.path, hit.at)
                    {
                        self.problem = Some(e);
                    }
                });
            }
            if let Some(words) = &hit.words {
                ui.add_space(8.0);
                ui.add(egui::Label::new(RichText::new(format!("“{words}”")).size(13.0).color(TEXT)).wrap());
            }
            ui.add_space(10.0);
            let long = if e.video { format!(" · {}", units::duration(e.seconds)) } else { String::new() };
            ui.label(theme::mono(format!("{}×{}{long} · {} · changed {}", e.width, e.height, units::bytes(e.size), upscaler::ui::ago(e.modified.max(0).cast_unsigned())), 11.0, WEAK));
            ui.add(egui::Label::new(small(e.path.parent().map(|p| p.display().to_string()).unwrap_or_default())).wrap());
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if theme::secondary(ui, "OPEN").on_hover_text("In the program Windows uses for it").clicked() {
                    shell::play(&e.path);
                }
                if theme::secondary(ui, "SHOW IN FOLDER").clicked() {
                    shell::reveal(&e.path);
                }
                if theme::secondary(ui, "FIND SIMILAR").on_hover_text("Pictures and moments in videos that look like this one").clicked() {
                    self.query.text.clear();
                    self.query.by = By::Look;
                    self.query.like = Some(e.id);
                    self.search();
                }
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if theme::secondary(ui, "TO OFFICINA").on_hover_text("To make it larger, clean it up or convert it").clicked() {
                    self.open_in("Officina", "officina-gui.exe", upscaler::prefs::data_dir(), &e.path);
                }
                if theme::secondary(ui, "TO CUBICULUM").on_hover_text("To edit it or bring it to life").clicked() {
                    self.open_in("Cubiculum", "cubiculum.exe", upscaler::studio::data_dir(), &e.path);
                }
                let button = egui::Button::new(theme::mono("TO PHONE", 11.5, TEXT)).fill(theme::RAISED).stroke(Stroke::new(1.0, BORDER)).corner_radius(RADIUS).min_size(Vec2::new(0.0, 32.0));
                egui::containers::menu::MenuButton::from_button(button).ui(ui, |ui| match Outbox::open().map(|o| o.phones()) {
                    Some(Ok(phones)) if !phones.is_empty() => {
                        for p in phones {
                            if ui.button(&p.name).clicked() {
                                self.send_to_phone(&p, &e.path);
                                ui.close();
                            }
                        }
                    }
                    Some(Err(e)) => {
                        ui.label(small(format!("{e:#}")));
                    }
                    _ => {
                        ui.label(small("No phone is linked yet. Officina's phone window does that."));
                    }
                });
            });
        });
        if close {
            self.open = None;
            self.playing = false;
        } else if self.open.as_ref().is_some_and(|o| o.entry.id == hit.entry.id) {
            self.open = Some(hit);
        }
    }
}
