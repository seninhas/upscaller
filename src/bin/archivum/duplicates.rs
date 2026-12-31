//! Files that are there twice. You pick what goes, and it goes to the Recycle Bin.

use eframe::egui::{self, Margin, RichText, Sense, Stroke, Vec2};

use upscaler::archive::find::Sorted;
use upscaler::archive::index::Entry;
use upscaler::archive::twins::Twins;
use upscaler::ui::theme::{self, ACCENT, ACCENT_HI, BORDER, RADIUS, TEXT, WEAK};
use upscaler::{shell, units};

use crate::pictures::Want;
use crate::{App, Ask, files, name_of, search, small};

const WIDTH: f32 = 200.0;
const HEIGHT: f32 = 268.0;

/// What stays and what goes in every group with a tick in it. A file can be in a group of exact
/// copies and in one of look-alikes; it goes only if something stays in both.
pub fn sorted(twins: &[Twins], ticked: &std::collections::HashSet<i64>) -> Result<Vec<Sorted>, usize> {
    let mut groups = Vec::new();
    let mut met = std::collections::HashSet::new();
    let mut full = 0;
    for t in twins {
        let (goes, stays): (Vec<Entry>, Vec<Entry>) = t.files.iter().cloned().partition(|e| ticked.contains(&e.id));
        if goes.is_empty() {
            continue;
        }
        if stays.is_empty() {
            full += 1;
        }
        groups.push((stays, goes.into_iter().filter(|e| met.insert(e.id)).collect()));
    }
    if full > 0 { Err(full) } else { Ok(groups) }
}

impl App {
    pub fn duplicates_page(&mut self, ui: &mut egui::Ui) {
        if self.twins.is_none() && !self.comparing {
            self.comparing = true;
            self.ask(Ask::Twins);
        }
        let twins = self.twins.take().unwrap_or_default();
        if !self.ticked.is_empty() {
            egui::Panel::bottom("remove").frame(theme::top_bar_frame().inner_margin(Margin::symmetric(14, 9))).show(ui, |ui| self.remove_bar(ui, &twins));
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::same(14))).show(ui, |ui| {
            let exact: Vec<&Twins> = twins.iter().filter(|t| t.exact).collect();
            ui.horizontal(|ui| {
                ui.label(theme::strong("Files you have more than once", 16.0));
                if self.comparing {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let r = ui.add_enabled(!exact.is_empty(), theme::micro_button("TICK ALL EXACT COPIES BUT ONE"));
                    if r.on_hover_text("Leaves the oldest file of each group. Look-alikes are for you to judge.").clicked() {
                        for t in &exact {
                            // These are the same to the last bit, so the oldest is the original.
                            let keep = t.files.iter().min_by_key(|e| (e.modified, e.path.as_os_str().len())).map(|e| e.id);
                            self.ticked.extend(t.files.iter().map(|e| e.id).filter(|id| Some(*id) != keep));
                        }
                        self.sure = false;
                    }
                    if !self.ticked.is_empty() && theme::micro_btn(ui, "CLEAR TICKS").clicked() {
                        self.ticked.clear();
                    }
                });
            });
            ui.label(small("Exact copies are the same to the last bit. Look-alikes show the same thing, such as a smaller version. Tick what should go."));
            ui.add_space(10.0);
            if twins.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    if !self.comparing {
                        ui.label(theme::strong(if self.is_working() { "Nothing yet. Your folders are still being looked through." } else { "Nothing is there twice." }, 16.0));
                    }
                });
                return;
            }
            ui.spacing_mut().item_spacing.y = 10.0;
            egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, HEIGHT + 26.0, twins.len(), |ui, rows| {
                for n in rows {
                    self.group(ui, n, &twins[n]);
                }
            });
        });
        // Unless an answer came in the meantime.
        if !twins.is_empty() || !self.comparing {
            self.twins.get_or_insert(twins);
        }
    }

    fn group(&mut self, ui: &mut egui::Ui, n: usize, t: &Twins) {
        theme::card(ui, |ui| {
            ui.set_height(HEIGHT);
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                theme::pill(ui, if t.exact { "EXACT COPIES" } else { "LOOK ALIKE" }, if t.exact { ACCENT_HI } else { WEAK });
                let gain: u64 = t.files.iter().filter(|e| self.ticked.contains(&e.id)).map(|e| e.size).sum();
                ui.label(theme::mono(if gain > 0 { format!("{} · frees {}", files(t.files.len()), units::bytes(gain)) } else { files(t.files.len()) }, 11.0, WEAK));
            });
            egui::ScrollArea::horizontal().id_salt(("group", n)).auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    for e in &t.files {
                        self.one(ui, e);
                    }
                });
            });
        });
    }

    fn one(&mut self, ui: &mut egui::Ui, e: &Entry) {
        ui.vertical(|ui| {
            ui.set_width(WIDTH);
            let mut goes = self.ticked.contains(&e.id);
            let (rect, r) = ui.allocate_exact_size(Vec2::new(WIDTH, 134.0), Sense::click());
            search::picture(self, ui, rect, &Want::small(&e.path, e.seconds / 2.0), false);
            ui.painter().rect_stroke(rect, RADIUS, Stroke::new(if goes { 2.0 } else { 1.0 }, if goes { ACCENT } else { BORDER }), egui::StrokeKind::Inside);
            let r = r.on_hover_text(e.path.display().to_string()).on_hover_cursor(egui::CursorIcon::PointingHand);
            let ink = if goes { ACCENT_HI } else { TEXT };
            let ticked = ui.checkbox(&mut goes, RichText::new("Goes").size(12.0).color(ink)).changed();
            if ticked || r.clicked() {
                self.sure = false;
                if !self.ticked.remove(&e.id) {
                    self.ticked.insert(e.id);
                }
            }
            ui.add(egui::Label::new(RichText::new(name_of(&e.path)).size(12.0).color(TEXT)).truncate());
            let long = if e.video { format!(" · {}", units::duration(e.seconds)) } else { String::new() };
            ui.label(theme::mono(format!("{}×{} · {}{long}", e.width, e.height, units::bytes(e.size)), 10.5, WEAK));
            ui.add(egui::Label::new(small(e.path.parent().map(name_of).unwrap_or_default())).truncate()).on_hover_text(e.path.display().to_string());
            if theme::micro_btn(ui, "SHOW IN FOLDER").clicked() {
                shell::reveal(&e.path);
            }
        });
    }

    fn remove_bar(&mut self, ui: &mut egui::Ui, twins: &[Twins]) {
        let groups = sorted(twins, &self.ticked);
        ui.horizontal(|ui| {
            let all: Vec<&Entry> = groups.iter().flatten().flat_map(|g| &g.1).collect();
            match &groups {
                Err(n) => {
                    ui.label(RichText::new(format!("In {n} group{} everything is ticked. Leave at least one file.", if *n == 1 { "" } else { "s" })).color(theme::WARN));
                }
                Ok(_) => {
                    ui.label(theme::mono(format!("{} ticked · {}", files(all.len()), units::bytes(all.iter().map(|e| e.size).sum())), 12.0, TEXT));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let Ok(groups) = &groups else { return };
                if self.removing {
                    ui.spinner();
                } else if !self.sure {
                    self.sure = theme::danger(ui, "MOVE TO THE RECYCLE BIN…").clicked();
                } else {
                    if theme::secondary(ui, "NO").clicked() {
                        self.sure = false;
                    }
                    if theme::danger(ui, &format!("YES, MOVE {}", files(all.len()))).clicked() {
                        self.sure = false;
                        self.removing = true;
                        self.ask(Ask::Remove(groups.clone()));
                    }
                    ui.label(small("You can bring them back from the Recycle Bin."));
                }
            });
        });
    }
}
