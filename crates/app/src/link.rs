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
        std::thread::spawn(move || Worker { ctx, out, client: Client::default(), since: 0, started: 0.0, online: true, look: None, seen: None }.run(inbox));
        Self { asks, news }
    }

    pub fn ask(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }
}

/// Stops a daemon that is running, and waits until it is gone.
pub fn stop_daemon() {
    let _ = Client::default().run(Command::Stop);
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
        let mut route_checked = None::<Instant>;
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
            if self.poll().is_err() && std::mem::take(&mut self.online) {
                self.tell(News::Offline);
            }
            self.follow();
        }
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
