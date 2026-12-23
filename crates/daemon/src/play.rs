//! Plays what happened in a local repository back to GitHub: the repository
//! itself, commits, issues, pull requests and what was said. Only `gh` and
//! `git` talk to GitHub, as if the person ran the commands now.

use crate::git::{at, direct, git, run};
use crate::journal::{Act, Names, Played, Step, none};
use crate::state::{State, random_token};
use glp_core::{LOCAL_OWNER, Outbox, PushAll};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// How the last or present playback goes. What is left is in the journal.
#[derive(Clone, Debug, Default)]
pub struct Playback {
    pub running: bool,
    pub done: usize,
    pub error: Option<String>,
    /// Shows our own proxy that the person approved this already.
    pub pass: String,
}

/// The answer's status, when there was one, and what gh said.
pub type No = (Option<u16>, String);

pub fn outbox(state: &State, repo: &str, upstream: String, public: bool, steps: &[Step], branches: Vec<glp_core::OutBranch>) -> Outbox {
    let play = state.plays.lock().unwrap().get(&repo.to_ascii_lowercase()).cloned().unwrap_or_default();
    Outbox {
        count: steps.len(),
        steps: steps.iter().take(50).map(|s| s.act.words()).collect(),
        target: upstream,
        public,
        running: play.running,
        done: play.done,
        error: play.error,
        branches,
    }
}

/// Starts it. How it goes is in the snapshot.
pub fn start(state: &Arc<State>, name: &str, how: PushAll) -> Result<(), String> {
    let repo = state.forge().repo(name).map_err(|e| e.text)?;
    if let Some((owner, name)) = how.to.as_deref().map(|t| t.split_once('/').unwrap_or(("", t))) {
        if !crate::git::good(name) || !(owner.is_empty() || crate::git::good(owner)) || owner.eq_ignore_ascii_case(LOCAL_OWNER) {
            return Err("Give the repository on GitHub as owner/name.".into());
        }
        if !repo.upstream.is_empty() && !repo.upstream.eq_ignore_ascii_case(how.to.as_deref().unwrap_or("")) {
            return Err(format!("This repository goes to {} already.", repo.upstream));
        }
    }
    let key = name.to_ascii_lowercase();
    {
        let mut plays = state.plays.lock().unwrap();
        let p = plays.entry(key.clone()).or_default();
        if p.running {
            return Err("It is being sent already.".into());
        }
        *p = Playback { running: true, pass: random_token(), ..Default::default() };
    }
    let state = state.clone();
    tokio::spawn(async move {
        // On its own task, so that even a panic ends in an answer.
        let work = tokio::spawn({
            let (state, key) = (state.clone(), key.clone());
            async move {
                let current = tokio::task::spawn_blocking(glp_core::route::current).await.ok().flatten();
                let routed = current.is_some_and(|p| p == state.socket);
                Player { state, key, login: String::new(), target: String::new(), routed }.play(how).await
            }
        });
        let result = work.await.unwrap_or(Err("GH Local Proxy ran into a problem.".into()));
        if let Some(p) = state.plays.lock().unwrap().get_mut(&key) {
            (p.running, p.error) = (false, result.err());
        }
        crate::local::look(&state, &key).await;
    });
    Ok(())
}

/// Lets gh ask GitHub. `routed` says that gh goes through us, and `pass` that the
/// person approved this already.
pub async fn api(state: &State, routed: bool, pass: &str, method: &str, path: &str, body: Option<Value>) -> Result<Value, No> {
    let mut cmd = Command::new("gh");
    cmd.args(["api", "--hostname", "github.com", "-X", method, path]);
    if routed {
        cmd.args(["-H", &format!("{PASS}: {pass}")]);
    } else if method != "GET" {
        // Otherwise the proxy sees to it that GitHub is not hurried.
        let gap = state.settings.borrow().throttle.write_gap_ms;
        tokio::time::sleep(Duration::from_millis(gap as u64)).await;
    }
    if body.is_some() {
        cmd.args(["--input", "-"]);
    }
    cmd.env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1").env_remove("GH_REPO").env_remove("GH_DEBUG");
    cmd.current_dir(&state.home).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // no console window
    let odd = |e: std::io::Error| (None, format!("Could not run gh: {e}"));
    let mut child = cmd.spawn().map_err(odd)?;
    let mut stdin = child.stdin.take().unwrap();
    let text = body.map(|b| b.to_string()).unwrap_or_default();
    let feed = async move {
        let _ = stdin.write_all(text.as_bytes()).await;
    };
    let long = Duration::from_secs(20 * 60);
    let both = async { tokio::join!(feed, child.wait_with_output()).1 };
    let out = tokio::time::timeout(long, both).await.map_err(|_| (None, "GitHub took too long.".to_owned()))?.map_err(odd)?;
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    // GraphQL reports errors in a good answer.
    if out.status.success() && answer.get("errors").is_none() {
        return Ok(answer);
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let status = said.rsplit_once("(HTTP ").and_then(|(_, t)| t.get(..3)?.parse().ok());
    // gh leaves out what was wrong with which field.
    let more: Vec<&str> = answer["errors"].as_array().into_iter().flatten().filter_map(|e| e["message"].as_str().or(e.as_str())).collect();
    Err((status, [said, more.join(". ")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")))
}

struct Player {
    state: Arc<State>,
    key: String,
    login: String,
    target: String,
    /// gh goes through us, so the limits are kept without waiting here.
    routed: bool,
}

impl Player {
    async fn api(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, No> {
        let pass = self.state.plays.lock().unwrap().get(&self.key).map(|p| p.pass.clone()).unwrap_or_default();
        api(&self.state, self.routed, &pass, method, path, body).await
    }

    async fn here(&self, method: &str, rest: &str, body: Option<Value>) -> Result<Value, No> {
        self.api(method, &format!("repos/{}{rest}", self.target), body).await
    }

    async fn play(mut self, how: PushAll) -> Result<(), String> {
        let text = |(_, e): No| e;
        self.login = self.api("GET", "user", None).await.map_err(text)?["login"].as_str().unwrap_or("").to_owned();
        let mut repo = self.state.forge().repo(&self.key).map_err(|e| e.text)?;
        let origin = crate::local::origin(&self.state, &self.key).await;
        let known = origin.is_some();
        self.target = match origin {
            Some(origin) => {
                self.settle(&mut repo, &origin, how.to.as_deref()).await?;
                origin
            }
            None => self.place(&repo, how.to).await?,
        };
        // Whoever has it as origin knows what is in it.
        let found = self.find(&repo, how.public, how.existing || known).await?;
        if !known {
            crate::local::give_origin(&self.state, &self.key, &self.address().await).await?;
        }
        {
            let forge = self.state.forge();
            let mut r = forge.repo(&self.key).map_err(|e| e.text)?;
            r.upstream = self.target.clone();
            forge.save_repo(&r).map_err(|e| e.text)?;
        }
        // All of them at first, and later those that are used.
        let labels = |s: Step| match s.act {
            Act::Create { labels, .. } | Act::Edit { labels: Some(labels), .. } => labels,
            _ => vec![],
        };
        let used: Vec<String> = self.state.forge().steps(&self.key).map_err(|e| e.text)?.0.into_iter().flat_map(labels).collect();
        let first = repo.upstream.is_empty();
        let ours: Vec<_> = repo.labels.iter().filter(|l| first || used.contains(&l.name)).cloned().collect();
        if !ours.is_empty() {
            self.labels(&ours).await?;
        }
        let (dir, mut default) = (self.dir(), found["default_branch"].as_str().unwrap_or("").to_owned());
        let mut skip = how.skip;
        loop {
            let next = {
                let forge = self.state.forge();
                forge.note_refs(&self.key).map_err(|e| e.text)?;
                let (steps, names) = forge.steps(&self.key).map_err(|e| e.text)?;
                steps.into_iter().next().map(|s| (s, names))
            };
            let Some((step, names)) = next else { break };
            // What belongs to a skipped issue has nowhere to go.
            let lost = !matches!(step.act, Act::Create { .. }) && step.act.number().is_some_and(|n| !names.items.contains_key(&n));
            let how = match std::mem::take(&mut skip) || lost {
                true => Played { skipped: true, ..Default::default() },
                false => {
                    let real = self.step(&step, &names).await.map_err(|e| format!("{}: {e}", step.act.words()))?;
                    Played { real, ..Default::default() }
                }
            };
            self.state.forge().played(&self.key, &step, true, &how).map_err(|e| e.text)?;
            if let Some(p) = self.state.plays.lock().unwrap().get_mut(&self.key) {
                p.done += 1;
            }
            // The first branch that arrives becomes the default one there.
            if let Act::Refs { changes } = &step.act {
                let head = run(git().args(at(&dir)).args(["symbolic-ref", "--short", "HEAD"])).await?;
                let head = String::from_utf8_lossy(&head).trim().to_owned();
                if head != default && changes.iter().any(|c| c.name == format!("refs/heads/{head}") && !none(&c.new)) {
                    self.here("PATCH", "", Some(json!({ "default_branch": head }))).await.map_err(text)?;
                    default = head;
                }
            }
            crate::local::look(&self.state, &self.key).await;
        }
        let same = |k: &str, v: &str| found[k].as_str().unwrap_or("") == v;
        if !same("description", &repo.description) || !same("homepage", &repo.homepage) {
            self.here("PATCH", "", Some(json!({ "description": repo.description, "homepage": repo.homepage }))).await.map_err(text)?;
        }
        Ok(())
    }

    fn dir(&self) -> PathBuf {
        crate::local::dir(&self.state.home, &self.key)
    }

    /// Everything goes to `origin`. That can be another one than the last time.
    async fn settle(&self, repo: &mut crate::forge::Repo, origin: &str, to: Option<&str>) -> Result<(), String> {
        let same = |a: &str| a.eq_ignore_ascii_case(origin) || format!("{}/{a}", self.login).eq_ignore_ascii_case(origin);
        if to.is_some_and(|t| !same(t)) {
            return Err(format!("The project's origin is {origin}, and that is where it goes. To change that: git remote set-url origin ADDRESS"));
        }
        if repo.upstream.is_empty() || same(&repo.upstream) {
            return Ok(());
        }
        let names = self.state.forge().steps(&self.key).map_err(|e| e.text)?.1;
        let id = async |r: &str| self.api("GET", &format!("repos/{r}"), None).await.ok().and_then(|v| v["id"].as_u64());
        let (before, after) = (id(&repo.upstream).await, id(origin).await);
        if before.is_some() && before == after {
            return Ok(()); // It was renamed.
        }
        if !names.items.is_empty() {
            return Err(format!("Issues and pull requests went to {} before, but origin is {origin} now. Their numbers would not fit. Set origin back to go on.", repo.upstream));
        }
        repo.upstream.clear();
        Ok(())
    }

    async fn place(&self, repo: &crate::forge::Repo, to: Option<String>) -> Result<String, String> {
        if !repo.upstream.is_empty() {
            return Ok(repo.upstream.clone());
        }
        if let Some(to) = to {
            return Ok(if to.contains('/') { to } else { format!("{}/{to}", self.login) });
        }
        let owner = match repo.owner.strip_prefix("id:") {
            Some(id) => {
                let query = "query($id:ID!){node(id:$id){... on User{login} ... on Organization{login}}}";
                let found = self.api("POST", "graphql", Some(json!({ "query": query, "variables": { "id": id } }))).await.map_err(|(_, e)| e)?;
                found["data"]["node"]["login"].as_str().ok_or("The owner cannot be found on GitHub.")?.to_owned()
            }
            None if repo.owner.is_empty() => self.login.clone(),
            None => repo.owner.clone(),
        };
        Ok(format!("{owner}/{}", repo.name))
    }

    /// The repository on GitHub, made now if it is not there.
    async fn find(&self, repo: &crate::forge::Repo, public: Option<bool>, existing: bool) -> Result<Value, String> {
        match self.here("GET", "", None).await {
            Ok(found) => {
                // It was sent somewhere else in the meantime, or is someone else's.
                if repo.upstream.is_empty() && !existing {
                    let url = self.url().await;
                    let used = !run(git().args(direct(&url)).args(["ls-remote", &url])).await?.is_empty();
                    let talk = self.here("GET", "/issues?state=all&per_page=1", None).await.map_err(|(_, e)| e)?;
                    if used || talk.as_array().is_some_and(|t| !t.is_empty()) {
                        return Err(format!("{} is on GitHub already, and not empty. Choose another name, or say that this belongs into it.", self.target));
                    }
                }
                Ok(found)
            }
            Err((Some(404), _)) if repo.upstream.is_empty() => {
                let (owner, name) = self.target.split_once('/').unwrap_or_default();
                let told = repo.visibility.to_ascii_lowercase();
                let visibility = match public {
                    Some(true) => "public",
                    Some(false) if told == "public" => "private",
                    _ => &told,
                };
                let mut new = json!({ "name": name, "description": repo.description, "homepage": repo.homepage, "private": visibility != "public" });
                let path = match owner.eq_ignore_ascii_case(&self.login) {
                    true => "user/repos".to_owned(),
                    false => {
                        if !visibility.is_empty() {
                            new["visibility"] = visibility.into();
                        }
                        format!("orgs/{owner}/repos")
                    }
                };
                self.api("POST", &path, Some(new)).await.map_err(|(_, e)| format!("{} could not be made: {e}", self.target))
            }
            Err((Some(404), _)) => Err(format!("{} is not on GitHub any more, or you may not see it.", self.target)),
            Err((_, e)) => Err(e),
        }
    }

    async fn url(&self) -> String {
        // Lets the tests stand in for GitHub. Not in release builds.
        #[cfg(debug_assertions)]
        if let Ok(base) = std::env::var("GH_LOCAL_PROXY_GIT_UPSTREAM") {
            return format!("{base}/{}.git", self.target);
        }
        self.address().await
    }

    /// In the way that gh is set to.
    async fn address(&self) -> String {
        let mut cmd = Command::new("gh");
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let way = run(cmd.args(["config", "get", "git_protocol", "-h", "github.com"])).await.unwrap_or_default();
        match String::from_utf8_lossy(&way).trim() {
            "ssh" => format!("git@github.com:{}.git", self.target),
            _ => format!("https://github.com/{}.git", self.target),
        }
    }

    async fn labels(&self, ours: &[crate::forge::Label]) -> Result<(), String> {
        let mut there = Vec::new();
        for page in 1.. {
            let found = self.here("GET", &format!("/labels?per_page=100&page={page}"), None).await.map_err(|(_, e)| e)?;
            let found = found.as_array().cloned().unwrap_or_default();
            let last = found.len() < 100;
            there.extend(found);
            if last {
                break;
            }
        }
        for l in ours {
            let known = there.iter().find(|t| t["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&l.name)));
            let body = json!({ "name": l.name, "color": l.color, "description": l.description });
            let done = match known {
                None => self.here("POST", "/labels", Some(body)).await,
                Some(_) => continue, // GitHub's may have been changed on purpose.
            };
            done.map_err(|(_, e)| format!("Label {}: {e}", l.name))?;
        }
        Ok(())
    }

    /// Does one step. Gives the number or id of what was made.
    async fn step(&self, step: &Step, names: &Names) -> Result<Option<u64>, String> {
        let text = |(_, e): No| e;
        let real = |n: &u64| names.items.get(n).copied().unwrap_or(*n);
        let body = |t: &str| {
            let ours = format!("github.com/{LOCAL_OWNER}/{}", self.state.forge().repo(&self.key).map(|r| r.name).unwrap_or_default());
            names.text(t).replace(&ours, &format!("github.com/{}", self.target))
        };
        match &step.act {
            Act::Refs { changes } => self.push(changes).await.map(|()| None),
            Act::Create { title, body: b, labels, assignees, pull, .. } => {
                let b = body(b);
                let n = match step.begun.as_ref().map(|p| p.real) {
                    Some(Some(n)) => n,
                    begun => {
                        // Perhaps it was made, and only the answer got lost.
                        let before = if begun.is_some() { self.made(title, names).await? } else { None };
                        let (path, new) = match pull {
                            None => ("/issues", json!({ "title": title, "body": b })),
                            Some(p) => ("/pulls", json!({ "title": title, "body": b, "base": p.base, "head": p.head, "draft": p.draft })),
                        };
                        match before {
                            Some(n) => n,
                            None => self.make(step, path, new).await?["number"].as_u64().ok_or("GitHub gave no number.")?,
                        }
                    }
                };
                // The rest of it can fail by itself.
                self.state.forge().played(&self.key, step, false, &Played { real: Some(n), ..Default::default() }).map_err(|e| e.text)?;
                if !labels.is_empty() {
                    self.here("PUT", &format!("/issues/{n}/labels"), Some(json!({ "labels": labels }))).await.map_err(text)?;
                }
                if !assignees.is_empty() {
                    self.assign(n, assignees).await?;
                }
                Ok(Some(n))
            }
            Act::Edit { number, title, body: b, labels, assignees, base, draft } => {
                let n = real(number);
                let mut new = serde_json::Map::new();
                if let Some(t) = title {
                    new.insert("title".into(), t.as_str().into());
                }
                if let Some(b) = b {
                    new.insert("body".into(), body(b).into());
                }
                if !new.is_empty() {
                    self.here("PATCH", &format!("/issues/{n}"), Some(new.into())).await.map_err(text)?;
                }
                if let Some(l) = labels {
                    self.here("PUT", &format!("/issues/{n}/labels"), Some(json!({ "labels": l }))).await.map_err(text)?;
                }
                if let Some(a) = assignees {
                    self.assign(n, a).await?;
                }
                if let Some(b) = base {
                    self.here("PATCH", &format!("/pulls/{n}"), Some(json!({ "base": b }))).await.map_err(text)?;
                }
                if let Some(draft) = draft {
                    let id = self.here("GET", &format!("/pulls/{n}"), None).await.map_err(text)?["node_id"].clone();
                    let what = if *draft { "convertPullRequestToDraft" } else { "markPullRequestReadyForReview" };
                    let query = format!("mutation($id:ID!){{{what}(input:{{pullRequestId:$id}}){{clientMutationId}}}}");
                    self.api("POST", "graphql", Some(json!({ "query": query, "variables": { "id": id } }))).await.map_err(text)?;
                }
                Ok(None)
            }
            Act::Comment { number, body: b, .. } => {
                let (n, b) = (real(number), body(b));
                if step.begun.is_some() {
                    // Perhaps it is there, and only the answer got lost.
                    let all = self.here("GET", &format!("/issues/{n}/comments?per_page=100"), None).await.map_err(text)?;
                    let taken: Vec<u64> = names.comments.values().copied().collect();
                    let same = |c: &&Value| c["body"].as_str() == Some(&b) && c["id"].as_u64().is_some_and(|i| !taken.contains(&i));
                    if let Some(c) = all.as_array().and_then(|a| a.iter().rev().find(same)) {
                        return Ok(c["id"].as_u64());
                    }
                }
                Ok(self.make(step, &format!("/issues/{n}/comments"), json!({ "body": b })).await?["id"].as_u64())
            }
            Act::CommentEdit { id, body: b, .. } => match names.comments.get(id) {
                Some(id) => self.here("PATCH", &format!("/issues/comments/{id}"), Some(json!({ "body": body(b) }))).await.map(|_| None).map_err(text),
                None => Ok(None),
            },
            Act::CommentDelete { id, .. } => match names.comments.get(id) {
                Some(id) => gone(self.here("DELETE", &format!("/issues/comments/{id}"), None).await),
                None => Ok(None),
            },
            Act::Review { number, state, body: b } => {
                // GitHub lets nobody approve their own work.
                let head = match state.as_str() {
                    "APPROVED" => "Approved.",
                    "CHANGES_REQUESTED" => "Changes requested.",
                    _ => "",
                };
                let b = format!("{head}\n\n{}", body(b)).trim().to_owned();
                if b.is_empty() {
                    return Ok(None);
                }
                self.make(step, &format!("/pulls/{}/reviews", real(number)), json!({ "event": "COMMENT", "body": b })).await?;
                Ok(None)
            }
            Act::State { number, open, reason, pull } => {
                let mut new = json!({ "state": if *open { "open" } else { "closed" } });
                if !pull && !reason.is_empty() {
                    new["state_reason"] = reason.to_ascii_lowercase().into();
                }
                self.here("PATCH", &format!("/issues/{}", real(number)), Some(new)).await.map(|_| None).map_err(text)
            }
            Act::Merged { number, commit, head } => self.merged(real(number), commit, head).await.map(|()| None),
            Act::Delete { number } => {
                let id = match self.here("GET", &format!("/issues/{}", real(number)), None).await {
                    Ok(i) => i["node_id"].clone(),
                    Err(e) => return gone(Err(e)),
                };
                let query = "mutation($id:ID!){deleteIssue(input:{issueId:$id}){clientMutationId}}";
                self.api("POST", "graphql", Some(json!({ "query": query, "variables": { "id": id } }))).await.map(|_| None).map_err(text)
            }
        }
    }

    /// Makes something that must not be there twice.
    async fn make(&self, step: &Step, path: &str, new: Value) -> Result<Value, String> {
        self.state.forge().played(&self.key, step, false, &Played::default()).map_err(|e| e.text)?;
        self.here("POST", path, Some(new)).await.map_err(|(status, e)| {
            if status.is_some_and(|s| (400..500).contains(&s)) {
                let _ = self.state.forge().not_begun(step);
            }
            e
        })
    }

    async fn made(&self, title: &str, names: &Names) -> Result<Option<u64>, String> {
        let all = self.here("GET", "/issues?state=all&sort=created&direction=desc&per_page=20", None).await.map_err(|(_, e)| e)?;
        let taken: Vec<u64> = names.items.values().copied().collect();
        let numbers = all.as_array().into_iter().flatten().filter(|i| i["title"].as_str() == Some(title)).filter_map(|i| i["number"].as_u64());
        Ok(numbers.filter(|n| !taken.contains(n)).max())
    }

    /// Of the people named here, GitHub knows only the one who is signed in.
    async fn assign(&self, n: u64, who: &[String]) -> Result<(), String> {
        let me = who.iter().any(|w| w == crate::forge::me() || w.eq_ignore_ascii_case(&self.login));
        let how = if me {
            "POST"
        } else {
            let i = self.here("GET", &format!("/issues/{n}"), None).await.map_err(|(_, e)| e)?;
            if !i["assignees"].as_array().is_some_and(|a| a.iter().any(|a| a["login"].as_str() == Some(&self.login))) {
                return Ok(());
            }
            "DELETE"
        };
        self.here(how, &format!("/issues/{n}/assignees"), Some(json!({ "assignees": [self.login] }))).await.map(drop).map_err(|(_, e)| e)
    }

    /// The merge commit is there already, the same as here. GitHub sees by
    /// itself that a pull request is in it, but not after a squash or rebase.
    async fn merged(&self, n: u64, commit: &str, head: &str) -> Result<(), String> {
        let text = |(_, e): No| e;
        let inside = run(git().args(at(&self.dir())).args(["merge-base", "--is-ancestor", head, commit])).await.is_ok();
        for wait in 0..if inside { 10 } else { 1 } {
            tokio::time::sleep(Duration::from_millis(300 * wait)).await;
            let p = self.here("GET", &format!("/pulls/{n}"), None).await.map_err(text)?;
            if p["merged"] == true {
                return Ok(());
            }
            // From an earlier try.
            if p["state"] == "closed" && !inside {
                return Ok(());
            }
        }
        let note = format!("Merged as {commit}.");
        self.here("POST", &format!("/issues/{n}/comments"), Some(json!({ "body": note }))).await.map_err(text)?;
        self.here("PATCH", &format!("/pulls/{n}"), Some(json!({ "state": "closed" }))).await.map(drop).map_err(text)
    }

    async fn push(&self, changes: &[glp_core::PushChange]) -> Result<(), String> {
        let (url, dir) = (self.url().await, self.dir());
        let list = run(git().args(direct(&url)).args(["ls-remote", &url])).await?;
        let list = String::from_utf8_lossy(&list).into_owned();
        let is = |name: &str| list.lines().find_map(|l| l.split_once('\t').filter(|(_, n)| *n == name).map(|(o, _)| o.to_owned()));
        let mut cmd = git();
        cmd.args(at(&dir)).args(direct(&url)).args(["push", "--atomic", "--no-verify"]);
        let mut what = Vec::new();
        for c in changes {
            let there = is(&c.name);
            if there.as_deref() == (!none(&c.new)).then_some(&c.new) {
                continue;
            }
            let new = if none(&c.new) { "" } else { &c.new };
            // As we left it, it may be moved in any way. Otherwise only forward,
            // so that nobody's work is lost.
            if there.as_deref() == (!none(&c.old)).then_some(&c.old) {
                cmd.arg(format!("--force-with-lease={}:{}", c.name, there.unwrap_or_default()));
            } else if new.is_empty() {
                return Err(format!("{} has changed on GitHub since, so it was not deleted.", c.name));
            }
            what.push(format!("{new}:{}", c.name));
        }
        if what.is_empty() {
            return Ok(());
        }
        let out = cmd.arg(&url).args(&what).stdin(Stdio::null()).output().await.map_err(|e| format!("Could not run git: {e}"))?;
        match out.status.success() {
            true => Ok(()),
            false => Err(format!("GitHub did not take it: {}", String::from_utf8_lossy(&out.stderr).trim())),
        }
    }
}

/// What is gone already need not be deleted.
fn gone(r: Result<Value, No>) -> Result<Option<u64>, String> {
    match r {
        Ok(_) | Err((Some(404 | 410), _)) => Ok(None),
        Err((_, e)) => Err(e),
    }
}

pub const PASS: &str = "x-glp-play";

/// Whether a request belongs to something the person started and that goes on now.
pub fn passes(state: &State, pass: &str) -> bool {
    !pass.is_empty() && (state.passes.lock().unwrap().contains(pass) || state.plays.lock().unwrap().values().any(|p| p.running && p.pass == pass))
}

/// A new repository that has to land here, although nothing in the request
/// says so.
pub fn lands_here(state: &State, method: &str, path: &str, body: &[u8]) -> bool {
    if !state.settings.borrow().work_locally || method != "POST" {
        return false;
    }
    let parts: Vec<&str> = path.split('?').next().unwrap_or("").trim_matches('/').split('/').collect();
    match parts.as_slice() {
        ["user", "repos"] | ["orgs", _, "repos"] => true,
        ["graphql"] => {
            let v: Value = serde_json::from_slice(body).unwrap_or_default();
            v["query"].as_str().is_some_and(|q| q.trim_start().starts_with("mutation") && q.contains("createRepository("))
        }
        _ => false,
    }
}
