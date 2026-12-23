//! Writes that wait for a yes or no.

use crate::app::App;
use crate::link::Ask;
use crate::theme::*;
use crate::traffic::body_job;
use crate::widgets::*;
use eframe::egui::{self, Align, Layout, RichText, Ui};
use glp_core::Exchange;

impl App {
    pub fn held(&mut self, ui: &mut Ui) {
        let Some(s) = self.model.state.clone() else { return };
        let held: Vec<Exchange> = self.model.held().cloned().collect();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            card(ui, |ui| {
                let mut settings = self.draft.clone().unwrap_or_else(|| s.settings.clone());
                let before = settings.clone();
                let rows = [
                    (&mut settings.hold_writes, "Approve changes first", "New pull requests, comments, merges and other changes from gh wait here. gh waits too, until you decide. Reading is never held."),
                    (&mut settings.hold_pushes, "Approve pushes first", "Works when git pushes go through the proxy. git waits until you decide."),
                ];
                for (on, name, about) in rows {
                    ui.horizontal(|ui| {
                        switch(ui, on, name);
                        ui.vertical(|ui| {
                            ui.label(title(name));
                            ui.label(dim(about));
                        });
                    });
                }
                if settings != before {
                    self.draft = Some(settings);
                }
            });
            ui.add_space(6.0);
            if held.is_empty() {
                let pushes = s.settings.hold_pushes && self.model.git_port.is_some();
                let text = match (s.settings.hold_writes, pushes) {
                    (true, true) => "The next change from gh or push from git stops here first.",
                    (true, false) => "The next change from gh stops here first.",
                    (false, true) => "The next push from git stops here first.",
                    (false, false) => "Changes go straight to GitHub while this is off.",
                };
                card(ui, |ui| empty(ui, "Nothing is waiting", text));
            } else {
                ui.horizontal(|ui| {
                    ui.label(title(format!("{} waiting", plural(held.len() as u64, "change", "changes"))));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if held.len() > 1 {
                            if danger(ui, "Reject all").clicked() {
                                self.asks.extend(held.iter().map(|e| Ask::Decide { id: e.id, approve: false }));
                            }
                            if ui.button("Approve all").clicked() {
                                self.asks.extend(held.iter().map(|e| Ask::Decide { id: e.id, approve: true }));
                            }
                        }
                    });
                });
            }
            for e in &held {
                card(ui, |ui| self.held_one(ui, e));
            }
            self.past_writes(ui);
        });
    }

    fn held_one(&mut self, ui: &mut Ui, e: &Exchange) {
        ui.horizontal(|ui| {
            badge(ui, &e.method, PURPLE);
            ui.label(title(what(e)));
            if let Some(repo) = &e.repo {
                ui.label(RichText::new(repo).color(BLUE));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "Approve").clicked() {
                    self.asks.push(Ask::Decide { id: e.id, approve: true });
                }
                if danger(ui, "Reject").clicked() {
                    self.asks.push(Ask::Decide { id: e.id, approve: false });
                }
            });
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            if let Some(c) = &e.command {
                ui.label(mono(c).color(GREEN));
            }
            ui.label(dim(&e.client));
            if let Some(f) = &e.folder {
                ui.label(mono(f).color(DIM));
            }
            ui.label(dim(ago(e.started)));
        });
        match self.model.details.get(&e.id) {
            None => {
                self.model.details.insert(e.id, Err("Loading".into()));
                self.asks.push(Ask::Detail(e.id));
            }
            Some(Ok(d)) if !d.request_body.is_empty() => {
                egui::Frame::new().fill(DEEP).corner_radius(6).inner_margin(10).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical().id_salt(e.id).max_height(260.0).min_scrolled_height(260.0).auto_shrink([false, true]).show(ui, |ui| {
                        ui.add(egui::Label::new(body_job(e, &d.request_body)).wrap().selectable(true));
                    });
                });
            }
            Some(_) => {}
        }
    }

    fn past_writes(&mut self, ui: &mut Ui) {
        use glp_core::Phase::*;
        let past = self.model.items.values().rev();
        let past: Vec<_> = past.filter(|e| e.write && !matches!(e.phase, Held | Throttled | Sent)).take(12).collect();
        if past.is_empty() {
            return;
        }
        ui.add_space(6.0);
        card(ui, |ui| {
            ui.label(title("Earlier changes"));
            for e in past {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (text, color) = outcome(e);
                        ui.label(dim(ago(e.started)).small());
                        ui.label(RichText::new(text).color(color));
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.label(mono(what(e)));
                            ui.add(egui::Label::new(dim(e.repo.as_deref().unwrap_or(""))).truncate());
                        });
                    });
                });
            }
        });
    }
}
