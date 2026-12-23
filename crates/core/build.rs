//! Notes which commit this is built from, and when.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    // While working on it, everything would be built again at each change.
    let release = std::env::var("PROFILE").is_ok_and(|p| p == "release");
    let (mut commit, mut at) = ("debug".to_owned(), 0);
    if release {
        // Someone else's repository around a copy of the source does not count.
        let ours = git(&["ls-files", "--error-unmatch", "build.rs"]).is_some();
        commit = git(&["rev-parse", "--short=7", "HEAD"]).filter(|_| ours).unwrap_or_default();
        if !commit.is_empty() && git(&["status", "--porcelain", "--untracked-files=no"]).is_none_or(|s| !s.is_empty()) {
            commit.push('+');
        }
        at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        println!("cargo::rerun-if-changed=..");
        println!("cargo::rerun-if-changed=../../Cargo.lock");
        if let Some(log) = git(&["rev-parse", "--path-format=absolute", "--git-path", "logs/HEAD"]).filter(|_| ours) {
            println!("cargo::rerun-if-changed={log}");
        }
    } else {
        println!("cargo::rerun-if-changed=build.rs");
    }
    println!("cargo::rustc-env=GLP_COMMIT={commit}");
    println!("cargo::rustc-env=GLP_BUILT={at}");
    println!("cargo::rustc-env=GLP_VERSION={}", if commit.is_empty() { version } else { format!("{version} ({commit})") });
}
