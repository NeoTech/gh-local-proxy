//! Pushes that git is done with, but that are not on GitHub yet. What happens to
//! a push is written down as events, which are never changed: it arrived, was
//! kept, was sent or could not be. The pushes that wait now follow from those.
//! The commits are held by references of their own in our copy of the repository.

use crate::git::{Target, at, direct, git, refresh, run};
use crate::state::State;
use glp_core::{Exchange, Phase, PushChange, PushStep, now};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub enum Event {
    /// Written before git hears that all is well.
    Arrived {
        exchange: Box<Exchange>,
        /// Commits and diff, as shown in the app.
        text: String,
        upstream: String,
        dir: PathBuf,
        changes: Vec<PushChange>,
    },
    /// The commits are safe here. These are the branches git really took.
    Kept { changes: Vec<PushChange> },
    /// Git did not finish.
    Lost { why: String },
    Sending,
    Failed { why: String },
    Sent { said: String },
    Dropped,
    /// A newer push has these branches.
    Replaced { by: u64, names: Vec<String> },
}

impl Event {
    fn words(&self) -> String {
        match self {
            Self::Arrived { .. } => "Arrived from git".into(),
            Self::Kept { .. } => "Kept here".into(),
            Self::Lost { why } => format!("Lost: {why}"),
            Self::Sending => "Sending to GitHub".into(),
            Self::Failed { why } => format!("Not sent: {why}"),
            Self::Sent { .. } => "Sent to GitHub".into(),
            Self::Dropped => "Dropped".into(),
            Self::Replaced { by, names } => {
                let names: Vec<_> = names.iter().map(|n| short(n)).collect();
                format!("Replaced by push {by}: {}", names.join(", "))
            }
        }
    }
}

/// What the events of one push add up to.
#[derive(Clone, Debug)]
pub struct Waiting {
    pub exchange: Exchange,
    pub text: String,
    pub upstream: String,
    pub dir: PathBuf,
    pub changes: Vec<PushChange>,
    kept: bool,
    /// Being sent right now.
    busy: bool,
}

pub type All = BTreeMap<u64, Waiting>;

/// The only place that decides what an event means.
fn apply(all: &mut All, id: u64, when: f64, event: &Event) {
    if let Event::Arrived { exchange, text, upstream, dir, changes } = event {
        let exchange = Exchange { id, phase: Phase::Sent, steps: Vec::new(), ..(**exchange).clone() };
        let (text, upstream, dir, changes) = (text.clone(), upstream.clone(), dir.clone(), changes.clone());
        all.insert(id, Waiting { exchange, text, upstream, dir, changes, kept: false, busy: false });
    }
    let Some(w) = all.get_mut(&id) else { return };
    let e = &mut w.exchange;
    e.steps.push(PushStep { at: when, what: event.words() });
    match event {
        Event::Arrived { .. } => {}
        Event::Kept { changes } => (w.kept, w.changes, e.phase) = (true, changes.clone(), Phase::Held),
        Event::Sending => (w.busy, e.phase, e.error) = (true, Phase::Sent, None),
        Event::Failed { why } => (w.busy, e.phase, e.error) = (false, Phase::Held, Some(why.clone())),
        Event::Lost { why } => (e.phase, e.error) = (Phase::Failed, Some(why.clone())),
        Event::Dropped => e.phase = Phase::Rejected,
        Event::Replaced { names, .. } => {
            w.changes.retain(|c| !names.contains(&c.name));
            if w.changes.is_empty() {
                e.phase = Phase::Replaced;
            } else {
                let names: Vec<_> = names.iter().map(|n| short(n)).collect();
                w.text = format!("[Pushed again since, so not part of this: {}]\n\n{}", names.join(", "), w.text);
            }
        }
        Event::Sent { .. } => {
            (e.phase, e.error) = (Phase::Done, None);
            // What waits behind it was compared with GitHub before this.
            let (dir, sent) = (w.dir.clone(), w.changes.clone());
            for other in all.iter_mut().filter(|(n, o)| **n != id && o.dir == dir).map(|(_, o)| o) {
                for c in &mut other.changes {
                    if let Some(s) = sent.iter().find(|s| s.name == c.name && s.old == c.old) {
                        c.old = s.new.clone();
                    }
                }
            }
        }
    }
}

fn over(w: &Waiting) -> bool {
    !matches!(w.exchange.phase, Phase::Held | Phase::Sent)
}

pub struct Queue {
    db: Connection,
    pub all: All,
    /// The highest number that was ever used.
    pub last: u64,
}

impl Queue {
    pub fn open(home: &Path, keep_days: u32) -> Result<Self, String> {
        let path = home.join("pushes.sqlite");
        let err = |e: rusqlite::Error| format!("{}: {e}", path.display());
        let db = Connection::open(&path).map_err(err)?;
        // Git was told that these are safe, so every one is on the disk at once.
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS event(seq INTEGER PRIMARY KEY AUTOINCREMENT, push INTEGER NOT NULL, at REAL NOT NULL, json TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS event_push ON event(push);",
        )
        .map_err(err)?;
        let (mut all, mut last, mut newest) = (All::new(), 0, BTreeMap::new());
        {
            let mut q = db.prepare("SELECT push, at, json FROM event ORDER BY seq").map_err(err)?;
            let mut rows = q.query([]).map_err(err)?;
            while let Some(r) = rows.next().map_err(err)? {
                let (id, when, json): (i64, f64, String) = (r.get(0).map_err(err)?, r.get(1).map_err(err)?, r.get(2).map_err(err)?);
                // Not starting is better than forgetting a push.
                let event = serde_json::from_str(&json).map_err(|e| format!("{}: {e}", path.display()))?;
                apply(&mut all, id as u64, when, &event);
                last = last.max(id as u64);
                newest.insert(id as u64, when);
            }
        }
        // Finished ones go when the log forgets them, but never the last number.
        let oldest = now() - keep_days as f64 * 86400.0;
        for id in all.iter().filter(|(id, w)| over(w) && newest[id] < oldest && **id != last).map(|(id, _)| *id) {
            db.execute("DELETE FROM event WHERE push = ?1", [id as i64]).map_err(err)?;
        }
        all.retain(|_, w| !over(w));
        Ok(Self { db, all, last })
    }

    /// All of these, or none. Returns what became of the pushes.
    fn record(&mut self, events: Vec<(u64, Event)>) -> Result<Vec<Waiting>, String> {
        let err = |e: rusqlite::Error| format!("pushes.sqlite: {e}");
        let when = now();
        let tx = self.db.transaction().map_err(err)?;
        for (id, event) in &events {
            let json = serde_json::to_string(event).map_err(|e| e.to_string())?;
            tx.execute("INSERT INTO event(push, at, json) VALUES(?1, ?2, ?3)", params![*id as i64, when, json]).map_err(err)?;
        }
        tx.commit().map_err(err)?;
        for (id, event) in &events {
            apply(&mut self.all, *id, when, event);
            self.last = self.last.max(*id);
        }
        let now: Vec<_> = events.iter().filter_map(|(id, _)| self.all.get(id).cloned()).collect();
        self.all.retain(|_, w| !over(w));
        Ok(now)
    }
}

/// Writes events down and shows them in the app.
fn record(state: &State, events: Vec<(u64, Event)>) -> Result<Vec<Waiting>, String> {
    let said = events.iter().find_map(|(_, e)| if let Event::Sent { said } = e { Some(said.clone()) } else { None });
    let mut queue = state.queue.lock().unwrap();
    let after = queue.record(events)?;
    let mut log = state.log();
    for w in &after {
        let id = w.exchange.id;
        let d = log.detail(id);
        d.request_body = w.text.clone();
        d.response_body = said.clone().unwrap_or_default();
        let shown = log.update(id, |e| {
            (e.phase, e.error, e.steps) = (w.exchange.phase, w.exchange.error.clone(), w.exchange.steps.clone());
        });
        if over(w) && let Some(e) = shown {
            log.count_repo(&e);
            state.store.save(e);
        }
    }
    Ok(after)
}

/// Called while git waits. When this fails, git hears that the push failed.
pub fn arrive(state: &State, exchange: Exchange, text: String, upstream: String, dir: PathBuf, changes: Vec<PushChange>) -> Result<u64, String> {
    let id = state.log().add(exchange.clone());
    let event = Event::Arrived { exchange: Box::new(Exchange { id, ..exchange }), text, upstream, dir, changes };
    match record(state, vec![(id, event)]) {
        Ok(_) => Ok(id),
        Err(e) => {
            state.log().update(id, |x| (x.phase, x.error) = (Phase::Failed, Some(e.clone())));
            Err(format!("the push could not be kept: {e}"))
        }
    }
}

/// Puts right what was under way when the daemon ended.
pub async fn recover(state: &Arc<State>) {
    let (half, sending): (Vec<_>, Vec<_>) = {
        let queue = state.queue.lock().unwrap();
        let ids = |f: fn(&Waiting) -> bool| queue.all.iter().filter(|(_, w)| f(w)).map(|(id, _)| *id).collect();
        (ids(|w| !w.kept), ids(|w| w.busy))
    };
    for id in sending {
        tell(record(state, vec![(id, Event::Failed { why: "The proxy stopped while sending. Try again.".into() })]));
    }
    for id in half {
        keep(state, id).await;
    }
}

fn tell<T>(r: Result<T, String>) {
    if let Err(e) = r {
        eprintln!("Could not write down what happened to a push: {e}");
    }
}

fn none(id: &str) -> bool {
    id.bytes().all(|b| b == b'0')
}

fn short(name: &str) -> &str {
    name.strip_prefix("refs/heads/").or(name.strip_prefix("refs/")).unwrap_or(name)
}

async fn ask(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = run(git().args(at(dir)).args(args)).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

async fn value(dir: &Path, name: &str) -> Option<String> {
    ask(dir, &["rev-parse", "-q", "--verify", name]).await.ok()
}

/// Called when git has delivered everything, with the repository locked.
pub async fn keep(state: &Arc<State>, id: u64) {
    let Some(w) = state.queue.lock().unwrap().all.get(&id).cloned() else { return };
    let mut taken = Vec::new();
    for c in &w.changes {
        // Git can still refuse one of several.
        let is = value(&w.dir, &c.name).await;
        if if none(&c.new) { is.is_none() } else { is.as_deref() == Some(&c.new) } {
            taken.push(c.clone());
        }
    }
    if taken.is_empty() {
        tell(record(state, vec![(id, Event::Lost { why: "git did not finish the push. Push again.".into() })]));
        return;
    }
    for (i, c) in taken.iter().enumerate().filter(|(_, c)| !none(&c.new)) {
        if let Err(e) = ask(&w.dir, &["update-ref", &format!("refs/glp/{id}/{i}"), &c.new]).await {
            tell(record(state, vec![(id, Event::Lost { why: format!("The commits could not be kept. Push again. {e}") })]));
            return;
        }
    }
    // The newest push of a branch is the one that counts.
    let mut events = vec![(id, Event::Kept { changes: taken.clone() })];
    for (other, o) in state.queue.lock().unwrap().all.iter().filter(|(n, o)| **n != id && o.kept && !o.busy && o.dir == w.dir) {
        let names: Vec<_> = o.changes.iter().filter(|c| taken.iter().any(|t| t.name == c.name)).map(|c| c.name.clone()).collect();
        if !names.is_empty() {
            events.push((*other, Event::Replaced { by: id, names }));
        }
    }
    match record(state, events) {
        Ok(after) => {
            for gone in after.iter().filter(|w| over(w)) {
                release(gone).await;
            }
        }
        // It arrived, so the next start tries this again.
        Err(e) => return eprintln!("Could not keep push {id}: {e}"),
    }
    // Our copy goes on showing what GitHub has. A fetch would put it right too.
    for c in &taken {
        let _ = match none(&c.old) {
            true => ask(&w.dir, &["update-ref", "-d", &c.name]).await,
            false => ask(&w.dir, &["update-ref", &c.name, &c.old]).await,
        };
    }
}

/// Lets git clean up the commits, now that nothing waits for them.
async fn release(w: &Waiting) {
    let held = ask(&w.dir, &["for-each-ref", "--format=%(refname)", &format!("refs/glp/{}/", w.exchange.id)]).await.unwrap_or_default();
    for name in held.lines() {
        let _ = ask(&w.dir, &["update-ref", "-d", name]).await;
    }
}

/// False when there is no such push, or it is being sent already.
pub fn send(state: &Arc<State>, id: u64) -> bool {
    let free = |w: &Waiting| w.kept && !w.busy;
    let Some(w) = state.queue.lock().unwrap().all.get(&id).filter(|w| free(w)).cloned() else { return false };
    if let Err(e) = record(state, vec![(id, Event::Sending)]) {
        tell::<()>(Err(e));
        return false;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let begun = Instant::now();
        let long = Duration::from_secs(30 * 60);
        let done = tokio::time::timeout(long, forward(&state, &w)).await.unwrap_or(Err("GitHub took too long.".into()));
        state.log().update(id, |e| e.total_ms = begun.elapsed().as_millis() as u64);
        let event = match done {
            Ok(said) => Event::Sent { said },
            Err(why) => Event::Failed { why },
        };
        match record(&state, vec![(id, event)]) {
            Ok(after) => {
                for gone in after.iter().filter(|w| over(w)) {
                    release(gone).await;
                }
            }
            Err(e) => tell::<()>(Err(e)),
        }
    });
    true
}

/// The answer is what GitHub said.
async fn forward(state: &Arc<State>, w: &Waiting) -> Result<String, String> {
    let repo = w.exchange.repo.clone().unwrap_or_default();
    let target = Target { upstream: w.upstream.clone(), repo: repo.clone(), dir: w.dir.clone() };
    // Time has passed. Compare with what GitHub has now.
    refresh(state, &target).await.map_err(|e| format!("GitHub could not be reached: {e}"))?;
    let _one = state.mirror(&repo).lock_owned().await;
    let mut cmd = git();
    cmd.args(at(&w.dir)).args(direct(&w.upstream)).args(["push", "--atomic", "--no-verify"]);
    let mut what = Vec::new();
    for c in &w.changes {
        let is = value(&w.dir, &c.name).await;
        let old = (!none(&c.old)).then_some(c.old.as_str());
        let within = async |a: &str, b: &str| ask(&w.dir, &["merge-base", "--is-ancestor", a, b]).await.is_ok();
        let there = match is.as_deref() {
            None => none(&c.new),
            Some(is) => is == c.new || (!none(&c.new) && Some(is) != old && within(&c.new, is).await),
        };
        if there {
            continue;
        }
        let fits = is.as_deref() == old
            || match is.as_deref() {
                Some(is) => !none(&c.new) && within(is, &c.new).await,
                None => false,
            };
        if !fits {
            return Err(format!("{} has changed on GitHub since. Run git pull --rebase in the project and push again, or drop this one.", short(&c.name)));
        }
        cmd.arg(format!("--force-with-lease={}:{}", c.name, is.unwrap_or_default()));
        what.push(format!("{}:{}", if none(&c.new) { "" } else { &c.new }, c.name));
    }
    if what.is_empty() {
        return Ok("GitHub had all of this already.".into());
    }
    let out = cmd.arg(&w.upstream).args(&what).stdin(std::process::Stdio::null()).output().await.map_err(|e| format!("Could not run git: {e}"))?;
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    match out.status.success() {
        true => Ok(said),
        false => Err(format!("GitHub did not take it: {said}")),
    }
}

/// The commits stay in the project they came from.
pub async fn forget(state: &State, id: u64) -> bool {
    if !state.queue.lock().unwrap().all.get(&id).is_some_and(|w| w.kept && !w.busy) {
        return false;
    }
    match record(state, vec![(id, Event::Dropped)]) {
        Ok(after) => {
            for gone in &after {
                release(gone).await;
            }
            true
        }
        Err(e) => {
            tell::<()>(Err(e));
            false
        }
    }
}

/// gh cannot know that a branch is still here, so its error is explained.
pub fn explain(state: &State, asked: &[u8], answer: &[u8]) -> Option<String> {
    let asked: serde_json::Value = serde_json::from_slice(asked).ok()?;
    if !asked["query"].as_str()?.contains("createPullRequest") {
        return None;
    }
    let head = asked["variables"]["input"]["headRefName"].as_str()?;
    let full = format!("refs/heads/{}", head.rsplit(':').next()?);
    let mut answer: serde_json::Value = serde_json::from_slice(answer).ok()?;
    let said = answer["errors"][0]["message"].as_str()?.to_owned();
    let queue = state.queue.lock().unwrap();
    let w = queue.all.values().find(|w| w.changes.iter().any(|c| c.name == full))?;
    let repo = w.exchange.repo.as_deref().unwrap_or("");
    answer["errors"][0]["message"] =
        format!("{said}. GH Local Proxy: {} of {repo} is not on GitHub yet. Send it under Held changes in the app, then try again", short(&full)).into();
    Some(answer.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(name: &str, old: &str, new: &str) -> PushChange {
        PushChange { name: format!("refs/heads/{name}"), old: old.into(), new: new.into() }
    }

    #[test]
    fn the_events_alone_give_back_the_same_pushes() {
        let home = std::env::temp_dir().join(format!("glp-queue-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let arrived = |changes: Vec<PushChange>| Event::Arrived {
            exchange: Box::new(crate::listen::blank("github.com".into(), "git".into())),
            text: "diff".into(),
            upstream: "u".into(),
            dir: "d".into(),
            changes,
        };
        let mut q = Queue::open(&home, 14).unwrap();
        let (one, two) = (vec![change("main", "a", "b"), change("x", "0", "c")], vec![change("main", "a", "d")]);
        q.record(vec![(1, arrived(one.clone()))]).unwrap();
        q.record(vec![(1, Event::Kept { changes: one })]).unwrap();
        q.record(vec![(1, Event::Sending)]).unwrap();
        q.record(vec![(2, arrived(two.clone())), (2, Event::Kept { changes: two })]).unwrap();
        q.record(vec![(1, Event::Failed { why: "offline".into() })]).unwrap();
        q.record(vec![(1, Event::Replaced { by: 2, names: vec!["refs/heads/main".into()] })]).unwrap();
        q.record(vec![(3, arrived(vec![])), (3, Event::Dropped)]).unwrap();
        let shown = format!("{:?}", q.all);
        drop(q);
        let q = Queue::open(&home, 14).unwrap();
        assert_eq!(format!("{:?}", q.all), shown);
        assert_eq!((q.all.len(), q.last, q.all[&1].changes.len(), q.all[&1].exchange.steps.len()), (2, 3, 1, 5));
        drop(q);
        // Finished ones are forgotten in time. Waiting ones never are.
        let mut q = Queue::open(&home, 0).unwrap();
        assert_eq!((q.all.len(), q.last), (2, 3));
        q.record(vec![(1, Event::Sent { said: String::new() })]).unwrap();
        assert_eq!(q.all[&2].changes[0].old, "a");
        drop(q);
        let _ = std::fs::remove_dir_all(&home);
    }
}
