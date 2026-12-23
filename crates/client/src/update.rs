//! Finds a newer release on GitHub and installs it. Everything goes through
//! gh, so it needs no other way to the internet.

use glp_core::{home_dir, route};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where the releases are.
pub const HOME: &str = env!("CARGO_PKG_REPOSITORY");

fn repo() -> &'static str {
    HOME.trim_start_matches("https://github.com/")
}

pub fn page(version: &str) -> String {
    format!("{HOME}/releases/tag/v{version}")
}

fn gh(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.args(args).stdin(Stdio::null()).current_dir(home_dir());
    cmd.env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1").env_remove("GH_REPO").env_remove("GH_DEBUG").env_remove("GH_HOST");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // no console window
    let out = cmd.output().map_err(|e| format!("Could not run gh: {e}"))?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
    }
}

/// Only plain ones such as 1.2.3, because it ends up in file names.
fn parts(version: &str) -> Option<[u32; 3]> {
    let all: Vec<u32> = version.split('.').map(|p| p.parse().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit()))).collect::<Option<_>>()?;
    all.try_into().ok()
}

fn newer(tag: &str, than: &str) -> Option<String> {
    let version = tag.trim().strip_prefix('v')?;
    (parts(version)? > parts(than)?).then(|| version.to_owned())
}

/// The newest release, if it is newer than this program.
pub fn look() -> Result<Option<String>, String> {
    let path = format!("repos/{}/releases/latest", repo());
    let tag = gh(&["api", "--hostname", "github.com", &path, "--jq", ".tag_name"])?;
    Ok(newer(&tag, env!("CARGO_PKG_VERSION")))
}

/// Whether the installer put this program here. A copy from the zip is not
/// ours to replace.
pub fn installed() -> bool {
    cfg!(windows) && std::env::current_exe().is_ok_and(|e| e.with_file_name("unins000.exe").exists())
}

fn folder() -> PathBuf {
    home_dir().join("update")
}

/// Gets the installer, and compares it with the checksum in the release.
pub fn download(version: &str) -> Result<PathBuf, String> {
    parts(version).ok_or("This is not a version.")?;
    let (dir, file) = (folder(), format!("gh-local-proxy-{version}-setup.exe"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (tag, from, to) = (format!("v{version}"), format!("github.com/{}", repo()), dir.to_string_lossy().into_owned());
    gh(&["release", "download", &tag, "--repo", &from, "--pattern", &file, "--pattern", "SHA256SUMS.txt", "--dir", &to])?;
    let read = |name: &str| std::fs::read(dir.join(name)).map_err(|e| format!("{name}: {e}"));
    check(&read(&file)?, &file, &String::from_utf8_lossy(&read("SHA256SUMS.txt")?)).inspect_err(|_| forget())?;
    Ok(dir.join(file))
}

fn check(data: &[u8], name: &str, sums: &str) -> Result<(), String> {
    let want = sums.lines().filter_map(|l| l.split_once(char::is_whitespace)).find(|(_, n)| n.trim().trim_start_matches('*') == name);
    let want = want.ok_or(format!("The release has no checksum for {name}, so it was not installed."))?.0;
    let is: String = Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect();
    if want.eq_ignore_ascii_case(&is) { Ok(()) } else { Err(format!("{name} is not what the release says it is, so it was not installed.")) }
}

fn note() -> PathBuf {
    home_dir().join("after-update.json")
}

/// Runs the installer. It ends the app and the daemon, and starts the app
/// again. So this only comes back when something went wrong.
pub fn install(setup: &Path) -> Result<(), String> {
    let gh = route::current().is_some_and(|s| s == home_dir().join("gh.sock"));
    let was = serde_json::json!({ "gh": gh, "pushes": route::git_current().is_some() });
    std::fs::write(note(), was.to_string()).map_err(|e| e.to_string())?;
    let end = Command::new(setup).args(["/SILENT", "/NORESTART", "/RELAUNCH=1"]).current_dir(home_dir()).status();
    let _ = std::fs::remove_file(note());
    match end {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("The installer did not finish ({s}).")),
        Err(e) => Err(format!("The installer did not start: {e}")),
    }
}

/// After an update: whether gh and pushes went through the proxy before.
pub fn before() -> Option<(bool, bool)> {
    let raw = std::fs::read(note()).ok()?;
    let _ = std::fs::remove_file(note());
    // The installer that started us is still there for a moment.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(20));
        forget();
    });
    let was: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    Some((was["gh"] == true, was["pushes"] == true))
}

fn forget() {
    let _ = std::fs::remove_dir_all(folder());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_versions_count() {
        assert_eq!(newer("v0.10.0\n", "0.9.9").as_deref(), Some("0.10.0"));
        for tag in ["v0.9.9", "v0.9.8", "0.10.0", "v1.0", "v1.0.0-beta", "v1.0.0/../x", "v+1.0.0", ""] {
            assert_eq!(newer(tag, "0.9.9"), None, "{tag}");
        }
    }

    #[test]
    fn a_changed_file_is_refused() {
        let sums = "00  other.exe\nba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  a.exe\n";
        assert!(check(b"abc", "a.exe", sums).is_ok());
        assert!(check(b"abd", "a.exe", sums).unwrap_err().contains("not what"));
        assert!(check(b"abc", "b.exe", sums).unwrap_err().contains("no checksum"));
    }

    /// Reads from GitHub: cargo test -p glp-client -- --ignored
    #[test]
    #[ignore]
    fn a_real_release_can_be_had() {
        assert!(look().is_ok());
        let setup = download("0.3.0").unwrap();
        assert!(std::fs::metadata(&setup).unwrap().len() > 5_000_000);
        forget();
    }
}
