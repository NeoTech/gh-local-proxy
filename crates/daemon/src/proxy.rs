//! Carries one request to GitHub and back.

use crate::batch::{self, Flight, Outcome, Place, Way};
use crate::caller::{self, Caller};
use crate::state::{Cached, State};
use bytes::Bytes;
use futures_util::TryStreamExt;
use glp_core::throttle::{Decision, LimitInfo};
use glp_core::{Exchange, Phase, Served, classify::classify, now, redact};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Body as _, Frame, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Request, Response, StatusCode};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Body = UnsyncBoxBody<Bytes, Error>;

/// Larger bodies are streamed: uploads, downloads and logs.
const BUFFER: u64 = 8 << 20;
const SHOW: usize = 64 << 10;
const RETRIES: u32 = 3;

#[derive(Clone)]
pub struct Origin {
    /// Set when the connection was opened for a certain host.
    pub host: Option<String>,
    pub client: Option<String>,
    pub caller: Caller,
}

pub fn full(data: impl Into<Bytes>) -> Body {
    Full::new(data.into()).map_err(|never| match never {}).boxed_unsync()
}

/// An error in the shape GitHub uses, so gh prints it properly.
fn answer(status: StatusCode, message: &str) -> Response<Body> {
    let json = serde_json::json!({ "message": format!("GH Local Proxy: {message}") });
    let mut r = Response::new(full(json.to_string()));
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    r
}

/// Marks the request as abandoned if the client hangs up first.
pub struct Entry {
    state: Arc<State>,
    pub id: u64,
    begun: Instant,
    open: bool,
}

impl Entry {
    pub fn open(state: Arc<State>, exchange: Exchange) -> Self {
        let id = state.log().add(exchange);
        Self { state, id, begun: Instant::now(), open: true }
    }

    pub fn update(&self, change: impl FnOnce(&mut Exchange)) {
        self.state.log().update(self.id, change);
    }

    pub fn close(&mut self, change: impl FnOnce(&mut Exchange)) {
        if !std::mem::take(&mut self.open) {
            return;
        }
        let ms = self.begun.elapsed().as_millis() as u64;
        let mut log = self.state.log();
        log.unhold(self.id);
        let done = log.update(self.id, |e| {
            e.total_ms = ms;
            change(e);
        });
        if let Some(e) = done {
            log.stats.bytes_down += e.bytes_down;
            log.stats.wait_ms += e.wait_ms;
            log.stats.throttled += (e.wait_ms > 0) as u64;
            log.stats.revalidated += (e.served == Served::Revalidated) as u64;
            log.stats.shared += (e.served == Served::Shared) as u64;
            log.stats.from_memory += (e.served == Served::Memory) as u64;
            log.count_repo(&e);
            self.state.store.save(e);
        }
    }

    fn fail(&mut self, status: StatusCode, message: &str) -> Response<Body> {
        self.close(|e| {
            e.phase = Phase::Failed;
            e.status = Some(status.as_u16());
            e.error = Some(message.to_owned());
        });
        answer(status, message)
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.close(|e| e.phase = Phase::Abandoned);
    }
}

/// Gives the booked place back even when the client hangs up mid-request.
pub struct Booking<'a> {
    state: &'a State,
    account: &'a str,
    resource: &'a str,
    open: bool,
}

impl<'a> Booking<'a> {
    pub fn new(state: &'a State, account: &'a str, resource: &'a str) -> Self {
        Self { state, account, resource, open: true }
    }

    pub fn finish(mut self, status: Option<u16>, info: &LimitInfo, body: &[u8]) -> bool {
        self.open = false;
        self.state.throttle.lock().unwrap().finish(self.account, self.resource, status, info, body, now())
    }
}

impl Drop for Booking<'_> {
    fn drop(&mut self) {
        if self.open {
            let none = LimitInfo::default();
            self.state.throttle.lock().unwrap().finish(self.account, self.resource, None, &none, b"", now());
        }
    }
}

const HOP: &[&str] = &[
    "connection", "proxy-connection", "proxy-authorization", "proxy-authenticate", "keep-alive", "te",
    "trailer", "transfer-encoding", "upgrade",
];

fn strip_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP {
        headers.remove(*name);
    }
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

fn shown(headers: &HeaderMap) -> Vec<(String, String)> {
    let one = |(n, v): (&HeaderName, &HeaderValue)| {
        (n.to_string(), redact::header(n.as_str(), &String::from_utf8_lossy(v.as_bytes())))
    };
    headers.iter().map(one).collect()
}

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in parts {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.finalize().into()
}

/// "GitHub CLI 2.103.1 Agent/claude-code_2-1" becomes "gh · claude-code".
fn client_name(agent: &str) -> String {
    let base = if agent.starts_with("GitHub CLI") { "gh" } else { agent.split(['/', ' ']).next().unwrap_or("") };
    let base = if base.is_empty() { "unknown" } else { base };
    match agent.split_once("Agent/") {
        Some((_, a)) => format!("{base} · {}", a.split(['_', ' ', '/']).next().unwrap_or(a)),
        None => base.to_owned(),
    }
}

pub fn limits(headers: &HeaderMap) -> LimitInfo {
    let number = |n: &str| text(headers, n).parse::<f64>().ok();
    // Reset times are in GitHub's time. This computer's clock may be off.
    let http_date = time::format_description::well_known::Rfc2822;
    let date = text(headers, "date").replace("GMT", "+0000");
    let behind = time::OffsetDateTime::parse(&date, &http_date).map_or(0.0, |d| d.unix_timestamp() as f64 - now());
    // Under two seconds is only rounding and travel time.
    let behind = if behind.abs() < 2.0 { 0.0 } else { behind };
    LimitInfo {
        resource: Some(text(headers, "x-ratelimit-resource").to_owned()).filter(|s| !s.is_empty()),
        limit: number("x-ratelimit-limit").map(|n| n as u32),
        remaining: number("x-ratelimit-remaining").map(|n| n as u32),
        reset: number("x-ratelimit-reset").map(|r| r - behind),
        retry_after: number("retry-after"),
    }
}

/// The body as text for the log and the limit check.
pub fn unzip(headers: &HeaderMap, body: &Bytes) -> Bytes {
    use std::io::Read;
    if text(headers, "content-encoding") != "gzip" {
        return body.clone();
    }
    let mut out = Vec::new();
    let _ = flate2::read::GzDecoder::new(&body[..]).take(BUFFER).read_to_end(&mut out);
    out.into()
}

pub fn upstream(host: &str, path: &str) -> String {
    // Lets the tests stand in for GitHub. Not in release builds.
    #[cfg(debug_assertions)]
    if let Ok(base) = std::env::var("GH_LOCAL_PROXY_UPSTREAM") {
        return format!("{base}{path}");
    }
    format!("https://{host}{path}")
}

fn from_cache(c: &Cached, fresh: Option<&HeaderMap>) -> Response<Body> {
    let mut r = Response::new(full(c.body.clone()));
    *r.status_mut() = StatusCode::from_u16(c.status).unwrap_or(StatusCode::OK);
    *r.headers_mut() = c.headers.clone();
    for (name, value) in fresh.into_iter().flatten() {
        if name.as_str().starts_with("x-ratelimit") || name == header::DATE {
            r.headers_mut().insert(name.clone(), value.clone());
        }
    }
    r
}

pub async fn handle(state: Arc<State>, origin: Origin, req: Request<Incoming>) -> Result<Response<Body>, Error> {
    let begun = Instant::now();
    let (parts, incoming) = req.into_parts();
    let host = match &origin.host {
        Some(h) => h.clone(),
        None => text(&parts.headers, "host").to_ascii_lowercase(),
    };
    let host = host.trim_end_matches(":443").to_owned();
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str()).to_owned();
    let method = parts.method.clone();
    if host.is_empty() || host.contains(['/', '@', '?', '#', '\\']) {
        return Ok(answer(StatusCode::BAD_REQUEST, "The request names no valid host."));
    }

    let (body, stream) = match incoming.size_hint().exact() {
        Some(n) if n <= BUFFER => (incoming.collect().await?.to_bytes(), None),
        // `gh api --input -` does not say how much it sends.
        None if origin.client.is_none() && glp_core::classify::is_local(&path, b"") => {
            (http_body_util::Limited::new(incoming, BUFFER as usize).collect().await?.to_bytes(), None)
        }
        _ => (Bytes::new(), Some(incoming)),
    };
    let asked = Asked { begun, parts, host, path, method, stream };
    let mix = (origin.client.is_none() && asked.path == "/graphql").then(|| crate::gql::halves(&body)).flatten();
    match mix {
        Some(m) => mixed(state, origin, asked, m).await,
        None => one(state, origin, asked, body).await,
    }
}

/// A request that was taken in.
struct Asked {
    begun: Instant,
    parts: hyper::http::request::Parts,
    host: String,
    path: String,
    method: hyper::Method,
    /// Its body, when that is too large to hold.
    stream: Option<Incoming>,
}

/// Asks here and at GitHub, and makes one answer of it.
async fn mixed(state: Arc<State>, origin: Origin, asked: Asked, m: crate::gql::Halves) -> Result<Response<Body>, Error> {
    let near = crate::local::gh(&state, "POST".into(), "/graphql".into(), String::new(), m.here.into(), true).await;
    let near: serde_json::Value = serde_json::from_slice(&near.body).unwrap_or_default();
    let (mut head, body) = one(state, origin, asked, m.github.into()).await?.into_parts();
    let body = body.collect().await?.to_bytes();
    let mut all: serde_json::Value = match head.status {
        StatusCode::OK => serde_json::from_slice(&unzip(&head.headers, &body)).unwrap_or_default(),
        // No internet. gh goes on with those that were found.
        StatusCode::BAD_GATEWAY => {
            let errors: Vec<_> = m.keys.iter().map(|k| serde_json::json!({ "type": "NOT_FOUND", "path": [k], "message": "GitHub cannot be reached" })).collect();
            let none: serde_json::Map<_, _> = m.keys.iter().map(|k| (k.clone(), serde_json::Value::Null)).collect();
            serde_json::json!({ "data": none, "errors": errors })
        }
        _ => return Ok(Response::from_parts(head, full(body))),
    };
    if !all["data"].is_object() {
        all["data"] = serde_json::json!({});
    }
    for (k, v) in near["data"].as_object().into_iter().flatten() {
        all["data"][k] = v.clone();
    }
    if let Some(more) = near["errors"].as_array() {
        let mut errors = all["errors"].as_array().cloned().unwrap_or_default();
        errors.extend(more.iter().cloned());
        all["errors"] = errors.into();
    }
    head.status = StatusCode::OK;
    for name in [header::CONTENT_ENCODING, header::CONTENT_LENGTH, header::ETAG] {
        head.headers.remove(name);
    }
    head.headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    Ok(Response::from_parts(head, full(all.to_string())))
}

async fn one(state: Arc<State>, origin: Origin, asked: Asked, body: Bytes) -> Result<Response<Body>, Error> {
    let Asked { begun, mut parts, host, path, method, mut stream } = asked;
    let class = classify(method.as_str(), &host, &path, &body);
    if let Some(folder) = origin.caller.folder.as_ref().filter(|_| class.write) {
        // A new repository's push does not say which folder it comes from.
        let mut all = state.callers.lock().unwrap();
        all.retain(|f| f != folder);
        all.push(folder.clone());
        if all.len() > 16 {
            all.remove(0);
        }
    }
    let auth = text(&parts.headers, "authorization").to_owned();
    let who = hash(&[auth.as_bytes()]);
    let account = match auth.is_empty() {
        true => "anonymous".to_owned(),
        false => who[..3].iter().map(|b| format!("{b:02x}")).collect(),
    };
    let agent = client_name(text(&parts.headers, "user-agent"));
    let folder = origin.caller.folder.as_deref().zip(class.repo.as_deref());
    let exchange = Exchange {
        id: 0,
        rev: 0,
        started: now(),
        method: method.to_string(),
        path: redact::path(&host, &path),
        host: host.clone(),
        operation: class.operation.clone(),
        write: class.write,
        resource: class.resource.into(),
        repo: class.repo.clone(),
        client: match &origin.client {
            Some(c) => format!("{c} · {agent}"),
            None => agent,
        },
        command: origin.caller.command.clone(),
        folder: folder.and_then(|(dir, repo)| caller::checkout(dir, repo)),
        account: account.clone(),
        phase: Phase::Sent,
        served: Served::GitHub,
        status: None,
        wait_ms: 0,
        wait_reason: None,
        total_ms: 0,
        bytes_up: stream.as_ref().map_or(body.len() as u64, |s| s.size_hint().lower()),
        bytes_down: 0,
        error: None,
        batch: 0,
        steps: Vec::new(),
    };
    let id = {
        let mut log = state.log();
        let id = log.add(exchange);
        let d = log.detail(id);
        d.request_headers = shown(&parts.headers);
        d.request_body = redact::body(&body, stream.is_some(), SHOW);
        id
    };
    let mut entry = Entry { state: state.clone(), id, begun, open: true };
    let settings = state.settings.borrow().clone();

    // Local repositories are for this computer only.
    let here = origin.client.is_none();
    let approved = here && crate::play::passes(&state, text(&parts.headers, crate::play::PASS));
    let about_local = glp_core::classify::is_local(&path, &body) || (here && !approved && crate::play::lands_here(&state, method.as_str(), &path, &body));
    if about_local && !here {
        return Ok(entry.fail(StatusCode::NOT_FOUND, "local repositories can only be reached from the computer they are on."));
    }
    // Who am I, what can you do: gh asks this along with the real question.
    let general = here && api_general(&method, &path, &body);
    if about_local || (general && origin.caller.local) {
        return Ok(local(&state, entry, method.as_str(), &path, &parts.headers, body).await);
    }

    // A workflow has no login of its own on GitHub, but may be lent one.
    let (mut who, mut account) = (who, account);
    if let Some(run) = crate::runs::who_asks(&auth).filter(|_| here && class.resource != "none" || here && host == "uploads.github.com") {
        let token = match crate::runs::login(&state, run).await {
            Ok(t) => format!("token {t}"),
            Err(e) => return Ok(entry.fail(StatusCode::FORBIDDEN, &e)),
        };
        who = hash(&[token.as_bytes()]);
        account = who[..3].iter().map(|b| format!("{b:02x}")).collect();
        parts.headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&token)?);
    }

    // Same question, same credential, same format.
    let api = class.resource != "none";
    let cacheable = api && !class.write && stream.is_none();
    let key = hash(&[
        &who,
        method.as_str().as_bytes(),
        host.as_bytes(),
        path.as_bytes(),
        text(&parts.headers, "accept").as_bytes(),
        text(&parts.headers, "accept-encoding").as_bytes(),
        text(&parts.headers, "x-github-api-version").as_bytes(),
        text(&parts.headers, "graphql-features").as_bytes(),
        text(&parts.headers, "range").as_bytes(),
        &body,
    ]);
    let known = if cacheable { state.cached(&key) } else { None };
    if let Some(c) = known.as_ref().filter(|c| now() - c.at < settings.reuse_secs as f64) {
        entry.close(|e| {
            e.phase = Phase::Done;
            e.served = Served::Memory;
            e.status = Some(c.status);
            e.bytes_down = c.body.len() as u64;
        });
        return Ok(from_cache(c, None));
    }

    if class.write && settings.hold_writes && !approved {
        let decision = state.log().hold(id);
        entry.update(|e| e.phase = Phase::Held);
        if !decision.await.unwrap_or(false) {
            entry.close(|e| {
                e.phase = Phase::Rejected;
                e.status = Some(403);
            });
            return Ok(answer(StatusCode::FORBIDDEN, "this change was rejected in the app."));
        }
        entry.update(|e| e.phase = Phase::Sent);
    }

    let mut headers = parts.headers;
    strip_hop(&mut headers);
    headers.remove(header::HOST);
    headers.remove(crate::play::PASS);
    let asked_etag = headers.contains_key(header::IF_NONE_MATCH) || headers.contains_key(header::IF_MODIFIED_SINCE);
    let revalidate = known.filter(|c| settings.etag_cache && !asked_etag && c.etag.is_some() && method == "GET");
    if let Some(etag) = revalidate.as_ref().and_then(|c| c.etag.as_deref()) {
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag)?);
    }
    if stream.is_none() {
        headers.remove(header::CONTENT_LENGTH);
    }

    // Alike questions share one answer.
    let mut flight = None;
    while settings.batch && cacheable && !asked_etag && flight.is_none() {
        match batch::board(&state, key, &account) {
            Place::First(f) => flight = Some(f),
            Place::Later(mut answer) => {
                entry.update(|e| e.wait_reason = Some("The same request is under way".into()));
                let Ok(c) = answer.wait_for(Option::is_some).await.map(|c| c.clone()) else { continue };
                let Some(c) = c else { continue };
                note_answer(&state, id, &c);
                entry.close(|e| {
                    e.phase = Phase::Done;
                    e.served = Served::Shared;
                    e.status = Some(c.status);
                    e.bytes_down = c.body.len() as u64;
                });
                return Ok(from_cache(&c, None));
            }
        }
    }
    // Different ones may still fit into one request.
    let mut _pass = None;
    if let Some(f) = flight.as_ref().filter(|_| class.resource == "graphql" && method == "POST")
        && let Some(query) = batch::read(&body)
    {
        let mut parts = vec![who.to_vec(), host.as_bytes().to_vec(), path.as_bytes().to_vec()];
        for (name, value) in &headers {
            if name != header::USER_AGENT {
                parts.extend([name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()]);
            }
        }
        // Headers keep the order they came in.
        let lane = hash(&parts.iter().map(Vec::as_slice).collect::<Vec<_>>());
        let way = Way { lane, account: account.clone(), host: host.clone(), path: path.clone(), headers: headers.clone() };
        match batch::ride(&state, id, way, query).await {
            Some(Outcome::Answer { headers, body, size }) => {
                let c = Cached { at: now(), account: account.clone(), etag: None, status: 200, headers, body };
                if f.current() && !has_errors(&c.body) {
                    state.remember(key, c.clone());
                }
                note_answer(&state, id, &c);
                entry.close(|e| {
                    e.phase = Phase::Done;
                    e.served = Served::Batch;
                    e.batch = size;
                    e.status = Some(200);
                    e.bytes_down = c.body.len() as u64;
                });
                f.share(c.clone());
                return Ok(from_cache(&c, None));
            }
            Some(Outcome::Alone(p)) => _pass = Some(p),
            None => {}
        }
    }

    let deadline = now() + settings.throttle.max_wait_secs as f64;
    let mut attempt = 0;
    loop {
        attempt += 1;
        // Downloads and sign-in have no quota and must not take up places.
        let _slot = match api && settings.throttle.enabled {
            true => Some(state.slots().acquire_owned().await?),
            false => None,
        };
        if let Err(wait) = turn(&state, &|change| entry.update(change), &account, class.resource, class.write, deadline).await {
            let message = format!("{} Try again in {} s.", wait.0, wait.1);
            let mut r = entry.fail(StatusCode::TOO_MANY_REQUESTS, &message);
            r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait.1));
            share_failure(&flight, &account, &r, &message);
            return Ok(r);
        }
        let booking = Booking::new(&state, &account, class.resource);
        entry.update(|e| e.phase = Phase::Sent);

        let streaming = stream.is_some();
        let mut out = state.client.request(method.clone(), upstream(&host, &path)).headers(headers.clone());
        out = match stream.take() {
            Some(s) => out.body(reqwest::Body::wrap_stream(s.into_data_stream())),
            // A POST without a body still needs a Content-Length.
            None if body.is_empty() && matches!(method.as_str(), "GET" | "HEAD") => out,
            None => out.body(body.clone()),
        };
        let mut res = match out.send().await {
            Ok(r) => r,
            Err(e) => {
                booking.finish(None, &LimitInfo::default(), b"");
                // No internet. Work on local repositories must go on.
                if general && !state.local.lock().unwrap().is_empty() {
                    return Ok(local(&state, entry, method.as_str(), &path, &headers, body).await);
                }
                let e = e.without_url();
                let cause = std::iter::successors(std::error::Error::source(&e), |e| e.source()).last();
                let cause = cause.map_or(e.to_string(), |c| c.to_string());
                let message = format!("could not reach {host}: {cause}");
                let r = entry.fail(StatusCode::BAD_GATEWAY, &message);
                share_failure(&flight, &account, &r, &message);
                return Ok(r);
            }
        };
        let status = res.status();
        let mut back = std::mem::take(res.headers_mut());
        let info = limits(&back);
        strip_hop(&mut back);
        let small = res.content_length().is_none_or(|n| n <= BUFFER);
        let json = text(&back, "content-type").contains("json");
        let bodyless = method == "HEAD" || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED;
        if !(api && (bodyless || (small && json))) {
            booking.finish(Some(status.as_u16()), &info, b"");
            return Ok(pass_through(entry, status, back, res));
        }

        let data = match res.bytes().await {
            Ok(b) => b,
            Err(e) => {
                booking.finish(None, &info, b"");
                return Ok(entry.fail(StatusCode::BAD_GATEWAY, &format!("the answer broke off: {}", e.without_url())));
            }
        };
        let plain = unzip(&back, &data);
        let (mut data, mut plain) = (data, plain);
        if class.write
            && has_errors(&plain)
            && let Some(better) = crate::queue::explain(&state, &body, &plain)
        {
            back.remove(header::CONTENT_ENCODING);
            data = better.into();
            plain = data.clone();
        }
        let refused = booking.finish(Some(status.as_u16()), &info, &plain);
        if refused {
            state.log().stats.limit_hits += 1;
            // GitHub did not carry out a refused request, so it is safe to repeat.
            if settings.throttle.enabled && !streaming && attempt <= RETRIES {
                entry.update(|e| e.wait_reason = Some("GitHub refused, trying again later".into()));
                continue;
            }
        }
        if class.write && !refused {
            state.expire(&account);
        }

        let mut served = Served::GitHub;
        let mut reply = match &revalidate {
            Some(c) if status == StatusCode::NOT_MODIFIED => {
                served = Served::Revalidated;
                state.remember(key, Cached { at: now(), ..c.clone() });
                from_cache(c, Some(&back))
            }
            _ => {
                let clean = class.resource != "graphql" || !has_errors(&plain);
                // A change since the question makes the answer old.
                let clean = clean && flight.as_ref().is_none_or(Flight::current);
                if cacheable && status == StatusCode::OK && method != "HEAD" && clean {
                    let etag = back.get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_owned);
                    let mut headers = back.clone();
                    headers.remove(header::CONTENT_LENGTH);
                    let entry = Cached { at: now(), account: account.clone(), etag, status: 200, headers, body: data.clone() };
                    state.remember(key, entry);
                }
                let mut r = Response::new(full(data.clone()));
                *r.status_mut() = status;
                *r.headers_mut() = back.clone();
                r
            }
        };
        if !bodyless || served == Served::Revalidated {
            reply.headers_mut().remove(header::CONTENT_LENGTH);
        }
        {
            let mut log = state.log();
            let d = log.detail(id);
            d.response_headers = shown(reply.headers());
            d.response_body = match (&revalidate, served) {
                (Some(c), Served::Revalidated) => redact::body(&unzip(&c.headers, &c.body), false, SHOW),
                _ => redact::body(&plain, false, SHOW),
            };
        }
        let code = reply.status().as_u16();
        if let Some(f) = &flight {
            let body = match (&revalidate, served) {
                (Some(c), Served::Revalidated) => c.body.clone(),
                _ => data.clone(),
            };
            f.share(Cached { at: now(), account: account.clone(), etag: None, status: code, headers: reply.headers().clone(), body });
        }
        entry.close(|e| {
            e.phase = Phase::Done;
            e.status = Some(code);
            e.served = served;
            e.bytes_down = data.len() as u64;
        });
        return Ok(reply);
    }
}

fn has_errors(plain: &[u8]) -> bool {
    plain.windows(9).any(|w| w == b"\"errors\":")
}

/// Everybody who waits for the same would only fail the same way.
fn share_failure(flight: &Option<Flight>, account: &str, r: &Response<Body>, message: &str) {
    if let Some(f) = flight {
        let body = serde_json::json!({ "message": format!("GH Local Proxy: {message}") }).to_string().into();
        f.share(Cached { at: now(), account: account.to_owned(), etag: None, status: r.status().as_u16(), headers: r.headers().clone(), body });
    }
}

fn note_answer(state: &State, id: u64, c: &Cached) {
    let mut log = state.log();
    let d = log.detail(id);
    d.response_headers = shown(&c.headers);
    d.response_body = redact::body(&unzip(&c.headers, &c.body), false, SHOW);
}

/// Questions about gh's user or GitHub's abilities, with nothing private in them.
fn api_general(method: &hyper::Method, path: &str, body: &[u8]) -> bool {
    if path != "/graphql" {
        return method == "GET" && path == "/user";
    }
    let json: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let doc = crate::gql::parse(json["query"].as_str().unwrap_or("")).unwrap_or_default();
    let roots = doc.roots();
    !roots.is_empty() && roots.iter().all(|r| matches!(*r, "viewer" | "__type"))
}

/// Answers from this computer.
async fn local(state: &Arc<State>, mut entry: Entry, method: &str, path: &str, headers: &HeaderMap, body: Bytes) -> Response<Body> {
    let accept = text(headers, "accept").to_owned();
    // Workflows sign in with a token of their own.
    let quiet = text(headers, "authorization").to_owned();
    let quiet = crate::runs::who_asks(&quiet).is_some();
    let a = crate::local::gh(state, method.to_owned(), path.to_owned(), accept, body.clone(), quiet).await;
    // Changes name their target by id, which starts with the repository.
    let named = String::from_utf8_lossy(&body);
    let start = format!("\"{}/", glp_core::LOCAL_OWNER);
    let repo = named.split(&start).nth(1).and_then(|t| t.split(['/', '"']).next()).filter(|n| crate::git::good(n) && *n != "-");
    let mut r = Response::new(full(a.body.clone()));
    *r.status_mut() = StatusCode::from_u16(a.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(a.kind));
    if a.more
        && let Ok(link) = HeaderValue::from_str(&format!("<https://api.github.com{}>; rel=\"next\"", next_page(path)))
    {
        r.headers_mut().insert(header::LINK, link);
    }
    {
        let mut log = state.log();
        let d = log.detail(entry.id);
        d.response_headers = shown(r.headers());
        d.response_body = redact::body(&Bytes::from(a.body.clone()), false, SHOW);
    }
    entry.close(|e| {
        e.phase = Phase::Done;
        e.served = Served::Local;
        e.status = Some(a.status);
        e.bytes_down = a.body.len() as u64;
        if let (None, Some(n)) = (&e.repo, repo) {
            e.repo = Some(format!("{}/{n}", glp_core::LOCAL_OWNER));
        }
    });
    r
}

fn next_page(path: &str) -> String {
    let (plain, query) = path.split_once('?').unwrap_or((path, ""));
    let (mut page, mut rest) = (1u64, Vec::new());
    for part in query.split('&').filter(|p| !p.is_empty()) {
        match part.strip_prefix("page=") {
            Some(n) => page = n.parse().unwrap_or(1),
            None => rest.push(part.to_owned()),
        }
    }
    rest.push(format!("page={}", page + 1));
    format!("{plain}?{}", rest.join("&"))
}

/// Changes the log entries of those who wait.
pub type Note<'a> = &'a (dyn Fn(&mut dyn FnMut(&mut Exchange)) + Sync);

/// Waits until the rules let the request go. Requests for the same quota queue
/// up in order. The error is the reason and how many seconds are left.
pub async fn turn(state: &State, note: Note<'_>, account: &str, resource: &str, write: bool, deadline: f64) -> Result<(), (&'static str, u64)> {
    let queue = {
        let mut turns = state.turns.lock().unwrap();
        turns.entry((account.to_owned(), resource.to_owned())).or_default().clone()
    };
    let begun = Instant::now();
    let left = Duration::from_secs_f64((deadline - now()).max(0.0));
    let Ok(_turn) = tokio::time::timeout(left, queue.lock()).await else {
        return Err(("too many requests are waiting.", 60));
    };
    let mut waited = false;
    loop {
        // Read again each round, so changed settings help those already waiting.
        let settings = state.settings.borrow().throttle.clone();
        let decision = state.throttle.lock().unwrap().ask(account, resource, write, now(), &settings);
        let Decision::Wait { until, reason } = decision else {
            // Queueing behind someone else's wait counts too.
            let ms = begun.elapsed().as_millis() as u64;
            if waited || ms > 50 {
                note(&mut |e| e.wait_ms += ms);
            }
            return Ok(());
        };
        if until > deadline {
            note(&mut |e| e.wait_ms += begun.elapsed().as_millis() as u64);
            return Err((reason_text(reason), (until - now()).ceil().max(1.0) as u64));
        }
        waited = true;
        note(&mut |e| {
            e.phase = Phase::Throttled;
            e.wait_reason = Some(reason.to_owned());
        });
        tokio::time::sleep(Duration::from_secs_f64((until - now()).clamp(0.005, 1.0))).await;
    }
}

fn reason_text(reason: &'static str) -> &'static str {
    match reason {
        "Quota used up" => "the GitHub quota is used up.",
        "GitHub asked us to slow down" => "GitHub asked us to slow down.",
        _ => "the request would wait too long.",
    }
}

fn pass_through(mut entry: Entry, status: StatusCode, headers: HeaderMap, res: reqwest::Response) -> Response<Body> {
    {
        let mut log = entry.state.log();
        let d = log.detail(entry.id);
        d.response_headers = shown(&headers);
        d.response_body = "[passed on without reading]".into();
    }
    entry.update(|e| e.status = Some(status.as_u16()));
    // The entry travels with the stream and closes when it ends. With a known
    // length nobody asks for more after the last byte, so that ends it too.
    let expected = res.content_length();
    if expected == Some(0) {
        entry.close(|e| e.phase = Phase::Done);
    }
    let chunks = futures_util::stream::try_unfold((res, entry, 0u64), move |(mut res, mut entry, sum)| async move {
        match res.chunk().await {
            Ok(Some(chunk)) => {
                let sum = sum + chunk.len() as u64;
                if expected == Some(sum) {
                    entry.close(|e| {
                        e.phase = Phase::Done;
                        e.bytes_down = sum;
                    });
                }
                Ok(Some((Frame::data(chunk), (res, entry, sum))))
            }
            Ok(None) => {
                entry.close(|e| {
                    e.phase = Phase::Done;
                    e.bytes_down = sum;
                });
                Ok(None)
            }
            Err(e) => {
                entry.close(|x| {
                    x.phase = Phase::Failed;
                    x.bytes_down = sum;
                    x.error = Some("The download broke off".into());
                });
                Err(Error::from(e.without_url()))
            }
        }
    });
    let mut r = Response::new(StreamBody::new(chunks.into_stream()).boxed_unsync());
    *r.status_mut() = status;
    *r.headers_mut() = headers;
    r
}

#[cfg(test)]
mod tests {
    #[test]
    fn reset_follows_githubs_clock() {
        let ahead = time::OffsetDateTime::now_utc() + time::Duration::seconds(100);
        let date = ahead.format(&time::format_description::well_known::Rfc2822).unwrap().replace("+0000", "GMT");
        let mut h = hyper::HeaderMap::new();
        h.insert("date", date.parse().unwrap());
        h.insert("x-ratelimit-reset", (ahead.unix_timestamp() + 50).to_string().parse().unwrap());
        let reset = super::limits(&h).reset.unwrap();
        assert!((reset - glp_core::now() - 50.0).abs() < 2.5, "{reset}");
    }

    #[test]
    fn client_names() {
        assert_eq!(super::client_name("GitHub CLI 2.103.1 Agent/claude-code_2-1-355_agent"), "gh · claude-code");
        assert_eq!(super::client_name("GitHub CLI 2.103.1"), "gh");
        assert_eq!(super::client_name("curl/8.1"), "curl");
        assert_eq!(super::client_name(""), "unknown");
    }
}
