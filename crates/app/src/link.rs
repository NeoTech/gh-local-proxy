//! The connection to the daemon. One thread does all the waiting, so the window
//! never freezes.

use eframe::egui;
use glp_core::{Control, Detail, Settings, Snapshot};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

pub enum Ask {
    Start,
    Stop,
    Decide { id: u64, approve: bool },
    Save(Box<Settings>),
    Detail(u64),
    NewRepo(String),
    /// Whether a local repository may run its workflows.
    Workflows(String, bool),
    StopRun(u64),
    /// Take in a project that is already on this computer.
    Adopt(std::path::PathBuf, String),
    /// Take a repository off the list and leave its folder alone.
    Forget(String),
    /// Stop the daemon, then the app.
    Quit,
    Route(bool),
    /// Port and key to send git pushes to, or none to send them to GitHub.
    RouteGit(Option<(u16, String)>),
}

pub enum News {
    Bye,
    State(Box<Snapshot>),
    Offline,
    Detail(u64, Result<Box<Detail>, String>),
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
        std::thread::spawn(move || Worker { ctx, out, control: None, since: 0, started: 0.0, online: true }.run(inbox));
        Self { asks, news }
    }

    pub fn ask(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }
}

/// Stops a daemon that is running, and waits until it is gone.
pub fn stop_daemon() {
    let (out, _news) = channel();
    let mut w = Worker { ctx: egui::Context::default(), out, control: None, since: 0, started: 0.0, online: true };
    let _ = w.act(Ask::Stop);
}

struct Worker {
    ctx: egui::Context,
    out: Sender<News>,
    control: Option<Control>,
    since: u64,
    started: f64,
    online: bool,
}

impl Worker {
    fn tell(&self, news: News) {
        let _ = self.out.send(news);
        self.ctx.request_repaint();
    }

    fn run(mut self, inbox: Receiver<Ask>) {
        // The app is of little use without the daemon, so start it right away.
        if self.poll().is_err() {
            self.start();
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
                    if matches!(ask, Ask::Route(_) | Ask::RouteGit(_) | Ask::Save(_) | Ask::Stop) {
                        route_checked = None;
                    }
                    if let Err(e) = self.act(ask) {
                        self.tell(News::Problem(e));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.poll().is_err() && std::mem::take(&mut self.online) {
                self.tell(News::Offline);
            }
        }
    }

    fn act(&mut self, ask: Ask) -> Result<(), String> {
        match ask {
            Ask::Start => self.start(),
            Ask::Stop => {
                self.call("POST", "/stop", None)?;
                // It restores gh's setting before it goes.
                let file = glp_core::home_dir().join("control.json");
                let begun = Instant::now();
                while file.exists() && begun.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Ask::Decide { id, approve } => {
                let what = if approve { "approve" } else { "reject" };
                self.call("POST", &format!("/{what}/{id}"), None)?;
            }
            Ask::Save(s) => {
                self.call("POST", "/settings", serde_json::to_string(&*s).ok())?;
                // The redirect holds the port, so it has to move along.
                if glp_core::route::git_current().is_some_and(|port| port != s.port) {
                    glp_core::route::git_enable(s.port, &s.git_key)?;
                }
            }
            Ask::Detail(id) => {
                let result = self.call("GET", &format!("/detail/{id}"), None);
                let detail = result.and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()));
                self.tell(News::Detail(id, detail.map(Box::new)));
            }
            Ask::RouteGit(to) => match to {
                Some((port, key)) => glp_core::route::git_enable(port, &key)?,
                None => glp_core::route::git_disable()?,
            },
            Ask::NewRepo(name) => {
                // Goes into an address, so nothing that would change its meaning.
                if !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
                    return Err("Use letters, digits, dots, dashes and underscores for the name.".into());
                }
                self.call("POST", &format!("/local/{name}"), None)?;
            }
            Ask::Adopt(path, name) => {
                let body = serde_json::json!({ "path": path, "name": name }).to_string();
                self.call("POST", "/adopt", Some(body))?;
            }
            Ask::Forget(name) => {
                self.call("POST", &format!("/local/{name}/forget"), None)?;
            }
            Ask::Quit => {
                // A daemon that is gone already must not keep the app here.
                let _ = self.act(Ask::Stop);
                self.tell(News::Bye);
            }
            Ask::Workflows(name, on) => {
                self.call("POST", &format!("/local/{name}/workflows/{}", if on { "on" } else { "off" }), None)?;
            }
            Ask::StopRun(id) => {
                self.call("POST", &format!("/run/{id}/cancel"), None)?;
            }
            Ask::Route(on) => {
                let socket = glp_core::home_dir().join("gh.sock");
                match on {
                    true => glp_core::route::enable(&socket)?,
                    false => glp_core::route::disable(&socket)?,
                }
            }
        }
        Ok(())
    }

    fn start(&mut self) {
        let mut exe = std::env::current_exe().unwrap_or_default();
        exe.set_file_name(if cfg!(windows) { "gh-proxyd.exe" } else { "gh-proxyd" });
        let mut cmd = std::process::Command::new(&exe);
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // no console window
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return self.tell(News::Problem(format!("Could not start {}: {e}", exe.display()))),
        };
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(80));
            if self.poll().is_ok() {
                return;
            }
            if let Ok(Some(status)) = child.try_wait() {
                return self.tell(News::Problem(format!("The daemon stopped at once ({status}). Run gh-proxyd in a terminal to see why.")));
            }
        }
        self.tell(News::Problem("The daemon does not answer.".into()));
    }

    fn poll(&mut self) -> Result<(), String> {
        let text = self.call("GET", &format!("/state/{}", self.since), None)?;
        let state: Snapshot = serde_json::from_str(&text).map_err(|e| e.to_string())?;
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

    fn call(&mut self, method: &str, path: &str, body: Option<String>) -> Result<String, String> {
        if self.control.is_none() {
            let file = glp_core::home_dir().join("control.json");
            let raw = std::fs::read(file).map_err(|_| "The daemon is not running.".to_owned())?;
            self.control = serde_json::from_slice(&raw).ok();
        }
        let c = self.control.as_ref().ok_or("The daemon is not running.")?;
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(4)))
            .build();
        let request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("http://127.0.0.1:{}{path}", c.port))
            .header("authorization", format!("Bearer {}", c.token))
            .body(body.unwrap_or_default());
        let sent = ureq::Agent::new_with_config(config).run(request.map_err(|e| e.to_string())?);
        let mut answer = match sent {
            Ok(a) => a,
            Err(e) => {
                self.control = None;
                return Err(format!("The daemon does not answer: {e}"));
            }
        };
        let text = answer.body_mut().with_config().limit(64 << 20).read_to_string().map_err(|e| e.to_string())?;
        match answer.status().as_u16() {
            200 => Ok(text),
            // Another daemon took over; its file has the new token.
            401 => {
                self.control = None;
                Err("The daemon was restarted.".into())
            }
            _ => Err(text),
        }
    }
}
