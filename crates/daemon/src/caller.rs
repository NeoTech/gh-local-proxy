//! Finds out which local command is calling.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Caller {
    pub command: Option<String>,
    pub folder: Option<PathBuf>,
    /// The command is about a local repository, so far as one can tell.
    pub local: bool,
}

#[cfg(windows)]
pub fn identify(stream: &uds_windows::UnixStream) -> Caller {
    use std::os::windows::io::AsRawSocket;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    use windows_sys::Win32::Networking::WinSock::WSAIoctl;
    const SIO_AF_UNIX_GETPEERPID: u32 = 0x5800_0100;

    let (mut pid, mut got) = (0u32, 0u32);
    // SAFETY: the out buffer is a u32 that lives across the call.
    let rc = unsafe {
        WSAIoctl(
            stream.as_raw_socket() as _,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&raw mut pid).cast(),
            4,
            &mut got,
            std::ptr::null_mut(),
            None,
        )
    };
    if rc != 0 || pid == 0 {
        return Caller::default();
    }
    let mut system = System::new();
    let pid = Pid::from_u32(pid);
    let what = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always).with_cwd(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, what);
    let Some(process) = system.process(pid) else { return Caller::default() };
    let args: Vec<String> = process.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let folder = process.cwd().map(Path::to_path_buf);
    let named = args.iter().any(|a| a.contains(&format!("{}/", glp_core::LOCAL_OWNER)));
    Caller {
        command: glp_core::redact::command(&args),
        local: named || folder.as_deref().is_some_and(only_local),
        folder,
    }
}

/// Whether the only GitHub addresses of the checkout are local ones.
fn only_local(dir: &Path) -> bool {
    let Some(root) = dir.ancestors().find(|d| d.join(".git").is_dir()) else { return false };
    let config = std::fs::read_to_string(root.join(".git/config")).unwrap_or_default();
    let mut urls = config.lines().filter(|l| l.trim_start().starts_with("url") && l.contains("github.com")).peekable();
    urls.peek().is_some() && urls.all(|l| l.contains(&format!("{}/", glp_core::LOCAL_OWNER)))
}

/// The checkout that `dir` is in, if it really belongs to `repo`.
/// `gh -R other/repo` runs anywhere, so the folder alone proves nothing.
pub fn checkout(dir: &Path, repo: &str) -> Option<String> {
    let root = dir.ancestors().find(|d| d.join(".git").is_dir())?;
    let config = std::fs::read_to_string(root.join(".git/config")).ok()?.to_ascii_lowercase();
    let repo = repo.to_ascii_lowercase();
    config
        .lines()
        .filter_map(|l| l.trim().strip_prefix("url"))
        .any(|l| l.trim_end().trim_end_matches(".git").ends_with(&repo))
        .then(|| root.display().to_string().trim_end_matches('\\').to_owned())
}
