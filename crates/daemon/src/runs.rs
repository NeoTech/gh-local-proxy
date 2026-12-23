//! Workflow runs of local repositories: what starts them, and their record.
//! `runner.rs` does the work.

use crate::api::Api;
use crate::flow::{self, Flow, Happened};
use crate::forge::{Forge, Item, Repo, Res, git, invalid, me};
use crate::state::State;
use glp_core::{LOCAL_OWNER, LocalRun, now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What workflows get as their GitHub token. It opens nothing on GitHub, and
/// tells the daemon that a change comes from a workflow.
pub const TOKEN: &str = "gh-local-proxy-run";
/// Kept per repository.
const KEEP: usize = 50;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub started: f64,
    pub completed: f64,
}

/// A `::warning::` and the like.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Note {
    pub level: String,
    pub message: String,
    pub path: String,
    pub line: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    pub key: String,
    pub name: String,
    /// `queued`, `in_progress` or `completed`.
    pub status: String,
    pub conclusion: String,
    pub started: f64,
    pub completed: f64,
    pub steps: Vec<Step>,
    pub notes: Vec<Note>,
    pub outputs: Value,
    /// Its failure does not count.
    pub optional: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Artifact {
    pub name: String,
    pub size: u64,
    pub created: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub id: u64,
    pub repo: String,
    pub number: u64,
    pub attempt: u64,
    pub workflow: String,
    pub path: String,
    /// The workflow file as it was.
    pub source: String,
    pub event: String,
    /// `github.event`.
    pub payload: Value,
    pub inputs: Value,
    pub git_ref: String,
    pub branch: String,
    /// What is checked out. For pull requests the test merge.
    pub sha: String,
    pub head_sha: String,
    /// Branch names of a pull request.
    pub base: String,
    pub head: String,
    pub title: String,
    pub status: String,
    pub conclusion: String,
    pub created: f64,
    pub started: f64,
    pub updated: f64,
    pub jobs: Vec<Job>,
    pub artifacts: Vec<Artifact>,
    /// `concurrency:` group.
    pub group: String,
    pub replaces: bool,
}

impl Run {
    pub fn job_id(&self, index: usize) -> u64 {
        self.id * 1000 + index as u64
    }

    pub fn done(&self) -> bool {
        self.status == "completed"
    }

    pub fn finish(&mut self, conclusion: &str) {
        (self.status, self.conclusion) = ("completed".into(), conclusion.into());
        for j in self.jobs.iter_mut().filter(|j| j.status != "completed") {
            j.finish(conclusion);
        }
    }

    /// The `github` context.
    pub fn github(&self) -> Value {
        let repo = format!("{LOCAL_OWNER}/{}", self.repo);
        let tag = self.git_ref.starts_with("refs/tags/");
        let short = self.git_ref.trim_start_matches("refs/heads/").trim_start_matches("refs/tags/").trim_start_matches("refs/");
        json!({
            "ref": self.git_ref, "ref_name": short, "ref_type": if tag { "tag" } else { "branch" }, "ref_protected": false, "sha": self.sha,
            "event_name": self.event, "event": self.payload, "repository": repo, "repository_owner": LOCAL_OWNER,
            "repositoryUrl": format!("git://github.com/{repo}.git"), "actor": me(), "triggering_actor": me(), "run_id": self.id.to_string(),
            "run_number": self.number.to_string(), "run_attempt": self.attempt.to_string(), "workflow": self.workflow,
            "workflow_ref": format!("{repo}/{}@{}", self.path, self.git_ref), "workflow_sha": self.sha, "head_ref": self.head,
            "base_ref": self.base, "server_url": "https://github.com", "api_url": "https://api.github.com",
            "graphql_url": "https://api.github.com/graphql", "token": TOKEN, "secret_source": "None",
        })
    }

    /// The contexts that are the same for the whole run.
    pub fn root(&self) -> Value {
        json!({ "github": self.github(), "inputs": self.inputs, "vars": {}, "secrets": { "GITHUB_TOKEN": TOKEN } })
    }
}

impl Job {
    pub fn finish(&mut self, conclusion: &str) {
        (self.status, self.conclusion, self.completed) = ("completed".into(), conclusion.into(), now());
        if self.started == 0.0 {
            self.started = self.completed;
        }
        for s in self.steps.iter_mut().filter(|s| s.status != "completed") {
            (s.status, s.conclusion) = ("completed".into(), if conclusion == "success" { "skipped" } else { conclusion }.into());
        }
    }
}

/// Logs and artifacts of a run.
pub fn folder(home: &Path, id: u64) -> PathBuf {
    home.join("runs").join(id.to_string())
}

pub fn log_file(home: &Path, run: &Run, job: usize, step: usize) -> PathBuf {
    folder(home, run.id).join(format!("log-{}-{job}-{step}.txt", run.attempt))
}

/// Something that happened to a pull request.
pub struct Event {
    pub repo: String,
    pub number: u64,
    pub action: &'static str,
}

pub struct Moved {
    pub name: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Workflow files at a commit.
pub fn files(dir: &Path, at: &str) -> Vec<(String, String)> {
    let list = git(dir, &["ls-tree", "--name-only", at, ".github/workflows/"]).unwrap_or_default();
    let yaml = list.lines().filter(|l| l.ends_with(".yml") || l.ends_with(".yaml"));
    yaml.filter_map(|p| Some((p.to_owned(), git(dir, &["cat-file", "blob", &format!("{at}:{p}")]).ok()?))).collect()
}

fn api(forge: &Forge) -> Api<'_> {
    Api { forge, make: &|_| Err("not here".into()), names: vec![], touched: vec![], launch: vec![], cancel: vec![] }
}

fn skips(dir: &Path, sha: &str) -> bool {
    let said = git(dir, &["show", "-s", "--format=%B", sha]).unwrap_or_default().to_lowercase();
    ["[skip ci]", "[ci skip]", "[no ci]", "[skip actions]", "[actions skip]"].iter().any(|w| said.contains(w))
}

/// Makes a run for every workflow that wants what happened.
pub fn plan(forge: &Forge, repo: &Repo, moved: &[Moved], events: &[Event]) -> Vec<u64> {
    let dir = forge.dir(&repo.name);
    let mut made = Vec::new();
    let mut each = |at: &str, happened: Happened, base: Run| {
        for (path, source) in files(&dir, at) {
            if repo.stopped.contains(&path) {
                continue;
            }
            let run = Run { path: path.clone(), source: source.clone(), ..base.clone() };
            let run = match flow::read(&path, &source) {
                Ok(f) if f.wants(&happened) => new(forge, repo, run, &f),
                Ok(_) => continue,
                // A pull request would only say the same thing again.
                Err(e) if happened.event == "push" => broken(forge, repo, run, &e),
                Err(_) => continue,
            };
            made.extend(run.ok());
        }
    };
    let rest = api(forge).rest_repo(repo);
    let default = git(&dir, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
    for m in moved {
        let Some(after) = &m.after else { continue };
        // A tag can be an object of its own.
        let Ok(sha) = git(&dir, &["rev-parse", &format!("{after}^{{commit}}")]) else { continue };
        if skips(&dir, &sha) {
            continue;
        }
        let tag = m.name.starts_with("refs/tags/");
        let short = m.name.trim_start_matches("refs/heads/").trim_start_matches("refs/tags/").to_owned();
        let from = m.before.clone().or_else(|| git(&dir, &["merge-base", &default, &sha]).ok().filter(|b| *b != sha));
        // The first push of all has everything in it.
        let changed = match &from {
            Some(f) => git(&dir, &["-c", "core.quotePath=false", "diff", "--name-only", f, &sha]),
            None => git(&dir, &["-c", "core.quotePath=false", "ls-tree", "-r", "--name-only", &sha]),
        };
        let zero = "0".repeat(40);
        let forced = m.before.as_ref().is_some_and(|b| git(&dir, &["merge-base", "--is-ancestor", b, &sha]).is_err());
        let show = |f: &str| git(&dir, &["show", "-s", &format!("--format={f}"), &sha]).unwrap_or_default();
        let author = json!({ "name": show("%an"), "email": show("%ae") });
        let head = json!({ "id": sha, "message": show("%B").trim_end(), "timestamp": show("%cI"), "author": author });
        let payload = json!({
            "ref": m.name, "before": m.before.as_ref().unwrap_or(&zero), "after": sha, "created": m.before.is_none(), "deleted": false,
            "forced": forced, "head_commit": head, "commits": [head], "repository": rest, "sender": { "login": me() }, "pusher": { "name": me() },
        });
        let happened = Happened {
            event: "push",
            name: short.clone(),
            tag,
            files: changed.unwrap_or_default().lines().map(str::to_owned).collect(),
            ..Default::default()
        };
        let base = Run {
            event: "push".into(),
            payload,
            git_ref: m.name.clone(),
            branch: short,
            sha: sha.clone(),
            head_sha: sha.clone(),
            title: show("%s"),
            ..Default::default()
        };
        each(&sha, happened, base);
    }
    for e in events {
        let Ok(i) = forge.item(&repo.name, e.number) else { continue };
        let Some(p) = &i.pull else { continue };
        if skips(&dir, &p.head_oid) {
            continue;
        }
        // Without a clean merge there is nothing to test. As on GitHub.
        let merged = if p.merged.is_some() { Some(p.merge_commit.clone()) } else { forge.test_merge(&repo.name, &i) };
        let Some(sha) = merged.or((i.state() == "CLOSED").then(|| p.head_oid.clone())) else { continue };
        let (from, to) = forge.range(&repo.name, p);
        let changed = git(&dir, &["-c", "core.quotePath=false", "diff", "--name-only", &from, &to]).unwrap_or_default();
        let happened = Happened {
            event: "pull_request",
            name: p.base.clone(),
            action: e.action.into(),
            files: changed.lines().map(str::to_owned).collect(),
            ..Default::default()
        };
        each(&sha.clone(), happened, pull_run(forge, repo, &i, e.action, &rest, sha));
    }
    made
}

fn pull_run(forge: &Forge, repo: &Repo, i: &Item, action: &str, rest: &Value, sha: String) -> Run {
    let p = i.pull.clone().unwrap_or_default();
    let pull = api(forge).rest_pull(repo, i);
    Run {
        event: "pull_request".into(),
        payload: json!({ "action": action, "number": i.number, "pull_request": pull, "repository": rest, "sender": { "login": me() } }),
        git_ref: format!("refs/pull/{}/merge", i.number),
        branch: p.head.clone(),
        sha,
        head_sha: p.head_oid,
        base: p.base,
        head: p.head,
        title: i.title.clone(),
        ..Default::default()
    }
}

/// `gh workflow run`.
pub fn dispatch(forge: &Forge, repo: &Repo, path: &str, name: &str, given: &Value) -> Res<u64> {
    let dir = forge.dir(&repo.name);
    let name = name.trim_start_matches("refs/heads/");
    let (git_ref, sha) = match forge.tip(&repo.name, name) {
        Some(sha) => (format!("refs/heads/{name}"), sha),
        None => {
            let tag = format!("refs/tags/{}", name.trim_start_matches("refs/tags/"));
            let sha = git(&dir, &["rev-parse", "-q", "--verify", &format!("{tag}^{{commit}}")]);
            (tag, sha.map_err(|_| invalid(format!("No ref found for: {name}")))?)
        }
    };
    let found = files(&dir, &sha).into_iter().find(|(p, _)| p == path);
    let (path, source) = found.ok_or_else(|| invalid(format!("{path} does not exist on {name}")))?;
    let flow = flow::read(&path, &source).map_err(|e| invalid(format!("{path}: {e}")))?;
    let on = flow.on("workflow_dispatch").ok_or_else(|| invalid("Workflow does not have 'workflow_dispatch' trigger"))?;
    let known = on["inputs"].as_object().cloned().unwrap_or_default();
    if let Some(odd) = given.as_object().and_then(|g| g.keys().find(|k| !known.contains_key(*k))) {
        return Err(invalid(format!("Unexpected inputs provided: [\"{odd}\"]")));
    }
    let (mut inputs, mut plain) = (json!({}), json!({}));
    for (k, about) in &known {
        let kind = about["type"].as_str().unwrap_or("string");
        let v = given.get(k).filter(|v| !v.is_null()).or(Some(&about["default"]).filter(|v| !v.is_null()));
        if v.is_none_or(|v| crate::expr::text(v).is_empty()) && about["required"] == true {
            return Err(invalid(format!("Required input '{k}' not provided")));
        }
        let text = v.map(crate::expr::text).unwrap_or_default();
        if let (Some(options), false) = (about["options"].as_array(), text.is_empty())
            && !options.iter().any(|o| crate::expr::text(o) == text)
        {
            return Err(invalid(format!("Provided value '{text}' for input '{k}' is not in the list of allowed values")));
        }
        plain[k] = text.as_str().into();
        inputs[k] = match kind {
            "boolean" => (text == "true").into(),
            "number" => text.parse::<f64>().map_or(Value::Null, Value::from),
            _ => text.into(),
        };
    }
    let rest = api(forge).rest_repo(repo);
    let run = Run {
        event: "workflow_dispatch".into(),
        payload: json!({ "inputs": plain, "ref": git_ref, "workflow": path, "repository": rest, "sender": { "login": me() } }),
        inputs,
        branch: name.trim_start_matches("refs/tags/").into(),
        git_ref,
        head_sha: sha.clone(),
        sha,
        path,
        source,
        ..Default::default()
    };
    new(forge, repo, run, &flow)
}

fn number(forge: &Forge, repo: &Repo, run: &mut Run) -> Res<()> {
    let all = forge.runs(&repo.name)?;
    run.repo = repo.name.clone();
    run.number = all.iter().filter(|r| r.path == run.path).map(|r| r.number).max().unwrap_or(0) + 1;
    run.attempt = 1;
    // gh keeps logs by id, so ids must not come back after a fresh start.
    run.id = forge.last_run()?.max(((now() - 1.7e9) * 100.0) as u64) + 1;
    (run.created, run.started, run.updated) = (now(), now(), now());
    // The oldest give way.
    for old in all.iter().skip(KEEP - 1).filter(|r| r.done()) {
        forge.delete_run(old.id)?;
    }
    Ok(())
}

fn new(forge: &Forge, repo: &Repo, mut run: Run, flow: &Flow) -> Res<u64> {
    number(forge, repo, &mut run)?;
    run.workflow = flow.name.clone();
    if run.title.is_empty() {
        run.title = flow.name.clone();
    }
    let root = run.root();
    let scope = crate::expr::Scope { root: &root, status: crate::expr::Status::Success, folder: None };
    if let Some(Ok(t)) = flow.doc["run-name"].as_str().map(|t| crate::expr::fill(t, &scope)) {
        run.title = t;
    }
    let c = &flow.doc["concurrency"];
    let group = if c.is_object() { &c["group"] } else { c };
    run.group = crate::expr::value(group, &scope).map(|v| crate::expr::text(&v)).unwrap_or_default();
    run.replaces = crate::expr::value(&c["cancel-in-progress"], &scope).is_ok_and(|v| crate::expr::truthy(&v));
    run.status = "queued".into();
    // Listed from the start, so that nobody takes the run for finished early.
    run.jobs = flow.jobs().map(|(k, j)| waiting(k, j)).collect();
    forge.save_run(&run)?;
    Ok(run.id)
}

pub fn waiting(key: &str, job: &Value) -> Job {
    let name = job["name"].as_str().filter(|n| !n.contains("${{")).unwrap_or(key);
    Job { key: key.into(), name: name.into(), status: "queued".into(), outputs: json!({}), ..Default::default() }
}

/// A run that only says what is wrong with the file.
fn broken(forge: &Forge, repo: &Repo, mut run: Run, error: &str) -> Res<u64> {
    number(forge, repo, &mut run)?;
    run.workflow = run.path.clone();
    let step = Step { name: "Read the workflow file".into(), started: now(), ..Default::default() };
    let note = Note { level: "failure".into(), message: format!("{}: {error}", run.path), path: run.path.clone(), line: 1 };
    run.jobs = vec![Job { key: "file".into(), name: "Workflow file".into(), steps: vec![step], notes: vec![note], ..Default::default() }];
    run.finish("failure");
    let file = log_file(forge.home(), &run, 0, 1);
    let _ = std::fs::create_dir_all(file.parent().unwrap());
    let lines: String = error.lines().map(|l| format!("{} {l}\n", crate::api::time(now()))).collect();
    let _ = std::fs::write(file, lines);
    forge.save_run(&run)?;
    // Nothing to launch.
    Ok(0)
}

pub fn edit(state: &State, id: u64, change: impl FnOnce(&mut Run)) {
    let forge = state.forge();
    let Ok(mut run) = forge.run(id) else { return };
    change(&mut run);
    run.updated = now();
    if let Err(e) = forge.save_run(&run) {
        eprintln!("{}", e.text);
    }
    let list = forge.run_summary(&run.repo);
    // The lock is held to the end, so that updates arrive in order.
    if let Some(r) = state.local.lock().unwrap().get_mut(&run.repo.to_ascii_lowercase()) {
        r.runs = list;
    }
}

pub fn summary(r: &Run) -> LocalRun {
    LocalRun {
        id: r.id,
        title: r.title.clone(),
        workflow: r.workflow.clone(),
        event: r.event.clone(),
        branch: r.branch.clone(),
        status: r.status.clone(),
        conclusion: r.conclusion.clone(),
        started: r.started,
        updated: r.updated,
    }
}

fn refs(dir: &Path) -> BTreeMap<String, String> {
    let list = git(dir, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags"]).unwrap_or_default();
    list.lines().filter_map(|l| l.split_once(' ')).map(|(n, o)| (n.to_owned(), o.to_owned())).collect()
}

/// Looks at what changed since the last time and starts what wants to run.
/// `quiet` is for changes that workflows made; they start nothing, as on
/// GitHub, or two workflows could keep each other busy forever.
pub async fn settle(state: &Arc<State>, name: &str, quiet: bool) {
    let (s, name) = (state.clone(), name.to_ascii_lowercase());
    let work = move || {
        let dir = crate::local::dir(&s.home, &name);
        let (before, after) = {
            let mut known = s.refs.lock().unwrap();
            let after = refs(&dir);
            (known.insert(name.clone(), after.clone()), after)
        };
        let forge = s.forge();
        let events: Vec<Event> = forge.events.take().into_iter().filter(|e| e.repo.eq_ignore_ascii_case(&name)).collect();
        let (Some(before), Ok(repo)) = (before, forge.repo(&name)) else { return vec![] };
        if quiet || !repo.workflows {
            return vec![];
        }
        let names = before.keys().chain(after.keys().filter(|k| !before.contains_key(*k)));
        let moved: Vec<Moved> = names
            .map(|n| Moved { name: n.clone(), before: before.get(n).cloned(), after: after.get(n).cloned() })
            .filter(|m| m.before != m.after)
            .collect();
        plan(&forge, &repo, &moved, &events)
    };
    for id in tokio::task::spawn_blocking(work).await.unwrap_or_default() {
        crate::runner::launch(state, id);
    }
}

/// Runs that were going when the daemon stopped will not go on.
pub fn clean_up(state: &State) {
    let open = state.forge().open_runs();
    for id in open {
        edit(state, id, |r| {
            r.jobs.iter_mut().filter(|j| j.status != "completed").for_each(|j| {
                j.notes.push(Note { level: "failure".into(), message: "GH Local Proxy was stopped during this run.".into(), ..Default::default() })
            });
            r.finish("cancelled")
        });
    }
    let _ = std::fs::remove_dir_all(state.home.join("work"));
}

pub fn switch(state: &State, name: &str, on: bool) -> Result<(), String> {
    let forge = state.forge();
    let mut repo = forge.repo(name).map_err(|e| e.text)?;
    repo.workflows = on;
    forge.save_repo(&repo).map_err(|e| e.text)?;
    let open: Vec<u64> = forge.runs(name).unwrap_or_default().iter().filter(|r| !r.done()).map(|r| r.id).collect();
    drop(forge);
    if !on {
        open.into_iter().for_each(|id| crate::runner::cancel(state, id));
    }
    Ok(())
}
