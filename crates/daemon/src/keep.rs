//! Keeps the daemon going. `start` begins a keeper that belongs to nobody, so
//! that closing the terminal or the program it was started from does not end
//! it, and the keeper starts the daemon again when it ends unexpectedly.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// No console window.
#[cfg(windows)]
const HIDDEN: u32 = 0x0800_0000;

fn myself(args: &[&str]) -> Result<Command, String> {
    let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, HIDDEN);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    Ok(cmd)
}

/// Waits until a daemon has written down where it listens. False if the
/// process ended before that.
fn ready(home: &Path, before: &Option<Vec<u8>>, child: &mut Child) -> bool {
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(30) {
        let now = std::fs::read(home.join("control.json")).ok().filter(|c| !c.is_empty());
        if now.is_some() && now != *before {
            return true;
        }
        if !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Starts a keeper and goes. With us gone, nobody finds it among the programs
/// that the terminal or app started.
pub fn start() -> Result<(), String> {
    let home = glp_core::home_dir();
    let before = std::fs::read(home.join("control.json")).ok();
    let mut cmd = myself(&["keep"])?;
    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        // Out of the job of who started us, if that lets anyone go.
        const BREAKAWAY: u32 = 0x0100_0000;
        cmd.creation_flags(HIDDEN | BREAKAWAY).spawn().or_else(|_| cmd.creation_flags(HIDDEN).spawn())
    };
    #[cfg(not(windows))]
    let child = cmd.spawn();
    let mut child = child.map_err(|e| e.to_string())?;
    if ready(&home, &before, &mut child) { Ok(()) } else { Err("The daemon stopped at once.".into()) }
}

/// Runs the daemon until it is told to stop.
pub fn keep() -> Result<(), String> {
    let home = glp_core::home_dir();
    let mut falls: Vec<Instant> = Vec::new();
    loop {
        let before = std::fs::read(home.join("control.json")).ok();
        let mut child = myself(&[])?.spawn().map_err(|e| e.to_string())?;
        let up = ready(&home, &before, &mut child);
        let end = child.wait().map_err(|e| e.to_string())?;
        if end.success() {
            return Ok(());
        }
        if !up && falls.is_empty() {
            // It never ran, so there is nothing to bring back.
            return Err("The daemon stopped at once.".into());
        }
        falls.retain(|t| t.elapsed() < Duration::from_secs(600));
        falls.push(Instant::now());
        if falls.len() > 5 {
            // Better without us than with gh and git calling at a closed door.
            let _ = crate::unroute(&home.join("gh.sock"));
            let _ = std::fs::remove_file(home.join("control.json"));
            return Err("The daemon keeps stopping.".into());
        }
        std::thread::sleep(Duration::from_millis(300 * (falls.len() as u64 - 1)));
    }
}
