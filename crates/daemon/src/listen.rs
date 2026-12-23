use crate::caller::{self, Caller};
use crate::proxy::{self, Body, Origin};
use crate::state::State;
use crate::tls::OPENED;
use base64::Engine;
use glp_core::{Exchange, Phase, Served, now};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};

async fn http<S>(state: Arc<State>, io: S, origin: Origin)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req| proxy::handle(state.clone(), origin.clone(), req));
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .serve_connection(TokioIo::new(io), service)
        .await;
}

/// The local socket. Windows has no async support for these, so two threads per
/// connection carry the bytes to an in-memory pipe.
#[cfg(windows)]
pub fn socket(state: Arc<State>) -> Result<(), String> {
    use std::io::copy;
    use tokio_util::io::SyncIoBridge;

    let _ = std::fs::remove_file(&state.socket);
    let listener = uds_windows::UnixListener::bind(&state.socket)
        .map_err(|e| format!("Could not open {}: {e}", state.socket.display()))?;
    let rt = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let (state, rt) = (state.clone(), rt.clone());
            std::thread::spawn(move || {
                let origin = Origin { host: None, client: None, caller: caller::identify(&stream) };
                let Ok(mut reader) = stream.try_clone() else { return };
                let mut writer = stream;
                let (ours, theirs) = tokio::io::duplex(64 << 10);
                let _guard = rt.enter();
                rt.spawn(http(state, theirs, origin));
                let (from_proxy, to_proxy) = tokio::io::split(ours);
                let mut from_proxy = SyncIoBridge::new_with_handle(from_proxy, rt.clone());
                let mut to_proxy = SyncIoBridge::new_with_handle(to_proxy, rt.clone());
                std::thread::spawn(move || {
                    let _ = copy(&mut reader, &mut to_proxy);
                    // Tells the proxy that the client is gone.
                    let _ = to_proxy.shutdown();
                });
                let _ = copy(&mut from_proxy, &mut writer);
                let _ = writer.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    Ok(())
}

/// The local socket. Only this user may use it.
#[cfg(unix)]
pub fn socket(state: Arc<State>) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let _ = std::fs::remove_file(&state.socket);
    let failed = |e: std::io::Error| format!("Could not open {}: {e}", state.socket.display());
    let listener = tokio::net::UnixListener::bind(&state.socket).map_err(failed)?;
    std::fs::set_permissions(&state.socket, std::fs::Permissions::from_mode(0o600)).map_err(failed)?;
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let state = state.clone();
                    tokio::spawn(async move {
                        let origin = Origin { host: None, client: None, caller: caller::identify(&stream) };
                        http(state, stream, origin).await;
                    });
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            }
        }
    });
    Ok(())
}

/// The network port. Follows the settings: a changed port or LAN switch rebinds.
pub async fn tcp(state: Arc<State>) {
    let mut settings = state.settings.subscribe();
    loop {
        let (port, lan) = {
            let s = settings.borrow_and_update();
            (s.port, s.lan)
        };
        let ip = if lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
        let addr = SocketAddr::new(IpAddr::V4(ip), port);
        let listener = TcpListener::bind(addr).await;
        {
            let mut log = state.log();
            log.listening = addr.to_string();
            log.listen_error = listener.as_ref().err().map(|e| format!("Port {port}: {e}"));
        }
        let accept = async {
            let Ok(listener) = &listener else { return std::future::pending().await };
            loop {
                match listener.accept().await {
                    Ok((stream, peer)) => drop(tokio::spawn(front(state.clone(), stream, peer))),
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                }
            }
        };
        let changed = async {
            while settings.changed().await.is_ok() {
                let s = settings.borrow_and_update();
                if (s.port, s.lan) != (port, lan) {
                    return;
                }
            }
            std::future::pending().await
        };
        tokio::select! { () = accept => {}, () = changed => {} }
    }
}

async fn front(state: Arc<State>, stream: TcpStream, peer: SocketAddr) {
    let service = service_fn(move |req| connect(state.clone(), peer.ip().to_canonical(), req));
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(std::time::Duration::from_secs(20))
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

pub fn refuse(status: StatusCode, text: &str) -> Response<Body> {
    let mut r = Response::new(proxy::full(format!("{text}\n")));
    *r.status_mut() = status;
    if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        let value = header::HeaderValue::from_static("Basic realm=\"gh-local-proxy\"");
        r.headers_mut().insert(header::PROXY_AUTHENTICATE, value);
    }
    r
}

fn credentials(req: &Request<Incoming>) -> Option<(String, String)> {
    let raw = req.headers().get(header::PROXY_AUTHORIZATION)?.to_str().ok()?;
    let text = base64::engine::general_purpose::STANDARD.decode(raw.strip_prefix("Basic ")?).ok()?;
    let (name, key) = std::str::from_utf8(&text).ok()?.split_once(':')?;
    Some((name.to_owned(), key.to_owned()))
}

pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// GitHub and the storage it hands out links to. Not an open proxy.
fn allowed(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    ["github.com", "githubusercontent.com", "githubassets.com", "ghcr.io"]
        .iter()
        .any(|d| host == *d || host.strip_suffix(d).is_some_and(|h| h.ends_with('.')))
        || (host.starts_with("productionresultssa") && host.ends_with(".blob.core.windows.net"))
}

async fn connect(state: Arc<State>, peer: IpAddr, req: Request<Incoming>) -> Result<Response<Body>, hyper::Error> {
    // Pushes go out with this user's own GitHub login, so only from here.
    if peer.is_loopback() && req.uri().path().starts_with("/git/") {
        return Ok(crate::git::handle(state, req).await);
    }
    // Git asks for a local repository as if we were a proxy for github.com.
    let github = req.method() != Method::CONNECT && req.uri().host() == Some("github.com");
    if peer.is_loopback() && github && crate::local::is_path(req.uri().path()) {
        return Ok(crate::git::handle(state, req).await);
    }
    let login = credentials(&req);
    if !peer.is_loopback() {
        let key = state.settings.borrow().access_key.clone();
        if !login.as_ref().is_some_and(|(_, k)| same(k, &key)) {
            return Ok(refuse(StatusCode::PROXY_AUTHENTICATION_REQUIRED, "Wrong or missing access key."));
        }
    }
    if req.method() != Method::CONNECT {
        return Ok(refuse(StatusCode::BAD_REQUEST, "This is a proxy for GitHub. Set it as HTTPS_PROXY."));
    }
    let target = req.uri().authority().cloned();
    let Some(target) = target.filter(|t| t.port_u16() == Some(443) && allowed(t.host())) else {
        return Ok(refuse(StatusCode::FORBIDDEN, "This proxy only reaches GitHub."));
    };
    let host = target.host().to_ascii_lowercase();
    let name = login.map(|(n, _)| n).filter(|n| !n.is_empty());
    let client = match name {
        Some(n) => format!("{} ({peer})", n.chars().filter(|c| !c.is_control()).take(40).collect::<String>()),
        None => peer.to_string(),
    };
    tokio::spawn(async move {
        let Ok(up) = hyper::upgrade::on(req).await else { return };
        let mut io = TokioIo::new(up);
        if !OPENED.contains(&host.as_str()) {
            return tunnel(state, host, client, &mut io).await;
        }
        let acceptor = tokio_rustls::TlsAcceptor::from(state.authority.config.clone());
        match acceptor.accept(io).await {
            Ok(tls) => {
                let origin = Origin { host: Some(host), client: Some(client), caller: Caller::default() };
                http(state, tls, origin).await;
            }
            Err(e) => {
                let mut x = blank(host, client);
                x.phase = Phase::Failed;
                x.error = Some(format!("No secure connection. Does this machine trust the proxy's certificate? ({e})"));
                let mut log = state.log();
                let id = log.add(x);
                if let Some(x) = log.update(id, |_| {}) {
                    state.store.save(x);
                }
            }
        }
    });
    Ok(Response::new(proxy::full("")))
}

pub fn blank(host: String, client: String) -> Exchange {
    Exchange {
        id: 0,
        rev: 0,
        started: now(),
        method: "CONNECT".into(),
        host,
        path: String::new(),
        operation: None,
        write: false,
        resource: "none".into(),
        repo: None,
        client,
        command: None,
        folder: None,
        account: String::new(),
        phase: Phase::Tunnel,
        served: Served::GitHub,
        batch: 0,
        steps: Vec::new(),
        status: None,
        wait_ms: 0,
        wait_reason: None,
        total_ms: 0,
        bytes_up: 0,
        bytes_down: 0,
        error: None,
    }
}

async fn tunnel<S: AsyncRead + AsyncWrite + Unpin>(state: Arc<State>, host: String, client: String, io: &mut S) {
    let id = state.log().add(blank(host.clone(), client));
    let begun = std::time::Instant::now();
    let result = async {
        let mut server = TcpStream::connect((host.as_str(), 443)).await?;
        tokio::io::copy_bidirectional(io, &mut server).await
    }
    .await;
    let mut log = state.log();
    let done = log.update(id, |x| {
        x.total_ms = begun.elapsed().as_millis() as u64;
        match result {
            Ok((up, down)) => (x.bytes_up, x.bytes_down) = (up, down),
            Err(e) => x.error = Some(e.to_string()),
        }
    });
    if let Some(x) = done {
        log.stats.bytes_down += x.bytes_down;
        state.store.save(x);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_github_is_reachable() {
        for ok in ["api.github.com", "github.com", "GitHub.com", "objects.githubusercontent.com"] {
            assert!(super::allowed(ok), "{ok}");
        }
        for no in ["evilgithub.com", "github.com.evil.net", "example.com", "x.blob.core.windows.net", "127.0.0.1"] {
            assert!(!super::allowed(no), "{no}");
        }
    }
}
