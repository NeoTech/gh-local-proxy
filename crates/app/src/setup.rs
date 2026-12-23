//! Daemon, routing, network access and limits.

use crate::app::App;
use crate::link::{Ask, Command};
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::{self, Align, DragValue, Layout, RichText, Ui};
use glp_core::{Settings, Snapshot};

impl App {
    pub fn setup(&mut self, ui: &mut Ui) {
        let Some(s) = self.model.state.clone() else { return };
        let mut settings = self.draft.clone().unwrap_or_else(|| s.settings.clone());
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            self.daemon(ui, &s);
            ui.add_space(6.0);
            ui.add_enabled_ui(!self.model.offline, |ui| {
                self.this_pc(ui, &settings);
                ui.add_space(6.0);
                self.network(ui, &s, &mut settings);
                ui.add_space(6.0);
                limits(ui, &mut settings);
                ui.add_space(6.0);
                answers(ui, &mut settings);
                ui.add_space(6.0);
                self.updates(ui, &s, &mut settings);
            });
        });
        if settings != s.settings {
            self.draft = Some(settings);
        }
    }

    fn daemon(&mut self, ui: &mut Ui, s: &Snapshot) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let off = self.model.offline;
                dot(ui, if off { RED } else { GREEN });
                ui.label(title(if off { "Daemon stopped" } else { "Daemon running" }));
                if !off {
                    ui.label(dim(format!("Version {}, started {}", s.version, ago(s.started))));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if off {
                        if primary(ui, "Start daemon").clicked() {
                            self.asks.push(Ask::Do(Command::Start));
                        }
                    } else if danger(ui, "Stop daemon").clicked() {
                        self.asks.push(Ask::Do(Command::Stop));
                    }
                });
            });
            ui.label(dim("Closing the window leaves both in the tray, next to the clock. Quit there stops both. Stopping it sends gh and git straight to GitHub again."));
            if let Some(e) = &s.listen_error {
                ui.label(RichText::new(format!("The network port is not open. {e}")).color(RED));
            }
        });
    }

    fn this_pc(&mut self, ui: &mut Ui, set: &Settings) {
        card(ui, |ui| {
            ui.label(title("This PC"));
            ui.add_space(4.0);
            let mut on = self.model.routed();
            setting(ui, "Send gh through the proxy", "Uses gh's own http_unix_socket setting. No certificate needed.", |ui| {
                if switch(ui, &mut on, "Send gh through the proxy").changed() {
                    self.asks.push(Ask::Do(Command::RouteGh(on)));
                }
            });
            let mut on = self.model.git_port == Some(set.port);
            setting(ui, "Send git pushes through the proxy", "Redirects pushes to github.com in git's global settings. Fetching and pulling are not touched.", |ui| {
                if switch(ui, &mut on, "Send git pushes through the proxy").changed() {
                    self.route_git(on);
                }
            });
            if let Some(other) = self.model.route.as_ref().filter(|_| !self.model.routed()) {
                ui.label(RichText::new(format!("gh is set to another socket: {}", other.display())).color(AMBER));
            }
        });
    }

    fn updates(&mut self, ui: &mut Ui, s: &Snapshot, set: &mut Settings) {
        card(ui, |ui| {
            ui.label(title("Updates"));
            ui.add_space(4.0);
            setting(ui, "Look for new versions", "Asks GitHub once a day, through gh. Nothing is installed until you click.", |ui| {
                switch(ui, &mut set.look_for_updates, "Look for new versions");
            });
            ui.horizontal(|ui| {
                if ui.button("Check now").clicked() {
                    self.asks.push(Ask::Newer);
                }
                if let Some((None, at)) = &self.model.newer {
                    ui.label(dim(format!("v{} is the newest. Checked {}.", s.version, ago(*at))));
                }
            });
            crate::app::update(ui, &self.model, &mut self.asks);
        });
    }

    fn network(&mut self, ui: &mut Ui, s: &Snapshot, set: &mut Settings) {
        card(ui, |ui| {
            ui.label(title("Other machines"));
            ui.add_space(4.0);
            setting(ui, "Accept machines on the network", "Windows Firewall may ask for permission the first time. Only GitHub can be reached, and only with the access key.", |ui| {
                switch(ui, &mut set.lan, "Accept machines on the network");
            });
            setting(ui, "Port", "Machines connect to this port.", |ui| {
                ui.add(DragValue::new(&mut set.port).range(1024..=65535).speed(1));
            });
            if !set.lan {
                ui.label(dim("Turn this on to see what to do on the other machine."));
                egui::CollapsingHeader::new("Undo it on another machine").show(ui, crate::guides::machine_off);
                return;
            }
            setting(ui, "Access key", "Every machine needs it. A new key locks out the old one.", |ui| {
                if ui.button("New key").clicked() {
                    // The daemon fills in a fresh one.
                    set.access_key.clear();
                }
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(set.access_key.clone());
                }
                if ui.button(if self.show_key { "Hide" } else { "Show" }).clicked() {
                    self.show_key = !self.show_key;
                }
            });
            if self.show_key {
                ui.label(mono(&set.access_key));
            }
            egui::CollapsingHeader::new("Set up another machine").default_open(true).show(ui, |ui| {
                ui.label(dim("Then its gh shares this quota and log. Its git pushes are not shown or held."));
                self.machine_on(ui, s, set, 1);
            });
            egui::CollapsingHeader::new("Undo it on another machine").show(ui, crate::guides::machine_off);
        });
    }
}

fn limits(ui: &mut Ui, set: &mut Settings) {
    let t = &mut set.throttle;
    card(ui, |ui| {
        ui.label(title("Limits"));
        ui.add_space(4.0);
        setting(ui, "Pace requests", "Holds requests back just enough to stay under GitHub's limits, and repeats the ones it refuses.", |ui| {
            switch(ui, &mut t.enabled, "Pace requests");
        });
        ui.add_enabled_ui(t.enabled, |ui| {
            setting(ui, "Requests at the same time", "GitHub allows 100.", |ui| {
                ui.add(DragValue::new(&mut t.max_concurrent).range(1..=100));
            });
            setting(ui, "REST points per minute", "GitHub allows 900. Reading costs 1, a change 5.", |ui| {
                ui.add(DragValue::new(&mut t.rest_points_per_min).range(10..=900));
            });
            setting(ui, "GraphQL points per minute", "GitHub allows 2,000.", |ui| {
                ui.add(DragValue::new(&mut t.graphql_points_per_min).range(10..=2000));
            });
            setting(ui, "Gap between changes", "GitHub asks for at least one second.", |ui| {
                ui.add(DragValue::new(&mut t.write_gap_ms).range(0..=10_000).speed(20).suffix(" ms"));
            });
            setting(ui, "Start spreading out at", "Below this share of the hourly quota, requests are spread evenly until it resets.", |ui| {
                ui.add(DragValue::new(&mut t.reserve_percent).range(0..=100).suffix(" %"));
            });
            setting(ui, "Longest wait", "After this gh gets an error that says when to try again.", |ui| {
                ui.add(DragValue::new(&mut t.max_wait_secs).range(1..=3600).suffix(" s"));
            });
        });
    });
}

fn answers(ui: &mut Ui, set: &mut Settings) {
    card(ui, |ui| {
        ui.label(title("Saving quota"));
        ui.add_space(4.0);
        setting(ui, "Ask GitHub only for what changed", "Repeated REST reads cost nothing when the answer is the same. Always up to date.", |ui| {
            switch(ui, &mut set.etag_cache, "Ask GitHub only for what changed");
        });
        setting(ui, "Batch reads", "Identical reads at the same time share one request. Different GraphQL reads that pile up go out as one, up to 10.", |ui| {
            switch(ui, &mut set.batch, "Batch reads");
        });
        if set.batch {
            setting(ui, "Gather for at most", "A lone read goes at once. The next ones gather while it is under way, up to this long.", |ui| {
                ui.add(DragValue::new(&mut set.batch_ms).range(0..=10_000).speed(20).suffix(" ms"));
            });
        }
        setting(ui, "Reuse identical answers for", "Helps when several agents ask the same thing. Answers can be this old. 0 turns it off.", |ui| {
            ui.add(DragValue::new(&mut set.reuse_secs).range(0..=300).suffix(" s"));
        });
        setting(ui, "Keep the log for", "Holds addresses and results. Contents of requests are never written to disk.", |ui| {
            ui.add(DragValue::new(&mut set.keep_days).range(1..=365).suffix(" days"));
        });
    });
}
