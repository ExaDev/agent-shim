//! Windows process liveness (`OpenProcess` + `GetExitCodeProcess`) and
//! detached process spawning flags (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`).

/// Win32 `STILL_ACTIVE` status value returned by `GetExitCodeProcess` while a
/// process has not yet terminated.
pub const WIN_STILL_ACTIVE: u32 = 259;

/// Creation flags passed to `CreateProcessW` to detach a background daemon cleanly
/// from the caller's console (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`).
pub const WIN_DETACHED_CREATION_FLAGS: u32 = 0x0000_0008 | 0x0000_0200;

/// Return `true` when `GetExitCodeProcess` reported `STILL_ACTIVE` (`259`).
pub fn is_exit_code_still_active(exit_code: u32) -> bool {
    exit_code == WIN_STILL_ACTIVE
}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, GetExitCodeProcess, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::is_exit_code_still_active;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an open Win32 process handle owned by this guard.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Check whether Windows process `pid` exists and is still active.
    pub fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is safe for any `pid`.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let guard = OwnedHandle(handle);
        let mut exit_code: u32 = 0;
        // SAFETY: `guard.0` is a valid non-null process handle and `exit_code` is stack-allocated.
        let ok = unsafe { GetExitCodeProcess(guard.0, &mut exit_code) };
        ok != 0 && is_exit_code_still_active(exit_code)
    }

    /// The process that started `pid`, or `None` when the process table does not list it. The starter may have ended since, and its number may name another process.
    pub fn parent_pid(pid: u32) -> Option<u32> {
        // SAFETY: a snapshot of the process table takes no pointers, and the process number is ignored for it.
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let snapshot = OwnedHandle(handle);
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).ok()?,
            ..Default::default()
        };
        // SAFETY: `snapshot.0` is an open snapshot and `entry` is a live structure whose size is set.
        let mut listed = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while listed != 0 {
            if entry.th32ProcessID == pid {
                return Some(entry.th32ParentProcessID);
            }
            // SAFETY: as for the first entry.
            listed = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        None
    }

    /// Return the subset of `pids` that are currently active, deduplicated in
    /// input order.
    pub fn running_among(pids: &[u32]) -> Vec<u32> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for &pid in pids {
            if pid != 0 && seen.insert(pid) && is_pid_alive(pid) {
                out.push(pid);
            }
        }
        out
    }

    /// Options for [`spawn_detached`].
    pub struct SpawnDetachedSpec<'a> {
        /// Executable program path or name.
        pub program: &'a OsStr,
        /// Command-line arguments passed to the child process.
        pub args: &'a [&'a OsStr],
        /// Optional working directory override.
        pub cwd: Option<&'a Path>,
        /// Clear inherited environment variables when true.
        pub env_clear: bool,
        /// Environment variables set on the child process.
        pub envs: &'a [(&'a OsStr, &'a OsStr)],
        /// Standard input redirection.
        pub stdin: Stdio,
        /// Standard output redirection.
        pub stdout: Stdio,
        /// Standard error redirection.
        pub stderr: Stdio,
    }

    /// Spawn a detached background child process using
    /// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`.
    pub fn spawn_detached(spec: SpawnDetachedSpec<'_>) -> io::Result<Child> {
        let mut cmd = Command::new(spec.program);
        cmd.args(spec.args);
        if let Some(dir) = spec.cwd {
            cmd.current_dir(dir);
        }
        if spec.env_clear {
            cmd.env_clear();
        }
        for (k, v) in spec.envs {
            cmd.env(k, v);
        }
        cmd.stdin(spec.stdin)
            .stdout(spec.stdout)
            .stderr(spec.stderr);
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        cmd.spawn()
    }
}

#[cfg(windows)]
pub use imp::{SpawnDetachedSpec, is_pid_alive, parent_pid, running_among, spawn_detached};

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_child_names_this_process_as_its_parent() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("cmd starts");
        let parent = parent_pid(child.id());
        drop(child.stdin.take());
        child.wait().expect("cmd ends");
        assert_eq!(parent, Some(std::process::id()));
        assert_eq!(parent_pid(u32::MAX), None);
    }

    #[test]
    fn exit_code_and_creation_flags_match_win32_constants() {
        assert!(is_exit_code_still_active(259));
        assert!(!is_exit_code_still_active(0));
        assert!(!is_exit_code_still_active(1));
        assert_eq!(WIN_DETACHED_CREATION_FLAGS, 0x0208);
    }
}
