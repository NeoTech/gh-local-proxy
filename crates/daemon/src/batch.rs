//! Fewer requests for the same questions. Identical reads that overlap share
//! one answer. Different GraphQL reads that pile up go out as one query.
//!
//! The first question never waits for company. While it is under way, others
//! gather, and they go on gathering while the limits make them wait. So the
//! busier it gets, the more fits into one request.

use crate::proxy::{Booking, limits, turn, unzip, upstream};
use crate::state::{Cached, State};
use bytes::Bytes;
use glp_core::{Exchange, Phase, now};
use hyper::StatusCode;
use hyper::header::{self, HeaderMap};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot, watch};

/// GitHub stops a query after ten seconds, so a batch must not get too heavy.
const MOST: usize = 10;
const MOST_BYTES: usize = 60_000;
const TRIES: u32 = 3;

pub type Key = [u8; 32];

#[derive(Default)]
pub struct Batches {
    flights: Mutex<HashMap<Key, (String, Arc<watch::Sender<Option<Cached>>>)>>,
    lanes: Mutex<HashMap<Key, Lane>>,
    news: Notify,
}

// ---- Identical questions ----

pub enum Place {
    /// Ask, and share the answer.
    First(Flight),
    /// Somebody is asking this already.
    Later(watch::Receiver<Option<Cached>>),
}

/// When dropped without an answer, one of those waiting asks instead.
pub struct Flight {
    state: Arc<State>,
    key: Key,
    tell: Arc<watch::Sender<Option<Cached>>>,
}

pub fn board(state: &Arc<State>, key: Key, account: &str) -> Place {
    let mut all = state.batches.flights.lock().unwrap();
    if let Some((_, tell)) = all.get(&key) {
        return Place::Later(tell.subscribe());
    }
    let tell = Arc::new(watch::channel(None).0);
    all.insert(key, (account.to_owned(), tell.clone()));
    Place::First(Flight { state: state.clone(), key, tell })
}

impl Flight {
    pub fn share(&self, answer: Cached) {
        self.leave();
        self.tell.send_replace(Some(answer));
    }

    /// Whether nothing was changed since the question was asked.
    pub fn current(&self) -> bool {
        self.state.batches.flights.lock().unwrap().get(&self.key).is_some_and(|(_, t)| Arc::ptr_eq(t, &self.tell))
    }

    fn leave(&self) {
        let mut all = self.state.batches.flights.lock().unwrap();
        // After a change, somebody else may be asking anew under this key.
        if all.get(&self.key).is_some_and(|(_, t)| Arc::ptr_eq(t, &self.tell)) {
            all.remove(&self.key);
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Batches {
    /// After a change, nobody may join a question from before it.
    pub fn expire(&self, account: &str) {
        self.flights.lock().unwrap().retain(|_, (a, _)| a != account);
    }
}

// ---- Different questions ----

/// Questions that may travel together: same credential, host and headers.
#[derive(Default)]
struct Lane {
    waiting: Vec<Job>,
    collecting: bool,
    under_way: usize,
}

struct Job {
    id: u64,
    since: tokio::time::Instant,
    query: Query,
    done: oneshot::Sender<Outcome>,
}

pub enum Outcome {
    /// Send it the normal way. Others gather for as long as this is kept.
    Alone(Pass),
    Answer { headers: HeaderMap, body: Bytes, size: u32 },
}

pub struct Pass {
    state: Arc<State>,
    lane: Key,
}

impl Pass {
    fn new(state: &Arc<State>, lane: Key) -> Self {
        state.batches.lanes.lock().unwrap().entry(lane).or_default().under_way += 1;
        Self { state: state.clone(), lane }
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        let mut lanes = self.state.batches.lanes.lock().unwrap();
        if let Some(l) = lanes.get_mut(&self.lane) {
            l.under_way -= 1;
            if l.under_way == 0 && l.waiting.is_empty() && !l.collecting {
                lanes.remove(&self.lane);
            }
        }
        drop(lanes);
        self.state.batches.news.notify_waiters();
    }
}

/// Where a batch goes.
#[derive(Clone)]
pub struct Way {
    pub lane: Key,
    pub account: String,
    pub host: String,
    pub path: String,
    pub headers: HeaderMap,
}

pub async fn ride(state: &Arc<State>, id: u64, way: Way, query: Query) -> Option<Outcome> {
    let (done, answer) = oneshot::channel();
    let start = {
        let mut lanes = state.batches.lanes.lock().unwrap();
        let l = lanes.entry(way.lane).or_default();
        l.waiting.push(Job { id, since: tokio::time::Instant::now(), query, done });
        !std::mem::replace(&mut l.collecting, true)
    };
    state.batches.news.notify_waiters();
    // Not part of any one request: gh may hang up while others still wait.
    if start {
        tokio::spawn(collect(state.clone(), way));
    }
    answer.await.ok()
}

async fn collect(state: Arc<State>, way: Way) {
    loop {
        // Gather for as long as the previous one is under way, within reason.
        loop {
            let news = state.batches.news.notified();
            tokio::pin!(news);
            news.as_mut().enable();
            let patience = Duration::from_millis(state.settings.borrow().batch_ms as u64);
            let until = {
                let mut lanes = state.batches.lanes.lock().unwrap();
                let l = lanes.entry(way.lane).or_default();
                l.waiting.retain(|j| !j.done.is_closed());
                let Some(first) = l.waiting.first() else {
                    l.collecting = false;
                    if l.under_way == 0 {
                        lanes.remove(&way.lane);
                    }
                    return;
                };
                let until = first.since + patience;
                if l.under_way == 0 || l.waiting.len() >= MOST || until <= tokio::time::Instant::now() {
                    break;
                }
                until
            };
            let _ = tokio::time::timeout_at(until, news).await;
        }
        let waiting = |state: &State| state.batches.lanes.lock().unwrap().get(&way.lane).map_or(0, |l| l.waiting.len());
        if waiting(&state) == 1 {
            for job in take(&state, &way.lane) {
                let _ = job.done.send(Outcome::Alone(Pass::new(&state, way.lane)));
            }
            continue;
        }
        let settings = state.settings.borrow().throttle.clone();
        let slot = match settings.enabled {
            true => state.slots().acquire_owned().await.ok(),
            false => None,
        };
        let note = |change: &mut dyn FnMut(&mut Exchange)| {
            let ids: Vec<u64> = state.batches.lanes.lock().unwrap().get(&way.lane).into_iter().flat_map(|l| l.waiting.iter().take(MOST).map(|j| j.id)).collect();
            note(&state, &ids, change);
        };
        let deadline = now() + settings.max_wait_secs as f64;
        let go = turn(&state, &note, &way.account, "graphql", false, deadline).await.is_ok();
        let jobs = take(&state, &way.lane);
        if jobs.is_empty() || !go {
            if go {
                drop(Booking::new(&state, &way.account, "graphql"));
            }
            // Each then says itself why it cannot go.
            alone(&state, &way, jobs);
            continue;
        }
        let pass = Pass::new(&state, way.lane);
        let (state, way) = (state.clone(), way.clone());
        tokio::spawn(async move {
            send(&state, &way, jobs, deadline, slot).await;
            drop(pass);
        });
    }
}

fn note(state: &State, ids: &[u64], change: &mut dyn FnMut(&mut Exchange)) {
    let mut log = state.log();
    for id in ids {
        log.update(*id, |e| {
            // Those who hung up are done.
            if matches!(e.phase, Phase::Sent | Phase::Throttled) {
                change(e);
                e.wait_ms = e.wait_ms.min(((now() - e.started) * 1000.0).max(0.0) as u64);
            }
        });
    }
}

fn take(state: &State, lane: &Key) -> Vec<Job> {
    let mut lanes = state.batches.lanes.lock().unwrap();
    let Some(l) = lanes.get_mut(lane) else { return Vec::new() };
    l.waiting.retain(|j| !j.done.is_closed());
    let (mut n, mut bytes) = (0, 0);
    for j in l.waiting.iter().take(MOST) {
        bytes += j.query.size;
        if n > 0 && bytes > MOST_BYTES {
            break;
        }
        n += 1;
    }
    l.waiting.drain(..n).collect()
}

fn alone(state: &Arc<State>, way: &Way, jobs: Vec<Job>) {
    for job in jobs {
        let _ = job.done.send(Outcome::Alone(Pass::new(state, way.lane)));
    }
}

/// The turn is booked already for the first try.
async fn send(state: &Arc<State>, way: &Way, jobs: Vec<Job>, deadline: f64, _slot: Option<tokio::sync::OwnedSemaphorePermit>) {
    let ids: Vec<u64> = jobs.iter().map(|j| j.id).collect();
    let note = |change: &mut dyn FnMut(&mut Exchange)| note(state, &ids, change);
    let queries: Vec<&Query> = jobs.iter().map(|j| &j.query).collect();
    let body = Bytes::from(merge(&queries));
    for attempt in 1..=TRIES {
        if attempt > 1 && turn(state, &note, &way.account, "graphql", false, deadline).await.is_err() {
            break;
        }
        note(&mut |e| e.phase = Phase::Sent);
        let booking = Booking::new(state, &way.account, "graphql");
        let out = state.client.post(upstream(&way.host, &way.path)).headers(way.headers.clone()).body(body.clone());
        let Ok(mut res) = out.send().await else { break };
        let (status, headers) = (res.status(), std::mem::take(res.headers_mut()));
        let info = limits(&headers);
        let Ok(data) = res.bytes().await else { break };
        let plain = unzip(&headers, &data);
        if booking.finish(Some(status.as_u16()), &info, &plain) {
            state.log().stats.limit_hits += 1;
            note(&mut |e| e.wait_reason = Some("GitHub refused, trying again later".into()));
            continue;
        }
        let answers = match status {
            StatusCode::OK => serde_json::from_slice(&plain).ok().and_then(|v| split(v, jobs.len())),
            _ => None,
        };
        // One bad question spoils the whole query. Alone, each gets its own answer.
        let Some(answers) = answers else { break };
        let mut headers = headers;
        for h in [header::CONTENT_ENCODING, header::CONTENT_LENGTH, header::ETAG] {
            headers.remove(h);
        }
        {
            let mut log = state.log();
            log.stats.batches += 1;
            log.stats.batched += jobs.len() as u64;
        }
        let size = jobs.len() as u32;
        for (job, answer) in jobs.into_iter().zip(answers) {
            let _ = job.done.send(Outcome::Answer { headers: headers.clone(), body: answer.to_string().into(), size });
        }
        return;
    }
    alone(state, way, jobs);
}

// ---- Merging and splitting queries ----

/// A question that can go together with others.
#[derive(Debug)]
pub struct Query {
    /// What is declared between the brackets.
    declared: Vec<String>,
    selected: Vec<String>,
    fragments: Vec<String>,
    variables: Map<String, Value>,
    size: usize,
}

/// None when it has to go alone: a change, or anything out of the ordinary.
pub fn read(body: &[u8]) -> Option<Query> {
    let Value::Object(mut all) = serde_json::from_slice(body).ok()? else { return None };
    let Value::String(text) = all.remove("query")? else { return None };
    let variables = match all.remove("variables") {
        Some(Value::Object(v)) => v,
        None | Some(Value::Null) => Map::new(),
        _ => return None,
    };
    all.remove("operationName");
    if !all.is_empty() || text.contains("\"\"\"") {
        return None;
    }
    let t = crate::gql::tokens(&text).ok()?;
    let (mut i, mut found) = (0, None);
    let mut fragments = Vec::new();
    while i < t.len() {
        if t[i] == "fragment" {
            let open = i + t[i..].iter().position(|x| x == "{")?;
            let end = close(&t, open)?;
            fragments.extend_from_slice(&t[i..=end]);
            i = end + 1;
            continue;
        }
        if found.is_some() {
            return None;
        }
        let mut declared = Vec::new();
        if t[i] == "query" {
            i += 1;
            if !matches!(t.get(i)?.as_str(), "(" | "{" | "@") {
                i += 1;
            }
            if t.get(i)? == "(" {
                let end = close(&t, i)?;
                declared = t[i + 1..end].to_vec();
                i = end + 1;
            }
        }
        if t.get(i)? != "{" {
            return None;
        }
        let end = close(&t, i)?;
        found = Some((declared, t[i + 1..end].to_vec()));
        i = end + 1;
    }
    let (declared, selected) = found?;
    let q = Query { declared, selected, fragments, variables, size: body.len() };
    // Fields at the top get their own names, so they must be plain fields.
    q.roots("").map(|_| q)
}

/// The place of the bracket that belongs to the one at `open`.
fn close(t: &[String], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, x) in t.iter().enumerate().skip(open) {
        match x.as_str() {
            "{" | "(" | "[" => depth += 1,
            "}" | ")" | "]" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Variables and fragments get names of their own.
fn rename(t: &[String], prefix: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(t.len());
    for (i, x) in t.iter().enumerate() {
        let before = if i > 0 { t[i - 1].as_str() } else { "" };
        let ours = before == "$" || before == "fragment" && (i == 1 || t[i - 2] == "}") || before == "..." && !matches!(x.as_str(), "on" | "@" | "{");
        out.push(if ours { format!("{prefix}{x}") } else { x.clone() });
    }
    out
}

impl Query {
    fn roots(&self, prefix: &str) -> Option<Vec<String>> {
        let t = rename(&self.selected, prefix);
        let (mut i, mut out) = (0, Vec::new());
        while i < t.len() {
            let key = &t[i];
            if !key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                return None;
            }
            i += 1;
            let mut name = key;
            if t.get(i).is_some_and(|x| x == ":") {
                name = t.get(i + 1)?;
                i += 2;
            }
            // It would tell about the whole batch.
            if name == "rateLimit" {
                return None;
            }
            out.extend([format!("{prefix}{key}"), ":".into(), name.clone()]);
            while let Some(x) = t.get(i) {
                let end = match x.as_str() {
                    "(" | "{" => close(&t, i)?,
                    "@" => i + 1,
                    _ => break,
                };
                out.extend_from_slice(t.get(i..=end)?);
                i = end + 1;
                if x == "{" {
                    break;
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }
}

fn merge(all: &[&Query]) -> String {
    let (mut declared, mut selected, mut fragments) = (Vec::new(), Vec::new(), Vec::new());
    let mut variables = Map::new();
    for (i, q) in all.iter().enumerate() {
        let p = format!("q{i}_");
        declared.extend(rename(&q.declared, &p));
        selected.extend(q.roots(&p).unwrap_or_default());
        fragments.extend(rename(&q.fragments, &p));
        variables.extend(q.variables.iter().map(|(k, v)| (format!("{p}{k}"), v.clone())));
    }
    let declared = if declared.is_empty() { String::new() } else { format!("({})", declared.join(" ")) };
    let query = format!("query Batch{declared} {{ {} }} {}", selected.join(" "), fragments.join(" "));
    json!({ "query": query.trim_end(), "variables": variables }).to_string()
}

/// None when an error cannot be traced to one question.
fn split(mut answer: Value, count: usize) -> Option<Vec<Value>> {
    let whose = |key: &str| {
        let (n, name) = key.strip_prefix('q')?.split_once('_')?;
        let n: usize = n.parse().ok()?;
        (n < count).then(|| (n, name.to_owned()))
    };
    let Value::Object(data) = answer.get_mut("data")?.take() else { return None };
    let mut out = vec![(Map::new(), Vec::new()); count];
    for (key, value) in data {
        let (n, name) = whose(&key)?;
        out[n].0.insert(name, value);
    }
    if let Some(Value::Array(errors)) = answer.get_mut("errors").map(Value::take) {
        for mut e in errors {
            // Too much at once: alone it may well fit.
            if e["type"].as_str().is_some_and(|t| t.contains("LIMIT")) {
                return None;
            }
            let (n, name) = whose(e["path"][0].as_str()?)?;
            e["path"][0] = name.into();
            // Places in a text the asker never saw.
            e.as_object_mut()?.remove("locations");
            out[n].1.push(e);
        }
    }
    let one = |(data, errors): (Map<String, Value>, Vec<Value>)| match errors.is_empty() {
        true => json!({ "data": data }),
        false => json!({ "data": data, "errors": errors }),
    };
    Some(out.into_iter().map(one).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(query: &str, variables: Value) -> Option<Query> {
        read(json!({ "query": query, "variables": variables }).to_string().as_bytes())
    }

    #[test]
    fn merges_and_splits() {
        let a = q(
            "query PR($owner: String!, $n: Int = 3) { repository(owner: $owner, name: \"a$b { ...x\") @include(if: true) { ...pr on: nodes(first: $n) { id } } viewer { login } }
             fragment pr on Repository { name ... on Node { id } ...more } fragment more on Repository { url(x: $n) fragment }",
            json!({"owner": "o"}),
        )
        .unwrap();
        let b = q("{ r: repository(owner: \"o\", name: \"b\") { name } __typename }", Value::Null).unwrap();
        let m: Value = serde_json::from_str(&merge(&[&a, &b])).unwrap();
        assert_eq!(
            m["query"],
            "query Batch($ q0_owner : String ! $ q0_n : Int = 3) { q0_repository : repository ( owner : $ q0_owner name : \"a$b { ...x\" ) @ include ( if : true ) \
             { ... q0_pr on : nodes ( first : $ q0_n ) { id } } q0_viewer : viewer { login } q1_r : repository ( owner : \"o\" name : \"b\" ) { name } q1___typename : __typename } \
             fragment q0_pr on Repository { name ... on Node { id } ... q0_more } fragment q0_more on Repository { url ( x : $ q0_n ) fragment }"
        );
        assert_eq!(m["variables"], json!({"q0_owner": "o"}));
        crate::gql::parse(m["query"].as_str().unwrap()).unwrap();

        let back = json!({
            "data": {"q0_repository": null, "q0_viewer": {"login": "me"}, "q1_r": {"name": "b"}, "q1___typename": "Query"},
            "errors": [{"type": "NOT_FOUND", "path": ["q0_repository"], "locations": [], "message": "no"}]
        });
        let s = split(back, 2).unwrap();
        assert_eq!(s[0], json!({"data": {"repository": null, "viewer": {"login": "me"}}, "errors": [{"type": "NOT_FOUND", "path": ["repository"], "message": "no"}]}));
        assert_eq!(s[1], json!({"data": {"r": {"name": "b"}, "__typename": "Query"}}));
    }

    #[test]
    fn leaves_the_unusual_alone() {
        for text in [
            "mutation { x }",
            "query A { x } query B { y }",
            "query { ...f } fragment f on Query { x }",
            "query { ... on Query { x } }",
            "query @live { x }",
            "{ rateLimit { cost } }",
            "{ x(a: \"\"\"b\"\"\") }",
            "{ x(a: \"å\") { b }",
            "",
        ] {
            assert!(q(text, Value::Null).is_none(), "{text}");
        }
        assert!(read(br#"{"query":"{x}","extensions":{}}"#).is_none());
        assert!(read(b"[]").is_none());
    }

    #[test]
    fn errors_for_everybody_are_not_split() {
        // As GitHub words them.
        for bad in [
            json!({"errors": [{"path": ["query", "q0_repository", "nope"], "message": "Field 'nope' doesn't exist"}]}),
            json!({"data": null, "errors": [{"path": ["q0_search"], "message": "x"}]}),
            json!({"data": {"q0_a": 1}, "errors": [{"message": "Something went wrong"}]}),
            json!({"data": {"q0_a": 1}, "errors": [{"type": "RESOURCE_LIMITS_EXCEEDED", "path": ["q0_a"]}]}),
            json!({"data": {"q7_a": 1}}),
        ] {
            assert!(split(bad.clone(), 2).is_none(), "{bad}");
        }
    }
}
