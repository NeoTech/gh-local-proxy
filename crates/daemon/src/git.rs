//! Serves git. For repositories on GitHub it takes pushes only: git runs against a copy of the repository kept here, and a
//! hook in that copy tells the daemon, which keeps the push until it is sent
//! from the app. Without that, the hook passes it on to GitHub.

use crate::listen::{blank, refuse, same};
use crate::proxy::{Body, Entry, Error, full};
use crate::state::{Delivery, State, random_token};
use bytes::Bytes;
use futures_util::TryStreamExt;
use glp_core::{LOCAL_OWNER, Phase, Push, PushContact, now};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode, header};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

pub struct Target {
    /// Where GitHub is reached: the address the remote had before the redirect.
    /// Empty for a repository that is kept here.
    pub upstream: String,
    pub repo: String,
    pub dir: PathBuf,
}

/// `/git/ssh/owner/repo.git/info/refs` gives the target and what is wanted.
fn parse(home: &Path, path: &str) -> Option<(Target, String)> {
    if crate::local::is_path(path) {
        return parse(home, &format!("/git/local{path}"));
    }
    let mut parts = path.strip_prefix("/git/")?.splitn(4, '/');
    let (way, owner, name, wanted) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let name = name.strip_suffix(".git").unwrap_or(name);
    if !good(owner) || !good(name) {
        return None;
    }
    if owner.eq_ignore_ascii_case(LOCAL_OWNER) {
        let target = Target { upstream: String::new(), repo: format!("{LOCAL_OWNER}/{name}"), dir: crate::local::dir(home, name) };
        return Some((target, wanted.to_owned()));
    }
    let upstream = match way {
        "ssh" => format!("git@github.com:{owner}/{name}.git"),
        "https" => format!("https://github.com/{owner}/{name}.git"),
        _ => return None,
    };
    // Lets the tests stand in for GitHub. Not in release builds.
    #[cfg(debug_assertions)]
    let upstream = match std::env::var("GH_LOCAL_PROXY_GIT_UPSTREAM") {
        Ok(base) => format!("{base}/{owner}/{name}.git"),
        Err(_) => upstream,
    };
    let dir = mirror(home, &format!("{owner}/{name}"))?;
    Some((Target { upstream, repo: format!("{owner}/{name}"), dir }, wanted.to_owned()))
}

pub fn good(s: &str) -> bool {
    // Names Windows keeps for devices.
    let stem = s.split('.').next().unwrap_or("").to_ascii_lowercase();
    let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul") || (stem.len() == 4 && (stem.starts_with("com") || stem.starts_with("lpt")) && stem.as_bytes()[3].is_ascii_digit());
    !device && !s.is_empty() && s.len() <= 100 && !s.starts_with(['.', '-']) && !s.ends_with('.') && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Points git at a folder. A bare repository has to be named outright: with
/// `safe.bareRepository=explicit` git does not use one it only finds itself in.
pub fn at(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut out = vec!["-C".into(), dir.into()];
    if dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.file_name().is_some_and(|n| n != ".git") {
        out.push("--git-dir=.".into());
    }
    out
}

pub fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0").kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // no console window
    cmd
}

/// Settings that keep our own traffic from being sent back to us. The longest
/// match wins in git, and nothing is longer than the full address.
pub fn direct(upstream: &str) -> Vec<String> {
    let mut out = Vec::new();
    for kind in ["insteadOf", "pushInsteadOf"] {
        out.extend(["-c".to_owned(), format!("url.{upstream}.{kind}={upstream}")]);
    }
    out
}

pub async fn run(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let out = cmd.stdin(Stdio::null()).output().await.map_err(|e| format!("Could not run git: {e}"))?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
    }
}

/// Makes the copy the same as GitHub. The first time it fetches everything.
pub async fn refresh(state: &State, target: &Target) -> Result<(), String> {
    let _one = state.mirror(&target.repo).lock_owned().await;
    if !target.dir.join("HEAD").exists() {
        std::fs::create_dir_all(&target.dir).map_err(|e| e.to_string())?;
        run(git().args(["init", "-q", "--bare"]).arg(&target.dir)).await?;
    }
    let mut cmd = git();
    cmd.args(at(&target.dir)).args(direct(&target.upstream));
    cmd.args(["fetch", "-q", "--prune", "--no-write-fetch-head", &target.upstream]);
    cmd.args(["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]);
    run(&mut cmd).await?;
    let _ = std::fs::write(target.dir.join(FETCHED), "");
    Ok(())
}

/// Marks a copy that was complete once, so that it can do without GitHub.
const FETCHED: &str = "glp-fetched";

fn packet(text: &str) -> String {
    format!("{:04x}{text}", text.len() + 4)
}

fn git_reply(kind: &str, body: Body) -> Response<Body> {
    let mut r = Response::new(body);
    r.headers_mut().insert(header::CONTENT_TYPE, kind.parse().unwrap());
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache"));
    r
}

/// Git shows plain text to the user.
fn no(status: StatusCode, text: &str) -> Response<Body> {
    let mut r = refuse(status, text);
    r.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("text/plain; charset=utf-8"));
    r
}

pub async fn handle(state: Arc<State>, req: Request<Incoming>) -> Response<Body> {
    let sent = req.headers().get("x-proxy-key").and_then(|v| v.to_str().ok()).unwrap_or("");
    let key = state.settings.borrow().git_key.clone();
    if !same(sent, &key) {
        return no(StatusCode::FORBIDDEN, "Git's settings for GH Local Proxy are out of date. Open the app.");
    }
    let Some((target, wanted)) = parse(&state.home, req.uri().path()) else {
        return no(StatusCode::NOT_FOUND, "No such repository address.");
    };
    let local = target.upstream.is_empty();
    if wanted.starts_with("info/lfs") {
        let text = match local {
            true => r#"{"message":"GH Local Proxy does not store LFS files for local repositories."}"#.to_owned(),
            false => format!(
                r#"{{"message":"GH Local Proxy does not carry LFS files. Run: git config lfs.url https://github.com/{}.git/info/lfs"}}"#,
                target.repo
            ),
        };
        let mut r = git_reply("application/vnd.git-lfs+json", full(text));
        *r.status_mut() = StatusCode::NOT_IMPLEMENTED;
        return r;
    }
    if local && !target.dir.join("HEAD").exists() {
        return no(StatusCode::NOT_FOUND, &format!("There is no {}. Create it in GH Local Proxy first.", target.repo));
    }
    let query = req.uri().query().unwrap_or("");
    let service = match (req.method(), wanted.as_str()) {
        (&Method::GET, "info/refs") => query.strip_prefix("service=git-"),
        (&Method::POST, w) => w.strip_prefix("git-"),
        _ => None,
    };
    let service = match service {
        Some("receive-pack") => "receive-pack",
        Some("upload-pack") if local => "upload-pack",
        _ => return no(StatusCode::FORBIDDEN, "Only pushes go through GH Local Proxy."),
    };
    if req.method() == Method::GET {
        let protocol = protocol(&req);
        let mut unreachable = None;
        if !local {
            unreachable = refresh(&state, &target).await.err();
            let contact = PushContact { repo: target.repo.clone(), at: now(), error: unreachable.clone() };
            *state.push_contact.lock().unwrap() = Some(contact);
            // What is kept here needs no GitHub now.
            if state.settings.borrow().hold_pushes && target.dir.join(FETCHED).exists() {
                unreachable = None;
            }
        }
        let list = async {
            if let Some(e) = unreachable {
                return Err(e);
            }
            let mut cmd = git();
            cmd.envs(protocol.iter().map(|p| ("GIT_PROTOCOL", p)));
            cmd.args(READING);
            run(cmd.args([service, "--stateless-rpc", "--http-backend-info-refs"]).arg(&target.dir)).await
        };
        let mut body = format!("{}0000", packet(&format!("# service=git-{service}\n"))).into_bytes();
        let list = list.await;
        match list {
            Ok(refs) => body.extend(refs),
            // Git prints this as "remote error".
            Err(e) if local => body.extend(packet(&format!("ERR GH Local Proxy: {e}")).bytes()),
            Err(e) => body.extend(packet(&format!("ERR GH Local Proxy could not reach GitHub: {e}")).bytes()),
        }
        return git_reply(&format!("application/x-git-{service}-advertisement"), full(body));
    }
    let done = match service {
        "receive-pack" => receive(state, target, req).await,
        _ => upload(target, req).await,
    };
    done.unwrap_or_else(|e| no(StatusCode::INTERNAL_SERVER_ERROR, &e))
}

/// What GitHub allows as well: partial clones, and fetching any commit.
const READING: &[&str] = &["-c", "transfer.hideRefs=refs/glp", "-c", "uploadpack.allowFilter=true", "-c", "uploadpack.allowAnySHA1InWant=true"];

/// Which version of git's protocol the client speaks, such as "version=2".
fn protocol(req: &Request<Incoming>) -> Option<String> {
    let v = req.headers().get("git-protocol")?.to_str().ok()?;
    v.chars().all(|c| c.is_ascii_alphanumeric() || "=:-._".contains(c)).then(|| v.to_owned())
}

/// Clone and fetch from a repository that is kept here.
async fn upload(target: Target, req: Request<Incoming>) -> Result<Response<Body>, String> {
    use std::io::Read;
    const MOST: usize = 64 << 20;
    let mut cmd = git();
    cmd.envs(protocol(&req).map(|p| ("GIT_PROTOCOL", p)));
    let zipped = req.headers().get(header::CONTENT_ENCODING).is_some_and(|v| v.as_bytes().ends_with(b"gzip"));
    let mut body = Limited::new(req.into_body(), MOST).collect().await.map_err(|e| e.to_string())?.to_bytes();
    if zipped {
        let mut plain = Vec::new();
        let mut reader = flate2::read::GzDecoder::new(&body[..]).take(MOST as u64);
        reader.read_to_end(&mut plain).map_err(|e| e.to_string())?;
        body = plain.into();
    }
    cmd.args(READING).args(["upload-pack", "--stateless-rpc"]).arg(&target.dir);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("Could not run git: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    tokio::spawn(async move { stdin.write_all(&body).await });
    let next = |(mut stdout, child): (tokio::process::ChildStdout, Child)| async move {
        let data = read_some(&mut stdout).await?;
        Ok::<_, Error>(data.map(|d| (Frame::data(d), (stdout, child))))
    };
    let stream = futures_util::stream::try_unfold((stdout, child), next);
    Ok(git_reply("application/x-git-upload-pack-result", StreamBody::new(stream.into_stream()).boxed_unsync()))
}

async fn read_some(from: &mut tokio::process::ChildStdout) -> Result<Option<Bytes>, Error> {
    let mut buffer = vec![0; 32 << 10];
    let n = from.read(&mut buffer).await?;
    buffer.truncate(n);
    Ok((n > 0).then(|| buffer.into()))
}

/// Open as long as git is connected.
struct Ticket {
    state: Arc<State>,
    name: String,
    /// Nobody else may touch the copy until the push is put aside.
    lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Ticket {
    async fn settle(&mut self) {
        let done = self.state.pushes.lock().unwrap().get_mut(&self.name).and_then(|d| d.waiting.take());
        if let Some(w) = done {
            crate::queue::keep(&self.state, w).await;
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let left = self.state.pushes.lock().unwrap().remove(&self.name);
        // Git hung up at the last moment. It may have said already that all is well.
        if let Some(w) = left.and_then(|d| d.waiting) {
            let (state, lock) = (self.state.clone(), self.lock.take());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                crate::queue::keep(&state, w).await;
                drop(lock);
            });
        }
    }
}

async fn receive(state: Arc<State>, target: Target, req: Request<Incoming>) -> Result<Response<Body>, String> {
    let hooks = state.home.join("hooks");
    std::fs::create_dir_all(&hooks).map_err(|e| e.to_string())?;
    std::fs::write(hooks.join("pre-receive"), "#!/bin/sh\nexec \"$GLP_EXE\" hook\n").map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(hooks.join("pre-receive"), std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }

    let hold = !target.upstream.is_empty() && state.settings.borrow().hold_pushes;
    let lock = if hold { Some(state.mirror(&target.repo).lock_owned().await) } else { None };
    let ticket = Ticket { state: state.clone(), name: random_token(), lock };
    state.pushes.lock().unwrap().insert(ticket.name.clone(), Delivery { hold, waiting: None });
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = git();
    cmd.arg("-c").arg(format!("core.hooksPath={}", hooks.display()));
    // The keep-alive also tells us when git has gone away.
    cmd.args(["-c", "receive.keepAlive=1"]);
    // GitHub decides for its own. Here the default branch must stay.
    let quiet = req.headers().contains_key("x-glp-run");
    let local = target.upstream.is_empty().then(|| (state.clone(), target.repo.split('/').next_back().unwrap_or("").to_owned()));
    cmd.args(["-c", if local.is_some() { "receive.denyDeleteCurrent=refuse" } else { "receive.denyDeleteCurrent=ignore" }]);
    cmd.args(["receive-pack", "--stateless-rpc"]).arg(&target.dir);
    cmd.env("GLP_EXE", exe.to_string_lossy().replace('\\', "/"))
        .env("GLP_TICKET", &ticket.name)
        .env("GLP_UPSTREAM", &target.upstream)
        .env("GLP_REPO", &target.repo)
        .env("GH_LOCAL_PROXY_HOME", &state.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("Could not run git: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut body = req.into_body();
    tokio::spawn(async move {
        while let Some(Ok(frame)) = body.frame().await {
            if let Ok(data) = frame.into_data()
                && stdin.write_all(&data).await.is_err()
            {
                break;
            }
        }
    });
    type Held = (tokio::process::ChildStdout, Child, Ticket);
    let next = move |(mut stdout, mut child, mut ticket): Held| {
        let local = local.clone();
        async move {
            let data = read_some(&mut stdout).await?;
            if data.is_none() {
                let _ = child.wait().await;
                ticket.settle().await;
            }
            if let (None, Some((state, name))) = (&data, local) {
                crate::local::pushed(&state, &name, quiet).await;
            }
            Ok::<_, Error>(data.map(|d| (Frame::data(d), (stdout, child, ticket))))
        }
    };
    let stream = futures_util::stream::try_unfold((stdout, child, ticket), next);
    Ok(git_reply("application/x-git-receive-pack-result", StreamBody::new(stream.into_stream()).boxed_unsync()))
}

/// Called by the hook. The answer is what git shows when the push is kept here.
/// When it is empty, the hook passes the push on.
pub fn decide(state: Arc<State>, push: Push) -> Result<String, String> {
    let mut exchange = blank(if push.local { "this PC" } else { "github.com" }.into(), "git".into());
    exchange.method = "PUSH".into();
    exchange.path = format!("/{}", push.repo);
    exchange.operation = Some(push.summary);
    exchange.repo = Some(push.repo.clone());
    exchange.command = Some("git push".into());
    exchange.write = true;
    exchange.phase = Phase::Sent;

    let mut pushes = state.pushes.lock().unwrap();
    let slot = pushes.get_mut(&push.ticket).ok_or("the push was cancelled.")?;
    if slot.hold {
        let dir = mirror(&state.home, &push.repo).ok_or("the repository has no valid name.")?;
        slot.waiting = Some(crate::queue::arrive(&state, exchange, push.text, push.upstream, dir, push.changes)?);
        return Ok("saved, but NOT on GitHub yet. Send it under Held changes in the app.".into());
    }
    drop(pushes);
    let mut entry = Entry::open(state.clone(), exchange);
    state.log().detail(entry.id).request_body = push.text;
    entry.close(|e| e.phase = Phase::Done);
    Ok(String::new())
}

fn mirror(home: &Path, repo: &str) -> Option<PathBuf> {
    let (owner, name) = repo.split_once('/')?;
    (good(owner) && good(name)).then(|| home.join("mirrors").join(owner.to_ascii_lowercase()).join(format!("{}.git", name.to_ascii_lowercase())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let get = |p: &str| parse(Path::new("h"), p).map(|(t, w)| (t.upstream, t.repo, w));
        let ssh = get("/git/ssh/acme/tiles.git/info/refs").unwrap();
        assert_eq!(ssh, ("git@github.com:acme/tiles.git".into(), "acme/tiles".into(), "info/refs".into()));
        for way in ["/git/ssh/local.pc/x.git/info/refs", "/local.pc/x/info/refs"] {
            assert_eq!(get(way).unwrap(), (String::new(), "local.pc/x".into(), "info/refs".into()));
        }
        assert_eq!(get("/git/https/a/b/git-receive-pack").unwrap().0, "https://github.com/a/b.git");
        for bad in ["/git/ssh/../x/info/refs", "/git/ssh/-o/x/info/refs", "/git/file/a/b/info/refs", "/git/ssh/a/%2e%2e/info/refs", "/git/ssh/a", "/local.pc/../x/info/refs", "/local.pc/con/info/refs"] {
            assert!(get(bad).is_none(), "{bad}");
        }
    }
}
