//! Sending files, links and text to a phone: the part of the phone window for it, and the button
//! on a finished item.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Margin, RichText, Stroke};

use upscaler::outbox::{self, Outbox, Parcel, Phone, What};
use upscaler::ui::ago;

use crate::theme::{self, BAD, DIVIDER, GOOD, RADIUS, TEXT, WARN, WEAK};
use crate::{Action, App, Msg};

/// How often to look whether something was sent or has arrived.
const LOOK: Duration = Duration::from_secs(1);
/// What the phone window lists.
const SHOWN: usize = 6;

#[derive(Default)]
pub struct Post {
    pub phones: Vec<Phone>,
    /// Those of them that are in Explorer's "Send to" menu.
    in_explorer: Vec<String>,
    /// While that menu is being changed, which takes a moment.
    changing_menu: bool,
    parcels: Vec<Parcel>,
    chosen: Option<String>,
    problem: Option<String>,
    looked: Option<Instant>,
    changed: Option<SystemTime>,
}

#[derive(Debug)]
pub enum Do {
    /// To the phone with this id.
    Send(String, Vec<What>),
    /// What was dropped on the phone window.
    Dropped(Vec<PathBuf>),
    Choose(String),
    Forget(String),
    ForgetPhone(String),
    InExplorer(String, bool),
}

impl Post {
    fn chosen(&self) -> Option<&Phone> {
        self.phones.iter().find(|p| Some(&p.id) == self.chosen.as_ref()).or(self.phones.first())
    }

    fn name_of(&self, id: &str) -> &str {
        self.phones.iter().find(|p| p.id == id).map_or("a phone", |p| &p.name)
    }

    /// How sending this file stands, if it was sent.
    fn about(&self, file: &Path) -> Option<&Parcel> {
        self.parcels.iter().find(|p| matches!(&p.what, What::File(f) if f == file))
    }

    fn look(&mut self) {
        let Some(outbox) = Outbox::open() else { return };
        self.looked = Some(Instant::now());
        let changed = outbox.changed();
        if changed == self.changed {
            return;
        }
        match outbox.phones().and_then(|p| Ok((p, outbox.all()?))) {
            Ok((phones, parcels)) => {
                self.in_explorer = phones.iter().filter(|p| outbox::in_explorer(p)).map(|p| p.id.clone()).collect();
                (self.phones, self.parcels, self.changed) = (phones, parcels, changed);
            }
            Err(e) => self.problem = Some(format!("{e:#}")),
        }
    }
}

impl App {
    pub fn post_tick(&mut self) {
        if self.post.looked.is_none_or(|t| t.elapsed() >= LOOK) {
            self.post.look();
        }
    }

    pub fn post_do(&mut self, what: Do) {
        let Some(outbox) = Outbox::open() else { return };
        self.post.problem = None;
        let result = match what {
            Do::Send(id, things) => self.send_to(&outbox, &id, things),
            Do::Dropped(files) => match self.post.chosen().map(|p| p.id.clone()) {
                Some(id) => self.send_to(&outbox, &id, files.into_iter().map(What::File).collect()),
                None => Ok(()),
            },
            Do::Choose(id) => {
                self.post.chosen = Some(id);
                Ok(())
            }
            Do::Forget(key) => outbox.forget(&key),
            Do::ForgetPhone(id) => {
                if let Some(p) = self.post.phones.iter().find(|p| p.id == id)
                    && let Ok(me) = std::env::current_exe()
                {
                    let _ = outbox::set_in_explorer(p, false, &me);
                }
                outbox.forget_phone(&id)
            }
            Do::InExplorer(id, on) => {
                if let Some(phone) = self.post.phones.iter().find(|p| p.id == id).cloned() {
                    self.post.changing_menu = true;
                    self.spawn("officina-send-to", move |tx| {
                        let done = std::env::current_exe().map_err(anyhow::Error::from).and_then(|me| outbox::set_in_explorer(&phone, on, &me));
                        let _ = tx.send(Msg::InExplorer(phone.id, on, done.map_err(|e| format!("{e:#}"))));
                    });
                }
                Ok(())
            }
        };
        if let Err(e) = result {
            self.post.problem = Some(format!("{e:#}"));
        }
        self.post.look();
    }

    fn send_to(&self, outbox: &Outbox, id: &str, things: Vec<What>) -> anyhow::Result<()> {
        let phone = Phone { id: id.into(), name: self.post.name_of(id).into(), ..Default::default() };
        // The rest still goes when one of them can't.
        let results: Vec<_> = things.into_iter().map(|w| outbox.send(&phone, w)).collect();
        results.into_iter().collect::<anyhow::Result<Vec<_>>>().map(drop)
    }

    #[cfg(test)]
    pub fn post_problem(&self) -> Option<&str> {
        self.post.problem.as_deref()
    }

    #[cfg(test)]
    pub fn changing_menu(&self) -> bool {
        self.post.changing_menu
    }

    pub fn in_explorer(&mut self, id: String, on: bool, done: Result<(), String>) {
        self.post.changing_menu = false;
        self.post.in_explorer.retain(|p| *p != id);
        match done {
            Ok(()) if on => self.post.in_explorer.push(id),
            Ok(()) => {}
            Err(e) => self.post.problem = Some(e),
        }
    }
}

/// The button that sends a finished file, once there is a phone to send it to.
pub fn button(ui: &mut egui::Ui, post: &Post, file: &Path, actions: &mut Vec<Action>) {
    let send = |p: &Phone| Action::Post(Do::Send(p.id.clone(), vec![What::File(file.into())]));
    match &post.phones[..] {
        [] => {}
        [one] => {
            if theme::micro_btn(ui, "TO PHONE").on_hover_text(format!("Sends it to {}", one.name)).clicked() {
                actions.push(send(one));
            }
        }
        many => {
            egui::containers::menu::MenuButton::from_button(theme::micro_button("TO PHONE")).ui(ui, |ui| {
                for p in many {
                    if ui.button(&p.name).clicked() {
                        actions.push(send(p));
                    }
                }
            });
        }
    }
}

/// How sending a finished file stands.
pub fn line(ui: &mut egui::Ui, post: &Post, file: &Path) {
    if let Some(e) = post.problem.as_ref().filter(|_| !post.phones.is_empty()) {
        ui.label(theme::mono(e, 10.5, BAD));
    }
    if let Some(p) = post.about(file) {
        let to = post.name_of(&p.phone).to_uppercase();
        let (text, colour) = if p.arrived_unix_ms.is_some() { (format!("ARRIVED ON {to}"), GOOD) } else { (format!("ON ITS WAY TO {to}"), WEAK) };
        ui.label(theme::mono(text, 10.5, colour)).on_hover_text("At once while Nuntius is open or notifications from the PC are set up, otherwise within about 15 minutes.");
    }
}

/// The part of the phone window that sends.
pub fn section(ui: &mut egui::Ui, post: &Post, actions: &mut Vec<Action>) {
    let Some(phone) = post.chosen() else { return };
    egui::Frame::new().fill(theme::BG).stroke(Stroke::new(1.0, DIVIDER)).corner_radius(RADIUS).inner_margin(Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        theme::spec_header(ui, "Send to", if post.phones.len() == 1 { &phone.name } else { "" });
        if post.phones.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                for p in &post.phones {
                    if ui.selectable_label(p.id == phone.id, &p.name).on_hover_text(format!("Last seen {}", ago(p.seen_unix_ms / 1000))).clicked() {
                        actions.push(Action::Post(Do::Choose(p.id.clone())));
                    }
                }
            });
        }
        ui.label(RichText::new("Drop files on this window, or type a link or text.").color(WEAK).size(11.5));
        ui.add_space(4.0);
        let draft = egui::Id::unique("post-draft");
        let mut text = ui.data(|d| d.get_temp::<String>(draft)).unwrap_or_default();
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 24.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let send = ui.add_enabled(!text.trim().is_empty(), theme::micro_button("SEND")).clicked();
            if theme::micro_btn(ui, "FILES…").clicked()
                && let Some(files) = rfd::FileDialog::new().set_title(format!("Send to {}", phone.name)).pick_files()
            {
                actions.push(Action::Post(Do::Send(phone.id.clone(), files.into_iter().map(What::File).collect())));
            }
            let field = ui.add(egui::TextEdit::singleline(&mut text).hint_text("Link or text").desired_width(f32::INFINITY));
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (send || entered) && !text.trim().is_empty() {
                actions.push(Action::Post(Do::Send(phone.id.clone(), vec![What::typed(&text)])));
                text.clear();
            }
        });
        ui.data_mut(|d| d.insert_temp(draft, text));

        let mine: Vec<&Parcel> = post.parcels.iter().filter(|p| p.phone == phone.id).collect();
        for p in mine.iter().take(SHOWN) {
            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 20.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let hover = if p.arrived_unix_ms.is_some() { "Off the list. It stays on the phone." } else { "Don't send it" };
                if theme::micro_btn(ui, "×").on_hover_text(hover).clicked() {
                    actions.push(Action::Post(Do::Forget(p.key.clone())));
                }
                let colour = match (&p.what, p.arrived_unix_ms) {
                    (_, Some(_)) => GOOD,
                    (What::File(f), None) if !f.is_file() => WARN,
                    _ => WEAK,
                };
                ui.label(theme::mono(p.state().to_uppercase(), 10.5, colour));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(theme::mono(p.what.label(), 11.0, TEXT)).truncate());
                });
            });
        }
        if mine.len() > SHOWN {
            ui.label(theme::mono(format!("AND {} MORE", mine.len() - SHOWN), 10.5, WEAK));
        }
        ui.horizontal(|ui| {
            let mut on = post.in_explorer.contains(&phone.id);
            if ui.add_enabled(!post.changing_menu, egui::Checkbox::new(&mut on, "In Explorer's \"Send to\" menu")).on_hover_text("Right-click files in Explorer, then \"Send to\". Windows 11 has it under \"Show more options\".").changed() {
                actions.push(Action::Post(Do::InExplorer(phone.id.clone(), on)));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::micro_btn(ui, "FORGET PHONE").on_hover_text("Takes it off this list, with what still waits for it. It comes back when Nuntius on it connects again.").clicked() {
                    actions.push(Action::Post(Do::ForgetPhone(phone.id.clone())));
                }
            });
        });
        if let Some(e) = &post.problem {
            ui.label(theme::mono(e, 10.5, BAD));
        }
    });
    ui.add_space(8.0);
}
