//! Which folders belong to the library, the downloads it needs, and files that can't be read.

use eframe::egui::{self, Margin, RichText};

use upscaler::ui::theme::{self, GOOD, TEXT, WARN, WEAK};
use upscaler::shell;

use crate::pictures::Pictures;
use crate::{App, Ask, find_tools, name_of, small};

impl App {
    pub fn folders_page(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(14))).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.set_max_width(780.0);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        if self.tools.is_err() {
                            theme::card(ui, |ui| {
                                if self.get_tools.show(ui) {
                                    self.tools = find_tools(&self.config);
                                    self.pictures = Pictures::new(&self.ctx, self.tools.clone().ok());
                                }
                            });
                            ui.add_space(10.0);
                        }
                        self.chosen(ui);
                        ui.add_space(10.0);
                        self.looking(ui);
                        ui.add_space(10.0);
                        self.listening(ui);
                        ui.add_space(10.0);
                        self.unreadable(ui);
                    });
                });
            });
        });
    }

    fn chosen(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, |ui| {
            theme::spec_header(ui, "Folders", &self.settings.folders.len().to_string());
            ui.add_space(4.0);
            ui.label(small("Archivum looks at the pictures and videos in these folders and the ones inside them. It changes nothing there. What Cubiculum keeps private is always left out, and nobody is recognised or named."));
            ui.add_space(8.0);
            if self.settings.folders.is_empty() {
                ui.label(RichText::new("Nothing is read before you add a folder.").size(13.0).color(TEXT));
            }
            let mut remove = None;
            for f in &self.settings.folders {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::micro_btn(ui, "REMOVE").on_hover_text("Only from the library. The files stay where they are.").clicked() {
                            remove = Some(f.clone());
                        }
                        if self.missing.contains(f) {
                            ui.label(theme::mono("NOT THERE NOW", 10.5, WARN)).on_hover_text("Is its drive plugged in? What Archivum knows about it is kept.");
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(f.display().to_string()).size(13.0).color(TEXT)).truncate());
                        });
                    });
                });
            }
            if let Some(f) = remove {
                self.change(|s| s.folders.retain(|x| *x != f));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if theme::primary(ui, "ADD A FOLDER…", true).clicked()
                    && let Some(d) = rfd::FileDialog::new().set_title("A folder for the library").pick_folder()
                {
                    self.add_folder(&d);
                }
                if !self.settings.folders.is_empty() && !self.is_working() && theme::secondary(ui, "LOOK AGAIN NOW").on_hover_text("It also looks by itself every 15 minutes while this window is open").clicked() {
                    self.start_over();
                }
            });
        });
    }

    fn looking(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, |ui| {
            theme::spec_header(ui, "Search by describing", if self.eyes { "READY" } else { "" });
            ui.add_space(4.0);
            if self.eyes {
                let c = &self.counts;
                ui.label(small(format!("{} of {} files looked at. You can describe what you look for in many languages.", c.looked, c.files)));
            } else {
                ui.label(small("Needs a model that knows what pictures show. It runs on your processor; nothing is sent anywhere. Until then you can search by name."));
                ui.add_space(6.0);
                if self.get_eyes.show_for(ui, &self.config.models) {
                    self.eyes = true;
                    self.start_over();
                }
            }
        });
    }

    fn listening(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, |ui| {
            theme::spec_header(ui, "Search by what is said", if self.settings.speech && self.ears { "ON" } else { "OFF" });
            ui.add_space(4.0);
            let mut on = self.settings.speech;
            if ui.checkbox(&mut on, RichText::new("Listen to my videos too").size(13.0).color(TEXT)).changed() {
                self.change(|s| s.speech = on);
            }
            ui.label(small("Writes down what is said, on your processor. It takes about as long as the recordings do, so a large library needs days. It goes on where it stopped whenever Archivum is open."));
            if self.settings.speech {
                ui.add_space(6.0);
                if self.ears {
                    let c = &self.counts;
                    let done = c.sound > 0 && c.heard == c.sound;
                    ui.label(theme::mono(format!("{} OF {} VIDEOS WITH SOUND", c.heard, c.sound), 11.0, if done { GOOD } else { WEAK }));
                } else if self.get_ears.show_for(ui, &self.config.models) {
                    self.ears = true;
                    self.start_over();
                }
            }
        });
    }

    fn unreadable(&mut self, ui: &mut egui::Ui) {
        if self.problems.is_empty() {
            return;
        }
        theme::card(ui, |ui| {
            theme::spec_header(ui, "Files that can't be read", &self.problems.len().to_string());
            ui.add_space(6.0);
            egui::ScrollArea::vertical().id_salt("problems").max_height(220.0).show(ui, |ui| {
                for (path, why) in self.problems.iter().take(500) {
                    let r = ui.add(egui::Label::new(RichText::new(name_of(path)).size(12.0).color(TEXT)).truncate().sense(egui::Sense::click()));
                    if r.on_hover_text(format!("{}\n\n{why}", path.display())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        shell::reveal(path);
                    }
                }
            });
            ui.add_space(6.0);
            if theme::micro_btn(ui, "TRY THEM AGAIN").clicked() {
                self.pictures.retry();
                self.ask(Ask::TryAgain);
            }
        });
    }
}
