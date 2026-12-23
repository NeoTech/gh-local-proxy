//! Small building blocks used on every screen.

use crate::theme::*;
use eframe::egui::{self, Align, Color32, Frame, Layout, Margin, Response, RichText, Sense, Stroke, Ui, vec2};
use glp_core::{Exchange, Phase, Served};

pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(6)
        .inner_margin(Margin::symmetric(13, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn title(text: impl Into<String>) -> RichText {
    RichText::new(text).font(egui::FontId::new(14.0, bold())).color(TEXT)
}

pub fn dim(text: impl Into<String>) -> RichText {
    RichText::new(text).color(DIM)
}

pub fn mono(text: impl Into<String>) -> RichText {
    RichText::new(text).monospace()
}

pub fn primary(ui: &mut Ui, text: &str) -> Response {
    let text = RichText::new(text).font(egui::FontId::new(13.0, bold())).color(Color32::from_rgb(6, 32, 14));
    ui.add(egui::Button::new(text).fill(GREEN).stroke(Stroke::NONE))
}

pub fn danger(ui: &mut Ui, text: &str) -> Response {
    ui.add(egui::Button::new(RichText::new(text).color(RED)))
}

pub fn badge(ui: &mut Ui, text: &str, color: Color32) -> Response {
    Frame::new()
        .fill(color.gamma_multiply(0.16))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.45)))
        .corner_radius(4)
        .inner_margin(Margin::symmetric(7, 1))
        .show(ui, |ui| ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).selectable(false)))
        .response
}

pub fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 14.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

pub fn switch(ui: &mut Ui, on: &mut bool, name: &str) -> Response {
    let (rect, mut r) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    if r.clicked() {
        *on = !*on;
        r.mark_changed();
    }
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, name));
    let t = ui.ctx().animate_bool_responsive(r.id, *on);
    let fill = if *on { Color32::from_rgb(0x2e, 0xa0, 0x43) } else { RAISED };
    let line = if r.has_focus() || r.hovered() { TEXT } else { LINE };
    ui.painter().rect(rect, 10.0, fill, Stroke::new(1.0, line), egui::StrokeKind::Inside);
    let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
    ui.painter().circle_filled(egui::pos2(x, rect.center().y), 6.5, TEXT);
    r
}

/// A setting: name and explanation on the left, the control on the right.
pub fn setting(ui: &mut Ui, name: &str, about: &str, control: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let left = (ui.available_width() - 190.0).max(120.0);
        ui.allocate_ui_with_layout(vec2(left, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(left);
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.label(name);
            ui.label(dim(about).small());
        });
        ui.with_layout(Layout::right_to_left(Align::Center), control);
    });
    ui.add_space(3.0);
}

/// A command on a dark strip with a copy button.
pub fn copy_line(ui: &mut Ui, shown: &str, copied: &str) {
    Frame::new().fill(DEEP).corner_radius(4).inner_margin(Margin::symmetric(9, 4)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("Copy").clicked() {
                    ui.ctx().copy_text(copied.to_owned());
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(mono(shown)).truncate()).on_hover_text(shown);
                });
            });
        });
    });
}

pub fn bar(ui: &mut Ui, share: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 5.0), Sense::hover());
    ui.painter().rect_filled(rect, 3.0, RAISED);
    let mut full = rect;
    full.set_width(rect.width() * share.clamp(0.0, 1.0));
    ui.painter().rect_filled(full, 3.0, color);
}

pub fn empty(ui: &mut Ui, head: &str, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(26.0);
        ui.label(title(head));
        ui.label(dim(text));
        ui.add_space(26.0);
    });
}

/// How a request went, in a word or two.
pub fn outcome(e: &Exchange) -> (String, Color32) {
    match e.phase {
        Phase::Held if e.method == "PUSH" => ("Not sent yet".into(), PURPLE),
        Phase::Replaced => ("Replaced".into(), DIM),
        Phase::Rejected if e.method == "PUSH" => ("Dropped".into(), DIM),
        Phase::Done if e.method == "PUSH" && e.host == "github.com" => ("Sent to GitHub".into(), GREEN),
        Phase::Held => ("Needs approval".into(), PURPLE),
        // The daemon notes a push when it is let through; git reports the rest.
        Phase::Done if e.method == "PUSH" => ("Pushed".into(), GREEN),
        Phase::Throttled => ("Waiting".into(), AMBER),
        Phase::Sent => ("Under way".into(), BLUE),
        Phase::Failed => ("Failed".into(), RED),
        Phase::Rejected => ("Rejected".into(), RED),
        Phase::Abandoned => ("Cancelled".into(), DIM),
        Phase::Tunnel => ("Encrypted".into(), DIM),
        Phase::Done => {
            let status = e.status.unwrap_or(0);
            match e.served {
                _ if status >= 400 => (status.to_string(), RED),
                Served::Revalidated => (format!("{status} unchanged"), GREEN),
                Served::Memory => (format!("{status} reused"), GREEN),
                Served::Shared => (format!("{status} shared"), GREEN),
                Served::Batch => (format!("{status} batch of {}", e.batch), GREEN),
                Served::Local => (format!("{status} this PC"), GREEN),
                Served::GitHub => (status.to_string(), TEXT),
            }
        }
    }
}

pub fn what(e: &Exchange) -> String {
    match &e.operation {
        Some(op) => op.clone(),
        None if e.path.is_empty() || e.resource == "none" => format!("{}{}", e.host, e.path),
        None => e.path.trim_start_matches("/repos/").to_owned(),
    }
}

pub fn method_color(e: &Exchange) -> Color32 {
    if e.write { PURPLE } else { BLUE }
}

pub fn ago(then: f64) -> String {
    let s = (glp_core::now() - then).max(0.0) as u64;
    match s {
        0..=4 => "just now".into(),
        5..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86400),
    }
}

pub fn span(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

pub fn millis(ms: u64) -> String {
    if ms < 1000 { format!("{ms} ms") } else { format!("{:.1} s", ms as f64 / 1000.0) }
}

pub fn bytes(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1048575 => format!("{:.1} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1048576.0),
    }
}

pub fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}
