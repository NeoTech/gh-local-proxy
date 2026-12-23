//! What the desktop app talks to. Loopback only, and every call needs the token
//! from `control.json`, which only this user can read.

use crate::proxy::{Body, full};
use crate::state::State;
use glp_core::{Control, Settings};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::net::TcpListener;

fn port() -> u16 {
    std::env::var("GH_LOCAL_PROXY_CONTROL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(9419)
}

pub async fn bind() -> Result<TcpListener, String> {
    let port = port();
    TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("Control port {port} is taken. Is the daemon already running? ({e})"))
}

pub fn announce(state: &State, listener: &TcpListener) -> Result<(), String> {
    let control = Control {
        port: listener.local_addr().map_err(|e| e.to_string())?.port(),
        token: state.control_token.clone(),
        pid: std::process::id(),
    };
    let text = serde_json::to_string(&control).unwrap();
    std::fs::write(state.home.join("control.json"), text).map_err(|e| e.to_string())
}

pub async fn serve(state: Arc<State>, listener: TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        let state = state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let state = state.clone();
                async move { Ok::<_, std::convert::Infallible>(route(state, req).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
        });
    }
}

fn reply(status: StatusCode, body: String) -> Response<Body> {
    let mut r = Response::new(full(body));
    *r.status_mut() = status;
    r
}

async fn route(state: Arc<State>, req: Request<Incoming>) -> Response<Body> {
    let sent = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    if sent != format!("Bearer {}", state.control_token) {
        return reply(StatusCode::UNAUTHORIZED, "Wrong token".into());
    }
    let path = req.uri().path().to_owned();
    let method = req.method().as_str().to_owned();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let ok = || reply(StatusCode::OK, "{}".into());
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["state", since]) => {
            let snapshot = state.snapshot(since.parse().unwrap_or(0));
            reply(StatusCode::OK, serde_json::to_string(&snapshot).unwrap())
        }
        ("GET", ["detail", id]) => match id.parse().ok().and_then(|id| state.log().find_detail(id)) {
            Some(d) => reply(StatusCode::OK, serde_json::to_string(&d).unwrap()),
            // Pushes can wait for longer than details are kept.
            None if let Some(w) = state.queue.lock().unwrap().all.get(&id.parse().unwrap_or(0)) => {
                let d = glp_core::Detail { request_body: w.text.clone(), ..Default::default() };
                reply(StatusCode::OK, serde_json::to_string(&d).unwrap())
            }
            None => reply(StatusCode::NOT_FOUND, "Details are no longer kept".into()),
        },
        ("POST", [what @ ("approve" | "reject"), id]) => {
            let id = id.parse().unwrap_or(0);
            let push = match *what {
                "approve" => crate::queue::send(&state, id),
                _ => crate::queue::forget(&state, id).await,
            };
            match push || state.log().decide(id, *what == "approve") {
                true => ok(),
                false => reply(StatusCode::CONFLICT, "That request is no longer waiting".into()),
            }
        }
        ("POST", ["push"]) => {
            let Ok(body) = Limited::new(req.into_body(), 4 << 20).collect().await else {
                return reply(StatusCode::BAD_REQUEST, "Unreadable".into());
            };
            match serde_json::from_slice(&body.to_bytes()) {
                Ok(push) => match crate::git::decide(state, push) {
                    Ok(text) => reply(StatusCode::OK, text),
                    Err(e) => reply(StatusCode::FORBIDDEN, e),
                },
                Err(e) => reply(StatusCode::BAD_REQUEST, e.to_string()),
            }
        }
        ("POST", ["adopt"]) => {
            let Ok(body) = Limited::new(req.into_body(), 64 << 10).collect().await else {
                return reply(StatusCode::BAD_REQUEST, "Unreadable".into());
            };
            let v: serde_json::Value = serde_json::from_slice(&body.to_bytes()).unwrap_or_default();
            match crate::local::adopt(&state, v["path"].as_str().unwrap_or(""), v["name"].as_str().unwrap_or("")).await {
                Ok(name) => reply(StatusCode::OK, name),
                Err(e) => reply(StatusCode::BAD_REQUEST, e),
            }
        }
        ("POST", ["local", name, "forget"]) => match crate::local::forget(&state, name) {
            Ok(()) => ok(),
            Err(e) => reply(StatusCode::BAD_REQUEST, e),
        },
        ("POST", ["local", name, "push-all"]) => {
            let Ok(body) = Limited::new(req.into_body(), 64 << 10).collect().await else {
                return reply(StatusCode::BAD_REQUEST, "Unreadable".into());
            };
            let how = serde_json::from_slice(&body.to_bytes()).map_err(|e| e.to_string());
            match how.and_then(|how| crate::play::start(&state, name, how)) {
                Ok(()) => {
                    crate::local::look(&state, name).await;
                    ok()
                }
                Err(e) => reply(StatusCode::BAD_REQUEST, e),
            }
        }
        ("POST", ["local", name]) => match crate::local::create(&state, name).await {
            Ok(()) => {
                state.forge().wipe(name);
                ok()
            }
            Err(e) => reply(StatusCode::BAD_REQUEST, e),
        },
        ("POST", ["local", name, "workflows", how @ ("on" | "off")]) => match crate::runs::switch(&state, name, *how == "on") {
            Ok(()) => {
                crate::local::look(&state, name).await;
                ok()
            }
            Err(e) => reply(StatusCode::BAD_REQUEST, e),
        },
        ("POST", ["local", name, "branch"]) => {
            let Ok(body) = Limited::new(req.into_body(), 64 << 10).collect().await else {
                return reply(StatusCode::BAD_REQUEST, "Unreadable".into());
            };
            let how = serde_json::from_slice(&body.to_bytes()).map_err(|e| e.to_string());
            match how.and_then(|how| crate::local::choose(&state, name, &how)) {
                Ok(()) => {
                    crate::local::look(&state, name).await;
                    ok()
                }
                Err(e) => reply(StatusCode::BAD_REQUEST, e),
            }
        }
        ("POST", ["local", name, "first", on @ ("on" | "off")]) => match crate::local::first(&state, name, *on == "on").await {
            Ok(()) => ok(),
            Err(e) => reply(StatusCode::BAD_REQUEST, e),
        },
        // What GitHub says about them comes later.
        ("POST", ["local", name, "workflows", "github"]) => match crate::there::ask(&state, name, None) {
            Ok(()) => {
                // Who asks next has to see that it goes on.
                crate::local::look(&state, name).await;
                ok()
            }
            Err(e) => reply(StatusCode::BAD_REQUEST, e),
        },
        ("POST", ["local", name, "workflow"]) => {
            let Ok(body) = Limited::new(req.into_body(), 64 << 10).collect().await else {
                return reply(StatusCode::BAD_REQUEST, "Unreadable".into());
            };
            let how = serde_json::from_slice(&body.to_bytes()).map_err(|e| e.to_string());
            match how.and_then(|how| crate::runs::change(&state, name, &how)) {
                Ok(()) => {
                    crate::local::look(&state, name).await;
                    ok()
                }
                Err(e) => reply(StatusCode::BAD_REQUEST, e),
            }
        }
        ("GET", ["run", id, job, step]) => {
            // A dash leaves the choice to us.
            let at = glp_core::Look { run: id.parse().unwrap_or(0), job: job.parse().ok(), step: step.parse().ok() };
            match crate::runs::look(&state, at) {
                Ok(r) => reply(StatusCode::OK, serde_json::to_string(&r).unwrap()),
                Err(e) => reply(StatusCode::NOT_FOUND, e.text),
            }
        }
        ("POST", ["run", id, "cancel"]) => {
            crate::runner::cancel(&state, id.parse().unwrap_or(0));
            ok()
        }
        ("POST", ["settings"]) => {
            let Ok(body) = Limited::new(req.into_body(), 64 << 10).collect().await else {
                return reply(StatusCode::BAD_REQUEST, "Unreadable".into());
            };
            let parsed = serde_json::from_slice::<Settings>(&body.to_bytes()).map_err(|e| e.to_string());
            match parsed.and_then(|s| state.change_settings(s)) {
                Ok(()) => {
                    // Git's settings hold the port.
                    crate::local::route(&state).await.map_or_else(|e| reply(StatusCode::INTERNAL_SERVER_ERROR, e), |()| ok())
                }
                Err(e) => reply(StatusCode::BAD_REQUEST, e),
            }
        }
        ("POST", ["stop"]) => {
            state.stop.notify_one();
            ok()
        }
        _ => reply(StatusCode::NOT_FOUND, "Unknown".into()),
    }
}
