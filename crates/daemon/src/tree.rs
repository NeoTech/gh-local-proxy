//! Keeps hold of everything a job starts, so that nothing stays behind.

#[cfg(windows)]
pub struct Tree(isize);

#[cfg(windows)]
impl Tree {
    /// Windows ends the processes when the last handle goes, also if the
    /// daemon itself is ended.
    pub fn new() -> Result<Self, String> {
        use windows_sys::Win32::System::JobObjects::*;
        // SAFETY: plain calls with a zeroed struct of the size we pass on.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = size_of_val(&limits) as u32;
            if SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size) == 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            Ok(Self(job as isize))
        }
    }

    pub fn add(&self, child: &tokio::process::Child) {
        if let Some(h) = child.raw_handle() {
            // SAFETY: both handles are open for as long as we borrow them.
            unsafe { windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(self.0 as _, h as _) };
        }
    }

    pub fn kill(&self) {
        // SAFETY: the handle is ours.
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0 as _, 1) };
    }
}

#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        self.kill();
        // SAFETY: the handle is ours and not used again.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0 as _) };
    }
}

/// Elsewhere every step is a process group of its own.
#[cfg(not(windows))]
pub struct Tree(std::sync::Mutex<Vec<u32>>);

#[cfg(not(windows))]
impl Tree {
    pub fn new() -> Result<Self, String> {
        Ok(Self(Default::default()))
    }

    pub fn add(&self, child: &tokio::process::Child) {
        self.0.lock().unwrap().extend(child.id());
    }

    pub fn kill(&self) {
        for id in self.0.lock().unwrap().drain(..) {
            let _ = std::process::Command::new("kill").args(["-9", "--", &format!("-{id}")]).output();
        }
    }
}

#[cfg(not(windows))]
impl Drop for Tree {
    fn drop(&mut self) {
        self.kill();
    }
}
