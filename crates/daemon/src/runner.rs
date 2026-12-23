//! Runs the jobs of a workflow as plain programs on this computer.

use crate::expr::{self, Scope, Status};
use crate::flow::{self, Flow};
use crate::runs::{Artifact, Job, Note, Run, Step, edit, folder, log_file};
use crate::state::State;
use crate::tree::Tree;
use glp_core::{LOCAL_OWNER, now};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// One step may write this much.
const LOG_BYTES: usize = 8 << 20;
const ARTIFACT_BYTES: u64 = 1 << 30;

pub fn launch(state: &Arc<State>, id: u64) {
    let Ok(run) = state.forge().run(id) else { return };
    let stop = CancellationToken::new();
    {
        let mut running = state.running.lock().unwrap();
        if run.done() || running.contains_key(&id) {
            return;
        }
        running.insert(id, stop.clone());
    }
    if run.replaces {
        let open = state.forge().runs(&run.repo).unwrap_or_default();
        for old in open.iter().filter(|r| r.id != id && !r.done() && r.group == run.group) {
            cancel(state, old.id);
        }
    }
    let state = state.clone();
    tokio::spawn(async move {
        execute(&state, run, &stop).await;
        state.running.lock().unwrap().remove(&id);
    });
}

pub fn cancel(state: &State, id: u64) {
    let going = state.running.lock().unwrap().get(&id).cloned();
    match going {
        Some(stop) => stop.cancel(),
        None => edit(state, id, |r| {
            if !r.done() {
                r.finish("cancelled");
            }
        }),
    }
}

#[derive(Clone)]
struct Outcome {
    result: &'static str,
    outputs: Value,
    /// Failed, but allowed to.
    optional: bool,
}

fn outcome(result: &'static str) -> Outcome {
    Outcome { result, outputs: json!({}), optional: false }
}

async fn execute(state: &Arc<State>, run: Run, stop: &CancellationToken) {
    let id = run.id;
    let Ok(flow) = flow::read(&run.path, &run.source) else {
        return edit(state, id, |r| r.finish("failure"));
    };
    let flow = Arc::new(flow);
    let turn = {
        let mut groups = state.groups.lock().unwrap();
        groups.retain(|_, g| Arc::strong_count(g) > 1);
        let key = if run.group.is_empty() { format!("run {id}") } else { format!("{} {}", run.repo, run.group) };
        groups.entry(key).or_default().clone()
    };
    let _turn = tokio::select! {
        t = turn.lock_owned() => t,
        () = stop.cancelled() => return edit(state, id, |r| r.finish("cancelled")),
    };
    edit(state, id, |r| r.status = "in_progress".into());

    // A second attempt keeps the jobs that went well.
    let mut done: BTreeMap<String, Outcome> = BTreeMap::new();
    for j in run.jobs.iter().filter(|j| j.status == "completed") {
        let result = if j.conclusion == "skipped" { "skipped" } else { "success" };
        done.insert(j.key.clone(), Outcome { result, outputs: j.outputs.clone(), optional: false });
    }
    let run = Arc::new(run);
    let mut started: Vec<String> = done.keys().cloned().collect();
    let mut set = JoinSet::new();
    loop {
        for (key, job) in flow.jobs() {
            if started.contains(key) || flow::needs(job).iter().any(|n| !done.contains_key(n)) {
                continue;
            }
            started.push(key.clone());
            let before = flow.ancestors(key);
            let results: Vec<&Outcome> = before.iter().filter_map(|n| done.get(n)).collect();
            let status = match () {
                () if stop.is_cancelled() => Status::Cancelled,
                () if results.iter().any(|o| o.result == "failure" && !o.optional) => Status::Failure,
                () if results.iter().any(|o| o.result == "skipped" || o.result == "cancelled") => Status::Skipped,
                () => Status::Success,
            };
            let needs: Map<String, Value> = flow::needs(job)
                .into_iter()
                .map(|n| {
                    let o = &done[&n];
                    let result = if o.optional { "success" } else { o.result };
                    (n, json!({ "result": result, "outputs": o.outputs }))
                })
                .collect();
            let all = All { state: state.clone(), run: run.clone(), flow: flow.clone(), key: key.clone(), needs: needs.into() };
            let stop = stop.clone();
            set.spawn(async move { (all.key.clone(), all.run_all(status, stop).await) });
        }
        match set.join_next().await {
            Some(Ok((key, o))) => done.insert(key, o),
            Some(Err(e)) => {
                eprintln!("A job ended unexpectedly: {e}");
                break;
            }
            None => break,
        };
    }
    let bad = started.len() < flow.jobs().count() || done.len() < started.len();
    let any = |r: &str| done.values().any(|o| o.result == r && !o.optional);
    let conclusion = match () {
        () if stop.is_cancelled() => "cancelled",
        () if bad || any("failure") => "failure",
        () if any("cancelled") => "cancelled",
        () if done.values().all(|o| o.result == "skipped") => "skipped",
        () => "success",
    };
    edit(state, id, |r| r.finish(conclusion));
}

/// All jobs that one key of `jobs:` makes.
#[derive(Clone)]
struct All {
    state: Arc<State>,
    run: Arc<Run>,
    flow: Arc<Flow>,
    key: String,
    needs: Value,
}

impl All {
    fn root(&self) -> Value {
        let mut root = self.run.root();
        root["needs"] = self.needs.clone();
        root
    }

    fn job(&self) -> &Value {
        &self.flow.doc["jobs"][&self.key]
    }

    /// Changes the place that was kept for this key.
    fn first(&self, change: impl FnOnce(&mut Job)) {
        edit(&self.state, self.run.id, |r| {
            if let Some(j) = r.jobs.iter_mut().find(|j| j.key == self.key) {
                change(j);
            }
        });
    }

    fn give_up(&self, message: String) -> Outcome {
        self.first(|j| {
            j.notes.push(Note { level: "failure".into(), message, ..Default::default() });
            j.finish("failure");
        });
        outcome("failure")
    }

    async fn run_all(&self, status: Status, stop: CancellationToken) -> Outcome {
        let (root, job) = (self.root(), self.job());
        let scope = Scope { root: &root, status, folder: None };
        match expr::condition(job.get("if"), &scope) {
            Err(e) => return self.give_up(e),
            Ok(false) => {
                let how = if status == Status::Cancelled { "cancelled" } else { "skipped" };
                self.first(|j| j.finish(how));
                return outcome(how);
            }
            Ok(true) => {}
        }
        if !job["uses"].is_null() {
            return self.give_up("Workflows that call another workflow are not supported by GH Local Proxy.".into());
        }
        if !job["container"].is_null() || !job["services"].is_null() {
            return self.give_up("This job wants containers. GH Local Proxy runs jobs directly on this PC.".into());
        }
        let strategy = &job["strategy"];
        let made = expr::value(&strategy["matrix"], &scope).and_then(|m| flow::combinations(&m));
        let made = match made {
            Ok(m) => m,
            Err(e) => return self.give_up(e),
        };
        let total = made.len();
        let mut names = Vec::new();
        for m in &made {
            let mut root = root.clone();
            root["matrix"] = m.clone().into();
            root["strategy"] = json!({ "job-index": names.len(), "job-total": total });
            let scope = Scope { root: &root, status, folder: None };
            let name = job["name"].as_str().map(|n| expr::fill(n, &scope)).transpose();
            let plain = || match m.is_empty() {
                true => self.key.clone(),
                false => {
                    let values = m.values().flat_map(|v| match v {
                        Value::Object(o) => o.values().map(expr::text).collect(),
                        v => vec![expr::text(v)],
                    });
                    format!("{} ({})", self.key, values.collect::<Vec<_>>().join(", "))
                }
            };
            match name {
                Ok(n) if job["name"].as_str().is_some_and(|n| n.contains("${{")) || m.is_empty() => names.push(n.unwrap_or_else(plain)),
                Ok(n) => names.push(n.map_or_else(plain, |n| format!("{n} {}", plain().trim_start_matches(&self.key).trim()))),
                Err(e) => return self.give_up(e),
            }
        }
        let mut places = Vec::new();
        edit(&self.state, self.run.id, |r| {
            for (i, name) in names.iter().enumerate() {
                let at = if i == 0 { r.jobs.iter().position(|j| j.key == self.key) } else { None };
                let at = at.unwrap_or_else(|| {
                    r.jobs.push(crate::runs::waiting(&self.key, job));
                    r.jobs.len() - 1
                });
                r.jobs[at].name = name.clone();
                places.push(at);
            }
        });
        let fast = expr::value(&strategy["fail-fast"], &scope).ok().is_none_or(|v| v.is_null() || expr::truthy(&v));
        let most = strategy["max-parallel"].as_u64().unwrap_or(256).clamp(1, 256) as usize;
        let slots = Arc::new(tokio::sync::Semaphore::new(most));
        let all = stop.child_token();
        let mut set = JoinSet::new();
        for (i, (matrix, place)) in made.into_iter().zip(places).enumerate() {
            let mut root = root.clone();
            root["matrix"] = matrix.into();
            root["strategy"] = json!({ "job-index": i, "job-total": total, "fail-fast": fast, "max-parallel": most });
            let (me, stop, slots) = (self.clone(), all.clone(), slots.clone());
            set.spawn(async move {
                let _slot = slots.acquire_owned().await;
                me.one(place, root, stop).await
            });
        }
        let mut sum = outcome("success");
        while let Some(o) = set.join_next().await {
            let o = o.unwrap_or_else(|_| outcome("failure"));
            if o.result == "failure" && !o.optional && fast {
                all.cancel();
            }
            for (k, v) in o.outputs.as_object().into_iter().flatten() {
                if !expr::text(v).is_empty() || sum.outputs[k].is_null() {
                    sum.outputs[k] = v.clone();
                }
            }
            let weight = |o: &Outcome| match (o.result, o.optional) {
                ("failure", false) => 3,
                ("cancelled", _) => 2,
                ("failure", true) => 1,
                _ => 0,
            };
            if weight(&o) > weight(&sum) {
                (sum.result, sum.optional) = (o.result, o.optional);
            }
        }
        sum
    }

    async fn one(&self, place: usize, root: Value, stop: CancellationToken) -> Outcome {
        let set = |change: &dyn Fn(&mut Job)| edit(&self.state, self.run.id, |r| change(&mut r.jobs[place]));
        let slot = tokio::select! {
            s = self.state.job_slots.acquire() => s,
            () = stop.cancelled() => {
                set(&|j| j.finish("cancelled"));
                return outcome("cancelled");
            }
        };
        let _slot = slot;
        let home = self.state.home.join("work").join(format!("{}-{place}", self.run.id));
        let mut work = Work {
            all: self,
            place,
            space: home.join(self.run.repo.to_ascii_lowercase()),
            temp: home.join("_temp"),
            root,
            env: Map::new(),
            path: vec![],
            windows: false,
            defaults: Value::Null,
            masks: Default::default(),
            tree: match Tree::new() {
                Ok(t) => Arc::new(t),
                Err(e) => return self.give_up(e),
            },
        };
        let (result, outputs, optional) = work.job(&stop).await;
        // Whatever is still running would keep its files open.
        work.tree.kill();
        let seen = outputs.clone();
        set(&|j| {
            j.outputs = seen.clone();
            j.optional = optional;
            j.finish(result);
        });
        for _ in 0..10 {
            match std::fs::remove_dir_all(&home) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => tokio::time::sleep(Duration::from_millis(200)).await,
                _ => break,
            }
        }
        Outcome { result, outputs, optional: optional && result == "failure" }
    }
}

/// Where a step's output goes.
struct Paper {
    file: Mutex<(std::fs::File, usize)>,
    notes: Mutex<Vec<Note>>,
    masks: Arc<Mutex<Vec<String>>>,
}

impl Paper {
    fn say(&self, line: &str) {
        let mut line = line.to_owned();
        for m in self.masks.lock().unwrap().iter() {
            line = line.replace(m.as_str(), "***");
        }
        let mut f = self.file.lock().unwrap();
        if f.1 > LOG_BYTES {
            return;
        }
        f.1 += line.len();
        if f.1 > LOG_BYTES {
            line = "GH Local Proxy: this step writes too much. The rest is left out.".into();
        }
        let at = time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap_or_default();
        let _ = writeln!(f.0, "{at} {line}");
    }

    /// A line from a program. Some are meant for the runner.
    fn hear(&self, line: &str) {
        let parts = line.trim_start().strip_prefix("::").and_then(|l| l.split_once("::"));
        let Some((head, message)) = parts else { return self.say(line) };
        let (name, rest) = head.split_once(' ').unwrap_or((head, ""));
        let clean = |s: &str| s.replace("%0D", "\r").replace("%0A", "\n").replace("%3A", ":").replace("%2C", ",").replace("%25", "%");
        let message = clean(message);
        match name {
            "add-mask" => {
                if !message.trim().is_empty() {
                    self.masks.lock().unwrap().push(message);
                }
            }
            "error" | "warning" | "notice" => {
                let find = |k: &str| rest.split(',').find_map(|p| p.trim().strip_prefix(k)?.strip_prefix('=')).map(clean);
                self.say(&format!("##[{name}]{message}"));
                let level = if name == "error" { "failure" } else { name };
                self.note(level, &message, find("file"), find("line").and_then(|l| l.parse().ok()));
            }
            "group" => self.say(&format!("##[group]{message}")),
            "endgroup" => self.say("##[endgroup]"),
            "debug" => {}
            _ => self.say(line),
        }
    }

    fn note(&self, level: &str, message: &str, path: Option<String>, line: Option<u64>) {
        let mut notes = self.notes.lock().unwrap();
        if notes.len() < 50 {
            let mut message = message.to_owned();
            for m in self.masks.lock().unwrap().iter() {
                message = message.replace(m.as_str(), "***");
            }
            notes.push(Note { level: level.into(), message, path: path.unwrap_or(".github".into()), line: line.unwrap_or(1) });
        }
    }
}

enum End {
    Exit(i32),
    Cancelled,
    TooLong,
}

/// What ended a step early, if anything.
enum Stop {
    Failed(String),
    Cancelled,
}

struct Work<'a> {
    all: &'a All,
    place: usize,
    /// The checkout.
    space: PathBuf,
    temp: PathBuf,
    root: Value,
    env: Map<String, Value>,
    path: Vec<String>,
    /// The job asked for Windows; otherwise bash is the usual shell.
    windows: bool,
    defaults: Value,
    masks: Arc<Mutex<Vec<String>>>,
    tree: Arc<Tree>,
}

/// Slashes that every shell takes.
fn slashes(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn os() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        _ => "Linux",
    }
}

/// Git brings its own bash. Another one on the path could be WSL's, which
/// lives in a different system.
fn bash() -> &'static str {
    static BASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASH.get_or_init(|| {
        let near = || {
            let exec = crate::forge::git(Path::new("."), &["--exec-path"]).ok()?;
            Path::new(&exec).ancestors().map(|a| a.join("bin/bash.exe")).find(|p| p.exists())
        };
        let own = if cfg!(windows) { near() } else { None };
        own.map_or("bash".into(), |p| p.to_string_lossy().into_owned())
    })
}

fn found(program: &str) -> bool {
    let exts: &[&str] = if cfg!(windows) { &[".exe"] } else { &[""] };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| exts.iter().any(|e| d.join(format!("{program}{e}")).is_file()))
}

impl Work<'_> {
    fn scope(&self, status: Status) -> Scope<'_> {
        Scope { root: &self.root, status, folder: Some(&self.space) }
    }

    fn step(&self, number: usize, change: impl FnOnce(&mut Step)) {
        edit(&self.all.state, self.all.run.id, |r| {
            if let Some(s) = r.jobs[self.place].steps.get_mut(number - 1) {
                change(s);
            }
        });
    }

    fn begin(&self, number: usize) -> Arc<Paper> {
        self.step(number, |s| (s.status, s.started) = ("in_progress".into(), now()));
        let path = log_file(&self.all.state.home, &self.all.run, self.place, number);
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        // Without a file the step can still run; its output is lost.
        let file = std::fs::File::create(&path).or_else(|_| std::fs::File::create(if cfg!(windows) { "NUL" } else { "/dev/null" }));
        Arc::new(Paper { file: Mutex::new((file.expect("nowhere to write"), 0)), notes: Default::default(), masks: self.masks.clone() })
    }

    fn end(&self, number: usize, paper: &Paper, conclusion: &str) {
        let notes = std::mem::take(&mut *paper.notes.lock().unwrap());
        edit(&self.all.state, self.all.run.id, |r| {
            let j = &mut r.jobs[self.place];
            j.notes.extend(notes);
            if let Some(s) = j.steps.get_mut(number - 1) {
                (s.status, s.conclusion, s.completed) = ("completed".into(), conclusion.into(), now());
            }
        });
    }

    async fn job(&mut self, stop: &CancellationToken) -> (&'static str, Value, bool) {
        let job = self.all.job().clone();
        let steps = job["steps"].as_array().cloned().unwrap_or_default();
        let mut listed = vec!["Set up job".to_owned()];
        listed.extend(steps.iter().map(|s| title(s, None)));
        listed.push("Complete job".into());
        let last = listed.len();
        edit(&self.all.state, self.all.run.id, |r| {
            let j = &mut r.jobs[self.place];
            (j.status, j.started) = ("in_progress".into(), now());
            j.steps = listed.iter().map(|n| Step { name: n.clone(), status: "pending".into(), ..Default::default() }).collect();
        });
        let paper = self.begin(1);
        let ready = self.set_up(&job, &paper);
        let optional = expr::value(&job["continue-on-error"], &self.scope(Status::Success)).is_ok_and(|v| expr::truthy(&v));
        if let Err(e) = ready {
            paper.hear(&format!("::error::{e}"));
            self.end(1, &paper, "failure");
            return ("failure", json!({}), optional);
        }
        self.end(1, &paper, "success");

        let minutes = |v: &Value, s: &Scope| expr::value(v, s).ok().and_then(|v| expr::text(&v).parse::<f64>().ok()).filter(|m| *m > 0.0);
        let most = minutes(&job["timeout-minutes"], &self.scope(Status::Success)).unwrap_or(360.0).min(1e5);
        let until = tokio::time::Instant::now() + Duration::from_secs_f64(most * 60.0);
        let mut status = Status::Success;
        for (i, step) in steps.iter().enumerate() {
            let number = i + 2;
            if stop.is_cancelled() && status != Status::Cancelled {
                status = Status::Cancelled;
            }
            self.root["job"] = json!({ "status": match status { Status::Success => "success", Status::Failure => "failure", _ => "cancelled" } });
            let env = self.step_env(step, status);
            self.root["env"] = env.clone().unwrap_or_default().into();
            let go = env.as_ref().map_err(String::clone).and_then(|_| expr::condition(step.get("if"), &self.scope(status)));
            let name = title(step, Some(&self.scope(status)));
            self.step(number, |s| s.name = name);
            if go == Ok(false) {
                self.step(number, |s| (s.status, s.conclusion) = ("completed".into(), "skipped".into()));
                self.remember(step, "skipped", "skipped", json!({}));
                continue;
            }
            let paper = self.begin(number);
            let limit = minutes(&step["timeout-minutes"], &self.scope(status)).map(|m| Duration::from_secs_f64(m.min(1e5) * 60.0));
            let mut end = until.min(tokio::time::Instant::now() + limit.unwrap_or(Duration::from_secs(86400 * 30)));
            // Steps that clean up after a stop get to run, but not for long.
            let late = CancellationToken::new();
            let stop = if status == Status::Cancelled {
                end = end.min(tokio::time::Instant::now() + Duration::from_secs(300));
                &late
            } else {
                stop
            };
            let done = match go {
                Err(e) => (Err(Stop::Failed(e)), json!({})),
                Ok(_) => self.act(step, number, &env.unwrap_or_default(), &paper, stop, end).await,
            };
            let (outcome, outputs) = done;
            let how = match &outcome {
                Ok(()) => "success",
                Err(Stop::Cancelled) => "cancelled",
                Err(Stop::Failed(e)) => {
                    paper.hear(&format!("::error::{}", e.replace('%', "%25").replace('\n', "%0A")));
                    "failure"
                }
            };
            let forgiven = how == "failure" && expr::value(&step["continue-on-error"], &self.scope(status)).is_ok_and(|v| expr::truthy(&v));
            let counts = if forgiven { "success" } else { how };
            self.remember(step, how, counts, outputs);
            self.end(number, &paper, counts);
            match counts {
                "failure" if status == Status::Success => status = Status::Failure,
                "cancelled" => status = Status::Cancelled,
                _ => {}
            }
        }
        let paper = self.begin(last);
        let mut outputs = json!({});
        for (k, v) in job["outputs"].as_object().into_iter().flatten() {
            match expr::value(v, &self.scope(status)) {
                Ok(v) => outputs[k] = expr::text(&v).into(),
                Err(e) => paper.hear(&format!("::warning::{e}")),
            }
        }
        paper.say("Cleaning up. Programs that are still running are ended.");
        self.end(last, &paper, "success");
        let result = match status {
            Status::Success => "success",
            Status::Failure => "failure",
            _ => "cancelled",
        };
        (result, outputs, optional)
    }

    fn set_up(&mut self, job: &Value, paper: &Paper) -> Result<(), String> {
        let make = |p: &Path| std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()));
        make(&self.space)?;
        make(&self.temp)?;
        let run = self.all.run.clone();
        std::fs::write(self.temp.join("event.json"), run.payload.to_string()).map_err(|e| e.to_string())?;
        let wants = expr::value(&job["runs-on"], &self.scope(Status::Success))?;
        let wants = match &wants {
            Value::Array(a) => a.iter().map(expr::text).collect::<Vec<_>>().join(", "),
            v => expr::text(v),
        };
        self.windows = cfg!(windows) && wants.to_lowercase().contains("windows");
        self.defaults = job["defaults"]["run"].clone();
        self.root["steps"] = json!({});
        self.root["job"] = json!({ "status": "success" });
        self.root["runner"] = json!({
            "os": os(), "arch": if cfg!(target_arch = "aarch64") { "ARM64" } else { "X64" }, "name": "This PC", "environment": "self-hosted",
            "temp": slashes(&self.temp), "tool_cache": slashes(&self.temp), "debug": "",
        });
        self.root["github"]["workspace"] = slashes(&self.space).into();
        self.root["github"]["job"] = self.all.key.as_str().into();
        self.root["github"]["event_path"] = slashes(&self.temp.join("event.json")).into();
        paper.say(&format!("GH Local Proxy runs this job on this PC ({}), with your user rights.", os()));
        if !wants.is_empty() && !wants.to_lowercase().contains("self-hosted") {
            paper.say(&format!("The workflow asks for: {wants}"));
        }
        let secret = |s: &str| s.contains("secrets.") && s.replace("secrets.GITHUB_TOKEN", "").contains("secrets.");
        if secret(&job.to_string()) || secret(&self.all.flow.doc["env"].to_string()) {
            paper.hear("::warning::Local repositories have no secrets, so they are empty here.");
        }
        for env in [&self.all.flow.doc["env"], &job["env"]] {
            self.root["env"] = self.env.clone().into();
            let new = expr::value(env, &self.scope(Status::Success))?;
            self.env.extend(new.as_object().cloned().unwrap_or_default().into_iter().map(|(k, v)| (k, expr::text(&v).into())));
        }
        self.root["env"] = self.env.clone().into();
        Ok(())
    }

    fn step_env(&self, step: &Value, status: Status) -> Result<Map<String, Value>, String> {
        let mut root = self.root.clone();
        root["env"] = self.env.clone().into();
        let new = expr::value(&step["env"], &Scope { root: &root, status, folder: Some(&self.space) })?;
        let mut env = self.env.clone();
        env.extend(new.as_object().cloned().unwrap_or_default().into_iter().map(|(k, v)| (k, expr::text(&v).into())));
        Ok(env)
    }

    fn remember(&mut self, step: &Value, outcome: &str, conclusion: &str, outputs: Value) {
        if let Some(id) = step["id"].as_str() {
            self.root["steps"][id] = json!({ "outcome": outcome, "conclusion": conclusion, "outputs": outputs });
        }
    }

    async fn act(
        &mut self,
        step: &Value,
        number: usize,
        env: &Map<String, Value>,
        paper: &Arc<Paper>,
        stop: &CancellationToken,
        until: tokio::time::Instant,
    ) -> (Result<(), Stop>, Value) {
        let failed = |e: String| (Err(Stop::Failed(e)), json!({}));
        let there = Limits { stop, until };
        if let Some(name) = step["uses"].as_str() {
            let with = match expr::value(&step["with"], &self.scope(Status::Success)) {
                Ok(w) => w,
                Err(e) => return failed(e),
            };
            return match self.built_in(name, &with, env, paper, &there).await {
                Ok(outputs) => (Ok(()), outputs),
                Err(e) => (Err(e), json!({})),
            };
        }
        let fill = |v: &Value| match v.is_null() {
            true => Ok(None),
            false => expr::fill(&expr::text(v), &self.scope(Status::Success)).map(Some),
        };
        let flow_defaults = &self.all.flow.doc["defaults"]["run"];
        let pick = |k: &str| [&step[k], &self.defaults[k], &flow_defaults[k]].into_iter().find(|v| !v.is_null()).unwrap_or(&Value::Null);
        let (script, shell, dir) = match (fill(&step["run"]), fill(pick("shell")), fill(pick("working-directory"))) {
            (Ok(r), Ok(s), Ok(d)) => (r.unwrap_or_default(), s, d),
            (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return failed(e),
        };
        let dir = self.space.join(dir.unwrap_or_default());
        if !dir.is_dir() {
            return failed(format!("The folder {} does not exist. Is 'actions/checkout' missing?", slashes(&dir)));
        }
        let mut cmd = match self.shell(shell.as_deref(), &script, number) {
            Ok(c) => c,
            Err(e) => return failed(e),
        };
        paper.say(&format!("##[group]Run {}", script.lines().next().unwrap_or("")));
        script.lines().for_each(|l| paper.say(l));
        paper.say("##[endgroup]");
        let files = match self.surround(&mut cmd, number, env) {
            Ok(f) => f,
            Err(e) => return failed(e),
        };
        cmd.current_dir(&dir);
        let end = self.start(cmd, paper, &there).await;
        let said = self.hear_files(&files);
        let outputs = said.as_ref().cloned().unwrap_or_default();
        let result = match (end, said) {
            (Err(e), _) => Err(Stop::Failed(e)),
            (Ok(End::Cancelled), _) => {
                paper.say("Stopped.");
                Err(Stop::Cancelled)
            }
            (Ok(End::TooLong), _) => Err(Stop::Failed("The step took longer than it may.".into())),
            (Ok(End::Exit(0)), Err(e)) => Err(Stop::Failed(e)),
            (Ok(End::Exit(0)), Ok(_)) => Ok(()),
            (Ok(End::Exit(n)), _) => Err(Stop::Failed(format!("Process completed with exit code {n}."))),
        };
        (result, if outputs.is_object() { outputs } else { json!({}) })
    }

    /// The same command lines that GitHub documents for each shell.
    fn shell(&self, shell: Option<&str>, script: &str, number: usize) -> Result<Command, String> {
        let shell = shell.unwrap_or(if self.windows { "pwsh" } else { "" });
        let write = |ext: &str, text: String| {
            let path = self.temp.join(format!("step-{number}{ext}"));
            std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok::<_, String>(slashes(&path))
        };
        let unix = || script.replace("\r\n", "\n") + "\n";
        let with = |program: &str, args: &[&str]| {
            let mut c = Command::new(program);
            c.args(args);
            c
        };
        Ok(match shell {
            "" => with(bash(), &["-e", &write(".sh", unix())?]),
            "bash" => with(bash(), &["--noprofile", "--norc", "-eo", "pipefail", &write(".sh", unix())?]),
            "sh" => with(bash(), &["--posix", "-e", &write(".sh", unix())?]),
            "pwsh" | "powershell" => {
                // Without the newer one, the one in Windows does. It needs the
                // mark at the start to read the file as UTF-8.
                let program = if shell == "pwsh" && found("pwsh") { "pwsh" } else { "powershell" };
                let head = "$ErrorActionPreference = 'stop'\n[Console]::OutputEncoding = [Text.Encoding]::UTF8";
                let tail = "if ((Test-Path -LiteralPath variable:\\LASTEXITCODE)) { exit $LASTEXITCODE }";
                let file = write(".ps1", format!("\u{feff}{head}\n{script}\n{tail}\n"))?;
                let call = format!(". '{}'", file.replace('\'', "''"));
                with(program, &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &call])
            }
            #[cfg(windows)]
            "cmd" => {
                let file = write(".cmd", format!("@echo off\r\n{}\r\n", script.replace("\r\n", "\n").replace('\n', "\r\n")))?;
                let mut c = Command::new("cmd");
                c.raw_arg(format!("/D /E:ON /V:OFF /S /C \"CALL \"{}\"\"", file.replace('/', "\\")));
                c
            }
            "python" => with("python", &[&write(".py", unix())?]),
            custom if custom.contains("{0}") => {
                let file = write("", unix())?;
                let words: Vec<String> = custom.split_whitespace().map(|w| w.replace("{0}", &file)).collect();
                let mut c = Command::new(if words[0] == "bash" { bash() } else { &words[0] });
                c.args(&words[1..]);
                c
            }
            other => return Err(format!("The shell '{other}' is not known here.")),
        })
    }

    /// Environment, and the files a step can write to.
    fn surround(&self, cmd: &mut Command, number: usize, env: &Map<String, Value>) -> Result<[PathBuf; 3], String> {
        let g = &self.root["github"];
        let same = [
            "ref", "ref_name", "ref_type", "sha", "event_name", "repository", "repository_owner", "actor", "triggering_actor", "run_id",
            "run_number", "run_attempt", "workflow", "workflow_ref", "workflow_sha", "head_ref", "base_ref", "server_url", "api_url",
            "graphql_url", "workspace", "job", "event_path",
        ];
        for k in same {
            cmd.env(format!("GITHUB_{}", k.to_uppercase()), expr::text(&g[k]));
        }
        cmd.env("CI", "true").env("GITHUB_ACTIONS", "true").env("RUNNER_OS", os()).env("RUNNER_NAME", "This PC");
        cmd.env("RUNNER_ENVIRONMENT", "self-hosted").env("RUNNER_ARCH", expr::text(&self.root["runner"]["arch"]));
        cmd.env("RUNNER_TEMP", slashes(&self.temp)).env("RUNNER_TOOL_CACHE", slashes(&self.temp));
        // gh would otherwise act on GitHub as the person who is signed in.
        cmd.env("GH_TOKEN", self.all.run.token()).env("GH_REPO", format!("{LOCAL_OWNER}/{}", self.all.run.repo)).env("GH_PROMPT_DISABLED", "1");
        // Marks pushes to local repositories, so that they start nothing.
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.http://github.com/{LOCAL_OWNER}/.extraHeader"))
            .env("GIT_CONFIG_VALUE_0", format!("X-Glp-Run: {}", self.all.run.id))
            .env("GIT_TERMINAL_PROMPT", "0");
        for k in ["GH_LOCAL_PROXY_CONTROL_PORT", "GH_LOCAL_PROXY_UPSTREAM", "GH_LOCAL_PROXY_HOME"] {
            cmd.env_remove(k);
        }
        let file = |what: &str| {
            let p = self.temp.join(format!("{what}-{number}"));
            std::fs::write(&p, "").map(|()| p).map_err(|e| e.to_string())
        };
        let files = [file("env")?, file("output")?, file("path")?];
        for (name, p) in ["GITHUB_ENV", "GITHUB_OUTPUT", "GITHUB_PATH"].iter().zip(&files) {
            cmd.env(name, slashes(p));
        }
        cmd.env("GITHUB_STEP_SUMMARY", slashes(&file("summary")?));
        if !self.path.is_empty() {
            let old = std::env::var_os("PATH").unwrap_or_default();
            let all = self.path.iter().rev().map(PathBuf::from).chain(std::env::split_paths(&old));
            cmd.env("PATH", std::env::join_paths(all).map_err(|e| e.to_string())?);
        }
        for (k, v) in env.iter().filter(|(k, _)| !k.is_empty() && !k.contains(['=', '\0'])) {
            cmd.env(k, expr::text(v).replace('\0', ""));
        }
        Ok(files)
    }

    /// Takes in what a step left in `GITHUB_ENV` and the others.
    fn hear_files(&mut self, [env, output, path]: &[PathBuf; 3]) -> Result<Value, String> {
        // Windows PowerShell writes UTF-16 when told to append.
        let read = |p: &Path| {
            let raw = std::fs::read(p).unwrap_or_default();
            match raw.strip_prefix(&[0xff, 0xfe]) {
                Some(r) => String::from_utf16_lossy(&r.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
                None => String::from_utf8_lossy(&raw).trim_start_matches('\u{feff}').to_owned(),
            }
        };
        self.path.extend(read(path).lines().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()));
        for (k, v) in pairs(&read(env))? {
            self.env.insert(k, v.into());
        }
        Ok(pairs(&read(output))?.into_iter().map(|(k, v)| (k, Value::from(v))).collect::<Map<_, _>>().into())
    }

    async fn start(&self, mut cmd: Command, paper: &Arc<Paper>, limits: &Limits<'_>) -> Result<End, String> {
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000 | 0x4000); // no console window, and other programs go first
        #[cfg(unix)]
        cmd.process_group(0);
        // One pipe for both, so that lines keep their order.
        let (from, to) = std::io::pipe().map_err(|e| e.to_string())?;
        cmd.stdin(std::process::Stdio::null()).stdout(to.try_clone().map_err(|e| e.to_string())?).stderr(to);
        let name = cmd.as_std().get_program().to_string_lossy().into_owned();
        let mut child = cmd.spawn().map_err(|e| format!("Could not run {name}: {e}"))?;
        self.tree.add(&child);
        drop(cmd);
        let (tell, all_read) = tokio::sync::oneshot::channel();
        let p = paper.clone();
        std::thread::spawn(move || {
            let (mut from, mut line) = (BufReader::new(from), Vec::new());
            while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                p.hear(String::from_utf8_lossy(&line).trim_end_matches(['\n', '\r']));
                line.clear();
            }
            let _ = tell.send(());
        });
        let end = tokio::select! {
            s = child.wait() => End::Exit(s.map_err(|e| e.to_string())?.code().unwrap_or(1)),
            () = limits.stop.cancelled() => End::Cancelled,
            () = tokio::time::sleep_until(limits.until) => End::TooLong,
        };
        if !matches!(end, End::Exit(_)) {
            self.tree.kill();
            let _ = child.kill().await;
        }
        // A server left running for later steps keeps the pipe open.
        let _ = tokio::time::timeout(Duration::from_secs(2), all_read).await;
        Ok(end)
    }

    async fn built_in(&mut self, uses: &str, with: &Value, env: &Map<String, Value>, paper: &Arc<Paper>, limits: &Limits<'_>) -> Result<Value, Stop> {
        let fail = Stop::Failed;
        let name = uses.split('@').next().unwrap_or("").to_ascii_lowercase();
        let get = |k: &str| expr::text(&with[k]);
        paper.say(&format!("Run {uses}"));
        // Program to ask for its version, and the setting that names one.
        let tool = match name.as_str() {
            "actions/checkout" => return self.checkout(with, env, paper, limits).await,
            "actions/upload-artifact" => return self.upload(with, paper).map_err(fail),
            "actions/download-artifact" => return self.download(with, paper).map_err(fail),
            "actions/cache" | "actions/cache/restore" | "actions/cache/save" | "swatinem/rust-cache" => {
                paper.say("Nothing is cached here. Tools use their own caches on this PC.");
                return Ok(json!({ "cache-hit": "" }));
            }
            "actions/setup-node" => ("node --version", "node-version"),
            "actions/setup-python" => ("python --version", "python-version"),
            "actions/setup-go" => ("go version", "go-version"),
            "actions/setup-java" => ("java -version", "java-version"),
            "actions/setup-dotnet" => ("dotnet --version", "dotnet-version"),
            "oven-sh/setup-bun" => ("bun --version", "bun-version"),
            "pnpm/action-setup" => ("pnpm --version", "version"),
            "denoland/setup-deno" => ("deno --version", "deno-version"),
            "astral-sh/setup-uv" => ("uv --version", "version"),
            "dtolnay/rust-toolchain" | "actions-rust-lang/setup-rust-toolchain" => ("rustc --version", "toolchain"),
            _ => {
                let text = "GH Local Proxy cannot run this action. It knows actions/checkout, artifacts, caches (ignored) and common setup actions. Use 'run:' for the rest.";
                return Err(fail(format!("{uses}: {text}")));
            }
        };
        let mut cmd = Command::new(bash());
        cmd.args(["-c", &format!("{} 2>&1", tool.0)]);
        self.surround(&mut cmd, 0, env).map_err(fail)?;
        cmd.kill_on_drop(true).stdin(std::process::Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let out = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await;
        let out = out.map_err(|_| fail(format!("{} does not answer.", tool.0)))?.map_err(|e| fail(e.to_string()))?;
        let program = tool.0.split(' ').next().unwrap();
        if !out.status.success() {
            return Err(fail(format!("{program} is not installed on this PC. GH Local Proxy uses what is there and installs nothing.")));
        }
        let version = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").trim().to_owned();
        paper.say(&format!("Using what is installed on this PC: {version}"));
        let wanted = get(tool.1);
        if !fits_version(&wanted, &version) {
            paper.hear(&format!("::warning::The workflow asks for {program} {wanted}. This PC has {version}, which is used instead."));
        }
        Ok(json!({}))
    }

    async fn checkout(&mut self, with: &Value, env: &Map<String, Value>, paper: &Arc<Paper>, limits: &Limits<'_>) -> Result<Value, Stop> {
        let run = self.all.run.clone();
        let get = |k: &str| expr::text(&with[k]);
        let other = get("repository");
        if !other.is_empty() && !other.eq_ignore_ascii_case(&format!("{LOCAL_OWNER}/{}", run.repo)) {
            return Err(Stop::Failed(format!("Only the repository itself can be checked out here, not {other}.")));
        }
        let dest = self.space.join(get("path"));
        let bare = slashes(&crate::local::dir(&self.all.state.home, &run.repo));
        let there = slashes(&dest);
        let wanted = get("ref");
        let git = async |args: &[&str]| {
            let mut c = Command::new("git");
            c.args(args);
            self.surround(&mut c, 0, env).map_err(Stop::Failed)?;
            c.current_dir(&self.space);
            match self.start(c, paper, limits).await.map_err(Stop::Failed)? {
                End::Exit(n) => Ok(n == 0),
                End::Cancelled => Err(Stop::Cancelled),
                End::TooLong => Err(Stop::Failed("Checking out took too long.".into())),
            }
        };
        let must = async |args: &[&str]| match git(args).await? {
            true => Ok(()),
            false => Err(Stop::Failed(format!("git {} failed.", args.join(" ")))),
        };
        must(&["init", "-q", &there]).await?;
        let url = format!("https://github.com/{LOCAL_OWNER}/{}.git", run.repo);
        // Fails when this is the second checkout in the same place.
        if !dest.join(".git/refs/remotes/origin").exists() {
            must(&["-C", &there, "remote", "add", "origin", &url]).await?;
        }
        if !self.windows {
            // Scripts for bash do not work with Windows line ends.
            must(&["-C", &there, "config", "core.autocrlf", "false"]).await?;
        }
        let fetch = ["-C", &there, "fetch", "-q", "--tags", "--force", &bare, "+refs/heads/*:refs/remotes/origin/*"];
        must(&fetch).await?;
        let branch = run.git_ref.strip_prefix("refs/heads/");
        let quiet = ["-C", &there, "-c", "advice.detachedHead=false", "checkout", "-q", "--force"];
        let to = |more: &[&str]| [&quiet[..], more].concat().iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let last = if wanted.is_empty() {
            must(&["-C", &there, "fetch", "-q", &bare, &run.sha]).await?;
            match branch {
                Some(b) => to(&["-B", b, &run.sha]),
                None => to(&["--detach", &run.sha]),
            }
        } else {
            let short = wanted.trim_start_matches("refs/heads/");
            let known = crate::forge::git(&dest, &["rev-parse", "-q", "--verify", &format!("refs/remotes/origin/{short}")]).is_ok();
            if known {
                to(&["-B", short, &format!("origin/{short}")])
            } else {
                must(&["-C", &there, "fetch", "-q", &bare, &wanted]).await?;
                to(&["--detach", "FETCH_HEAD"])
            }
        };
        must(&last.iter().map(String::as_str).collect::<Vec<_>>()).await?;
        let on = if wanted.is_empty() { branch } else { None };
        if let Some(b) = on {
            git(&["-C", &there, "config", &format!("branch.{b}.remote"), "origin"]).await?;
            git(&["-C", &there, "config", &format!("branch.{b}.merge"), &format!("refs/heads/{b}")]).await?;
        }
        must(&["-C", &there, "log", "-1", "--format=Checked out %h %s"]).await?;
        if !matches!(get("submodules").as_str(), "" | "false") {
            paper.hear("::warning::Submodules are not fetched here.");
        }
        let sha = crate::forge::git(&dest, &["rev-parse", "HEAD"]).unwrap_or_default();
        Ok(json!({ "commit": sha, "ref": if wanted.is_empty() { run.git_ref.clone() } else { wanted } }))
    }

    fn artifacts(&self) -> PathBuf {
        folder(&self.all.state.home, self.all.run.id).join("artifacts")
    }

    fn upload(&self, with: &Value, paper: &Paper) -> Result<Value, String> {
        let get = |k: &str, or: &str| Some(expr::text(&with[k])).filter(|v| !v.is_empty()).unwrap_or(or.into());
        let name = get("name", "artifact");
        if name.contains(['/', '\\', ':', '"', '<', '>', '|', '*', '?']) || name.trim_matches('.').is_empty() {
            return Err(format!("'{name}' cannot be used as a name."));
        }
        let hidden = get("include-hidden-files", "false") == "true";
        let root = slashes(&self.space);
        let mut patterns: Vec<String> = Vec::new();
        for p in get("path", "").lines().map(str::trim).filter(|p| !p.is_empty()) {
            let (not, p) = p.strip_prefix('!').map_or(("", p), |p| ("!", p));
            let p = p.replace('\\', "/");
            let p = p.strip_prefix(&root).unwrap_or(&p).trim_start_matches("./").trim_matches('/').to_owned();
            if p.split('/').any(|s| s == "..") || Path::new(&p).is_absolute() || p.contains(':') {
                return Err(format!("'{p}' is outside of the workspace."));
            }
            let p = if p == "." { String::new() } else { p };
            patterns.push(match self.space.join(&p).is_dir() {
                true => format!("{not}{p}{}**", if p.is_empty() { "" } else { "/" }),
                false => format!("{not}{p}"),
            });
        }
        let hit = |n: &str| patterns.iter().fold(false, |hit, p| match p.strip_prefix('!') {
            Some(p) => hit && !flow::fits(p, n),
            None => hit || flow::fits(p, n),
        });
        let mut files = flow::walk(&self.space);
        files.retain(|(n, _)| hit(n) && (hidden || !n.split('/').any(|s| s.starts_with('.'))));
        if files.is_empty() {
            let text = "No files were found with the provided path.";
            return match get("if-no-files-found", "warn").as_str() {
                "error" => Err(text.into()),
                "ignore" => Ok(json!({})),
                _ => {
                    paper.hear(&format!("::warning::{text}"));
                    Ok(json!({}))
                }
            };
        }
        // Names start where the patterns begin to differ.
        let fixed = |p: &String| {
            let parts: Vec<&str> = p.split('/').collect();
            let end = parts.iter().position(|s| s.contains(['*', '?', '['])).unwrap_or(parts.len() - 1);
            parts[..end].iter().map(|s| s.to_string()).collect::<Vec<_>>()
        };
        let mut base: Option<Vec<String>> = None;
        for p in patterns.iter().filter(|p| !p.starts_with('!')) {
            let f = fixed(p);
            base = Some(match base {
                Some(b) => b.iter().zip(&f).take_while(|(a, b)| a == b).map(|(a, _)| a.clone()).collect(),
                None => f,
            });
        }
        let cut = base.filter(|b| !b.is_empty()).map_or(0, |b| b.join("/").len() + 1);
        let size: u64 = files.iter().filter_map(|(_, p)| p.metadata().ok()).map(|m| m.len()).sum();
        if size > ARTIFACT_BYTES {
            return Err("Artifacts can be 1 GB at most here.".into());
        }
        let to = self.artifacts().join(&name);
        if to.exists() {
            return Err(format!("There already is an artifact named '{name}' in this run."));
        }
        for (n, from) in &files {
            let to = to.join(&n[cut..]);
            std::fs::create_dir_all(to.parent().unwrap()).and_then(|()| std::fs::copy(from, &to)).map_err(|e| format!("{n}: {e}"))?;
        }
        paper.say(&format!("Kept {} file(s) as '{name}'. Get them with: gh run download {} -n {name}", files.len(), self.all.run.id));
        edit(&self.all.state, self.all.run.id, |r| r.artifacts.push(Artifact { name, size, created: now() }));
        Ok(json!({}))
    }

    fn download(&self, with: &Value, paper: &Paper) -> Result<Value, String> {
        let get = |k: &str| expr::text(&with[k]);
        let dest = self.space.join(get("path"));
        let (name, pattern) = (get("name"), get("pattern"));
        let all = std::fs::read_dir(self.artifacts()).into_iter().flatten().flatten();
        let mut names: Vec<String> = all.map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names.retain(|n| if name.is_empty() { pattern.is_empty() || flow::fits(&pattern, n) } else { *n == name });
        if names.is_empty() && !name.is_empty() {
            return Err(format!("There is no artifact named '{name}' in this run."));
        }
        for n in names {
            // Alone it goes straight in, otherwise each gets a folder.
            let to = if !name.is_empty() || get("merge-multiple") == "true" { dest.clone() } else { dest.join(&n) };
            for (file, from) in flow::walk(&self.artifacts().join(&n)) {
                let to = to.join(&file);
                std::fs::create_dir_all(to.parent().unwrap()).and_then(|()| std::fs::copy(from, &to)).map_err(|e| format!("{file}: {e}"))?;
            }
            paper.say(&format!("Took '{n}' to {}", slashes(&to)));
        }
        Ok(json!({ "download-path": slashes(&dest) }))
    }
}

struct Limits<'a> {
    stop: &'a CancellationToken,
    until: tokio::time::Instant,
}

fn title(step: &Value, scope: Option<&Scope>) -> String {
    let raw = match (step["name"].as_str(), step["uses"].as_str()) {
        (Some(n), _) => n.to_owned(),
        (_, Some(u)) => format!("Run {u}"),
        _ => format!("Run {}", expr::text(&step["run"]).trim().lines().next().unwrap_or("")),
    };
    scope.and_then(|s| expr::fill(&raw, s).ok()).unwrap_or(raw)
}

/// `name=value`, or `name<<END` with lines up to END.
fn pairs(text: &str) -> Result<Vec<(String, String)>, String> {
    let (mut out, mut lines) = (Vec::new(), text.lines());
    while let Some(line) = lines.next() {
        let (eq, long) = (line.find('='), line.find("<<"));
        if line.trim().is_empty() {
        } else if let Some(i) = long.filter(|l| eq.is_none_or(|e| *l < e)) {
            let (end, mut all) = (line[i + 2..].trim(), Vec::new());
            loop {
                match lines.next() {
                    Some(l) if l == end => break,
                    Some(l) => all.push(l),
                    None => return Err(format!("The value of '{}' has no end; '{end}' is missing.", &line[..i])),
                }
            }
            out.push((line[..i].trim().to_owned(), all.join("\n")));
        } else if let Some(i) = eq {
            out.push((line[..i].trim().to_owned(), line[i + 1..].to_owned()));
        } else {
            return Err(format!("Cannot read '{line}'. It should be name=value."));
        }
    }
    Ok(out)
}

/// Whether a version such as `20.x` or `^3.11` is what `v20.1.0` says.
fn fits_version(wanted: &str, has: &str) -> bool {
    let numbers = |s: &str| {
        let s = &s[s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len())..];
        let end = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
        s[..end].split('.').filter(|p| !p.is_empty()).map(str::to_owned).collect::<Vec<_>>()
    };
    let (w, h) = (numbers(wanted), numbers(has));
    if wanted.contains(['>', '<', '*', '|', '\n']) || wanted.starts_with("lts") {
        return true;
    }
    let count = if wanted.starts_with(['^', '~']) { 1 } else { w.len() };
    w.iter().take(count).zip(&h).all(|(a, b)| a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_that_steps_leave() {
        let all = pairs("a=1\nb=x=y\r\nlong<<END\none\n\ntwo=2\nEND\nurl=http://x/<<y\n").unwrap();
        let want = [("a", "1"), ("b", "x=y"), ("long", "one\n\ntwo=2"), ("url", "http://x/<<y")];
        assert_eq!(all, want.map(|(k, v)| (k.to_owned(), v.to_owned())));
        assert!(pairs("a<<END\nx").is_err() && pairs("oops").is_err());
    }

    #[test]
    fn versions() {
        for (w, h, ok) in [("20", "v20.1.0", true), ("20.x", "v24.1", false), ("", "v1", true), ("lts/*", "v24", true), ("stable", "rustc 1.100.0", true), ("^3.9", "Python 3.14.1", true), ("3.11", "Python 3.14.1", false)] {
            assert_eq!(fits_version(w, h), ok, "{w} {h}");
        }
    }
}
