//! Everything a person can have the daemon do, as commands. The desktop app and
//! the command line tool are two ways to give the same ones.

pub mod update;

use glp_core::{Control, Detail, FlowChange, Look, PushAll, RunDetail, Settings, Snapshot, route};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub enum Command {
    /// Start the daemon in the background.
    Start,
    /// Stop it, and wait until it is gone. gh and git go straight to GitHub again.
    Stop,
    /// Let a change through, or send a kept push to GitHub.
    Approve(u64),
    /// Refuse a change, or drop a kept push.
    Reject(u64),
    Save(Box<Settings>),
    NewRepo(String),
    /// Take in a project that is already on this computer.
    Adopt { path: PathBuf, name: String },
    /// Take a repository off the list and leave its folder alone.
    Forget(String),
    /// Whether a local repository may run its workflows.
    Workflows { repo: String, on: bool },
    /// What one workflow of a repository may do.
    Workflow { repo: String, how: FlowChange },
    /// Find out which workflows GitHub runs.
    AskGithub(String),
    /// Whether playing back sends a branch, or it stays here.
    Branch { repo: String, how: glp_core::BranchChoice },
    /// Whether git push and pull in its project use this computer or GitHub.
    LocalFirst { repo: String, on: bool },
    StopRun(u64),
    /// Play everything that happened in a local repository back to GitHub.
    PushAll { repo: String, how: PushAll },
    /// Whether gh on this computer goes through the proxy.
    RouteGh(bool),
    /// Whether git pushes on this computer go through the proxy.
    RoutePushes(bool),
}

#[derive(Default)]
pub struct Client {
    control: Option<Control>,
}

impl Client {
    pub fn run(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Start => self.start(),
            Command::Stop => self.stop(),
            Command::Approve(id) => self.post(&format!("/approve/{id}"), None),
            Command::Reject(id) => self.post(&format!("/reject/{id}"), None),
            Command::Save(s) => {
                self.post("/settings", serde_json::to_string(&*s).ok())?;
                // The redirect holds the port, so it has to move along.
                match route::git_current().is_some_and(|port| port != s.port) {
                    true => route::git_enable(s.port, &s.git_key),
                    false => Ok(()),
                }
            }
            Command::NewRepo(name) => self.post(&format!("/local/{}", plain(&name)?), None),
            Command::Adopt { path, name } => self.post("/adopt", Some(serde_json::json!({ "path": path, "name": name }).to_string())),
            Command::Forget(name) => self.post(&format!("/local/{}/forget", plain(&name)?), None),
            Command::Workflows { repo, on } => self.post(&format!("/local/{}/workflows/{}", plain(&repo)?, if on { "on" } else { "off" }), None),
            Command::Workflow { repo, how } => self.post(&format!("/local/{}/workflow", plain(&repo)?), serde_json::to_string(&how).ok()),
            Command::AskGithub(repo) => self.post(&format!("/local/{}/workflows/github", plain(&repo)?), None),
            Command::Branch { repo, how } => self.post(&format!("/local/{}/branch", plain(&repo)?), serde_json::to_string(&how).ok()),
            Command::LocalFirst { repo, on } => self.post(&format!("/local/{}/first/{}", plain(&repo)?, if on { "on" } else { "off" }), None),
            Command::StopRun(id) => self.post(&format!("/run/{id}/cancel"), None),
            Command::PushAll { repo, how } => self.post(&format!("/local/{}/push-all", plain(&repo)?), serde_json::to_string(&how).ok()),
            Command::RouteGh(on) => {
                let socket = glp_core::home_dir().join("gh.sock");
                if !on {
                    return route::disable(&socket);
                }
                // gh would only find a closed door.
                self.state(u64::MAX)?;
                route::enable(&socket)
            }
            Command::RoutePushes(true) => {
                let s = self.state(u64::MAX)?.settings;
                route::git_enable(s.port, &s.git_key)
            }
            Command::RoutePushes(false) => route::git_disable(),
        }
    }

    /// Requests that changed after revision `since`, and everything else.
    pub fn state(&mut self, since: u64) -> Result<Snapshot, String> {
        serde_json::from_str(&self.call("GET", &format!("/state/{since}"), None)?).map_err(|e| e.to_string())
    }

    pub fn detail(&mut self, id: u64) -> Result<Detail, String> {
        serde_json::from_str(&self.call("GET", &format!("/detail/{id}"), None)?).map_err(|e| e.to_string())
    }

    /// A workflow run, and the end of one of its logs.
    pub fn look(&mut self, at: Look) -> Result<RunDetail, String> {
        let place = |n: Option<usize>| n.map_or("-".into(), |n| n.to_string());
        serde_json::from_str(&self.call("GET", &format!("/run/{}/{}/{}", at.run, place(at.job), place(at.step)), None)?).map_err(|e| e.to_string())
    }

    fn post(&mut self, path: &str, body: Option<String>) -> Result<(), String> {
        self.call("POST", path, body).map(drop)
    }

    fn stop(&mut self) -> Result<(), String> {
        self.post("/stop", None)?;
        // It restores the settings of gh and git before it goes.
        let file = glp_core::home_dir().join("control.json");
        let begun = Instant::now();
        while file.exists() {
            if begun.elapsed() > Duration::from_secs(5) {
                return Err("The daemon takes long to stop.".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.control = None;
        Ok(())
    }

    fn start(&mut self) -> Result<(), String> {
        use std::process::Stdio;
        if self.state(u64::MAX).is_ok() {
            return Ok(());
        }
        let exe = std::env::current_exe().unwrap_or_default().with_file_name(format!("gh-proxyd{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("start").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // no console window
            keep_own_output();
        }
        // It ends as soon as the daemon runs by itself.
        let status = cmd.status().map_err(|e| format!("Could not start {}: {e}", exe.display()))?;
        if !status.success() {
            return Err("The daemon stopped at once. Run gh-proxyd in a terminal to see why.".into());
        }
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(10) {
            if self.state(u64::MAX).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        Err("The daemon does not answer.".into())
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

/// Without this the daemon also holds on to where our output goes, and a script
/// that reads it waits for as long as the daemon runs.
#[cfg(windows)]
fn keep_own_output() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only changes a flag of our own handle; a missing one is refused.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Goes into an address, so nothing that would change its meaning.
fn plain(name: &str) -> Result<&str, String> {
    match !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        true => Ok(name),
        false => Err("Use letters, digits, dots, dashes and underscores for the name.".into()),
    }
}
