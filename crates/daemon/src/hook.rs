//! Runs inside git when a push has arrived: describes it, waits for the answer
//! and sends it to GitHub. What it prints is shown to whoever runs `git push`.

use glp_core::{Control, Push, PushChange};
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};

const MOST_COMMITS: usize = 50;
const MOST_TEXT: usize = 200 << 10;

struct Change {
    old: String,
    new: String,
    name: String,
}

fn none(id: &str) -> bool {
    id.bytes().all(|b| b == b'0')
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

fn short(name: &str) -> &str {
    name.strip_prefix("refs/heads/").or(name.strip_prefix("refs/")).unwrap_or(name)
}

impl Change {
    fn verb(&self) -> &'static str {
        if none(&self.new) {
            "delete"
        } else if none(&self.old) {
            "push new"
        } else if git(&["merge-base", "--is-ancestor", &self.old, &self.new]).is_none() {
            "force push"
        } else {
            "push"
        }
    }

    fn describe(&self) -> String {
        let mut text = format!("{} {}\n", self.verb(), short(&self.name));
        if none(&self.new) {
            text += &format!("It was at {}\n", &self.old[..10.min(self.old.len())]);
            return text;
        }
        let most = format!("-{MOST_COMMITS}");
        let log = |range: &[&str]| {
            let mut args = vec!["log", "--no-color", "--format=commit %h  %an  %s", &most, &self.new];
            args.extend(range);
            git(&args).unwrap_or_default()
        };
        let old = format!("^{}", self.old);
        // A new branch is compared with where it left the branches GitHub has.
        let base = match none(&self.old) {
            false => {
                text += &log(&[&old]);
                if self.verb() == "force push"
                    && let Some(lost) = git(&["log", "--no-color", "--format=removes %h  %an  %s", &most, &self.old, "--not", &self.new])
                {
                    text += &format!("\n{lost}");
                }
                Some(self.old.clone())
            }
            true => {
                text += &log(&["--not", "--all"]);
                git(&["merge-base", "HEAD", &self.new])
            }
        };
        if let Some(base) = base {
            for args in [["diff", "--no-color", "--stat", &base, &self.new], ["diff", "--no-color", "--no-ext-diff", &base, &self.new]] {
                if let Some(part) = git(&args) {
                    text += &format!("\n\n{part}");
                }
            }
        }
        text += "\n";
        text
    }
}

fn ask(push: &Push) -> Result<String, String> {
    let file = glp_core::home_dir().join("control.json");
    let raw = std::fs::read(file).map_err(|_| "the daemon is not running.".to_owned())?;
    let control: Control = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let body = serde_json::to_vec(push).map_err(|e| e.to_string())?;
    let lost = |e: std::io::Error| format!("lost the daemon: {e}");
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", control.port)).map_err(lost)?;
    let head = format!(
        "POST /push HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        control.token,
        body.len()
    );
    stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(&body)).map_err(lost)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).map_err(lost)?;
    let (head, text) = answer.split_once("\r\n\r\n").ok_or("the daemon stopped.")?;
    match head.split(' ').nth(1) {
        Some("200") => Ok(text.to_owned()),
        _ => Err(text.to_owned()),
    }
}

pub fn run() -> Result<(), String> {
    let var = |n: &str| std::env::var(n).map_err(|_| "this is started by git, not by hand.".to_owned());
    let (ticket, upstream, repo) = (var("GLP_TICKET")?, var("GLP_UPSTREAM")?, var("GLP_REPO")?);
    let changes: Vec<Change> = std::io::stdin()
        .lock()
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ').map(str::to_owned);
            Some(Change { old: parts.next()?, new: parts.next()?, name: parts.next()? })
        })
        .collect();
    let summary = match changes.as_slice() {
        [one] => format!("{} {}", one.verb(), short(&one.name)),
        many => {
            let risky = many.iter().filter(|c| matches!(c.verb(), "force push" | "delete")).count();
            let note = if risky > 0 { format!(", {risky} forced or deleted") } else { String::new() };
            format!("push {} branches or tags{note}", many.len())
        }
    };
    let mut text = changes.iter().map(Change::describe).collect::<Vec<_>>().join("\n");
    if text.len() > MOST_TEXT {
        let cut = (0..=MOST_TEXT).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
        text.truncate(cut);
        text += "\n[The rest is too long to show]\n";
    }
    let local = upstream.is_empty();
    let list = changes.iter().map(|c| PushChange { name: c.name.clone(), old: c.old.clone(), new: c.new.clone() }).collect();
    let kept = ask(&Push { ticket, repo, upstream: upstream.clone(), summary: summary.clone(), text, local, changes: list })?;
    if local {
        return Ok(());
    }
    if !kept.is_empty() {
        eprintln!("GH Local Proxy: {summary} {kept}");
        return Ok(());
    }

    let mut cmd = Command::new("git");
    // Marks this copy as not yet settled. The receiving side must not see it.
    cmd.env_remove("GIT_QUARANTINE_PATH");
    cmd.args(crate::git::direct(&upstream));
    // All or nothing, and only if GitHub still has what git saw at the start.
    cmd.args(["push", "--atomic", "--no-verify", "--porcelain"]);
    for c in &changes {
        let old = if none(&c.old) { "" } else { &c.old };
        cmd.arg(format!("--force-with-lease={}:{old}", c.name));
    }
    cmd.arg(&upstream);
    for c in &changes {
        let new = if none(&c.new) { "" } else { &c.new };
        cmd.arg(format!("{new}:{}", c.name));
    }
    let status = cmd.stdin(Stdio::null()).stdout(Stdio::null()).status().map_err(|e| e.to_string())?;
    match status.success() {
        true => Ok(()),
        false => Err("GitHub did not take the push. See the lines above.".into()),
    }
}
