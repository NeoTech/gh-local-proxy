//! The connection to the daemon. One thread does all the waiting, so the window
//! never freezes.

use eframe::egui;
use glp_client::Client;
pub use glp_client::Command;
use glp_core::{Detail, Look, RunDetail, Snapshot};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

pub enum Ask {
    Do(Command),
    Detail(u64),
    /// Follow a workflow run, or stop following.
    Look(Option<Look>),
    /// Find out whether there is a new version.
    Newer,
    /// Download and install this version.
    Update(String),
    /// Stop the daemon, then the app.
    Quit,
}

pub enum News {
    Bye,
    State(Box<Snapshot>),
    Offline,
    Detail(u64, Result<Box<Detail>, String>),
    Run(Look, Result<Box<RunDetail>, String>),
    /// The socket gh is set to use.
    Route(Option<PathBuf>),
    /// The port git pushes are sent to.
    RouteGit(Option<u16>),
    /// A newer version, or None. The time it was asked.
    Newer(Option<String>),
    /// How far an update is, or None when it did not work out.
    Updating(Option<&'static str>),
    Problem(String),
}

pub struct Link {
    pub asks: Sender<Ask>,
    pub news: Receiver<News>,
}

impl Link {
    pub fn open(ctx: egui::Context) -> Self {
        let (asks, inbox) = channel();
        let (out, news) = channel();
        std::thread::spawn(move || Worker { ctx, out, client: Client::default(), since: 0, started: 0.0, online: true, look: None, seen: None, auto: false }.run(inbox));
        Self { asks, news }
    }

    pub fn ask(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }
}

/// Stops a daemon that is running, and waits until it is gone.
pub fn stop_daemon() {
    let _ = Client::default().run(Command::Stop);
    // Windows does not replace a program that is still on its way out.
    let begun = Instant::now();
    let Ok(exe) = std::env::current_exe() else { return };
    let daemon = exe.with_file_name(format!("gh-proxyd{}", std::env::consts::EXE_SUFFIX));
    while daemon.exists() && std::fs::OpenOptions::new().append(true).open(&daemon).is_err() && begun.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Worker {
    ctx: egui::Context,
    out: Sender<News>,
    client: Client,
    since: u64,
    started: f64,
    online: bool,
    look: Option<Look>,
    /// The last answer, to tell only what is new.
    seen: Option<RunDetail>,
    /// The settings say to look for new versions.
    auto: bool,
}

/// Notices when the daemon is gone although nobody stopped it.
#[derive(Default)]
struct Fall {
    since: Option<Instant>,
    helped: Vec<Instant>,
}

impl Fall {
    fn wants_help(&mut self, up: bool) -> bool {
        // It takes this file along when it is told to stop.
        if up || !glp_core::home_dir().join("control.json").exists() {
            self.since = None;
            return false;
        }
        // Usually its keeper is faster.
        if self.since.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(5) {
            return false;
        }
        self.since = None;
        self.helped.retain(|t| t.elapsed() < Duration::from_secs(600));
        self.helped.push(Instant::now());
        self.helped.len() <= 3
    }
}

impl Worker {
    fn tell(&self, news: News) {
        let _ = self.out.send(news);
        self.ctx.request_repaint();
    }

    fn run(mut self, inbox: Receiver<Ask>) {
        // The app is of little use without the daemon, so start it right away.
        if self.poll().is_err() {
            self.act(Ask::Do(Command::Start));
        }
        if let Some((gh, pushes)) = glp_client::update::before() {
            for (on, command) in [(gh, Command::RouteGh(true)), (pushes, Command::RoutePushes(true))] {
                if on {
                    self.act(Ask::Do(command));
                }
            }
        }
        let mut looked = None::<Instant>;
        let mut route_checked = None::<Instant>;
        let mut fall = Fall::default();
        loop {
            if route_checked.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
                self.tell(News::Route(glp_core::route::current()));
                self.tell(News::RouteGit(glp_core::route::git_current()));
                route_checked = Some(Instant::now());
            }
            match inbox.recv_timeout(Duration::from_millis(400)) {
                Ok(ask) => {
                    if matches!(ask, Ask::Do(Command::RouteGh(_) | Command::RoutePushes(_) | Command::Save(_) | Command::Stop)) {
                        route_checked = None;
                    }
                    self.act(ask);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            let up = self.poll().is_ok();
            if !up && std::mem::take(&mut self.online) {
                self.tell(News::Offline);
            }
            if up && self.auto && looked.is_none_or(|t| t.elapsed() > Duration::from_secs(86400)) {
                looked = Some(Instant::now());
                self.newer(false);
            }
            if fall.wants_help(up) {
                let _ = self.client.run(Command::Start);
            }
            self.follow();
        }
    }

    /// Beside the rest, because GitHub can take its time.
    fn newer(&self, by_hand: bool) {
        let (out, ctx) = (self.out.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let news = match glp_client::update::look() {
                Ok(v) => News::Newer(v),
                Err(e) if by_hand => News::Problem(format!("Could not look for a new version. {e}")),
                Err(_) => return,
            };
            let _ = out.send(news);
            ctx.request_repaint();
        });
    }

    fn update(&self, version: String) {
        let (out, ctx) = (self.out.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let tell = |news| {
                let _ = out.send(news);
                ctx.request_repaint();
            };
            tell(News::Updating(Some("Downloading")));
            let result = glp_client::update::download(&version).and_then(|setup| {
                tell(News::Updating(Some("Installing")));
                glp_client::update::install(&setup)
            });
            tell(News::Updating(None));
            if let Err(e) = result {
                tell(News::Problem(format!("Could not update. {e}")));
            }
        });
    }

    fn follow(&mut self) {
        let Some(look) = self.look.filter(|_| self.online) else { return };
        match self.client.look(look) {
            Ok(r) if self.seen.as_ref() == Some(&r) => {}
            Ok(r) => {
                self.seen = Some(r.clone());
                self.tell(News::Run(look, Ok(Box::new(r))));
            }
            Err(e) => {
                self.look = None;
                self.tell(News::Run(look, Err(e)));
            }
        }
    }

    fn act(&mut self, ask: Ask) {
        match ask {
            Ask::Look(look) => (self.look, self.seen) = (look, None),
            Ask::Do(command) => {
                if let Err(e) = self.client.run(command) {
                    self.tell(News::Problem(e));
                }
            }
            Ask::Detail(id) => {
                let detail = self.client.detail(id);
                self.tell(News::Detail(id, detail.map(Box::new)));
            }
            Ask::Newer => self.newer(true),
            Ask::Update(version) => self.update(version),
            Ask::Quit => {
                // A daemon that is gone already must not keep the app here.
                let _ = self.client.run(Command::Stop);
                self.tell(News::Bye);
            }
        }
    }

    fn poll(&mut self) -> Result<(), String> {
        let state = self.client.state(self.since)?;
        if state.started != self.started && self.since > 0 {
            // A new daemon counts from the beginning again.
            self.since = 0;
            return self.poll();
        }
        self.started = state.started;
        self.auto = state.settings.look_for_updates;
        let news = !self.online || state.rev != self.since || self.since == 0;
        self.since = state.rev;
        self.online = true;
        let _ = self.out.send(News::State(Box::new(state)));
        if news {
            self.ctx.request_repaint();
        } else {
            // Countdowns still have to move.
            self.ctx.request_repaint_after(Duration::from_millis(900));
        }
        Ok(())
    }
}
