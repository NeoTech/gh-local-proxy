//! Runs the real daemon against a stand-in for GitHub, over the local socket.

use glp_core::{Control, Exchange, Phase, Served, Settings, Snapshot};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use uds_windows::UnixStream;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Elsewhere than where it was built, such as on Linux when built on Windows.
fn proxyd() -> PathBuf {
    std::env::var_os("GLP_TEST_PROXYD").map_or(env!("CARGO_BIN_EXE_gh-proxyd").into(), PathBuf::from)
}

struct Reply {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

fn read_message(r: &mut impl BufRead) -> Option<(String, String, Vec<u8>)> {
    let mut first = String::new();
    if r.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let (mut headers, mut len, mut chunked) = (String::new(), None, false);
    loop {
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        let low = line.to_ascii_lowercase();
        if let Some(n) = low.strip_prefix("content-length:") {
            len = n.trim().parse::<usize>().ok();
        }
        chunked |= low.starts_with("transfer-encoding: chunked");
        headers += &low;
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size = String::new();
            r.read_line(&mut size).ok()?;
            let n = usize::from_str_radix(size.trim(), 16).ok()?;
            let mut part = vec![0; n + 2];
            r.read_exact(&mut part).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&part[..n]);
        }
    } else {
        body = vec![0; len.unwrap_or(0)];
        r.read_exact(&mut body).ok()?;
    }
    Some((first.trim().to_owned(), headers, body))
}

type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A stand-in GitHub. `answer` gets the request line, headers and call number.
fn github(answer: impl Fn(&str, &str, usize) -> (u16, String, Vec<u8>) + Send + Sync + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let (answer, count, log) = (Arc::new(answer), Arc::new(AtomicUsize::new(0)), seen.clone());
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let (answer, count, log) = (answer.clone(), count.clone(), log.clone());
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                while let Some((first, headers, _)) = read_message(&mut r) {
                    log.lock().unwrap().push((first.clone(), headers.clone()));
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let (status, extra, body) = answer(&first, &headers, n);
                    let len = if status == 304 { String::new() } else { format!("content-length: {}\r\n", body.len()) };
                    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{len}{extra}\r\n");
                    if w.write_all(head.as_bytes()).and_then(|_| w.write_all(&body)).is_err() {
                        break;
                    }
                }
            });
        }
    });
    (url, seen)
}

/// A port for a daemon to take in a moment. Below those that the system hands
/// out by itself, or one of its connections could be faster.
fn free() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let begin = std::process::id() as u16 % 80 * 100;
    loop {
        let port = 20000 + begin + NEXT.fetch_add(1, Ordering::Relaxed);
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

struct Daemon {
    child: Child,
    home: PathBuf,
    control: Control,
}

/// Free of what the tests themselves run in, which can be a workflow of ours.
fn program(name: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(name);
    for k in ["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GH_REPO"] {
        c.env_remove(k);
    }
    c
}

impl Daemon {
    fn start(name: &str, upstream: &str, change: impl FnOnce(&mut Settings)) -> Self {
        // Socket paths have a length limit, so stay close to the root.
        let home = std::env::temp_dir().join(format!("glp-{}-{name}", std::process::id()));
        // The daemon looks at the folder of who asks. The project's own may
        // belong to a local repository.
        std::env::set_current_dir(std::env::temp_dir()).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let mut settings = Settings { port: free(), ..Default::default() };
        settings.throttle.write_gap_ms = 0;
        change(&mut settings);
        std::fs::write(home.join("settings.json"), serde_json::to_string(&settings).unwrap()).unwrap();
        Self::run(home, upstream)
    }

    fn run(home: PathBuf, upstream: &str) -> Self {
        let child = program(proxyd())
            .env("GH_LOCAL_PROXY_HOME", &home)
            .env("GH_LOCAL_PROXY_CONTROL_PORT", free().to_string())
            .env("GH_LOCAL_PROXY_UPSTREAM", upstream)
            // Never the developer's own gh settings.
            .env("GH_TOKEN", "not-a-real-token")
            .env("GH_CONFIG_DIR", home.join("gh"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GH_LOCAL_PROXY_GIT_UPSTREAM", home.join("hub").to_string_lossy().replace('\\', "/"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        while !home.join("gh.sock").exists() {
            assert!(begun.elapsed() < Duration::from_secs(20), "the daemon did not start");
            std::thread::sleep(Duration::from_millis(30));
        }
        let control = serde_json::from_slice(&std::fs::read(home.join("control.json")).unwrap()).unwrap();
        Self { child, home, control }
    }

    /// Ends it without a chance to tidy up, and starts it again.
    fn crash(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for left in ["gh.sock", "control.json"] {
            let _ = std::fs::remove_file(self.home.join(left));
        }
        let fresh = Self::run(self.home.clone(), "http://127.0.0.1:1");
        // Only the old one's folder must stay.
        let mut fresh = std::mem::ManuallyDrop::new(fresh);
        std::mem::swap(&mut self.child, &mut fresh.child);
        std::mem::swap(&mut self.control, &mut fresh.control);
    }

    fn open(&self, request: &str, body: &str) -> UnixStream {
        let mut s = UnixStream::connect(self.home.join("gh.sock")).unwrap();
        let text = format!(
            "{request} HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token sekrit\r\nUser-Agent: GitHub CLI 2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(text.as_bytes()).unwrap();
        s
    }

    fn send(&self, request: &str, body: &str) -> Reply {
        let (first, headers, body) = read_message(&mut BufReader::new(self.open(request, body))).unwrap();
        Reply { status: first.split(' ').nth(1).unwrap().parse().unwrap(), headers, body }
    }

    fn ask(&self, request: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.control.port)).unwrap();
        let (token, len) = (&self.control.token, body.len());
        write!(s, "{request} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}").unwrap();
        let (first, _, body) = read_message(&mut BufReader::new(s)).unwrap();
        (first.split(' ').nth(1).unwrap().parse().unwrap(), String::from_utf8(body).unwrap())
    }

    fn state(&self) -> Snapshot {
        serde_json::from_str(&self.ask("GET /state/0", "").1).unwrap()
    }

    fn wait_for(&self, what: impl Fn(&Exchange) -> bool) -> Exchange {
        let begun = Instant::now();
        loop {
            if let Some(e) = self.state().changed.into_iter().rev().find(|e| what(e)) {
                return e;
            }
            assert!(begun.elapsed() < Duration::from_secs(10), "it never happened: {:?}", self.state().changed);
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn quota(remaining: u32, reset_in: u64) -> String {
    let reset = glp_core::now() as u64 + reset_in;
    format!("x-ratelimit-limit: 5000\r\nx-ratelimit-remaining: {remaining}\r\nx-ratelimit-reset: {reset}\r\nx-ratelimit-resource: core\r\n")
}

#[test]
fn passes_on_and_hides_the_token() {
    let (url, seen) = github(|_, _, _| (200, quota(4000, 900), b"{\"token\":\"abc\",\"ok\":1}".to_vec()));
    let d = Daemon::start("pass", &url, |_| {});
    let r = d.send("GET /repos/o/r/pulls?state=open", "");
    assert_eq!((r.status, &r.body[..]), (200, &b"{\"token\":\"abc\",\"ok\":1}"[..]));
    assert!(r.headers.contains("x-ratelimit-remaining: 4000"));
    assert!(seen.lock().unwrap()[0].1.contains("authorization: token sekrit"));
    let e = d.wait_for(|e| e.phase == Phase::Done);
    assert_eq!((e.repo.as_deref(), e.client.as_str(), e.write), (Some("o/r"), "gh", false));
    let detail = d.ask(&format!("GET /detail/{}", e.id), "").1;
    assert!(!detail.contains("sekrit") && !detail.contains("abc") && detail.contains("ok"));
    let q = &d.state().quotas[0];
    assert_eq!((q.remaining, q.limit), (4000, 5000));
}

#[test]
fn repeats_are_revalidated() {
    let (url, _) = github(|_, headers, _| match headers.contains("if-none-match: \"v1\"") {
        true => (304, format!("etag: \"v1\"\r\n{}", quota(4999, 900)), vec![]),
        false => (200, "etag: \"v1\"\r\n".into(), b"{\"a\":1}".to_vec()),
    });
    let d = Daemon::start("etag", &url, |_| {});
    for _ in 0..2 {
        let r = d.send("GET /repos/o/r", "");
        assert_eq!((r.status, &r.body[..]), (200, &b"{\"a\":1}"[..]));
    }
    d.wait_for(|e| e.served == Served::Revalidated && e.status == Some(200));
}

#[test]
fn memory_is_dropped_after_a_write() {
    let (url, seen) = github(|_, _, n| (200, String::new(), format!("{{\"n\":{n}}}").into_bytes()));
    let d = Daemon::start("memory", &url, |s| s.reuse_secs = 60);
    let query = r#"{"query":"query A{x}"}"#;
    assert_eq!(d.send("POST /graphql", query).body, b"{\"n\":0}");
    assert_eq!(d.send("POST /graphql", query).body, b"{\"n\":0}");
    assert_eq!(d.send("POST /graphql", r#"{"query":"query B{x}"}"#).body, b"{\"n\":1}");
    d.send("POST /repos/o/r/issues", "{}");
    assert_eq!(d.send("POST /graphql", query).body, b"{\"n\":3}");
    assert_eq!(seen.lock().unwrap().len(), 4);
}

#[test]
fn waits_when_github_says_so_and_tries_again() {
    let (url, seen) = github(|_, _, n| match n {
        0 => (403, "retry-after: 2\r\n".into(), b"{\"message\":\"You have exceeded a secondary rate limit\"}".to_vec()),
        _ => (200, String::new(), b"{}".to_vec()),
    });
    let d = Daemon::start("retry", &url, |_| {});
    let begun = Instant::now();
    assert_eq!(d.send("GET /user", "").status, 200);
    assert!(begun.elapsed() >= Duration::from_millis(1900), "{:?}", begun.elapsed());
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(d.state().stats.limit_hits, 1);
}

#[test]
fn used_up_quota_answers_429_without_asking_github() {
    let (url, seen) = github(|_, _, _| (200, quota(0, 900), b"{}".to_vec()));
    let d = Daemon::start("empty", &url, |s| s.throttle.max_wait_secs = 2);
    d.send("GET /user", "");
    let r = d.send("GET /user/repos", "");
    assert_eq!(r.status, 429);
    assert!(r.headers.contains("retry-after: "), "{}", r.headers);
    assert!(String::from_utf8_lossy(&r.body).contains("quota is used up"));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_burst_is_limited_and_all_of_it_arrives() {
    static NOW: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);
    let (url, _) = github(|_, _, _| {
        MOST.fetch_max(NOW.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        NOW.fetch_sub(1, Ordering::SeqCst);
        (200, quota(4000, 900), b"{}".to_vec())
    });
    let d = Daemon::start("burst", &url, |s| s.throttle.max_concurrent = 4);
    std::thread::scope(|s| {
        for i in 0..40 {
            let d = &d;
            s.spawn(move || assert_eq!(d.send(&format!("GET /repos/o/r/issues/{i}"), "").status, 200));
        }
    });
    let most = MOST.load(Ordering::SeqCst);
    assert!((2..=4).contains(&most), "{most} at once");
}

#[test]
fn writes_wait_for_approval() {
    let (url, seen) = github(|_, _, _| (201, String::new(), b"{\"id\":7}".to_vec()));
    let d = Daemon::start("hold", &url, |s| s.hold_writes = true);
    assert_eq!(d.send("GET /user", "").status, 201);
    std::thread::scope(|s| {
        let mutation = r#"{"query":"mutation PullRequestCreate{x}"}"#;
        let yes = s.spawn(|| d.send("POST /graphql", mutation));
        let e = d.wait_for(|e| e.phase == Phase::Held);
        assert_eq!(e.operation.as_deref(), Some("PullRequestCreate"));
        assert_eq!(seen.lock().unwrap().len(), 1, "it reached GitHub before approval");
        assert_eq!(d.ask(&format!("POST /approve/{}", e.id), "").0, 200);
        assert_eq!(yes.join().unwrap().body, b"{\"id\":7}");

        let no = s.spawn(|| d.send("DELETE /repos/o/r", ""));
        let e = d.wait_for(|e| e.phase == Phase::Held);
        assert_eq!(d.ask(&format!("POST /reject/{}", e.id), "").0, 200);
        assert_eq!(no.join().unwrap().status, 403);
        assert_eq!(d.ask(&format!("POST /approve/{}", e.id), "").0, 409);
    });
    assert_eq!(seen.lock().unwrap().len(), 2);

    // Ctrl+C in the terminal must not leave a change that can still be approved.
    let gone = d.open("DELETE /repos/o/gone", "");
    let e = d.wait_for(|e| e.phase == Phase::Held);
    drop(gone);
    d.wait_for(|x| x.id == e.id && x.phase == Phase::Abandoned);
    assert_eq!(d.ask(&format!("POST /approve/{}", e.id), "").0, 409);
}

#[test]
fn large_bodies_pass_both_ways() {
    let big = "x".repeat(12 << 20);
    let (url, _) = github(|_, headers, _| {
        assert!(headers.contains("content-length: 12582912") || headers.contains("chunked"), "{headers}");
        (200, String::new(), vec![b'y'; 12 << 20])
    });
    let d = Daemon::start("large", &url, |_| {});
    assert_eq!(d.send("POST /repos/o/r/releases/1/assets", &big).body.len(), 12 << 20);
    d.wait_for(|e| e.phase == Phase::Done && e.bytes_down == 12 << 20);
}

#[test]
fn a_redirect_is_finished() {
    let (url, _) = github(|_, _, _| (302, "location: https://x.githubusercontent.com/a?sig=1\r\n".into(), vec![]));
    let d = Daemon::start("redirect", &url, |_| {});
    let r = d.send("GET /repos/o/r/zipball", "");
    assert!(r.status == 302 && r.headers.contains("sig=1"));
    d.wait_for(|e| e.phase == Phase::Done && e.status == Some(302));
}

#[test]
fn the_log_survives_a_restart_and_control_needs_the_token() {
    let (url, _) = github(|_, _, _| (200, String::new(), b"{}".to_vec()));
    let mut d = Daemon::start("restart", &url, |_| {});
    d.send("GET /repos/o/r", "");
    d.wait_for(|e| e.phase == Phase::Done);
    let mut wrong = TcpStream::connect(("127.0.0.1", d.control.port)).unwrap();
    write!(wrong, "GET /state/0 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    assert!(read_message(&mut BufReader::new(wrong)).unwrap().0.contains("401"));

    assert_eq!(d.ask("POST /stop", "").0, 200);
    d.child.wait().unwrap();
    assert!(!d.home.join("gh.sock").exists() && !d.home.join("control.json").exists());
    let db = std::fs::read(d.home.join("log.sqlite")).unwrap();
    assert!(!db.windows(6).any(|w| w == b"sekrit"));
    let again = Daemon::start("restart", &url, |_| {});
    let s = again.state();
    assert_eq!((s.changed.len(), s.repos[0].name.as_str()), (1, "o/r"));
}

/// A clone of `o/r`, with git's settings redirecting pushes to the daemon.
struct Work<'a>(&'a Daemon);

impl<'a> Work<'a> {
    fn new(d: &'a Daemon) -> Self {
        let w = Self(d);
        let base = "[user]\nname=t\nemail=t@example.com\n[init]\ndefaultBranch=main\n[core]\nautocrlf=false\n[safe]\nbareRepository=explicit\n";
        std::fs::write(d.home.join("gitconfig"), base).unwrap();
        w.proxyd("route-git");
        w.at("", &["init", "-q", "--bare", "hub/o/r.git"]);
        w.at("", &["init", "-q", "project"]);
        w.git(&["remote", "add", "origin", "git@github.com:o/r.git"]);
        w.commit("one");
        // The first commit is there already, as in a normal clone.
        w.git(&["push", "-q", "../hub/o/r.git", "main"]);
        w
    }

    fn proxyd(&self, what: &str) {
        let mut c = program(proxyd());
        c.arg(what).env("GH_LOCAL_PROXY_HOME", &self.0.home).env("GH_CONFIG_DIR", self.0.home.join("gh")).env("XDG_CACHE_HOME", self.0.home.join("cache"));
        assert!(c.env("GIT_CONFIG_GLOBAL", self.0.home.join("gitconfig")).status().unwrap().success());
    }

    fn command(&self, dir: &str, args: &[&str]) -> Command {
        let mut c = program("git");
        c.args(args)
            .current_dir(self.0.home.join(dir))
            .env("GIT_CONFIG_GLOBAL", self.0.home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    fn at(&self, dir: &str, args: &[&str]) -> String {
        let out = self.command(dir, args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        self.at("project", args)
    }

    fn commit(&self, text: &str) -> String {
        std::fs::write(self.0.home.join("project/file.txt"), format!("{text}\n")).unwrap();
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", text]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn hub(&self, name: &str) -> Option<String> {
        let out = self.command("hub/o/r.git", &["--git-dir=.", "rev-parse", "-q", "--verify", name]).output().unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn push(&self, args: &[&str]) -> Child {
        self.command("project", &[&["push"], args].concat()).spawn().unwrap()
    }

    fn finish(&self, push: Child) -> (bool, String) {
        let out = push.wait_with_output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

}

impl Work<'_> {
    /// Pushes, which is done at once, and gives what waits now.
    fn kept(&self, args: &[&str]) -> Exchange {
        let before = self.0.state().changed.iter().map(|e| e.id).max().unwrap_or(0);
        let (ok, said) = self.finish(self.push(args));
        assert!(ok && said.contains("NOT on GitHub yet"), "{said}");
        self.0.wait_for(|e| e.id > before && e.phase == Phase::Held)
    }

    fn forward(&self, id: u64) {
        assert_eq!(self.0.ask(&format!("POST /approve/{id}"), "").0, 200);
    }

    /// Where the daemon's copy says the branch is.
    fn copy(&self, args: &[&str]) -> String {
        self.at("mirrors/o/r.git", &[&["--git-dir=."], args].concat())
    }
}

fn steps(e: &Exchange) -> Vec<&str> {
    e.steps.iter().map(|s| s.what.split(':').next().unwrap()).collect()
}

#[test]
fn a_push_is_kept_and_sent_later() {
    let d = Daemon::start("push", "http://127.0.0.1:1", |_| {});
    let w = Work::new(&d);
    let (first, second) = (w.hub("main").unwrap(), w.commit("two"));
    let e = w.kept(&["origin", "main"]);
    assert_eq!((e.operation.as_deref(), e.repo.as_deref(), e.write), (Some("push main"), Some("o/r"), true));
    assert_eq!(w.hub("main").unwrap(), first);
    let shown = d.ask(&format!("GET /detail/{}", e.id), "").1;
    assert!(shown.contains("two") && shown.contains("+two") && shown.contains("-one"), "{shown}");
    w.forward(e.id);
    let e = d.wait_for(|x| x.id == e.id && x.phase == Phase::Done);
    assert_eq!(w.hub("main").unwrap(), second);
    assert_eq!(steps(&e), ["Arrived from git", "Kept here", "Sending to GitHub", "Sent to GitHub"]);
    assert_ne!(d.ask(&format!("POST /approve/{}", e.id), "").0, 200);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(w.copy(&["for-each-ref", "refs/glp"]), "");
}

#[test]
fn dropped_and_replaced_pushes_never_arrive() {
    let d = Daemon::start("pushno", "http://127.0.0.1:1", |_| {});
    let w = Work::new(&d);
    let first = w.hub("main").unwrap();
    w.commit("two");
    let one = w.kept(&["origin", "main", "main:side"]);
    let last = w.commit("three");
    // Takes over main, and leaves the other branch.
    let two = w.kept(&["origin", "main"]);
    let one = d.wait_for(|e| e.id == one.id && e.steps.len() == 3);
    assert_eq!((one.phase, steps(&one)[2]), (Phase::Held, &*format!("Replaced by push {}", two.id)));
    w.forward(one.id);
    d.wait_for(|e| e.id == one.id && e.phase == Phase::Done);
    assert_eq!(w.hub("main").unwrap(), first);
    assert!(w.hub("side").is_some());
    let three = w.kept(&["--force", "origin", "main~1:main"]);
    assert_eq!(d.wait_for(|e| e.id == two.id && e.phase != Phase::Held).phase, Phase::Replaced);
    d.ask(&format!("POST /reject/{}", three.id), "");
    assert_eq!(d.wait_for(|e| e.id == three.id && e.phase != Phase::Held).phase, Phase::Rejected);
    assert_eq!(w.hub("main").unwrap(), first);
    // After dropping, the same commits can be pushed again.
    let again = w.kept(&["origin", "main"]);
    w.forward(again.id);
    d.wait_for(|e| e.id == again.id && e.phase == Phase::Done);
    assert_eq!(w.hub("main").unwrap(), last);
}

#[test]
fn kept_pushes_outlive_a_crash_and_need_no_github() {
    let mut d = Daemon::start("pushoff", "http://127.0.0.1:1", |_| {});
    let (one, two, last) = {
        let w = Work::new(&d);
        w.commit("two");
        let one = w.kept(&["origin", "main:a"]);
        // GitHub goes away.
        std::fs::rename(d.home.join("hub"), d.home.join("away")).unwrap();
        let last = w.commit("three");
        let two = w.kept(&["origin", "main:b"]);
        w.forward(two.id);
        let failed = d.wait_for(|e| e.id == two.id && e.error.is_some());
        assert_eq!(failed.phase, Phase::Held);
        assert!(failed.error.unwrap().contains("could not be reached"));
        (one.id, two.id, last)
    };
    d.crash();
    let state = d.state();
    let waiting: Vec<_> = state.changed.iter().filter(|e| e.phase == Phase::Held).map(|e| e.id).collect();
    assert_eq!(waiting, [one, two]);
    assert!(d.ask(&format!("GET /detail/{two}"), "").1.contains("+three"));
    let w = Work(&d);
    // Not even a clean-up by git may take the commits.
    w.copy(&["gc", "-q", "--prune=now"]);
    std::fs::rename(d.home.join("away"), d.home.join("hub")).unwrap();
    w.forward(two);
    let e = d.wait_for(|e| e.id == two && e.phase == Phase::Done);
    assert_eq!(steps(&e), ["Arrived from git", "Kept here", "Sending to GitHub", "Not sent", "Sending to GitHub", "Sent to GitHub"]);
    assert_eq!(w.hub("b").unwrap(), last);
    // A new push never gets the number of an old one.
    w.commit("four");
    assert!(w.kept(&["origin", "main:c"]).id > two);
}

#[test]
fn force_new_and_deleted_branches_are_named() {
    let d = Daemon::start("pushkind", "http://127.0.0.1:1", |s| s.hold_pushes = false);
    let w = Work::new(&d);
    let named = |args: &[&str], name: &str| {
        let (ok, said) = w.finish(w.push(args));
        assert!(ok, "{said}");
        d.wait_for(|e| e.operation.as_deref() == Some(name) && e.phase == Phase::Done);
    };
    named(&["origin", "main:feature"], "push new feature");
    w.git(&["commit", "-q", "--amend", "-m", "other"]);
    named(&["--force", "origin", "main"], "force push main");
    assert_eq!(w.hub("main").unwrap(), w.git(&["rev-parse", "HEAD"]));
    named(&["origin", ":feature"], "delete feature");
    assert_eq!(w.hub("feature"), None);
    w.git(&["tag", "v1"]);
    named(&["origin", "v1"], "push new tags/v1");
}

#[test]
fn a_push_github_moved_past_stays_here() {
    let d = Daemon::start("pushold", "http://127.0.0.1:1", |_| {});
    let w = Work::new(&d);
    w.commit("two");
    let id = w.kept(&["origin", "main"]).id;
    // Someone else pushes while this one waits.
    w.at("", &["clone", "-q", "hub/o/r.git", "other"]);
    std::fs::write(d.home.join("other/new.txt"), "x").unwrap();
    w.at("other", &["add", "."]);
    w.at("other", &["commit", "-qm", "theirs"]);
    w.at("other", &["push", "-q", "../hub/o/r.git", "HEAD:main"]);
    let theirs = w.hub("main");
    w.forward(id);
    let e = d.wait_for(|e| e.id == id && e.error.is_some());
    assert!(e.phase == Phase::Held && e.error.as_ref().unwrap().contains("changed on GitHub since"), "{e:?}");
    assert_eq!(w.hub("main"), theirs);
    // The way out that the message gives.
    w.git(&["pull", "-q", "--rebase", "../hub/o/r.git", "main"]);
    let next = w.kept(&["origin", "main"]).id;
    w.forward(next);
    d.wait_for(|e| e.id == next && e.phase == Phase::Done);
    assert_eq!(w.hub("main").unwrap(), w.git(&["rev-parse", "HEAD"]));
}

#[test]
fn a_large_push_and_a_wrong_key() {
    let d = Daemon::start("pushbig", "http://127.0.0.1:1", |s| s.hold_pushes = false);
    let w = Work::new(&d);
    // Does not compress, and is over git's 1 MB limit for sending in one piece.
    let mut x = 1u64;
    let noise: Vec<u8> = (0..3 << 20).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
    std::fs::write(d.home.join("project/noise.bin"), noise).unwrap();
    let head = w.commit("big");
    let (ok, said) = w.finish(w.push(&["origin", "main"]));
    assert!(ok, "{said}");
    assert_eq!(w.hub("main").unwrap(), head);

    let file = d.home.join("gitconfig");
    let text = std::fs::read_to_string(&file).unwrap().replace("X-Proxy-Key: ", "X-Proxy-Key: x");
    std::fs::write(&file, text).unwrap();
    w.commit("three");
    assert!(!w.finish(w.push(&["origin", "main"])).0);
    assert_eq!(w.hub("main").unwrap(), head);
}

#[test]
fn redirect_covers_every_address_and_is_undone() {
    let d = Daemon::start("pushroute", "http://127.0.0.1:1", |_| {});
    let w = Work::new(&d);
    let file = d.home.join("gitconfig");
    let port = d.state().settings.port;
    // Twice must not double anything.
    w.proxyd("route-git");
    for (address, way) in [("git@github.com:o/r.git", "ssh"), ("ssh://git@github.com/o/r.git", "ssh"), ("https://github.com/o/r.git", "https")] {
        w.git(&["remote", "set-url", "origin", address]);
        assert_eq!(w.git(&["remote", "get-url", "--push", "--all", "origin"]), format!("http://127.0.0.1:{port}/git/{way}/o/r.git"));
        assert_eq!(w.git(&["remote", "get-url", "origin"]), address);
    }
    w.git(&["remote", "set-url", "origin", "https://example.com/o/r.git"]);
    assert_eq!(w.git(&["remote", "get-url", "--push", "origin"]), "https://example.com/o/r.git");
    w.proxyd("unroute");
    let left = std::fs::read_to_string(file).unwrap();
    assert!(!left.contains("127.0.0.1") && left.contains("t@example.com"), "{left}");
}

#[test]
fn local_repositories_work_without_github() {
    let d = Daemon::start("local", "http://127.0.0.1:1", |_| {});
    let w = Work::new(&d);
    assert_eq!(d.ask("POST /local/Notes", "").0, 200);
    assert_eq!(d.ask("POST /local/notes", "").0, 400);
    assert_eq!(d.ask("POST /local/..", "").0, 400);
    assert_eq!(d.state().local[0].branch, None);

    // Pushing does not wait, although pushes to GitHub do.
    w.git(&["remote", "add", "pc", "https://github.com/local.pc/Notes.git"]);
    let mut x = 1u64;
    let noise: Vec<u8> = (0..2 << 20).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
    std::fs::write(d.home.join("project/noise.bin"), noise).unwrap();
    let head = w.commit("big");
    w.git(&["push", "-q", "pc", "main:trunk"]);
    d.wait_for(|e| e.repo.as_deref() == Some("local.pc/Notes") && e.phase == Phase::Done);
    let r = &d.state().local[0];
    assert_eq!((r.name.as_str(), r.branch.as_deref(), r.subject.as_str()), ("Notes", Some("trunk"), "big"));

    // Every way to write the address, and any case.
    w.at("", &["clone", "-q", "git@github.com:local.pc/notes.git", "second"]);
    assert_eq!(w.at("second", &["rev-parse", "HEAD"]), head);
    w.at("", &["clone", "-q", "--depth=1", "--filter=blob:none", "ssh://git@github.com/local.pc/notes", "third"]);
    std::fs::write(d.home.join("second/new.txt"), "x").unwrap();
    w.at("second", &["add", "."]);
    w.at("second", &["commit", "-qm", "theirs"]);
    w.at("second", &["push", "-q"]);
    w.git(&["fetch", "-q", "pc"]);
    assert_eq!(w.git(&["rev-parse", "pc/trunk"]), w.at("second", &["rev-parse", "HEAD"]));
    // The older push is refused, and the default branch stays.
    w.commit("mine");
    assert!(!w.finish(w.push(&["pc", "main:trunk"])).0);
    assert!(!w.finish(w.push(&["pc", ":trunk"])).0);

    // Still held for GitHub.
    let id = w.kept(&["origin", "main"]).id;
    d.ask(&format!("POST /reject/{id}"), "");

    let out = w.command("", &["ls-remote", "https://github.com/local.pc/other"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("Create it in GH Local Proxy"), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn many_branches_fetch_and_a_new_port_is_followed() {
    let d = Daemon::start("localport", "http://127.0.0.1:1", |_| {});
    let w = Work::new(&d);
    d.ask("POST /local/n", "");
    w.git(&["remote", "add", "pc", "https://github.com/local.pc/n"]);
    // Enough commits on both sides that git compresses what it asks.
    for i in 0..25 {
        w.git(&["commit", "-q", "--allow-empty", "-m", &format!("c{i}")]);
    }
    w.git(&["push", "-q", "pc", "main"]);
    w.at("", &["clone", "-q", "https://github.com/local.pc/n", "second"]);
    for i in 0..25 {
        w.at("second", &["commit", "-q", "--allow-empty", "-m", &format!("s{i}")]);
    }
    w.commit("more");
    w.git(&["push", "-q", "pc", "main"]);
    let mut settings = d.state().settings;
    settings.port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert_eq!(d.ask("POST /settings", &serde_json::to_string(&settings).unwrap()).0, 200);
    std::thread::sleep(Duration::from_millis(200));
    w.at("second", &["fetch", "-q"]);
    assert_eq!(w.at("second", &["rev-parse", "origin/main"]), w.git(&["rev-parse", "HEAD"]));
    w.proxyd("unroute");
    assert!(!std::fs::read_to_string(d.home.join("gitconfig")).unwrap().contains("local.pc"));
}

/// Real gh and git in an isolated setup, with a GitHub that must not be asked.
struct Gh<'a>(Work<'a>, Seen);

impl<'a> Gh<'a> {
    fn new(d: &'a Daemon, seen: Seen) -> Self {
        let w = Work::new(d);
        w.proxyd("route");
        w.git(&["remote", "remove", "origin"]);
        Self(w, seen)
    }

    fn try_gh(&self, args: &[&str]) -> (bool, String) {
        let home = &self.0.0.home;
        let mut c = program("gh");
        c.args(args).current_dir(home.join("project")).stdin(Stdio::null());
        c.env("GH_CONFIG_DIR", home.join("gh")).env("XDG_CACHE_HOME", home.join("cache")).env("GIT_CONFIG_GLOBAL", home.join("gitconfig")).env("GIT_CONFIG_NOSYSTEM", "1");
        c.env("GH_TOKEN", "not-a-real-token").env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1").env_remove("GH_REPO");
        let out = c.output().expect("these tests need gh");
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_owned())
    }

    fn gh(&self, args: &[&str]) -> String {
        let (ok, said) = self.try_gh(args);
        assert!(ok, "gh {args:?}: {said}");
        said
    }

    fn branch(&self, name: &str, file: &str, text: &str) {
        let w = &self.0;
        // After the first Push all, origin is GitHub.
        let to = if w.git(&["remote"]).lines().any(|r| r == "local") { "local" } else { "origin" };
        w.git(&["checkout", "-q", "-b", name, &format!("{to}/main")]);
        std::fs::write(w.0.home.join("project").join(file), text).unwrap();
        w.git(&["add", "."]);
        w.git(&["commit", "-qm", &format!("Work on {name}")]);
        w.git(&["push", "-q", "-u", to, name]);
    }
}

impl Drop for Gh<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(self.1.lock().unwrap().is_empty(), "GitHub was asked: {:?}", self.1.lock().unwrap());
        }
    }
}

#[test]
fn gh_issues_for_a_local_repository() {
    let (url, seen) = github(|_, _, _| (500, String::new(), b"{}".to_vec()));
    // Held changes are for GitHub only.
    let d = Daemon::start("ghissue", &url, |s| s.hold_writes = true);
    let g = Gh::new(&d, seen);
    g.gh(&["repo", "create", "local.pc/Demo", "--private", "-d", "A test", "--source", ".", "--push"]);
    assert_eq!(g.gh(&["repo", "view", "--json", "nameWithOwner,description", "--jq", ".nameWithOwner+.description"]), "local.pc/DemoA test");
    assert!(g.gh(&["issue", "create", "-t", "Crash", "-b", "It broke", "-l", "bug", "-a", "@me"]).ends_with("/local.pc/Demo/issues/1"));
    g.gh(&["issue", "create", "-t", "Other", "-b", ""]);
    g.gh(&["issue", "comment", "1", "-b", "Looking"]);
    g.gh(&["issue", "edit", "1", "--title", "Crash at start", "--add-label", "help wanted", "--remove-label", "bug"]);
    let view = g.gh(&["issue", "view", "1", "--json", "title,labels,comments,assignees", "--jq", "[.title,.labels[].name,.comments[].body,(.assignees|length)]|@csv"]);
    assert_eq!(view, r#""Crash at start","help wanted","Looking",1"#);
    g.gh(&["issue", "close", "2", "-r", "not planned"]);
    assert_eq!(g.gh(&["issue", "list", "--json", "number", "--jq", ".[].number"]), "1");
    assert_eq!(g.gh(&["issue", "list", "-s", "closed", "--search", "other", "--json", "stateReason", "--jq", ".[].stateReason"]), "NOT_PLANNED");
    assert_eq!(g.gh(&["api", "repos/{owner}/{repo}/issues?per_page=1&state=all", "--paginate", "--jq", ".[].title"]), "Other\nCrash at start");
    assert!(g.try_gh(&["issue", "view", "9"]).1.contains("number of 9"));
    assert!(!g.try_gh(&["issue", "create", "-t", "x", "-b", "", "-l", "nope"]).0);
    let e = d.wait_for(|e| e.operation.as_deref() == Some("IssueCreate"));
    assert_eq!((e.served, e.repo.as_deref(), e.phase), (Served::Local, Some("local.pc/Demo"), Phase::Done));
    assert_eq!(d.state().local[0].items.len(), 2);
}

#[test]
fn gh_pull_requests_for_a_local_repository() {
    let (url, seen) = github(|_, _, _| (500, String::new(), b"{}".to_vec()));
    let d = Daemon::start("ghpull", &url, |_| {});
    let g = Gh::new(&d, seen);
    let w = &g.0;
    g.gh(&["repo", "create", "local.pc/demo", "--private", "--source", ".", "--push"]);
    g.gh(&["issue", "create", "-t", "Bug", "-b", ""]);
    let state = |n: &str| g.gh(&["pr", "view", n, "--json", "state,commits,files", "--jq", "[.state,(.commits|length),(.files|length)]|@csv"]);

    g.branch("one", "file.txt", "better\n");
    g.gh(&["pr", "create", "-t", "Better", "-b", "Fixes #1", "--base", "main"]);
    assert!(!g.try_gh(&["pr", "create", "-t", "Again", "-b", "", "--base", "main"]).0);
    assert!(g.gh(&["pr", "diff", "2"]).contains("+better"));
    g.gh(&["pr", "review", "2", "--approve"]);
    std::fs::write(d.home.join("project/more.txt"), "x").unwrap();
    w.git(&["add", "."]);
    w.git(&["commit", "-qm", "more"]);
    w.git(&["push", "-q"]);
    assert_eq!(state("2"), r#""OPEN",2,2"#);
    g.gh(&["pr", "merge", "2", "--squash", "--delete-branch"]);
    assert_eq!(state("2"), r#""MERGED",2,2"#);
    assert_eq!(w.git(&["log", "-1", "--format=%s", "origin/main"]), "Better (#2)");
    assert_eq!(w.git(&["ls-remote", "--heads", "origin", "one"]), "");
    assert_eq!(g.gh(&["issue", "view", "1", "--json", "state", "--jq", ".state"]), "CLOSED");

    // Conflicts, also when asked directly.
    g.branch("two", "file.txt", "mine\n");
    g.gh(&["pr", "create", "-f", "--base", "main"]);
    g.branch("three", "file.txt", "theirs\n");
    g.gh(&["pr", "create", "-f", "--base", "main", "--draft"]);
    assert!(!g.try_gh(&["pr", "merge", "4", "--merge"]).0);
    g.gh(&["pr", "ready", "4"]);
    g.gh(&["pr", "merge", "4", "--merge"]);
    assert_eq!(g.gh(&["pr", "view", "3", "--json", "mergeable", "--jq", ".mergeable"]), "CONFLICTING");
    let before = w.git(&["ls-remote", "origin", "main"]);
    assert!(g.try_gh(&["api", "-X", "PUT", "repos/local.pc/demo/pulls/3/merge"]).1.contains("conflicts"));
    assert_eq!(w.git(&["ls-remote", "origin", "main"]), before);
    // Without its branch a pull request closes, and can still be read.
    w.git(&["push", "-q", "origin", ":two"]);
    assert_eq!(state("3"), r#""CLOSED",1,1"#);

    // Rebase keeps authors. A merge by hand is noticed.
    w.git(&["fetch", "-q"]);
    g.branch("four", "four.txt", "4");
    w.git(&["commit", "-q", "--amend", "--author", "Bob <bob@example.com>", "-m", "Bob's work"]);
    w.git(&["push", "-q", "-f"]);
    g.gh(&["pr", "create", "-f", "--base", "main"]);
    g.gh(&["pr", "merge", "5", "--rebase"]);
    w.git(&["fetch", "-q"]);
    assert_eq!(w.git(&["log", "-1", "--format=%an %s", "origin/main"]), "Bob Bob's work");
    g.branch("five", "five.txt", "5");
    g.gh(&["pr", "create", "-f", "--base", "main"]);
    w.git(&["push", "-q", "origin", "five:main"]);
    assert_eq!(state("6"), r#""MERGED",1,1"#);
    w.at("", &["clone", "-q", "https://github.com/local.pc/demo", "fresh"]);
}

#[test]
fn local_repositories_are_not_deleted_or_created_on_github_by_mistake() {
    let (url, seen) = github(|_, _, _| (500, String::new(), b"{}".to_vec()));
    let d = Daemon::start("ghno", &url, |_| {});
    let g = Gh::new(&d, seen);
    assert!(g.try_gh(&["repo", "create", "local.pc/a", "--private", "--add-readme"]).1.contains("start empty"));
    g.gh(&["repo", "create", "local.pc/a", "--private"]);
    assert!(!g.try_gh(&["repo", "create", "local.pc/a", "--private"]).0);
    assert!(!g.try_gh(&["repo", "delete", "local.pc/a", "--yes"]).0);
    assert!(d.home.join("repos/a.git/HEAD").exists());
    assert!(!g.try_gh(&["release", "create", "v1", "-n", "x", "-R", "local.pc/a"]).0);
    assert_eq!(d.send("GET /repos/local.pc/nope/issues", "").status, 404);
    // Without its length, as `gh api --input -` sends it.
    let mut s = UnixStream::connect(d.home.join("gh.sock")).unwrap();
    let text = "POST /repos/local.pc/a/issues HTTP/1.1\r\nHost: api.github.com\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n{\"title\":\"Pipe\"}\r\n0\r\n\r\n";
    s.write_all(text.as_bytes()).unwrap();
    assert!(read_message(&mut BufReader::new(s)).unwrap().0.contains("201"));
}

#[test]
fn issues_survive_a_restart_and_general_questions_go_to_github() {
    let (url, seen) = github(|_, _, _| (200, String::new(), br#"{"data":{"viewer":{"login":"real"}}}"#.to_vec()));
    let mut d = Daemon::start("ghkeep", &url, |_| {});
    d.ask("POST /local/n", "");
    assert_eq!(d.send("POST /repos/local.pc/n/issues", r#"{"title":"Keep me"}"#).status, 201);
    // Asked by a program that has nothing to do with local repositories.
    let r = d.send("POST /graphql", r#"{"query":"query UserCurrent{viewer{login}}"}"#);
    assert!(String::from_utf8_lossy(&r.body).contains("real"));
    assert_eq!(seen.lock().unwrap().len(), 1);
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    std::fs::remove_file(d.home.join("gh.sock")).unwrap();
    let port = d.control.port.to_string();
    // This time without a GitHub to reach.
    d.child = program(proxyd())
        .env("GH_LOCAL_PROXY_HOME", &d.home)
        .env("GH_LOCAL_PROXY_CONTROL_PORT", port)
        .env("GH_LOCAL_PROXY_UPSTREAM", "http://127.0.0.1:1")
        .env("GH_CONFIG_DIR", d.home.join("gh"))
        .env("XDG_CACHE_HOME", d.home.join("cache"))
        .env("GIT_CONFIG_GLOBAL", d.home.join("gitconfig"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let begun = Instant::now();
    while !d.home.join("gh.sock").exists() {
        assert!(begun.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(30));
    }
    let r = d.send("GET /repos/local.pc/n/issues/1", "");
    assert!(String::from_utf8_lossy(&r.body).contains("Keep me"));
    let r = d.send("POST /graphql", r#"{"query":"query UserCurrent{viewer{login}}"}"#);
    assert_eq!(r.status, 200);
}

impl Gh<'_> {
    /// A repository with one workflow file, pushed.
    fn with_flow(&self, on: bool, flow: &str) {
        self.gh(&["repo", "create", "local.pc/w", "--private"]);
        if on {
            self.0.0.ask("POST /local/w/workflows/on", "");
        }
        let work = self.0.0.home.join("project");
        std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
        std::fs::write(work.join(".github/workflows/w.yml"), flow).unwrap();
        self.0.git(&["remote", "add", "origin", "https://github.com/local.pc/w.git"]);
        self.push("Start");
    }

    fn push(&self, title: &str) {
        self.0.git(&["add", "."]);
        self.0.git(&["commit", "-q", "--allow-empty", "-m", title]);
        self.0.git(&["push", "-q", "-u", "origin", "HEAD"]);
    }

    fn runs(&self) -> Vec<glp_core::LocalRun> {
        self.0.0.state().local[0].runs.clone()
    }

    /// Waits for the newest run to end. Returns its id and conclusion.
    fn ended(&self) -> (String, String) {
        let begun = Instant::now();
        loop {
            let r = self.runs().into_iter().next().expect("nothing runs");
            if r.status == "completed" {
                return (r.id.to_string(), r.conclusion);
            }
            assert!(begun.elapsed() < Duration::from_secs(40), "still going: {r:?}");
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

fn quiet_github() -> (String, Seen) {
    github(|_, _, _| (500, String::new(), b"{}".to_vec()))
}

#[test]
fn workflows_run_only_when_turned_on() {
    let (url, seen) = quiet_github();
    let d = Daemon::start("flowoff", &url, |_| {});
    let g = Gh::new(&d, seen);
    g.with_flow(false, "on: [push, workflow_dispatch]\njobs: {a: {runs-on: x, steps: [{run: 'echo ran > \"$RUNNER_TEMP/../../../ran\"'}]}}");
    assert!(g.runs().is_empty());
    assert_eq!((d.state().local[0].workflows, d.state().local[0].run_workflows), (1, false));
    let (ok, said) = g.try_gh(&["workflow", "run", "w.yml"]);
    assert!(!ok && said.contains("Workflows are off"), "{said}");
    assert!(!d.home.join("ran").exists());
    d.ask("POST /local/w/workflows/on", "");
    // Turning it on does not run what was pushed before.
    assert!(g.runs().is_empty());
    g.push("Now");
    assert_eq!(g.ended().1, "success");
    assert!(d.home.join("ran").exists());
}

#[test]
fn failing_workflows_can_be_read_and_run_again() {
    let (url, seen) = quiet_github();
    let d = Daemon::start("flowfail", &url, |_| {});
    let g = Gh::new(&d, seen);
    g.with_flow(
        true,
        r#"
name: CI
on: push
jobs:
  good:
    runs-on: ubuntu-latest
    outputs: { word: "${{ steps.s.outputs.word }}" }
    steps:
      - id: s
        run: |
          echo "word=kept" >> "$GITHUB_OUTPUT"
          echo "::add-mask::hush"
          echo "a hush b [$GH_TOKEN] [${{ secrets.NOPE }}]"
  bad:
    needs: good
    runs-on: ubuntu-latest
    steps:
      - run: echo "::error file=a.txt,line=3::Broken here"; test "$GITHUB_RUN_ATTEMPT" = 2
      - run: echo never
      - if: failure()
        run: echo "tidy ${{ needs.good.outputs.word }}"
  last:
    needs: bad
    runs-on: ubuntu-latest
    steps: [{ run: echo last }]
"#,
    );
    let (id, how) = g.ended();
    assert_eq!(how, "failure");
    let jobs = |jq: &str| g.gh(&["run", "view", &id, "--json", "jobs", "--jq", jq]);
    assert_eq!(jobs("[.jobs[].conclusion]|join(\",\")"), "success,failure,skipped");
    assert_eq!(jobs("[.jobs[1].steps[].conclusion]|join(\",\")"), "success,failure,skipped,success,success");
    let log = g.gh(&["run", "view", &id, "--log"]);
    assert!(log.contains(&format!("a *** b [gh-local-proxy-run-{id}] []")) && log.contains("tidy kept") && !log.contains("never\n"), "{log}");
    assert!(g.gh(&["run", "view", &id, "--log-failed"]).contains("exit code 1"));
    // The app looks at what failed, or at what one picks.
    let look = |at: &str| serde_json::from_str::<glp_core::RunDetail>(&d.ask(&format!("GET /run/{id}/{at}"), "").1).unwrap();
    let r = look("-/-");
    assert_eq!((r.job, r.step, r.jobs.len()), (1, 1, 3));
    assert!(r.log.contains("Broken here") && r.jobs[1].notes[0].contains("Broken here"), "{r:?}");
    assert!(look("0/1").log.contains("a *** b"));
    assert!(g.gh(&["run", "view", &id]).contains("Broken here"));
    g.gh(&["run", "rerun", &id, "--failed"]);
    g.gh(&["run", "watch", &id, "--exit-status", "-i", "1"]);
    assert_eq!(jobs("[.jobs[].conclusion]|join(\",\")"), "success,success,success");
    // The first job was not run again, and its log is still there.
    assert!(g.gh(&["run", "view", &id, "--log"]).contains("a *** b"));

    // A file with a mistake says so.
    std::fs::write(d.home.join("project/.github/workflows/w.yml"), "on: push\njobs:\n  a:\n    steps: 3\n").unwrap();
    g.push("Oops");
    let (id, how) = g.ended();
    assert_eq!(how, "failure");
    assert!(g.gh(&["run", "view", &id, "--log"]).contains("Job 'a' has no 'steps:'"));
}

#[test]
fn stopping_a_run_ends_everything_it_started() {
    let (url, seen) = quiet_github();
    let mut d = Daemon::start("flowstop", &url, |_| {});
    let alive = |file: &std::path::Path| {
        let size = |f: &std::path::Path| std::fs::metadata(f).map_or(0, |m| m.len());
        let before = size(file);
        std::thread::sleep(Duration::from_millis(700));
        size(file) > before
    };
    let beat = d.home.join("beat");
    {
        let g = Gh::new(&d, seen);
        g.with_flow(
            true,
            r#"
on: { push: , workflow_dispatch: { inputs: { mode: { default: long } } } }
concurrency: { group: only, cancel-in-progress: true }
jobs:
  a:
    runs-on: ubuntu-latest
    timeout-minutes: ${{ inputs.mode == 'short' && 0.05 || 5 }}
    steps:
      - run: (while true; do echo x >> "$RUNNER_TEMP/../../../beat"; sleep 0.1; done) & sleep 0.5
      - run: sleep 100
      - if: cancelled()
        run: echo "said goodbye"
"#,
        );
        let wait = |want: bool| {
            let begun = Instant::now();
            while alive(&beat) != want {
                assert!(begun.elapsed() < Duration::from_secs(20), "wanted {want}: {:?}", g.runs());
            }
        };
        wait(true);
        let first = g.runs()[0].id.to_string();
        g.gh(&["run", "cancel", &first]);
        assert_eq!(g.ended(), (first.clone(), "cancelled".into()));
        assert!(!alive(&beat), "the background program is still there");
        assert!(g.gh(&["run", "view", &first, "--log"]).contains("said goodbye"));
        assert!(!d.home.join("project").join(format!("{first}-0")).exists());

        g.gh(&["workflow", "run", "w.yml", "-f", "mode=short"]);
        let (id, how) = g.ended();
        assert_eq!(how, "failure");
        assert!(g.gh(&["run", "view", &id]).contains("longer than it may"));

        // A newer run takes the place of an older one.
        g.push("One");
        wait(true);
        g.push("Two");
        let begun = Instant::now();
        while g.runs()[1].conclusion != "cancelled" {
            assert!(begun.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(80));
        }
        wait(true);
    }
    // Ending the daemon the hard way takes its programs along.
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    // Elsewhere only a service manager can do that.
    assert!(!cfg!(windows) || !alive(&beat), "the programs outlived the daemon");
    std::fs::remove_file(d.home.join("gh.sock")).unwrap();
    d.child = program(proxyd())
        .env("GH_LOCAL_PROXY_HOME", &d.home)
        .env("GH_LOCAL_PROXY_CONTROL_PORT", d.control.port.to_string())
        .env("GH_LOCAL_PROXY_UPSTREAM", "http://127.0.0.1:1")
        .env("GH_CONFIG_DIR", d.home.join("gh"))
        .env("XDG_CACHE_HOME", d.home.join("cache"))
        .env("GIT_CONFIG_GLOBAL", d.home.join("gitconfig"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let begun = Instant::now();
    while !d.home.join("gh.sock").exists() {
        assert!(begun.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(30));
    }
    let r = d.send("GET /repos/local.pc/w/actions/runs?per_page=1", "");
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["workflow_runs"][0]["conclusion"], "cancelled");
}

#[test]
fn workflows_do_not_set_each_other_off() {
    let (url, seen) = quiet_github();
    let d = Daemon::start("flowloop", &url, |_| {});
    let g = Gh::new(&d, seen);
    g.with_flow(
        true,
        r#"
on: { push: { branches: [main, 'made/*'], paths-ignore: ['*.md'] }, pull_request: }
jobs:
  a:
    if: github.event_name == 'push'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: |
          git config user.name Bot; git config user.email bot@example.com
          echo more >> made.txt; git add .; git commit -qm "Made by a workflow"; git push -q
          git push -q origin HEAD:made/x; git checkout -q made/x; echo y > y; git add .; git commit -qm Y; git push -q origin made/x
          gh pr create -t "From a workflow" -b "" --base main --head made/x
  b:
    if: github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: test -e y && test "$GITHUB_BASE_REF" = main && test "$(git rev-parse HEAD)" = "$GITHUB_SHA"
"#,
    );
    let (id, how) = g.ended();
    assert_eq!(how, "success", "{}", g.gh(&["run", "view", &id, "--log"]));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(g.runs().len(), 1, "{:?}", g.runs());
    assert_eq!(g.gh(&["pr", "list", "--json", "title", "--jq", ".[].title"]), "From a workflow");
    let w = &g.0;
    w.git(&["pull", "-q"]);
    std::fs::write(d.home.join("project/new.md"), "x").unwrap();
    g.push("Only text");
    assert_eq!(g.runs().len(), 1);
    // Closing and opening it again by hand counts.
    g.gh(&["pr", "close", "1"]);
    g.gh(&["pr", "reopen", "1"]);
    assert_eq!(g.ended().1, "success", "{}", g.gh(&["run", "view", &g.runs()[0].id.to_string(), "--log"]));
    assert_eq!(g.runs().len(), 2);
    g.gh(&["pr", "checks", "1"]);
    assert_eq!(g.gh(&["pr", "view", "1", "--json", "statusCheckRollup", "--jq", "[.statusCheckRollup[].conclusion]|sort|join(\",\")"]), "SKIPPED,SUCCESS");
}

#[test]
fn matrices_shells_and_artifacts() {
    let (url, seen) = quiet_github();
    let d = Daemon::start("flowmore", &url, |_| {});
    let g = Gh::new(&d, seen);
    let windows = r#"
      - { shell: pwsh, run: '"P=åäö" >> $env:GITHUB_ENV; exit 0' }
      - { shell: cmd, run: 'echo cmd %N%' }
      - { shell: powershell, run: 'if ($env:P -ne "åäö") { exit 1 }' }"#;
    let flow = r#"
name: More
run-name: For ${{ inputs.who }}
on: { workflow_dispatch: { inputs: { who: { required: true }, loud: { type: boolean } } } }
env: { N: "${{ inputs.who }}" }
jobs:
  make:
    runs-on: ${{ matrix.os }}
    strategy: { matrix: { os: [ubuntu-latest], n: [1, 2], include: [{ n: 2, extra: yes-please }] } }
    steps:
      - uses: actions/checkout@v4
      - run: mkdir -p out && echo "$N-${{ matrix.n }}-${{ matrix.extra }}-${{ inputs.loud }}" > out/${{ matrix.n }}.txtWINDOWS
      - uses: actions/upload-artifact@v4
        with: { name: "n${{ matrix.n }}", path: out/*.txt }
  use:
    needs: make
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with: { pattern: n*, merge-multiple: true }
      - run: test "$(cat 1.txt 2.txt | tr '\n' ' ')" = "me-1--true me-2-yes-please-true "
      - uses: someone/unknown-action@v1
        continue-on-error: true
"#;
    g.with_flow(true, &flow.replace("WINDOWS", if cfg!(windows) { windows } else { "" }));
    assert!(g.try_gh(&["workflow", "run", "More"]).1.contains("Required input 'who'"));
    g.gh(&["workflow", "run", "More", "-f", "who=me", "-f", "loud=true"]);
    let (id, how) = g.ended();
    let log = g.gh(&["run", "view", &id, "--log"]);
    assert_eq!(how, "success", "{log}");
    assert!(log.contains("make (ubuntu-latest, 2, yes-please)") && log.contains("cannot run this action"), "{log}");
    assert_eq!(g.runs()[0].title, "For me");
    g.gh(&["run", "download", &id, "-n", "n2", "-D", "got"]);
    assert_eq!(std::fs::read_to_string(d.home.join("project/got/2.txt")).unwrap(), "me-2-yes-please-true\n");
    g.gh(&["run", "delete", &id]);
    assert!(g.gh(&["run", "list"]).is_empty() && !d.home.join("runs").join(&id).exists());
}

#[test]
fn new_repositories_go_to_the_chosen_folder() {
    let (url, _seen) = quiet_github();
    let mut d = Daemon::start("place", &url, |_| {});
    let w = Work::new(&d);
    w.git(&["remote", "remove", "origin"]);
    assert_eq!(d.ask("POST /local/old", "").0, 200);
    let spot = d.home.join("my repos");
    let mut set = d.state().settings;
    set.repo_folder = "not/whole".into();
    assert_eq!(d.ask("POST /settings", &serde_json::to_string(&set).unwrap()).0, 400);
    set.repo_folder = spot.display().to_string();
    assert_eq!(d.ask("POST /settings", &serde_json::to_string(&set).unwrap()).0, 200);
    assert_eq!(d.state().repo_folder, set.repo_folder);
    assert_eq!(d.ask("POST /local/New", "").0, 200);
    assert!(spot.join("New.git/HEAD").exists() && d.home.join("repos/old.git/HEAD").exists());
    assert_eq!(d.ask("POST /local/new", "").0, 400);
    w.git(&["push", "-q", "https://github.com/local.pc/new.git", "main"]);
    assert_eq!(d.send("POST /repos/local.pc/new/issues", r#"{"title":"Here"}"#).status, 201);

    // Both are there after a restart, also when the setting has changed since.
    set.repo_folder = String::new();
    d.ask("POST /settings", &serde_json::to_string(&set).unwrap());
    again(&mut d);
    let all = d.state().local;
    let new = all.iter().find(|r| r.name == "New").unwrap();
    assert_eq!((all.len(), new.branch.as_deref(), new.items.len()), (2, Some("main"), 1));

    // As if the drive was taken out. The name stays taken until it is let go.
    std::fs::rename(&spot, d.home.join("away")).unwrap();
    assert!(d.state().local.iter().any(|r| r.name == "New" && r.missing));
    assert!(d.ask("POST /local/new", "").1.contains("cannot be found"));
    std::fs::rename(d.home.join("away"), &spot).unwrap();
    assert!(!d.state().local.iter().any(|r| r.missing));
    // Off the list, but nothing is deleted and nobody else gets the name.
    assert_eq!(d.ask("POST /local/new/forget", "").0, 200);
    again(&mut d);
    assert!(spot.join("New.git/HEAD").exists() && !d.state().local.iter().any(|r| r.name == "New"));
    assert!(d.ask("POST /local/new", "").1.contains("removed from the list"));
    let add = |p: &std::path::Path| d.ask("POST /adopt", &serde_json::json!({ "path": p, "name": "other" }).to_string());
    assert_eq!(add(&spot.join("New.git")), (200, "New".into()));
    assert_eq!(d.state().local.iter().find(|r| r.name == "New").unwrap().items.len(), 1);
    std::fs::rename(&spot, d.home.join("away")).unwrap();
    assert_eq!(d.ask("POST /local/new/forget", "").0, 200);
    assert_eq!(d.ask("POST /local/new", "").0, 200);
    // A new one with an old name starts with nothing.
    assert!(d.state().local.iter().all(|r| r.items.is_empty()));
}

fn again(d: &mut Daemon) {
    d.child.kill().unwrap();
    d.child.wait().unwrap();
    std::fs::remove_file(d.home.join("gh.sock")).unwrap();
    d.child = program(proxyd())
        .env("GH_LOCAL_PROXY_HOME", &d.home)
        .env("GH_LOCAL_PROXY_CONTROL_PORT", d.control.port.to_string())
        .env("GH_LOCAL_PROXY_UPSTREAM", "http://127.0.0.1:1")
        .env("GH_CONFIG_DIR", d.home.join("gh"))
        .env("XDG_CACHE_HOME", d.home.join("cache"))
        .env("GIT_CONFIG_GLOBAL", d.home.join("gitconfig"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let begun = Instant::now();
    while !d.home.join("gh.sock").exists() {
        assert!(begun.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(30));
    }
    d.control = serde_json::from_slice(&std::fs::read(d.home.join("control.json")).unwrap()).unwrap();
}

#[test]
fn existing_projects_can_be_added() {
    let (url, seen) = quiet_github();
    let d = Daemon::start("adopt", &url, |_| {});
    let g = Gh::new(&d, seen);
    let w = &g.0;
    let add = |path: std::path::PathBuf, name: &str| d.ask("POST /adopt", &serde_json::json!({ "path": path, "name": name }).to_string());
    let work = d.home.join("project");
    w.git(&["tag", "v1"]);
    w.git(&["branch", "side"]);
    // Hooks of the project have no say in this.
    std::fs::write(work.join(".git/hooks/pre-push"), "#!/bin/sh\nexit 1\n").unwrap();
    assert_eq!(add(work.clone(), "My-App"), (200, "My-App".into()));
    std::fs::remove_file(work.join(".git/hooks/pre-push")).unwrap();
    let repo = || d.state().local.into_iter().find(|r| r.name == "My-App").unwrap();
    assert_eq!((repo().branch.as_deref(), repo().branches), (Some("main"), 2));
    // Its origin is left free for GitHub.
    assert_eq!(w.git(&["remote"]), "local");
    assert_eq!(w.git(&["config", "remote.local.url"]), "https://github.com/local.pc/My-App.git");
    assert!(add(work.join(".git/.."), "again").0 == 200 && d.state().local.len() == 1);

    // What is not in there yet shows up by itself.
    std::fs::write(work.join("new.txt"), "x").unwrap();
    w.commit("two");
    std::fs::write(work.join("other.txt"), "x").unwrap();
    let begun = Instant::now();
    let p = loop {
        let p = repo().project.unwrap();
        if p.ahead == 1 || begun.elapsed() > Duration::from_secs(20) {
            break p;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!((p.branch.as_str(), p.ahead, p.changed > 0, p.missing), ("main", 1, true, false));
    // Plain push and gh find their way.
    w.git(&["push", "-q"]);
    g.gh(&["issue", "create", "-t", "Works", "-b", ""]);
    assert_eq!(repo().items.len(), 1);

    // A project from GitHub keeps its own remote.
    w.at("", &["init", "-q", "hubby"]);
    w.at("hubby", &["remote", "add", "origin", "https://github.com/o/r.git"]);
    w.at("hubby", &["commit", "-q", "--allow-empty", "-m", "x"]);
    assert_eq!(add(d.home.join("hubby"), "").1, "hubby");
    assert_eq!(w.at("hubby", &["config", "remote.origin.url"]), "https://github.com/o/r.git");
    assert_eq!(w.at("hubby", &["config", "remote.local.url"]), "https://github.com/local.pc/hubby.git");

    assert_eq!(d.state().local.iter().find(|r| r.name == "hubby").unwrap().outbox.target, "o/r");
    // Plain push can go to either.
    w.at("hubby", &["config", "branch.main.remote", "origin"]);
    w.at("hubby", &["config", "branch.main.merge", "refs/heads/main"]);
    let first = |name: &str, on: &str| d.ask(&format!("POST /local/{name}/first/{on}"), "").0;
    let hubby = || d.state().local.into_iter().find(|r| r.name == "hubby").unwrap().project.unwrap();
    let target = |branch: &str| w.at("hubby", &["for-each-ref", "--format=%(upstream:remotename) %(push:remotename)", &format!("refs/heads/{branch}")]);
    assert_eq!((first("hubby", "on"), first("My-App", "on"), first("nope", "on")), (200, 400, 400));
    assert!(hubby().pushes_here && hubby().hub == "origin" && hubby().here == "local");
    assert_eq!(target("main"), "local local");
    w.at("hubby", &["commit", "-q", "--allow-empty", "-m", "y"]);
    w.at("hubby", &["push", "-q"]);
    w.at("hubby", &["pull", "-q"]);
    w.at("hubby", &["checkout", "-q", "-b", "v1.2/new"]);
    w.at("hubby", &["push", "-q"]);
    w.at("hubby", &["push", "-q", "-u", "local", "HEAD"]);
    assert_eq!(d.state().local.iter().find(|r| r.name == "hubby").unwrap().branches, 2);
    assert_eq!(first("hubby", "off"), 200);
    assert!(!hubby().pushes_here);
    assert_eq!((target("main"), target("v1.2/new")), ("origin origin".into(), "origin origin".into()));

    // Off the list and back again, from the project and in the usual folder.
    assert_eq!(d.ask("POST /local/hubby/forget", "").0, 200);
    assert!(d.home.join("repos/hubby.git/HEAD").exists() && !d.state().local.iter().any(|r| r.name == "hubby"));
    assert_eq!(add(d.home.join("hubby"), "").1, "hubby");
    assert!(d.state().local.iter().any(|r| r.name == "hubby" && r.project.is_some()));

    // A bare one stays where it is, and can be let go.
    w.at("", &["clone", "-q", "--bare", "project", "Shared.git"]);
    assert_eq!(add(d.home.join("Shared.git"), "").1, "Shared");
    assert!(!d.home.join("repos/shared.git").exists());
    w.at("", &["clone", "-q", "https://github.com/local.pc/shared.git", "copy"]);
    assert_eq!(d.ask("POST /local/shared/forget", "").0, 200);
    assert!(d.home.join("Shared.git/HEAD").exists() && d.state().local.len() == 2);

    // Mistakes leave nothing behind.
    std::fs::create_dir_all(d.home.join("plain")).unwrap();
    assert_eq!(add(d.home.join("nowhere"), "").0, 400);
    w.at("", &["clone", "-q", "--depth=1", &format!("file://{}", work.display().to_string().replace('\\', "/")), "shallow"]);
    w.at("shallow", &["remote", "remove", "origin"]);
    let (status, said) = add(d.home.join("shallow"), "");
    assert_eq!(status, 400, "{said}");
    assert!(!d.home.join("repos/shallow.git").exists() && d.state().local.len() == 2);
}

/// A stand-in that takes its time and understands merged queries. It keeps the
/// GraphQL texts it was sent.
fn slow_github(ms: u64) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let log = log.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                while let Some((first, _, body)) = read_message(&mut r) {
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let q = v["query"].as_str().unwrap_or("").to_owned();
                    log.lock().unwrap().push((first, q.clone()));
                    std::thread::sleep(Duration::from_millis(ms));
                    // Every "key : item ( id : N )" gets N back.
                    let (mut data, mut errors) = (serde_json::Map::new(), Vec::new());
                    let t: Vec<&str> = q.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|t| !t.is_empty()).collect();
                    for w in t.windows(4).filter(|w| w[1] == "item") {
                        match w[3] {
                            "404" => {
                                data.insert(w[0].into(), serde_json::Value::Null);
                                errors.push(serde_json::json!({"type": "NOT_FOUND", "path": [w[0]], "message": "none"}));
                            }
                            n => drop(data.insert(w[0].into(), n.into())),
                        }
                    }
                    let mut all = serde_json::json!({ "data": data });
                    if !errors.is_empty() {
                        all["errors"] = errors.into();
                    }
                    if q.contains("broken") {
                        all = serde_json::json!({"errors": [{"path": ["query", "broken"], "message": "no such field"}]});
                    }
                    let body = all.to_string();
                    let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len());
                }
            });
        }
    });
    (url, seen)
}

fn item(n: usize) -> String {
    serde_json::json!({ "query": format!("query Q {{ a: item(id: {n}) }}") }).to_string()
}

#[test]
fn reads_that_pile_up_go_as_one_query() {
    let (url, seen) = slow_github(400);
    let d = Daemon::start("batch", &url, |_| {});
    let texts = |from: usize| seen.lock().unwrap()[from..].iter().map(|(_, q)| q.clone()).collect::<Vec<_>>();
    let all = |bodies: Vec<String>| -> Vec<serde_json::Value> {
        std::thread::scope(|s| {
            let first = s.spawn(|| d.send("POST /graphql", &item(1)));
            std::thread::sleep(Duration::from_millis(120));
            let rest: Vec<_> = bodies.iter().map(|b| s.spawn(|| d.send("POST /graphql", b))).collect();
            assert_eq!(first.join().unwrap().body, br#"{"data":{"a":"1"}}"#);
            rest.into_iter().map(|r| serde_json::from_slice(&r.join().unwrap().body).unwrap()).collect()
        })
    };
    // Eight different ones behind the first: two requests in all.
    let mut bodies: Vec<_> = (2..9).map(item).collect();
    bodies.push(item(404));
    let got = all(bodies);
    for (i, v) in got[..7].iter().enumerate() {
        assert_eq!(*v, serde_json::json!({"data": {"a": (i + 2).to_string()}}));
    }
    assert_eq!(got[7], serde_json::json!({"data": {"a": null}, "errors": [{"type": "NOT_FOUND", "path": ["a"], "message": "none"}]}));
    // The first went as it was written.
    assert_eq!((texts(0).len(), texts(0)[0].as_str()), (2, "query Q { a: item(id: 1) }"));
    let s = d.state();
    assert_eq!((s.stats.batches, s.stats.batched, s.stats.saved()), (1, 8, 7));
    assert_eq!(s.changed.iter().filter(|e| e.served == Served::Batch && e.batch == 8 && e.phase == Phase::Done).count(), 8);

    // One that GitHub does not understand gets its own error; the others work.
    let bad = r#"{"query":"{ broken }"}"#.to_owned();
    let from = texts(0).len();
    let got = all(vec![item(20), bad, item(21)]);
    assert_eq!((&got[0]["data"]["a"], &got[2]["data"]["a"]), (&"20".into(), &"21".into()));
    assert_eq!(got[1]["errors"][0]["message"], "no such field");
    assert_eq!(texts(from).len(), 5);

    // Changes never travel together.
    let from = texts(0).len();
    all((30..33).map(|n| item(n).replace("query Q", "mutation M")).collect());
    assert_eq!(texts(from).iter().filter(|q| q.starts_with("mutation M")).count(), 3);

    let mut set = d.state().settings;
    set.batch = false;
    d.ask("POST /settings", &serde_json::to_string(&set).unwrap());
    let from = texts(0).len();
    all((40..44).map(item).collect());
    assert_eq!(texts(from).len(), 5);
}

#[test]
fn same_reads_share_one_request() {
    let (url, seen) = slow_github(600);
    let d = Daemon::start("share", &url, |_| {});
    let count = || seen.lock().unwrap().len();
    std::thread::scope(|s| {
        // The one who asks first hangs up. Somebody else takes over.
        let first = d.open("GET /repos/o/r/pulls", "");
        std::thread::sleep(Duration::from_millis(100));
        let rest: Vec<_> = (0..6).map(|_| s.spawn(|| d.send("GET /repos/o/r/pulls", ""))).collect();
        std::thread::sleep(Duration::from_millis(150));
        drop(first);
        for r in rest {
            assert_eq!(r.join().unwrap().status, 200);
        }
    });
    assert_eq!((count(), d.state().stats.shared), (2, 5));

    // After a change nobody gets an answer from before it.
    std::thread::scope(|s| {
        let write = s.spawn(|| d.send("POST /repos/o/r/issues", "{}"));
        std::thread::sleep(Duration::from_millis(400));
        let old = s.spawn(|| d.send("GET /repos/o/r/issues", ""));
        write.join().unwrap();
        d.send("GET /repos/o/r/issues", "");
        old.join().unwrap();
    });
    assert_eq!((count(), d.state().stats.shared), (5, 5));
}

#[test]
fn waiting_reads_gather_while_the_limits_hold_them() {
    let (url, seen) = slow_github(20);
    let d = Daemon::start("gather", &url, |s| s.throttle.max_concurrent = 1);
    std::thread::scope(|s| {
        // Takes the only place there is.
        let busy: Vec<_> = (0..25).map(|n| s.spawn({ let d = &d; move || d.send(&format!("GET /repos/o/r/issues/{n}"), "") })).collect();
        std::thread::sleep(Duration::from_millis(60));
        let reads: Vec<_> = (1..13).map(|n| s.spawn({ let d = &d; move || (n, d.send("POST /graphql", &item(n))) })).collect();
        for r in reads {
            let (n, r) = r.join().unwrap();
            assert_eq!(String::from_utf8(r.body).unwrap(), format!(r#"{{"data":{{"a":"{n}"}}}}"#));
        }
        busy.into_iter().for_each(|b| drop(b.join()));
    });
    let sent = seen.lock().unwrap().iter().filter(|(_, q)| !q.is_empty()).count();
    assert!(sent <= 4, "{sent}");
}

#[test]
fn git_coming_by_is_noticed_without_a_push() {
    let (url, _seen) = quiet_github();
    let d = Daemon::start("contact", &url, |_| {});
    let w = Work::new(&d);
    assert_eq!(d.state().push_contact, None);
    w.git(&["remote", "get-url", "--push", "origin"]);
    assert_eq!(d.state().push_contact, None);
    w.git(&["push", "--dry-run", "origin", "main"]);
    let c = d.state().push_contact.unwrap();
    assert_eq!((c.repo.as_str(), c.error), ("o/r", None));
    // Nothing was sent, so nothing is in the log or waits for a yes.
    assert!(d.state().changed.is_empty());
    std::fs::rename(d.home.join("hub"), d.home.join("gone")).unwrap();
    // Without GitHub it is noticed too, and still works, as the push would be kept.
    w.git(&["push", "--dry-run", "origin", "main"]);
    assert!(d.state().push_contact.unwrap().error.is_some());
}

/// A GitHub that keeps what it is told, for one repository.
#[derive(Default)]
struct Hub {
    dir: PathBuf,
    repo: Option<serde_json::Value>,
    items: Vec<serde_json::Value>,
    comments: Vec<(u64, serde_json::Value)>,
    /// The next issue with this title is made, but the answer gets lost.
    lose: String,
    /// Refuse issues with this title.
    refuse: String,
    log: Vec<String>,
}

impl Hub {
    fn git(&self, args: &[&str]) -> bool {
        let mut c = program("git");
        c.args(args).env("GIT_CONFIG_GLOBAL", self.dir.join("none")).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("GIT_CONFIG_PARAMETERS");
        c.stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
    }

    fn answer(&mut self, method: &str, path: &str, b: serde_json::Value) -> (u16, serde_json::Value) {
        use serde_json::json;
        let path = path.split('?').next().unwrap().trim_matches('/').to_owned();
        if method != "GET" {
            self.log.push(format!("{method} {path}"));
        }
        let parts: Vec<&str> = path.split('/').collect();
        let name = self.repo.as_ref().unwrap_or(&b)["name"].as_str().unwrap_or("app").to_owned();
        let git = self.dir.join(format!("me/{name}.git")).to_string_lossy().into_owned();
        match (method, parts.as_slice()) {
            ("GET", ["user"]) => return (200, json!({ "login": "me" })),
            ("POST", ["user", "repos"]) => {
                assert!(self.git(&["init", "-q", "--bare", "--initial-branch=main", &git]));
                self.repo = Some(b.clone());
                return (201, b);
            }
            _ => {}
        }
        let Some(repo) = self.repo.as_mut().filter(|_| path.starts_with(&format!("repos/me/{name}"))) else { return (404, json!({ "message": "Not Found" })) };
        let number = parts.get(4).and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
        match (method, &parts[3..]) {
            ("GET", []) => (200, repo.clone()),
            ("PATCH", []) => {
                b.as_object().unwrap().iter().for_each(|(k, v)| repo[k] = v.clone());
                (200, repo.clone())
            }
            ("GET", ["labels"]) => (200, json!([{ "name": "bug" }])),
            ("POST", ["labels"]) => (201, b),
            ("GET", ["issues"]) => (200, self.items.iter().rev().cloned().collect()),
            ("POST", [kind @ ("issues" | "pulls")]) => {
                if b["title"] == self.refuse.as_str() {
                    return (422, json!({ "message": "Validation Failed", "errors": [{ "message": "no such thing" }] }));
                }
                let mut i = b.clone();
                (i["number"], i["state"], i["merged"]) = ((self.items.len() + 1).into(), "open".into(), false.into());
                if *kind == "pulls" {
                    let out = program("git").args(["--git-dir", &git, "rev-parse", "-q", "--verify", b["head"].as_str().unwrap()]).output().unwrap();
                    if !out.status.success() {
                        return (422, json!({ "message": "head is missing" }));
                    }
                    i["sha"] = String::from_utf8(out.stdout).unwrap().trim().into();
                }
                self.items.push(i.clone());
                if b["title"] == self.lose.as_str() {
                    self.lose.clear();
                    return (500, json!({ "message": "lost" }));
                }
                (201, i)
            }
            ("GET", ["pulls", _]) => {
                let i = self.items[number - 1].clone();
                let (sha, base) = (i["sha"].as_str().unwrap(), i["base"].as_str().unwrap());
                if i["state"] == "open" && self.git(&["--git-dir", &git, "merge-base", "--is-ancestor", sha, base]) {
                    (self.items[number - 1]["merged"], self.items[number - 1]["state"]) = (true.into(), "closed".into());
                }
                (200, self.items[number - 1].clone())
            }
            ("GET", ["issues", _]) => (200, self.items[number - 1].clone()),
            ("PATCH", ["issues" | "pulls", _]) => {
                b.as_object().unwrap().iter().for_each(|(k, v)| self.items[number - 1][k] = v.clone());
                (200, self.items[number - 1].clone())
            }
            ("PUT", ["issues", _, "labels"]) => {
                self.items[number - 1]["labels"] = b["labels"].clone();
                (200, json!([]))
            }
            ("GET", ["issues", _, "comments"]) => (200, self.comments.iter().filter(|(n, _)| *n == number as u64).map(|(_, c)| c.clone()).collect()),
            ("POST", ["issues", _, "comments"] | ["pulls", _, "reviews"]) => {
                let c = json!({ "id": 100 + self.comments.len(), "body": b["body"] });
                self.comments.push((number as u64, c.clone()));
                (201, c)
            }
            _ => (404, json!({ "message": format!("{method} {path}") })),
        }
    }

    fn serve(self) -> (String, Arc<Mutex<Hub>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(Mutex::new(self));
        let all = hub.clone();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let hub = all.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(s.try_clone().unwrap());
                    while let Some((first, headers, body)) = read_message(&mut r) {
                        assert!(!headers.contains("x-glp-play"));
                        let mut words = first.split(' ');
                        let (method, path) = (words.next().unwrap(), words.next().unwrap());
                        let (status, v) = hub.lock().unwrap().answer(method, path, serde_json::from_slice(&body).unwrap_or_default());
                        let v = v.to_string();
                        let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{v}", v.len());
                    }
                });
            }
        });
        (url, hub)
    }
}

/// Sends everything, and gives the error it stopped at.
fn push_all(d: &Daemon, how: &str) -> Option<String> {
    let (status, said) = d.ask("POST /local/app/push-all", how);
    assert_eq!(status, 200, "{said}");
    let begun = Instant::now();
    loop {
        let o = d.state().local[0].outbox.clone();
        if !o.running {
            return o.error;
        }
        assert!(begun.elapsed() < Duration::from_secs(60), "{o:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn work_done_here_is_played_back_to_github() {
    let home = std::env::temp_dir().join(format!("glp-{}-play", std::process::id()));
    let (url, hub) = Hub { dir: home.join("hub"), lose: "Third".into(), ..Default::default() }.serve();
    let d = Daemon::start("play", &url, |s| (s.work_locally, s.hold_writes, s.throttle.write_gap_ms) = (true, true, 0));
    let g = Gh::new(&d, Default::default());
    let w = &g.0;
    // As if it went to GitHub.
    g.gh(&["repo", "create", "app", "--public", "--description", "Mine", "--source", ".", "--push"]);
    g.gh(&["issue", "create", "-t", "Bug", "-b", "", "-l", "bug"]);
    g.gh(&["issue", "create", "-t", "Oops", "-b", ""]);
    g.gh(&["issue", "delete", "2", "--yes"]);
    g.gh(&["issue", "create", "-t", "Third", "-b", "after #1"]);
    g.branch("one", "file.txt", "better\n");
    g.gh(&["pr", "create", "-t", "Better", "-b", "Fixes #1", "--base", "main"]);
    g.gh(&["pr", "comment", "4", "-b", "about #3"]);
    g.gh(&["pr", "review", "4", "--approve"]);
    g.gh(&["pr", "merge", "4", "--merge", "--delete-branch"]);
    w.git(&["fetch", "-q"]);
    g.branch("two", "two.txt", "2");
    g.gh(&["pr", "create", "-t", "Flat", "-b", "", "--base", "main"]);
    g.gh(&["pr", "merge", "5", "--squash", "--delete-branch"]);
    assert!(hub.lock().unwrap().log.is_empty() && hub.lock().unwrap().repo.is_none());
    let o = d.state().local[0].outbox.clone();
    assert!(o.target.is_empty() && !o.steps.iter().any(|s| s.contains("Oops")), "{o:?}");

    // The answer about one of them gets lost on the way.
    let error = push_all(&d, "{}").unwrap();
    assert!(error.contains("Third"), "{error}");
    assert_eq!(push_all(&d, "{}"), None);
    // From now on origin is GitHub, and work goes on here.
    assert_eq!(w.git(&["config", "remote.origin.url"]), "https://github.com/me/app.git");
    assert_eq!(w.git(&["config", "remote.local.url"]), "https://github.com/local.pc/app.git");
    assert_eq!(w.git(&["config", "branch.main.remote"]), "local");
    {
        let h = hub.lock().unwrap();
        assert_eq!((&h.repo.as_ref().unwrap()["private"], &h.repo.as_ref().unwrap()["description"]), (&false.into(), &"Mine".into()));
        let titles: Vec<_> = h.items.iter().map(|i| i["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["Bug", "Third", "Better", "Flat"], "{:?}", h.log);
        let states: Vec<_> = h.items.iter().map(|i| (i["state"].as_str().unwrap(), i["merged"].as_bool().unwrap())).collect();
        assert_eq!(states, [("closed", false), ("open", false), ("closed", true), ("closed", false)]);
        assert_eq!((&h.items[2]["body"], &h.items[0]["labels"][0]), (&"Fixes #1".into(), &"bug".into()));
        let said: Vec<_> = h.comments.iter().map(|(n, c)| (*n, c["body"].as_str().unwrap())).collect();
        assert_eq!(said[..2], [(3, "about #2"), (3, "Approved.")]);
        assert!(said[2].0 == 4 && said[2].1.starts_with("Merged as "));
    }
    assert_eq!(hub.lock().unwrap().repo.as_ref().unwrap()["default_branch"], "main");
    // The very same commits.
    let there = w.at("hub/me/app.git", &["--git-dir=.", "for-each-ref", "--format=%(refname) %(objectname)"]);
    assert_eq!(there, w.at("repos/app.git", &["--git-dir=.", "for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"]));
    assert_eq!(w.at("repos/app.git", &["--git-dir=.", "for-each-ref", "refs/glp"]), "");
    let o = d.state().local[0].outbox.clone();
    assert_eq!((o.count, o.target.as_str()), (0, "me/app"));

    // More work, and a step that GitHub does not take.
    hub.lock().unwrap().refuse = "Never".into();
    g.gh(&["issue", "create", "-t", "Never", "-b", ""]);
    g.gh(&["issue", "comment", "6", "-b", "lost with it"]);
    g.gh(&["issue", "close", "3", "-c", "done"]);
    assert_eq!(d.state().local[0].outbox.count, 4);
    assert!(push_all(&d, "{}").unwrap().contains("no such thing"));
    assert!(push_all(&d, "{}").is_some());
    assert_eq!(push_all(&d, r#"{"skip":true}"#), None);
    {
        let h = hub.lock().unwrap();
        assert_eq!((h.items.len(), h.items[1]["state"].as_str(), h.comments.last().unwrap().1["body"].as_str()), (4, Some("closed"), Some("done")));
    }
    let before = hub.lock().unwrap().log.len();
    assert_eq!(push_all(&d, "{}"), None);
    assert_eq!(hub.lock().unwrap().log.len(), before);
    assert_eq!(d.ask("POST /local/app/push-all", r#"{"to":"me/other"}"#).0, 400);
    // Someone else's commits on GitHub are safe.
    w.at("", &["clone", "-q", "hub/me/app.git", "theirs"]);
    w.at("theirs", &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    w.at("theirs", &["push", "-q", "../hub/me/app.git", "HEAD:main"]);
    w.git(&["checkout", "-q", "main"]);
    w.git(&["pull", "-q", "local", "main"]);
    w.commit("ours");
    w.git(&["push", "-q", "local", "main"]);
    assert!(push_all(&d, "{}").unwrap().contains("did not take it"));
}

#[test]
fn one_question_about_local_and_github_repositories() {
    let (url, seen) = github(|_, _, _| (200, String::new(), br#"{"data":{"viewer":{"login":"real"},"b":{"name":"r"}}}"#.to_vec()));
    let d = Daemon::start("mixed", &url, |_| {});
    d.ask("POST /local/w", "");
    let query = r#"{"query":"fragment repo on Repository{name} query N{viewer{login} a: repository(owner: \"local.pc\", name: \"w\"){...repo} b: repository(owner: \"o\", name: \"r\"){...repo}}"}"#;
    let ask = || serde_json::from_slice::<serde_json::Value>(&d.send("POST /graphql", query).body).unwrap();
    let v = ask();
    assert_eq!((&v["data"]["a"]["name"], &v["data"]["b"]["name"], &v["data"]["viewer"]["login"]), (&"w".into(), &"r".into(), &"real".into()), "{v}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    // And without internet.
    let d = Daemon::start("mixedoff", "http://127.0.0.1:1", |_| {});
    d.ask("POST /local/w", "");
    let v: serde_json::Value = serde_json::from_slice(&d.send("POST /graphql", query).body).unwrap();
    assert!(v["data"]["a"]["name"] == "w" && v["data"]["b"].is_null() && v["errors"][0]["type"] == "NOT_FOUND", "{v}");
}

#[test]
fn single_workflows_can_be_off_or_use_the_login() {
    let (url, seen) = github(|_, _, _| (200, String::new(), br#"{"name":"from github"}"#.to_vec()));
    let d = Daemon::start("flowone", &url, |_| {});
    // This one is about asking GitHub.
    let g = Gh::new(&d, Default::default());
    g.with_flow(true, "on: push\njobs: {a: {runs-on: x, steps: [{run: 'gh api repos/o/r'}]}}");
    let calls = || seen.lock().unwrap().iter().filter(|s| format!("{s:?}").contains("/repos/o/r")).count();
    // Its own token opens nothing on GitHub.
    let (id, how) = g.ended();
    assert_eq!((how.as_str(), calls()), ("failure", 0));
    assert!(g.gh(&["run", "view", &id, "--log"]).contains("may not use your GitHub login"));
    let set = |how: &str| assert_eq!(d.ask("POST /local/w/workflow", how).0, 200);
    set(r#"{"file":"w.yml","login":true}"#);
    g.push("Again");
    let (id, how) = g.ended();
    let log = g.gh(&["run", "view", &id, "--log"]);
    assert!(how == "success" && log.contains("from github") && !log.contains("not-a-real-token"), "{log}");
    assert_eq!(calls(), 1);
    // The run is over, and so is what it may do.
    let mut s = UnixStream::connect(d.home.join("gh.sock")).unwrap();
    s.write_all(format!("GET /repos/o/r HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token gh-local-proxy-run-{id}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
    assert!(read_message(&mut BufReader::new(s)).unwrap().0.contains("403"));
    let flow = d.state().local[0].flows[0].clone();
    assert!(flow.on && flow.login && flow.path == ".github/workflows/w.yml");
    set(r#"{"file":"w.yml","on":false}"#);
    let before = g.runs().len();
    g.push("Quiet");
    assert_eq!(g.runs().len(), before);
    assert_eq!(d.ask("POST /local/w/workflow", r#"{"file":"nope.yml","on":true}"#).0, 400);
}

/// As if it had been sent there.
fn set_upstream(d: &Daemon, repo: &str, to: &str) {
    let db = rusqlite::Connection::open(d.home.join("local.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(db.execute("UPDATE repo SET json = json_set(json, '$.upstream', ?2) WHERE name = ?1", [repo, to]).unwrap(), 1);
}

#[test]
fn a_workflow_can_be_switched_on_github() {
    let off = Arc::new(AtomicUsize::new(0));
    let (url, seen) = github({
        let off = off.clone();
        move |first, _, _| {
            let list = |state: &str| format!(r#"{{"workflows":[{{"path":".github/workflows/w.yml","state":"{state}"}}]}}"#).into_bytes();
            match first.split(' ').take(2).collect::<Vec<_>>()[..] {
                ["GET", p] if p.starts_with("/repos/me/app/actions/workflows?") => (200, String::new(), list(if off.load(Ordering::SeqCst) == 1 { "disabled_manually" } else { "active" })),
                ["PUT", "/repos/me/app/actions/workflows/w.yml/disable"] => {
                    off.store(1, Ordering::SeqCst);
                    (204, String::new(), vec![])
                }
                _ => (403, String::new(), br#"{"message":"No rights"}"#.to_vec()),
            }
        }
    });
    // Other changes wait for approval, this one is approved by the click.
    let d = Daemon::start("flowthere", &url, |s| s.hold_writes = true);
    let g = Gh::new(&d, Default::default());
    g.with_flow(true, "on: push\njobs: {a: {runs-on: x, steps: [{run: 'true'}]}}");
    let settled = || {
        let begun = Instant::now();
        loop {
            let r = d.state().local[0].clone();
            if !r.flows_asking {
                return r;
            }
            assert!(begun.elapsed() < Duration::from_secs(60), "{r:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // It is not on GitHub at first, so nobody is asked.
    assert_eq!(d.ask("POST /local/w/workflows/github", "").0, 200);
    assert_eq!(settled().flows[0].github, None);
    assert_eq!(d.ask("POST /local/w/workflow", r#"{"file":"w.yml","github":false}"#).0, 400);
    let asked = || seen.lock().unwrap().iter().filter(|(l, _)| l.contains("/actions/workflows")).count();
    assert_eq!(asked(), 0);

    set_upstream(&d, "w", "me/app");
    d.ask("POST /local/w/workflows/github", "");
    assert_eq!(settled().flows[0].github, Some(true));
    assert_eq!(d.ask("POST /local/w/workflow", r#"{"file":"w.yml","github":false}"#).0, 200);
    let r = settled();
    assert_eq!((r.flows[0].github, r.flows[0].on, r.flows_error), (Some(false), true, None));
    d.ask("POST /local/w/workflows/github", "");
    assert_eq!(settled().flows[0].github, Some(false));
    // A refusal is told, and nothing is shown that is not so.
    assert_eq!(d.ask("POST /local/w/workflow", r#"{"file":"w.yml","github":true}"#).0, 200);
    let r = settled();
    assert!(r.flows[0].github == Some(false) && r.flows_error.as_ref().is_some_and(|e| e.contains("No rights")), "{r:?}");
}

#[test]
fn branches_can_stay_here() {
    let home = std::env::temp_dir().join(format!("glp-{}-stay", std::process::id()));
    let (url, _hub) = Hub { dir: home.join("hub"), ..Default::default() }.serve();
    let d = Daemon::start("stay", &url, |s| (s.work_locally, s.throttle.write_gap_ms) = (true, 0));
    let g = Gh::new(&d, Default::default());
    let w = &g.0;
    g.gh(&["repo", "create", "app", "--public", "--source", ".", "--push"]);
    g.branch("side", "side.txt", "1");
    let there = |b: &str| {
        let out = program("git").args(["--git-dir", &home.join("hub/me/app.git").to_string_lossy(), "rev-parse", "-q", "--verify", b]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let choose = |name: &str, goes: bool| d.ask("POST /local/app/branch", &serde_json::json!({ "name": name, "goes": goes }).to_string()).0;
    let out = || d.state().local[0].outbox.clone();
    assert!(out().branches.iter().all(|b| b.goes) && out().branches.len() == 2);
    assert_eq!((choose("side", false), choose("nope", false)), (200, 400));
    assert_eq!(push_all(&d, "{}"), None);
    assert!(there("main") == w.git(&["rev-parse", "local/main"]) && there("side").is_empty());
    let o = out();
    assert!(o.count == 0 && o.branches.len() == 1 && !o.branches[0].goes, "{o:?}");

    // It goes on here, while others are sent.
    w.commit("more");
    w.git(&["push", "-q", "local", "side"]);
    w.git(&["checkout", "-q", "main"]);
    w.commit("other");
    w.git(&["push", "-q", "local", "main"]);
    assert_eq!(push_all(&d, "{}"), None);
    assert!(there("main") == w.git(&["rev-parse", "main"]) && there("side").is_empty() && out().count == 0);
    // Later it goes after all, with everything since.
    assert_eq!(choose("side", true), 200);
    assert_eq!(out().steps, ["Push side"]);
    assert_eq!(push_all(&d, "{}"), None);
    assert_eq!(there("side"), w.git(&["rev-parse", "side"]));
    assert!(out().branches.is_empty());

    // A pull request takes its branch along.
    g.branch("fix", "fix.txt", "1");
    assert_eq!(choose("fix", false), 200);
    g.gh(&["pr", "create", "-t", "Fix", "-b", "", "--base", "main"]);
    assert_eq!(out().branches.iter().map(|b| (b.goes, b.needed)).collect::<Vec<_>>(), [(true, Some(1))]);
    assert_eq!(choose("fix", false), 400);
    assert_eq!(push_all(&d, "{}"), None);
    assert_eq!(there("fix"), w.git(&["rev-parse", "fix"]));
}

#[test]
fn push_all_goes_to_origin() {
    let home = std::env::temp_dir().join(format!("glp-{}-orig", std::process::id()));
    let (url, _hub) = Hub { dir: home.join("hub"), ..Default::default() }.serve();
    let d = Daemon::start("orig", &url, |s| s.throttle.write_gap_ms = 0);
    let g = Gh::new(&d, Default::default());
    let w = &g.0;
    w.git(&["remote", "add", "origin", "git@github.com:me/theirs.git"]);
    let path = home.join("project");
    assert_eq!(d.ask("POST /adopt", &serde_json::json!({ "path": path, "name": "app" }).to_string()).0, 200);
    let target = || d.state().local[0].outbox.target.clone();
    assert_eq!(target(), "me/theirs");
    assert!(push_all(&d, r#"{"to":"me/other"}"#).unwrap().contains("origin is me/theirs"));
    assert_eq!(push_all(&d, "{}"), None);
    assert_eq!(w.at("hub/me/theirs.git", &["--git-dir=.", "rev-parse", "main"]), w.git(&["rev-parse", "main"]));
    assert_eq!(w.git(&["config", "remote.origin.url"]), "git@github.com:me/theirs.git");

    // Numbers from one repository mean something else in another.
    assert_eq!(d.ask("POST /local/app/first/on", "").0, 200);
    g.gh(&["issue", "create", "-R", "local.pc/app", "-t", "One", "-b", ""]);
    assert_eq!(push_all(&d, "{}"), None);
    w.git(&["remote", "set-url", "origin", "https://github.com/me/third.git"]);
    g.gh(&["issue", "comment", "1", "-R", "local.pc/app", "-b", "more"]);
    assert!(push_all(&d, "{}").unwrap().contains("Issues and pull requests went to me/theirs"));
}
