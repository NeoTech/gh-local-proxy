//! Saves a picture of every screen to the folder in GH_LOCAL_PROXY_SHOTS.

use crate::app::{App, Tab};
use eframe::egui::{self, ColorImage};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Shots {
    begun: Option<Instant>,
    index: usize,
    asked: bool,
    picture: Arc<Mutex<Option<Arc<ColorImage>>>>,
}

const TABS: [Tab; 7] = [Tab::Repos, Tab::Local, Tab::Held, Tab::Setup, Tab::Guides, Tab::Traffic, Tab::Local];
/// The last one shows a workflow run.
const RUN: usize = 6;

pub fn step(app: &mut App, ctx: &egui::Context) {
    let Some(dir) = std::env::var_os("GH_LOCAL_PROXY_SHOTS") else { return };
    ctx.request_repaint_after(Duration::from_millis(50));
    let picture = app.shots().picture.clone();
    let taken = picture.lock().unwrap().take();
    if let Some(image) = taken {
        let index = app.shots().index;
        let name = if index == RUN { "run.png".into() } else { format!("{:?}.png", TABS[index]).to_lowercase() };
        save(&Path::new(&dir).join(name), &image);
        let shots = app.shots();
        (shots.index, shots.asked, shots.begun) = (shots.index + 1, false, None);
    }
    let Some(tab) = TABS.get(app.shots().index).copied() else {
        return ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    };
    app.tab = tab;
    let last = app.shots().index == RUN;
    if last && app.look.is_none() {
        let run = app.model.state.iter().flat_map(|s| &s.local).flat_map(|r| &r.runs).filter(|r| r.status == "in_progress").last();
        if let Some(id) = run.map(|r| r.id) {
            app.open_run(Some(glp_core::Look { run: id, ..Default::default() }));
        }
    }
    if tab == Tab::Traffic && app.traffic.selected.is_none() {
        app.traffic.selected = app.model.items.values().rev().find(|e| e.operation.is_some()).map(|e| e.id);
    }
    // The newest one with the questions before it goes to GitHub.
    let repos = app.model.state.iter().flat_map(|s| &s.local).filter(|r| r.outbox.count > 0);
    if let Some(r) = repos.max_by(|a, b| a.updated.total_cmp(&b.updated)).filter(|_| tab == Tab::Local && !last) {
        app.sending = Some((r.name.clone(), glp_core::PushAll { to: Some(r.name.clone()), public: Some(false), ..Default::default() }));
    }
    if last {
        app.sending = None;
    }
    let shots = app.shots();
    let begun = *shots.begun.get_or_insert_with(Instant::now);
    if !shots.asked && begun.elapsed() > Duration::from_millis(1500) {
        shots.asked = true;
        ctx.request_screenshot(move |image| *picture.lock().unwrap() = Some(image));
    }
}

fn save(path: &Path, image: &ColorImage) {
    let file = std::fs::File::create(path).unwrap();
    let mut encoder = png::Encoder::new(file, image.width() as u32, image.height() as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let raw: Vec<u8> = image.pixels().iter().flat_map(|p| p.to_array()).collect();
    encoder.write_header().unwrap().write_image_data(&raw).unwrap();
}
