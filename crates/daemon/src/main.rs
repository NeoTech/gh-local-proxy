//! The proxy daemon. `gh` talks to it over a local socket, other machines over
//! TCP, and the desktop app over a control port on loopback.

mod api;
mod batch;
mod caller;
mod control;
mod expr;
mod flow;
mod forge;
mod git;
mod gql;
mod hook;
mod journal;
mod keep;
mod listen;
mod local;
mod play;
mod proxy;
mod queue;
mod runner;
mod runs;
mod state;
mod store;
mod there;
mod tls;
mod tree;
mod zip;

use state::State;
use std::sync::Arc;

const HELP: &str = "gh-proxyd            run the daemon in this terminal
gh-proxyd start      run it in the background, and again if it ever crashes
gh-proxyd route      send gh on this computer through the proxy
gh-proxyd route-git  send git pushes on this computer through the proxy
gh-proxyd unroute    let gh and git talk to GitHub directly again";

fn main() {
    let home = glp_core::home_dir();
    let socket = home.join("gh.sock");
    let result = match std::env::args().nth(1).as_deref() {
        None => run(),
        Some("route") => glp_core::route::enable(&socket),
        Some("route-git") => route_git(&home),
        Some("unroute") => unroute(&socket).and(glp_core::route::local_disable()),
        Some("start") => keep::start(),
        Some("keep") => keep::keep(),
        // Started by git when a push arrives.
        Some("hook") => hook::run(),
        _ => {
            println!("{HELP}");
            Ok(())
        }
    };
    if let Err(e) = result {
        eprintln!("gh-proxyd: {e}");
        std::process::exit(1);
    }
}

fn unroute(socket: &std::path::Path) -> Result<(), String> {
    glp_core::route::disable(socket).and(glp_core::route::git_disable())
}

/// Such as systemd asks a service to stop.
async fn terminated() {
    #[cfg(unix)]
    if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        s.recv().await;
        return;
    }
    std::future::pending().await
}

fn route_git(home: &std::path::Path) -> Result<(), String> {
    let raw = std::fs::read(home.join("settings.json")).map_err(|_| "Start the daemon once first.")?;
    let settings: glp_core::Settings = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    glp_core::route::git_enable(settings.port, &settings.git_key)
}

fn run() -> Result<(), String> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let result = rt.block_on(async {
        // Taking the control port first makes a second daemon stop here,
        // before it can touch the running one's socket.
        let home = glp_core::home_dir();
        std::fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
        // It has keys and the contents of pushes in it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", home.display()))?;
        }
        let control = control::bind().await?;
        let state = Arc::new(State::open(home)?);
        runs::clean_up(&state);
        local::open(&state).await?;
        // Not before the repositories are known: an early answer would lack them.
        control::announce(&state, &control)?;
        tokio::spawn(control::serve(state.clone(), control));
        tokio::spawn(local::keep_watching(state.clone()));
        queue::recover(&state).await;
        listen::socket(state.clone())?;
        tokio::spawn(listen::tcp(state.clone()));
        println!("gh-proxyd {} is running. Socket: {}", env!("CARGO_PKG_VERSION"), state.socket.display());
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminated() => {}
            _ = state.stop.notified() => {}
        }
        // Without this gh would keep dialing a socket nobody answers.
        if let Err(e) = glp_core::route::disable(&state.socket) {
            eprintln!("Could not restore gh's settings: {e}");
        }
        if let Err(e) = glp_core::route::git_disable() {
            eprintln!("Could not restore git's settings: {e}");
        }
        let _ = std::fs::remove_file(&state.socket);
        let _ = std::fs::remove_file(state.home.join("control.json"));
        state.store.flush();
        Ok(())
    });
    // Socket threads block on reads; do not wait for them.
    rt.shutdown_background();
    result
}
