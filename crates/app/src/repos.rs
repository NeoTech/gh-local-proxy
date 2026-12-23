//! First screen: is it on, what has it done, and which repositories are active.

use crate::app::{App, Tab};
use crate::link::{Ask, Command};
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::{self, Align, Color32, Layout, RichText, Sense, Ui};
use glp_core::{Exchange, RepoView, Snapshot};

impl App {
    pub fn repos(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let Some(s) = self.model.state.clone() else { return };
            self.banner(ui, &s);
            ui.add_space(6.0);
            numbers(ui, &s);
            ui.add_space(6.0);
            self.repo_list(ui, &s);
            ui.add_space(6.0);
            self.stream(ui);
        });
    }

    fn banner(&mut self, ui: &mut Ui, s: &Snapshot) {
        card(ui, |ui| {
            let routed = self.model.routed();
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if routed {
                        if ui.button("Send gh straight to GitHub").clicked() {
                            self.asks.push(Ask::Do(Command::RouteGh(false)));
                        }
                    } else if ui.add_enabled_ui(!self.model.offline, |ui| primary(ui, "Send gh through the proxy")).inner.clicked() {
                        self.asks.push(Ask::Do(Command::RouteGh(true)));
                    }
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        let (head, text) = match routed {
                            true => ("gh is going through the proxy", "Every gh command on this PC is logged, paced and kept under GitHub's limits."),
                            false => ("gh is not using the proxy yet", "Turn it on to log and pace every gh command on this PC. It changes one gh setting, and stopping the daemon changes it back."),
                        };
                        ui.label(RichText::new(head).heading());
                        ui.add(egui::Label::new(dim(text)).wrap());
                    });
                });
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let mut settings = self.draft.clone().unwrap_or_else(|| s.settings.clone());
                let mut changed = switch(ui, &mut settings.hold_writes, "Approve changes first").changed();
                ui.label("Approve changes first");
                ui.add_space(18.0);
                changed |= switch(ui, &mut settings.throttle.enabled, "Pace requests").changed();
                ui.label("Pace requests");
                if changed {
                    self.draft = Some(settings);
                }
            });
        });
    }

    fn repo_list(&mut self, ui: &mut Ui, s: &Snapshot) {
        ui.horizontal(|ui| {
            ui.label(title("Repositories"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.repo_filter).hint_text("Filter").desired_width(220.0));
            });
        });
        let wanted = self.repo_filter.to_lowercase();
        let mut repos: Vec<_> = s.repos.iter().filter(|r| r.name.to_lowercase().contains(&wanted)).collect();
        repos.sort_by(|a, b| b.last.total_cmp(&a.last));
        if repos.is_empty() {
            let text = match s.repos.is_empty() {
                true => "They appear here as gh commands use them.",
                false => "No repository matches the filter.",
            };
            card(ui, |ui| empty(ui, "No repositories", text));
        }
        for r in repos.into_iter().take(30) {
            card(ui, |ui| self.repo(ui, r));
        }
    }

    fn repo(&mut self, ui: &mut Ui, r: &RepoView) {
        let same = |e: &&Exchange| e.repo.as_ref().is_some_and(|n| n.eq_ignore_ascii_case(&r.name));
        let held = self.model.held().filter(same).count() as u64;
        let last = self.model.items.values().rev().filter(same).find_map(|e| e.command.clone());
        ui.horizontal(|ui| {
            ui.hyperlink_to(RichText::new(&r.name).font(egui::FontId::new(15.0, bold())), format!("https://github.com/{}", r.name));
            if held > 0 {
                badge(ui, &plural(held, "change waiting", "changes waiting"), PURPLE);
            }
            if r.failed > 0 {
                badge(ui, &format!("{} failed", r.failed), RED);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Show traffic").clicked() {
                    self.traffic.filter = r.name.clone();
                    self.tab = Tab::Traffic;
                }
                if let Some(folder) = &r.folder
                    && ui.button("Open folder").clicked()
                {
                    let _ = std::process::Command::new("explorer").arg(folder).spawn();
                }
            });
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            if let Some(folder) = &r.folder {
                ui.label(mono(folder).color(DIM));
            }
            ui.label(dim(plural(r.requests, "request", "requests")));
            ui.label(dim(plural(r.writes, "change", "changes")));
            ui.label(dim(ago(r.last)));
            if let Some(last) = last {
                ui.label(mono(last).color(GREEN));
            }
        });
    }

    fn stream(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(title("Latest requests"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Show all").clicked() {
                        self.traffic.filter.clear();
                        self.tab = Tab::Traffic;
                    }
                });
            });
            let mut open = None;
            for e in self.model.items.values().rev().take(8) {
                let row = ui.horizontal(|ui| {
                    ui.add_sized([64.0, 20.0], egui::Label::new(mono(&e.method).color(method_color(e))).selectable(false));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (text, color) = outcome(e);
                        ui.label(dim(ago(e.started)).small());
                        ui.label(RichText::new(text).color(color));
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(mono(what(e))).truncate().selectable(false));
                        });
                    });
                });
                if row.response.interact(Sense::click()).clicked() {
                    open = Some(e.id);
                }
            }
            if self.model.items.is_empty() {
                empty(ui, "Nothing yet", "Requests show up here the moment they arrive.");
            }
            if let Some(id) = open {
                self.traffic.filter.clear();
                self.traffic.selected = Some(id);
                self.tab = Tab::Traffic;
            }
        });
    }
}

fn numbers(ui: &mut Ui, s: &Snapshot) {
    let st = &s.stats;
    let free = st.revalidated + st.from_memory + st.shared;
    let mut requests = plural(st.writes, "change", "changes");
    if st.saved() > 0 {
        requests += &format!(". GitHub was spared {}", st.saved());
    }
    let batches = match st.batches {
        0 => "Cost no quota".into(),
        n => format!("Cost no quota. {} more went in {}", st.batched, plural(n, "batch", "batches")),
    };
    let hits: (String, Color32) = match st.limit_hits {
        0 => ("GitHub never refused".into(), GREEN),
        n => (format!("GitHub refused {n}×"), AMBER),
    };
    ui.columns(4, |c| {
        let all = [
            ("Requests", st.requests.to_string(), (requests, DIM)),
            ("Free answers", free.to_string(), (batches, DIM)),
            ("Paced", st.throttled.to_string(), (format!("Waited {} in all", millis(st.wait_ms)), DIM)),
            ("Limit refusals", st.limit_hits.to_string(), hits),
        ];
        for (ui, (name, value, (note, color))) in c.iter_mut().zip(all) {
            card(ui, |ui| {
                ui.label(dim(name));
                ui.label(RichText::new(value).font(egui::FontId::new(25.0, bold())));
                ui.label(RichText::new(note).small().color(color));
            });
        }
    });
    ui.label(dim(format!("Since the daemon started {}.", ago(s.started))).small());
}
