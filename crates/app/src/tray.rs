//! The icon next to the clock. Closing the window leaves the app there, so that
//! a running daemon is always in sight.

use eframe::egui;

#[derive(Clone, Copy, PartialEq)]
pub enum Wish {
    Show,
    Quit,
}

/// A branch mark on a dark tile; with a dot when something waits.
pub fn picture(size: u32, waiting: bool) -> Vec<u8> {
    let s = size as f32 / 32.0;
    let line = |p: (f32, f32), a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        ((p.0 - a.0 - t * dx).powi(2) + (p.1 - a.1 - t * dy).powi(2)).sqrt()
    };
    let far = |p: (f32, f32), c: (f32, f32)| ((p.0 - c.0).powi(2) + (p.1 - c.1).powi(2)).sqrt();
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = ((x as f32 + 0.5) / s, (y as f32 + 0.5) / s);
            let mut c = [0.0f32; 4];
            let mut put = |edge: f32, color: [u8; 3]| {
                let a = (0.5 - edge * s).clamp(0.0, 1.0);
                for i in 0..3 {
                    c[i] = c[i] * (1.0 - a) + color[i] as f32 * a;
                }
                c[3] += (255.0 - c[3]) * a;
            };
            // Rounded tile.
            let q = ((p.0 - 16.0).abs() - 9.0, (p.1 - 16.0).abs() - 9.0);
            put((q.0.max(0.0).powi(2) + q.1.max(0.0).powi(2)).sqrt() - 7.0, [22, 27, 34]);
            let green = [63, 185, 80];
            let marks = [
                line(p, (11.0, 9.0), (11.0, 23.0)) - 1.6,
                line(p, (21.0, 12.0), (11.0, 19.0)) - 1.6,
                far(p, (11.0, 8.5)) - 3.4,
                far(p, (11.0, 23.5)) - 3.4,
                far(p, (21.5, 11.5)) - 3.4,
            ];
            put(marks.into_iter().fold(f32::MAX, f32::min), green);
            if waiting {
                put(far(p, (24.0, 24.0)) - 7.5, [22, 27, 34]);
                put(far(p, (24.0, 24.0)) - 6.0, [240, 170, 50]);
            }
            out.extend(c.map(|v| v as u8));
        }
    }
    out
}

#[cfg(windows)]
pub use here::*;

#[cfg(windows)]
mod here {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    pub struct Tray {
        icon: TrayIcon,
        pub wishes: Receiver<Wish>,
        shown: (bool, String),
    }

    fn icon(waiting: bool) -> Option<Icon> {
        Icon::from_rgba(picture(32, waiting), 32, 32).ok()
    }

    impl Tray {
        pub fn new(ctx: &egui::Context) -> Result<Self, String> {
            let (tell, wishes) = channel();
            let send = {
                let ctx = ctx.clone();
                move |w: Wish| {
                    let _ = tell.send(w);
                    ctx.request_repaint();
                }
            };
            let (open, quit) = (MenuItem::new("Open GH Local Proxy", true, None), MenuItem::new("Quit and stop the daemon", true, None));
            let menu = Menu::with_items(&[&open, &PredefinedMenuItem::separator(), &quit]).map_err(|e| e.to_string())?;
            let quit = quit.id().clone();
            let s = send.clone();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| s(if e.id == quit { Wish::Quit } else { Wish::Show }))));
            let s = send.clone();
            TrayIconEvent::set_event_handler(Some(move |e| {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                    s(Wish::Show);
                }
            }));
            listen(send);
            let mut b = TrayIconBuilder::new().with_menu(Box::new(menu)).with_menu_on_left_click(false).with_tooltip("GH Local Proxy");
            if let Some(i) = icon(false) {
                b = b.with_icon(i);
            }
            Ok(Self { icon: b.build().map_err(|e| e.to_string())?, wishes, shown: (false, String::new()) })
        }

        pub fn say(&mut self, waiting: bool, text: String) {
            if self.shown.0 != waiting {
                let _ = self.icon.set_icon(icon(waiting));
            }
            if self.shown.1 != text {
                let _ = self.icon.set_tooltip(Some(&text));
            }
            self.shown = (waiting, text);
        }
    }

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::{CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent, WaitForSingleObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

    static BELL: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

    /// One name for each home folder and purpose.
    fn name(what: &str) -> Vec<u16> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        glp_core::home_dir().hash(&mut h);
        format!("Local\\GhLocalProxy-{:x}{what}\0", h.finish()).encode_utf16().collect()
    }

    /// Asks the running app to quit, and waits for it.
    pub fn quit_running() {
        let begun = std::time::Instant::now();
        loop {
            // SAFETY: the names end with a zero and outlive the calls, and each
            // handle is closed once.
            unsafe {
                let bell = OpenEventW(EVENT_MODIFY_STATE, 0, name("").as_ptr());
                if bell.is_null() {
                    return;
                }
                CloseHandle(bell);
                let quit = OpenEventW(EVENT_MODIFY_STATE, 0, name("-quit").as_ptr());
                if !quit.is_null() {
                    SetEvent(quit);
                    CloseHandle(quit);
                }
            }
            if begun.elapsed().as_secs() > 20 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    /// False when the app already runs. That one then shows its window.
    pub fn first() -> bool {
        let name = name("");
        // SAFETY: the name ends with a zero and outlives the call. The handle is
        // kept for as long as the app runs.
        unsafe {
            let bell = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
            if bell.is_null() {
                return true;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                // Any process; only the one that is waiting will use it.
                AllowSetForegroundWindow(u32::MAX);
                SetEvent(bell);
                return false;
            }
            let _ = BELL.set(bell as isize);
        }
        true
    }

    fn listen(send: impl Fn(Wish) + Send + Sync + 'static) {
        let Some(bell) = BELL.get().copied() else { return };
        let send = std::sync::Arc::new(send);
        let s = send.clone();
        std::thread::spawn(move || {
            // SAFETY: as below.
            let quit = unsafe { CreateEventW(std::ptr::null(), 0, 0, name("-quit").as_ptr()) };
            if !quit.is_null() && unsafe { WaitForSingleObject(quit, INFINITE) } == 0 {
                s(Wish::Quit);
            }
        });
        std::thread::spawn(move || {
            // SAFETY: the handle is never closed.
            while unsafe { WaitForSingleObject(bell as _, INFINITE) } == 0 {
                send(Wish::Show);
            }
        });
    }
}

/// Elsewhere closing the window ends the app, as before.
#[cfg(not(windows))]
pub struct Tray {
    pub wishes: std::sync::mpsc::Receiver<Wish>,
}

#[cfg(not(windows))]
impl Tray {
    pub fn new(_: &egui::Context) -> Result<Self, String> {
        Err("no tray here".into())
    }

    pub fn say(&mut self, _: bool, _: String) {}
}

#[cfg(not(windows))]
pub fn quit_running() {}

#[cfg(not(windows))]
pub fn first() -> bool {
    true
}
