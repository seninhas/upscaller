//! The line about a new version, for the top of a window, and its switch.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use eframe::egui::{self, Margin};

use super::theme::{self, ACCENT_HI, RAISED, TEXT};
use crate::news::{self, News};

/// How often to see whether a day has passed since GitHub was last asked.
const AGAIN: Duration = Duration::from_secs(3600);

#[derive(Default)]
pub struct Notice {
    news: Arc<Mutex<News>>,
}

fn lock(news: &Mutex<News>) -> MutexGuard<'_, News> {
    news.lock().unwrap_or_else(|e| e.into_inner())
}

impl Notice {
    /// Looks now, and again while the window is open.
    pub fn watch(&self, ctx: &egui::Context) {
        *lock(&self.news) = News::load();
        let (news, ctx) = (Arc::downgrade(&self.news), ctx.clone());
        let _ = std::thread::Builder::new().name("upscaler-news".into()).spawn(move || {
            loop {
                let found = news::look();
                let Some(news) = news.upgrade() else { return };
                *lock(&news) = found;
                drop(news);
                ctx.request_repaint();
                std::thread::sleep(AGAIN);
            }
        });
    }

    /// One line with a button to the release page, when there is something newer.
    pub fn show(&self, ui: &mut egui::Ui) {
        let _ = self.show_inner(ui, false);
    }

    /// Like [`Self::show`], plus an inline `"UPDATE NOW"` button that returns `true` when clicked
    /// so the host window can open or trigger its in-app update flow.
    pub fn show_with_update(&self, ui: &mut egui::Ui) -> bool {
        self.show_inner(ui, true)
    }

    fn show_inner(&self, ui: &mut egui::Ui, offer_update: bool) -> bool {
        let Some(version) = lock(&self.news).newer() else { return false };
        let mut update_clicked = false;
        let frame = theme::panel_frame(RAISED).inner_margin(Margin::symmetric(14, 6));
        egui::Panel::top("news").frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(theme::mono(format!("Version {version} is out."), 11.5, TEXT));
                if offer_update
                    && theme::micro_primary(ui, "UPDATE NOW", true)
                        .on_hover_text("Check and apply signed release update in Settings")
                        .clicked()
                {
                    update_clicked = true;
                }
                if theme::micro_btn(ui, "SEE WHAT'S NEW").on_hover_text("Opens the download page. Nothing is installed by itself.").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(version.page()));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(theme::micro_button("×")).on_hover_text("Not until the next version").clicked() {
                        *lock(&self.news) = News::hide(version);
                    }
                    ui.label(theme::mono("NEW", 10.5, ACCENT_HI));
                });
            });
        });
        update_clicked
    }

    pub fn switch(&self, ui: &mut egui::Ui) {
        let mut on = !lock(&self.news).off;
        if ui.checkbox(&mut on, "Tell me when a new version is out (asks GitHub once a day)").changed() {
            *lock(&self.news) = News::turn(!on);
        }
    }

    /// Something to show without asking anyone, for the tests of the windows.
    #[doc(hidden)]
    pub fn of(news: News) -> Self {
        Self { news: Arc::new(Mutex::new(news)) }
    }
}
