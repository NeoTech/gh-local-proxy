//! Points `gh` at the proxy, and back, through gh's own configuration.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gh(args: &[&str]) -> Result<String, String> {
    run("gh", args)
}

fn git(args: &[&str]) -> Result<String, String> {
    run("git", args)
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // no console window
    }
    let out = cmd.output().map_err(|e| format!("Could not run {program}: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub fn current() -> Option<PathBuf> {
    gh(&["config", "get", "http_unix_socket"]).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

pub fn enable(socket: &Path) -> Result<(), String> {
    // Someone else's socket is not ours to replace.
    if let Some(other) = current().filter(|c| c != socket) {
        return Err(format!("gh already uses another socket: {}", other.display()));
    }
    gh(&["config", "set", "http_unix_socket", &socket.to_string_lossy()]).map(drop)
}

/// Clears the setting only when it is ours.
pub fn disable(socket: &Path) -> Result<(), String> {
    if current().as_deref() == Some(socket) {
        gh(&["config", "set", "http_unix_socket", ""])?;
    }
    Ok(())
}

/// Remote addresses whose pushes are redirected, by how they reach GitHub.
const PUSHES: &[(&str, &[&str])] = &[
    ("ssh", &["git@github.com:", "ssh://git@github.com/"]),
    ("https", &["https://github.com/"]),
];

/// Sections in git's global settings that match.
fn sections(pattern: &str) -> Vec<String> {
    let listed = git(&["config", "--global", "--name-only", "--get-regexp", pattern]);
    let mut sections: Vec<String> = listed
        .unwrap_or_default()
        .lines()
        .filter_map(|name| name.rsplit_once('.').map(|(section, _)| section.to_owned()))
        .collect();
    sections.sort();
    sections.dedup();
    sections
}

fn remove(sections: Vec<String>) -> Result<(), String> {
    sections.iter().try_for_each(|s| git(&["config", "--global", "--remove-section", s]).map(drop))
}

/// The push redirect, for any port.
fn git_sections() -> Vec<String> {
    sections(r"^(url|http)\.http://127\.0\.0\.1:[0-9]+/git/")
}

/// The port git pushes are sent to, if they are.
pub fn git_current() -> Option<u16> {
    let ours = git_sections().into_iter().find(|s| s.starts_with("url."))?;
    ours.strip_prefix("url.http://127.0.0.1:")?.split('/').next()?.parse().ok()
}

/// Redirects pushes only. Fetching and pulling stay as they are.
pub fn git_enable(port: u16, key: &str) -> Result<(), String> {
    git_disable()?;
    let base = format!("http://127.0.0.1:{port}/git/");
    let add = |name: String, value: &str| git(&["config", "--global", "--add", &name, value]).map(drop);
    let all = || {
        // The key and "no proxy" first: a redirect without them would fail.
        add(format!("http.{base}.extraHeader"), &format!("X-Proxy-Key: {key}"))?;
        add(format!("http.{base}.proxy"), "")?;
        for (way, addresses) in PUSHES {
            for address in *addresses {
                add(format!("url.{base}{way}/.pushInsteadOf"), address)?;
            }
        }
        Ok(())
    };
    all().inspect_err(|_: &String| drop(git_disable()))
}

pub fn git_disable() -> Result<(), String> {
    remove(git_sections())
}

fn local_base() -> String {
    format!("http://github.com/{}/", crate::LOCAL_OWNER)
}

/// Makes git ask us for repositories of the local owner. They keep a github.com
/// address, which is how gh recognises them, but git goes through our port for
/// it, unencrypted because it never leaves this computer.
pub fn local_enable(port: u16, key: &str) -> Result<(), String> {
    let base = local_base();
    let (proxy, header) = (format!("http://127.0.0.1:{port}"), format!("X-Proxy-Key: {key}"));
    let get = |name: &str| git(&["config", "--global", "--get", &format!("http.{base}.{name}")]).ok();
    if get("proxy").as_ref() == Some(&proxy) && get("extraHeader").as_ref() == Some(&header) {
        return Ok(());
    }
    local_disable()?;
    let add = |name: String, value: &str| git(&["config", "--global", "--add", &name, value]).map(drop);
    add(format!("http.{base}.proxy"), &proxy)?;
    add(format!("http.{base}.extraHeader"), &header)?;
    for (_, addresses) in PUSHES {
        for address in *addresses {
            // The push form too: otherwise the push redirect would win.
            for kind in ["insteadOf", "pushInsteadOf"] {
                add(format!("url.{base}.{kind}"), &format!("{address}{}/", crate::LOCAL_OWNER))?;
            }
        }
    }
    Ok(())
}

pub fn local_disable() -> Result<(), String> {
    remove(sections(&format!("^(url|http)\\.{}", local_base().replace('.', "\\."))))
}
