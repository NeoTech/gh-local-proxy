//! Types and rules shared by the daemon and the desktop app.
//! Nothing in here does network or window work, so all of it can be unit-tested.

pub mod classify;
pub mod redact;
pub mod route;
pub mod throttle;
pub mod types;

pub use types::*;

use std::path::PathBuf;

/// Folder for settings, the log database, the socket and the local certificate.
/// `GH_LOCAL_PROXY_HOME` overrides it, which the tests use.
pub fn home_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("GH_LOCAL_PROXY_HOME") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default();
    base.join(".gh-local-proxy")
}

pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
