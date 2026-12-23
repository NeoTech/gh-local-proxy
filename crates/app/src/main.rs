//! The desktop app. It shows and steers the daemon but does no proxying itself,
//! so closing the window never cuts off a running `gh`. It then stays in the tray.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod guides;
mod held;
mod link;
mod local;
mod repos;
mod setup;
#[cfg(feature = "shots")]
mod shots;
mod theme;
mod traffic;
mod tray;
mod widgets;

fn main() -> eframe::Result {
    // For the installer: files in use cannot be replaced.
    if std::env::args().nth(1).as_deref() == Some("--quit") {
        tray::quit_running();
        link::stop_daemon();
        return Ok(());
    }
    if !tray::first() {
        return Ok(());
    }
    let icon = eframe::egui::IconData { rgba: tray::picture(64, false), width: 64, height: 64 };
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([1280.0, 860.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "GH Local Proxy",
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(app::App::new(&cc.egui_ctx)))
        }),
    )
}
