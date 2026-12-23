//! Every request, and what was in it.

use crate::app::App;
use crate::link::Ask;
use crate::theme::*;
use crate::widgets::*;
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{self, Align, Color32, FontId, Layout, RichText, Ui};
use egui_extras::{Column, TableBuilder};
use glp_core::{Exchange, Phase, Served};

#[derive(Clone, Copy, PartialEq, Default)]
pub enum Kind {
    #[default]
    All,
    Changes,
    Waiting,
    Problems,
    Free,
}

#[derive(Default)]
pub struct Traffic {
    pub filter: String,
    pub kind: Kind,
    pub selected: Option<u64>,
    answer: bool,
    /// Coloured text of the shown body, so it is not rebuilt every frame.
    shown: Option<(u64, bool, usize, LayoutJob)>,
}

fn matches(e: &Exchange, kind: Kind, words: &str) -> bool {
    let kind = match kind {
        Kind::All => true,
        Kind::Changes => e.write,
        Kind::Waiting => matches!(e.phase, Phase::Held | Phase::Throttled | Phase::Sent),
        Kind::Problems => {
            matches!(e.phase, Phase::Failed | Phase::Rejected) || e.error.is_some() || e.status.is_some_and(|s| s >= 400)
        }
        Kind::Free => matches!(e.served, Served::Revalidated | Served::Memory | Served::Shared),
    };
    let has = |s: &str| s.to_lowercase().contains(words);
    let any = |s: &Option<String>| s.as_deref().is_some_and(has);
    kind && (words.is_empty() || has(&e.path) || has(&e.host) || has(&e.client) || any(&e.repo) || any(&e.command) || any(&e.operation))
}

impl App {
    pub fn traffic_screen(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.traffic.filter).hint_text("Filter by repository, command, client or path").desired_width(330.0));
            if !self.traffic.filter.is_empty() && ui.button("Clear").clicked() {
                self.traffic.filter.clear();
            }
            for (kind, name) in [
                (Kind::All, "All"),
                (Kind::Changes, "Changes"),
                (Kind::Waiting, "Waiting"),
                (Kind::Problems, "Problems"),
                (Kind::Free, "Free"),
            ] {
                ui.selectable_value(&mut self.traffic.kind, kind, name);
            }
        });
        ui.add_space(4.0);
        let words = self.traffic.filter.trim().to_lowercase();
        let kind = self.traffic.kind;
        let ids: Vec<u64> = self.model.items.values().rev().filter(|e| matches(e, kind, &words)).map(|e| e.id).collect();
        if self.traffic.selected.is_some() {
            let width = (ui.available_width() * 0.44).max(340.0);
            egui::Panel::right("inspector")
                .default_size(width)
                .resizable(true)
                .frame(egui::Frame::new().inner_margin(egui::Margin { left: 12, ..Default::default() }))
                .show(ui, |ui| self.inspector(ui));
        }
        if ids.is_empty() {
            let text = if self.model.items.is_empty() { "Requests show up here the moment they arrive." } else { "No request matches the filter." };
            return empty(ui, "Nothing to show", text);
        }
        self.table(ui, &ids);
    }

    fn table(&mut self, ui: &mut Ui, ids: &[u64]) {
        let roomy = ui.available_width() > 700.0;
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink(false)
            .column(Column::exact(74.0))
            .column(Column::exact(64.0))
            .column(Column::remainder().at_least(120.0).clip(true));
        if roomy {
            table = table.column(Column::initial(150.0).clip(true)).column(Column::initial(150.0).clip(true));
        }
        table = table.column(Column::exact(118.0)).column(Column::exact(62.0));
        let mut names = vec!["When", "Type", "Request"];
        if roomy {
            names.extend(["Command", "Client"]);
        }
        names.extend(["Result", "Time"]);
        let mut clicked = None;
        table
            .header(24.0, |mut row| {
                for name in names {
                    row.col(|ui| drop(ui.label(dim(name).small())));
                }
            })
            .body(|body| {
                body.rows(27.0, ids.len(), |mut row| {
                    let e = &self.model.items[&ids[row.index()]];
                    row.set_selected(self.traffic.selected == Some(e.id));
                    let selected = self.traffic.selected == Some(e.id);
                    let mut first = true;
                    let mut cell = |text: RichText| {
                        row.col(|ui| {
                            if std::mem::take(&mut first) && selected {
                                let edge = ui.max_rect();
                                ui.painter().vline(edge.left() + 1.0, edge.y_range(), egui::Stroke::new(2.0, BLUE));
                            }
                            ui.add_space(4.0);
                            ui.add(egui::Label::new(text).truncate().selectable(false));
                        });
                    };
                    cell(dim(ago(e.started)).small());
                    cell(mono(&e.method).color(method_color(e)));
                    let repo = e.repo.as_deref().filter(|_| e.operation.is_some());
                    cell(mono(repo.map_or(what(e), |r| format!("{}  {r}", what(e)))));
                    if roomy {
                        cell(mono(e.command.as_deref().unwrap_or("")).color(GREEN));
                        cell(dim(&e.client));
                    }
                    let (text, color) = outcome(e);
                    cell(RichText::new(text).color(color));
                    cell(dim(if e.total_ms > 0 { millis(e.total_ms) } else { String::new() }).small());
                    if row.response().clicked() {
                        clicked = Some(e.id);
                    }
                });
            });
        if let Some(id) = clicked {
            // A second click closes the panel.
            self.traffic.selected = (self.traffic.selected != Some(id)).then_some(id);
        }
    }

    fn inspector(&mut self, ui: &mut Ui) {
        let Some(e) = self.traffic.selected.and_then(|id| self.model.items.get(&id)).cloned() else {
            self.traffic.selected = None;
            return;
        };
        ui.horizontal(|ui| {
            badge(ui, &e.method, method_color(&e));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    self.traffic.selected = None;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(title(what(&e))).truncate());
                });
            });
        });
        egui::Grid::new("facts").num_columns(2).spacing([14.0, 3.0]).show(ui, |ui| {
            let mut fact = |name: &str, value: String| {
                if !value.is_empty() {
                    ui.label(dim(name));
                    ui.add(egui::Label::new(value).wrap());
                    ui.end_row();
                }
            };
            fact("Result", outcome(&e).0);
            fact("Address", format!("{}{}", e.host, e.path));
            fact("Repository", e.repo.clone().unwrap_or_default());
            fact("Command", e.command.clone().unwrap_or_default());
            fact("Folder", e.folder.clone().unwrap_or_default());
            fact("Client", e.client.clone());
            if e.wait_ms > 0 {
                fact("Waited", format!("{}. {}", millis(e.wait_ms), e.wait_reason.clone().unwrap_or_default()));
            } else if e.phase == Phase::Throttled {
                fact("Waiting", e.wait_reason.clone().unwrap_or_default());
            }
            fact("Size", format!("{} up, {} down", bytes(e.bytes_up), bytes(e.bytes_down)));
            fact("Problem", e.error.clone().unwrap_or_default());
        });
        ui.add_space(4.0);
        let answer = &mut self.traffic.answer;
        ui.horizontal(|ui| {
            ui.selectable_value(answer, false, "Request");
            ui.selectable_value(answer, true, "Answer");
        });
        let answer = *answer;
        let (headers, body) = match self.model.details.get(&e.id) {
            None => {
                self.model.details.insert(e.id, Err("Loading".into()));
                self.asks.push(Ask::Detail(e.id));
                return;
            }
            Some(Err(text)) => return drop(ui.label(dim(text))),
            Some(Ok(d)) if answer => (&d.response_headers, &d.response_body),
            Some(Ok(d)) => (&d.request_headers, &d.request_body),
        };
        egui::Frame::new().fill(DEEP).corner_radius(6).inner_margin(10).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt((e.id, answer)).auto_shrink(false).show(ui, |ui| {
                if !body.is_empty() {
                    let fresh = |(id, a, len, _): &(u64, bool, usize, LayoutJob)| (*id, *a, *len) == (e.id, answer, body.len());
                    if !self.traffic.shown.as_ref().is_some_and(fresh) {
                        self.traffic.shown = Some((e.id, answer, body.len(), body_job(&e, body)));
                    }
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(body.clone());
                    }
                    if let Some((.., job)) = &self.traffic.shown {
                        ui.add(egui::Label::new(job.clone()).wrap().selectable(true));
                    }
                    ui.separator();
                }
                for (name, value) in headers {
                    ui.add(egui::Label::new(two_colors(name, value)).wrap());
                }
            });
        });
    }
}

fn format(color: Color32) -> TextFormat {
    TextFormat::simple(FontId::monospace(12.5), color)
}

fn two_colors(name: &str, value: &str) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.append(name, 0.0, format(BLUE));
    job.append(&format!(": {value}"), 0.0, format(DIM));
    job
}

/// Colours pretty-printed JSON: names, texts and other values. GraphQL queries
/// inside get their line breaks back.
pub fn body_job(e: &Exchange, text: &str) -> LayoutJob {
    if e.method == "PUSH" { diff_job(text) } else { json_job(text) }
}

fn diff_job(text: &str) -> LayoutJob {
    let mut job = LayoutJob::default();
    for line in text.split_inclusive('\n') {
        let color = match line {
            l if l.starts_with("force push") || l.starts_with("delete ") || l.starts_with("removes ") => AMBER,
            l if l.starts_with("push ") || l.starts_with("commit ") => TEXT,
            l if l.starts_with("+++") || l.starts_with("---") || l.starts_with("diff ") || l.starts_with("index ") => DIM,
            l if l.starts_with("@@") => BLUE,
            l if l.starts_with('+') => GREEN,
            l if l.starts_with('-') => RED,
            _ => DIM,
        };
        job.append(line, 0.0, format(color));
    }
    job
}

pub fn json_job(text: &str) -> LayoutJob {
    let mut job = LayoutJob::default();
    for line in text.split_inclusive('\n') {
        let start = line.len() - line.trim_start().len();
        let (indent, rest) = line.split_at(start);
        job.append(indent, 0.0, format(DIM));
        let value = match rest.starts_with('"').then(|| rest.find("\": ")).flatten() {
            Some(end) => {
                job.append(&rest[..=end], 0.0, format(BLUE));
                job.append(": ", 0.0, format(DIM));
                &rest[end + 3..]
            }
            None => rest,
        };
        let color = if value.starts_with('"') {
            GREEN
        } else if value.starts_with(['{', '}', '[', ']']) {
            DIM
        } else {
            AMBER
        };
        if value.starts_with('"') && value.contains("\\n") {
            job.append(&value.replace("\\n", "\n").replace("\\t", "  "), 0.0, format(color));
        } else {
            job.append(value, 0.0, format(color));
        }
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_text_is_kept() {
        let text = "{\n  \"a\": \"b\",\n  \"n\": 1\n}";
        assert_eq!(json_job(text).text, text);
        assert_eq!(json_job("[12 bytes, not JSON]").text, "[12 bytes, not JSON]");
    }
}
