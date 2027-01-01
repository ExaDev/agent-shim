//! Unix process inspection, signaling, zombie-aware liveness, and detached spawning.

#[cfg(all(unix, any(test, not(target_os = "linux"))))]
use std::collections::BTreeSet;
use std::collections::{BTreeMap, HashSet};
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
#[cfg(unix)]
use std::time::Duration;
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
use std::time::Instant;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[cfg(unix)]
use rustix::process::{
    Pid, Signal, getpgid, getppid, getsid, kill_process, kill_process_group, setpgid, setsid,
    test_kill_process,
};

/// POSIX signals used across frontdoor, supervision, and launcher lifecycles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsSignal {
    /// `SIGTERM` (graceful shutdown).
    Term,
    /// `SIGKILL` (forceful termination).
    Kill,
    /// `SIGINT` (interrupt).
    Int,
    /// `SIGHUP` (hangup).
    Hup,
    /// `SIGUSR1` (user-defined 1).
    Usr1,
    /// `SIGUSR2` (frontdoor handover).
    Usr2,
    /// `SIGWINCH` (terminal window resize).
    Winch,
}

#[cfg(unix)]
impl From<OsSignal> for Signal {
    fn from(sig: OsSignal) -> Self {
        match sig {
            OsSignal::Term => Self::TERM,
            OsSignal::Kill => Self::KILL,
            OsSignal::Int => Self::INT,
            OsSignal::Hup => Self::HUP,
            OsSignal::Usr1 => Self::USR1,
            OsSignal::Usr2 => Self::USR2,
            OsSignal::Winch => Self::WINCH,
        }
    }
}

/// Process summary entry produced when walking the parent process chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessAncestor {
    /// Process identifier.
    pub pid: u32,
    /// Parent process identifier (`0` if unavailable or root).
    pub ppid: u32,
    /// Short executable command name if available.
    pub comm: String,
    /// Command-line arguments if readable.
    pub cmdline: Vec<String>,
}

/// Parse `(comm, state, ppid)` from a Linux `/proc/<pid>/stat` line.
///
/// The process name inside `(...)` may contain spaces or `)` characters, so we
/// anchor on the *last* `)` before reading `<state>` and `<ppid>`.
pub fn parse_proc_stat_info(stat_line: &str) -> Option<(String, char, u32)> {
    let open = stat_line.find('(')?;
    let close = stat_line.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = stat_line[open + 1..close].to_string();
    let rest = stat_line[close + 1..].trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    Some((comm, state, ppid))
}

/// Return `true` if a Linux `/proc/<pid>/stat` line describes a zombie (`Z`)
/// or dead (`X`) process.
pub fn is_proc_stat_zombie(stat_line: &str) -> bool {
    matches!(parse_proc_stat_info(stat_line), Some((_, 'Z' | 'X', _)))
}

/// Parse `/proc/<pid>/cmdline` NUL-separated bytes into arguments.
pub fn parse_proc_cmdline(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(|&b| b == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Parse `ps -o pid=,stat=` lines and return PIDs in zombie (`Z`) state.
pub fn parse_ps_zombies(output: &str) -> HashSet<u32> {
    let mut zombies = HashSet::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Some(stat) = parts.next() else {
            continue;
        };
        if let Ok(pid) = pid_str.parse::<u32>()
            && stat.starts_with('Z')
        {
            zombies.insert(pid);
        }
    }
    zombies
}

/// Parse `/proc/net/tcp` or `/proc/net/tcp6` contents for a loopback
/// `ESTABLISHED` socket matching `client_port -> server_port` and return its
/// kernel socket inode.
pub fn parse_proc_net_tcp_inode(
    proc_tcp: &str,
    client_port: u16,
    server_port: u16,
    is_v6: bool,
) -> Option<u64> {
    for line in proc_tcp.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        // State 01 = TCP_ESTABLISHED.
        if cols[3] != "01" {
            continue;
        }
        let Some((local_ip, local_p)) = split_proc_addr_port(cols[1]) else {
            continue;
        };
        let Some((rem_ip, rem_p)) = split_proc_addr_port(cols[2]) else {
            continue;
        };
        if local_p != client_port || rem_p != server_port {
            continue;
        }
        if !is_proc_loopback(local_ip, is_v6) || !is_proc_loopback(rem_ip, is_v6) {
            continue;
        }
        if let Ok(inode) = cols[9].parse::<u64>()
            && inode > 0
        {
            return Some(inode);
        }
    }
    None
}

fn split_proc_addr_port(field: &str) -> Option<(&str, u16)> {
    let (ip, port_hex) = field.rsplit_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    Some((ip, port))
}

fn is_proc_loopback(hex_ip: &str, is_v6: bool) -> bool {
    if !is_v6 {
        let Ok(word) = u32::from_str_radix(hex_ip, 16) else {
            return false;
        };
        #[cfg(target_endian = "little")]
        {
            word.to_le_bytes()[0] == 127
        }
        #[cfg(target_endian = "big")]
        {
            word.to_be_bytes()[0] == 127
        }
    } else {
        if hex_ip.len() != 32 {
            return false;
        }
        #[cfg(target_endian = "little")]
        {
            // ::1 in Linux /proc/net/tcp6 (4 x u32 little-endian formatted words)
            hex_ip.eq_ignore_ascii_case("00000000000000000000000001000000")
                || hex_ip[..24].eq_ignore_ascii_case("0000000000000000FFFF0000")
                    && is_proc_loopback(&hex_ip[24..], false)
        }
        #[cfg(target_endian = "big")]
        {
            hex_ip.eq_ignore_ascii_case("00000000000000000000000000000001")
                || hex_ip[..24].eq_ignore_ascii_case("00000000000000000000FFFF")
                    && is_proc_loopback(&hex_ip[24..], false)
        }
    }
}

/// Parse `lsof -F p` output and return the first positive PID found.
pub fn parse_lsof_pids(output: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix('p')
            && let Ok(pid) = rest.trim().parse::<u32>()
            && pid > 0
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
    }
    pids
}

/// Return the current process ID.
#[cfg(unix)]
pub fn current_pid() -> u32 {
    std::process::id()
}

/// Convert a `u32` pid to `rustix::process::Pid` if valid (`1..=i32::MAX`).
#[cfg(unix)]
fn to_rustix_pid(pid: u32) -> Option<Pid> {
    let raw = i32::try_from(pid).ok()?;
    if raw <= 0 {
        return None;
    }
    Pid::from_raw(raw)
}

/// Check if a process ID is currently alive and not a zombie.
///
/// Mirrors Node signal `0` liveness combined with `/proc/<pid>/stat`
/// zombie filtering on Linux.
#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    let Some(rpid) = to_rustix_pid(pid) else {
        return false;
    };
    let signaled = match test_kill_process(rpid) {
        Ok(()) => true,
        Err(err) => err == rustix::io::Errno::PERM,
    };
    if !signaled {
        return false;
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && is_proc_stat_zombie(&stat)
    {
        return false;
    }
    true
}

/// Whether `pid` is alive and has not exited: [`is_pid_alive`], and off Linux, which has no `/proc` to say so, one `ps` asking whether it is a zombie still waiting to be reaped.
#[cfg(unix)]
pub fn is_running(pid: u32) -> bool {
    let alive = is_pid_alive(pid);
    #[cfg(not(target_os = "linux"))]
    let alive = alive && !read_zombies(&[pid]).contains(&pid);
    alive
}

/// The shortest pause between one process-table read ending and the next starting. Each `ps` scans the device directory, so reads that follow each other without a pause, which a steady stream of callers makes, cost a host more system time than the checks they serve: the zombie check is advisory, and a process that has exited but was not waited for counts as running only until the next read.
#[cfg(unix)]
pub const PROCESS_STATE_READ_MIN_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(all(unix, not(target_os = "linux")))]
static PROCESS_STATES: SharedRead = SharedRead::new(PROCESS_STATE_READ_MIN_INTERVAL);

/// One `ps` over `pids`, giving those that are zombies; none when it cannot be run or fails.
#[cfg(all(unix, not(target_os = "linux")))]
fn read_zombies(pids: &[u32]) -> HashSet<u32> {
    let pid_list = pids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    Command::new("ps")
        .args(["-p", &pid_list, "-o", "pid=,stat="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| parse_ps_zombies(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_default()
}

/// The callers one read answers, and what it read.
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
#[derive(Default)]
struct SharedBatch {
    pids: Mutex<BTreeSet<u32>>,
    answer: OnceLock<HashSet<u32>>,
}

#[cfg(all(unix, any(test, not(target_os = "linux"))))]
struct SharedState {
    collecting: Option<Arc<SharedBatch>>,
    reading: bool,
    finished: Option<Instant>,
}

/// A read of the process table shared by every caller that is waiting when it starts: at most one runs at a time, the next never starts within `interval` of the last one ending (measured from the end because a caller preempted between being chosen to read and reading would start later than any time noted beforehand, bringing the following read too close), and a caller always gets one that began after it asked. A caller blocks until then, so an asynchronous one asks from a thread that may block.
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
struct SharedRead {
    interval: Duration,
    state: Mutex<SharedState>,
    changed: Condvar,
}

#[cfg(all(unix, any(test, not(target_os = "linux"))))]
impl SharedRead {
    const fn new(interval: Duration) -> Self {
        Self {
            interval,
            state: Mutex::new(SharedState {
                collecting: None,
                reading: false,
                finished: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn read(&self, pids: &[u32], read: &dyn Fn(&[u32]) -> HashSet<u32>) -> HashSet<u32> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let batch = Arc::clone(state.collecting.get_or_insert_default());
        batch
            .pids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(pids);
        loop {
            if let Some(answer) = batch.answer.get() {
                return answer.clone();
            }
            if state.reading {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let wait = state.finished.map_or(Duration::ZERO, |at| {
                self.interval.saturating_sub(at.elapsed())
            });
            if wait.is_zero() {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        // This caller's batch is the one collecting: a batch stops collecting only when one of its own callers starts its read.
        state.collecting = None;
        state.reading = true;
        drop(state);
        let asked: Vec<u32> = batch
            .pids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        let answer = batch.answer.get_or_init(|| read(&asked)).clone();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.reading = false;
        state.finished = Some(Instant::now());
        drop(state);
        self.changed.notify_all();
        answer
    }
}

/// Return the subset of `pids` that are currently live, deduplicated in input
/// order and excluding zombie processes.
///
/// Off Linux the zombie check reads the process table, so a call can block for up to [`PROCESS_STATE_READ_MIN_INTERVAL`] after the last read ended.
#[cfg(unix)]
pub fn running_among(pids: &[u32]) -> Vec<u32> {
    let mut seen = HashSet::new();
/// The session `pid` is in, named by its leader's process id.
///
/// # Errors
///
/// Returns the OS error when the process does not exist or cannot be asked about.
#[cfg(unix)]
pub fn session_of(pid: u32) -> io::Result<u32> {
    let target = to_rustix_pid(pid).ok_or(io::ErrorKind::InvalidInput)?;
    Ok(getsid(Some(target))?.as_raw_nonzero().get().unsigned_abs())
}

/// Puts this process in a session of its own, so that no terminal is its own. A daemon that kept its launcher's terminal would be stopped, with every session it serves, the first time a child of it read from there.
///
/// # Errors
///
/// Returns the OS error when the process leads a group and its parent, whose group it has to join first, is gone.
#[cfg(unix)]
pub fn lead_own_session() -> io::Result<()> {
    let own = rustix::process::getpid();
    if getsid(None)? == own {
        return Ok(());
    }
    // The leader of a process group may not start a session.
    if getpgid(None)? == own {
        setpgid(None, Some(getpgid(getppid())?))?;
    }
    setsid()?;
    Ok(())
}

    let mut alive = Vec::new();
    for &pid in pids {
        if pid == 0 || !seen.insert(pid) {
            continue;
        }
        if is_pid_alive(pid) {
            alive.push(pid);
        }
    }
    #[cfg(not(target_os = "linux"))]
    if !alive.is_empty() {
        let zombies = PROCESS_STATES.read(&alive, &read_zombies);
        alive.retain(|pid| !zombies.contains(pid));
    }
    alive
}

/// Send a POSIX signal to a specific process ID.
#[cfg(unix)]
pub fn send_signal(pid: u32, signal: OsSignal) -> io::Result<()> {
    let rpid = to_rustix_pid(pid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    kill_process(rpid, signal.into()).map_err(io::Error::from)
}

/// Send a POSIX signal to all processes in a process group (`-pgid`).
#[cfg(unix)]
pub fn signal_process_group(pgid: u32, signal: OsSignal) -> io::Result<()> {
    let rpid = to_rustix_pid(pgid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid pgid"))?;
    kill_process_group(rpid, signal.into()).map_err(io::Error::from)
}

/// Send `SIGTERM` to `pid`.
#[cfg(unix)]
pub fn terminate_pid(pid: u32) -> io::Result<()> {
    send_signal(pid, OsSignal::Term)
}

/// Send `SIGKILL` to `pid`.
#[cfg(unix)]
pub fn force_kill_pid(pid: u32) -> io::Result<()> {
    send_signal(pid, OsSignal::Kill)
}

/// Send `SIGUSR2` to `pid`.
#[cfg(unix)]
pub fn send_usr2(pid: u32) -> io::Result<()> {
    send_signal(pid, OsSignal::Usr2)
}

/// Options for [`spawn_detached`].
#[cfg(unix)]
pub struct SpawnDetachedSpec<'a> {
    /// Executable program path or name.
    pub program: &'a OsStr,
    /// Arguments passed to the child process.
    pub args: &'a [&'a OsStr],
    /// Optional working directory override.
    pub cwd: Option<&'a Path>,
    /// Whether to clear the inherited environment before applying [`Self::envs`].
    pub env_clear: bool,
    /// Environment entries set on the child process.
    pub envs: &'a [(OsString, OsString)],
    /// Standard input redirection.
    pub stdin: Stdio,
    /// Standard output redirection.
    pub stdout: Stdio,
    /// Standard error redirection.
    pub stderr: Stdio,
}

/// Spawn a detached background child in its own process group (`setpgid(0, 0)`).
#[cfg(unix)]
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
    cmd.process_group(0);
    cmd.spawn()
}

/// Read the command-line arguments of `pid` if accessible.
#[cfg(unix)]
pub fn process_cmdline(pid: u32) -> Option<Vec<String>> {
    to_rustix_pid(pid)?;
    if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let parsed = parse_proc_cmdline(&bytes);
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
        {
            let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !line.is_empty() {
                return Some(line.split_whitespace().map(ToString::to_string).collect());
            }
        }
    }
    None
}

/// Read `(comm, ppid)` of `pid` if accessible.
#[cfg(unix)]
pub fn process_comm_and_ppid(pid: u32) -> Option<(String, u32)> {
    to_rustix_pid(pid)?;
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some((comm, _, ppid)) = parse_proc_stat_info(&stat)
    {
        return Some((comm, ppid));
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "ppid=,comm="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let trimmed = text.trim();
            if let Some((ppid_s, comm)) = trimmed.split_once(char::is_whitespace)
                && let Ok(ppid) = ppid_s.trim().parse::<u32>()
            {
                return Some((comm.trim().to_string(), ppid));
            }
        }
    }
    None
}

/// Walk up the parent process chain from `start_pid` (inclusive) up to
/// `max_depth` steps, stopping at PID 1, `ppid == 0`, or cycles.
#[cfg(unix)]
pub fn walk_ancestors(start_pid: u32, max_depth: usize) -> Vec<ProcessAncestor> {
    let mut visited = HashSet::new();
    let mut out = Vec::new();
    let mut current = start_pid;
    while current > 0 && out.len() < max_depth && visited.insert(current) {
        let Some((comm, ppid)) = process_comm_and_ppid(current) else {
            break;
        };
        let cmdline = process_cmdline(current).unwrap_or_default();
        out.push(ProcessAncestor {
            pid: current,
            ppid,
            comm,
            cmdline,
        });
        if current <= 1 || ppid == 0 || ppid == current {
            break;
        }
        current = ppid;
    }
    out
}

/// Attribute a local loopback TCP peer (`client_port -> server_port`) to its
/// owning OS process ID.
///
/// Matches the client endpoint (`local_address = loopback:client_port`,
/// `rem_address = loopback:server_port`) so the server listener's own socket is
/// never misattributed.
#[cfg(unix)]
pub fn peer_pid_of_local_port(client_port: u16, server_port: u16) -> Option<u32> {
    if client_port == 0 || server_port == 0 {
        return None;
    }
    if let Some(pid) = peer_pid_procfs(client_port, server_port) {
        return Some(pid);
    }
    #[cfg(target_os = "macos")]
    {
        peer_pid_lsof(client_port, server_port)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(unix)]
fn peer_pid_procfs(client_port: u16, server_port: u16) -> Option<u32> {
    let inode = std::fs::read_to_string("/proc/net/tcp")
        .ok()
        .and_then(|s| parse_proc_net_tcp_inode(&s, client_port, server_port, false))
        .or_else(|| {
            std::fs::read_to_string("/proc/net/tcp6")
                .ok()
                .and_then(|s| parse_proc_net_tcp_inode(&s, client_port, server_port, true))
        })?;

    let target = format!("socket:[{inode}]");
    let proc_entries = std::fs::read_dir("/proc").ok()?;
    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd_entry in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd_entry.path())
                && link.as_os_str() == OsStr::new(&target)
            {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn peer_pid_lsof(client_port: u16, server_port: u16) -> Option<u32> {
    let out = Command::new("lsof")
        .args([
            "-nP",
            &format!("-iTCP:{client_port}"),
            "-a",
            &format!("-iTCP:{server_port}"),
            "-sTCP:ESTABLISHED",
            "-F",
            "p",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_lsof_pids(&text).into_iter().next()
}

/// Parses `/proc/net/tcp` or `/proc/net/tcp6` for the socket inode of an `ESTABLISHED`
/// (`01`) connection whose local address ends with `:<PORT_HEX>`.
pub fn parse_proc_net_tcp_established_inode(proc_net_tcp: &str, port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    let suffix = format!(":{port:04X}");
    for row in proc_net_tcp.lines().skip(1) {
        let fields: Vec<&str> = row.split_whitespace().collect();
        if fields.len() <= 9 || fields[3] != "01" {
            continue;
        }
        let local = fields[1];
        if local.len() >= suffix.len()
            && local[local.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
        {
            return Some(fields[9].to_owned());
        }
    }
    None
}

/// Parses `lsof -F pn` output and returns the first PID whose socket's local endpoint uses `port`.
pub fn pid_holding_local_port(lsof_fields: &str, port: u16) -> Option<u32> {
    if port == 0 {
        return None;
    }
    let mut pid: Option<u32> = None;
    for line in lsof_fields.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            pid = rest.trim().parse::<u32>().ok().filter(|&p| p > 0);
        } else if let Some(rest) = line.strip_prefix('n')
            && let Some(current_pid) = pid
        {
            let local = rest.split("->").next().unwrap_or("");
            if local.contains('@') || local.chars().any(char::is_whitespace) {
                continue;
            }
            if let Some((host, port_str)) = local.rsplit_once(':')
                && !host.is_empty()
                && if host.contains(':') {
                    host.starts_with('[') && host.ends_with(']')
                } else {
                    !host.contains('[') && !host.contains(']')
                }
                && port_str.parse::<u16>().ok() == Some(port)
            {
                return Some(current_pid);
            }
        }
    }
    None
}

/// Parses `ps -A -o pid=,ppid=` output into a `pid -> ppid` map.
pub fn parse_parent_table(ps_output: &str) -> BTreeMap<u32, u32> {
    let mut parents = BTreeMap::new();
    for line in ps_output.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid_str) = fields.next() else {
            continue;
        };
        let Some(ppid_str) = fields.next() else {
            continue;
        };
        if let (Ok(pid), Ok(ppid)) = (pid_str.parse::<u32>(), ppid_str.parse::<u32>()) {
            parents.insert(pid, ppid);
        }
    }
    parents
}

/// Resolves the PID of the local process holding a TCP socket whose local port is `port`.
#[cfg(target_os = "linux")]
pub fn peer_pid_by_local_port(port: u16) -> Option<u32> {
    let inode = ["/proc/net/tcp", "/proc/net/tcp6"]
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .find_map(|table| parse_proc_net_tcp_established_inode(&table, port))?;
    if inode.is_empty() || inode == "0" {
        return None;
    }
    let target = format!("socket:[{inode}]");
    let proc_entries = std::fs::read_dir("/proc").ok()?;
    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd_entry in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd_entry.path())
                && link.as_os_str() == OsStr::new(&target)
            {
                return Some(pid);
            }
        }
    }
    None
}

/// Resolves the PID of the local process holding a TCP socket whose local port is `port`.
#[cfg(target_os = "macos")]
pub fn peer_pid_by_local_port(port: u16) -> Option<u32> {
    if port == 0 {
        return None;
    }
    let out = Command::new("lsof")
        .args([
            "-nP",
            &format!("-iTCP:{port}"),
            "-sTCP:ESTABLISHED",
            "-F",
            "pn",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    pid_holding_local_port(&text, port)
}

/// Resolves the PID of the local process holding a TCP socket whose local port is `port`.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn peer_pid_by_local_port(_port: u16) -> Option<u32> {
    None
}

/// Reads every process's parent PID via `ps -A -o pid=,ppid=`, or returns `None` on failure.
#[cfg(unix)]
pub fn parent_table() -> Option<BTreeMap<u32, u32>> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_parent_table(&String::from_utf8_lossy(&out.stdout)))
}

/// Reads every process's parent PID (unsupported off Unix).
#[cfg(not(unix))]
pub fn parent_table() -> Option<BTreeMap<u32, u32>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn process_table_reads_are_shared_and_never_start_within_the_interval() {
        const INTERVAL: Duration = Duration::from_millis(40);
        const CALLERS: u32 = 8;
        let shared = SharedRead::new(INTERVAL);
        let starts: Mutex<Vec<(Instant, Vec<u32>)>> = Mutex::default();
        let read = |pids: &[u32]| {
            starts
                .lock()
                .expect("starts")
                .push((Instant::now(), pids.to_vec()));
            pids.iter().copied().filter(|pid| pid % 2 == 0).collect()
        };
        assert!(shared.read(&[1], &read).is_empty());
        std::thread::scope(|scope| {
            for pid in 1..=CALLERS {
                let (shared, read) = (&shared, &read);
                scope.spawn(move || {
                    assert_eq!(shared.read(&[pid], read).contains(&pid), pid % 2 == 0);
                });
            }
        });
        assert_eq!(shared.read(&[2], &read), HashSet::from([2]));
        let starts = starts.into_inner().expect("starts");
        assert!(starts.len() < 2 + CALLERS as usize, "callers share a read");
        for pair in starts.windows(2) {
            assert!(pair[1].0.duration_since(pair[0].0) >= INTERVAL);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_read_delayed_before_it_starts_still_leaves_the_interval() {
        const INTERVAL: Duration = Duration::from_millis(40);
        let shared = SharedRead::new(INTERVAL);
        let starts: Mutex<Vec<Instant>> = Mutex::default();
        let read = |_: &[u32]| {
            let mut starts = starts.lock().expect("starts");
            // The first caller is held up after being chosen to read, as a loaded host holds it.
            if starts.is_empty() {
                std::thread::sleep(INTERVAL / 2);
            }
            starts.push(Instant::now());
            HashSet::new()
        };
        shared.read(&[1], &read);
        shared.read(&[1], &read);
        let starts = starts.into_inner().expect("starts");
        assert!(starts[1].duration_since(starts[0]) >= INTERVAL);
    }

    #[test]
    fn parse_proc_stat_handles_spaces_and_parens() {
        let line = "12345 (claude (worker)) Z 999 12345 12345 0 -1 4194304";
        assert_eq!(
            parse_proc_stat_info(line),
            Some(("claude (worker)".to_string(), 'Z', 999))
        );
        assert!(is_proc_stat_zombie(line));

        let running = "42 (agent-shim) S 1 42 42 0 -1 4194304";
        assert_eq!(
            parse_proc_stat_info(running),
            Some(("agent-shim".to_string(), 'S', 1))
        );
        assert!(!is_proc_stat_zombie(running));
    }

    #[test]
    fn parse_proc_cmdline_splits_nul() {
        assert_eq!(parse_proc_cmdline(b""), Vec::<String>::new());
        assert_eq!(
            parse_proc_cmdline(b"node\0--flag\0arg\0"),
            vec!["node", "--flag", "arg"]
        );
        assert_eq!(parse_proc_cmdline(b"bin\0only"), vec!["bin", "only"]);
    }

    #[test]
    fn parse_ps_zombies_extracts_z_states() {
        let out = "  123 Ss\n  456 Z+\n  789 Z\n  bad x\n";
        let zombies = parse_ps_zombies(out);
        assert!(zombies.contains(&456));
        assert!(zombies.contains(&789));
        assert!(!zombies.contains(&123));
    }

    #[test]
    fn parse_proc_net_tcp_inode_matches_client_port_and_server_port() {
        let v4 = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:9C40 0100007F:EA60 01 00000000:00000000 00:00000000 00000000  1000        0 551234 1 00000000 20 4 30 10 -1
   1: 0100007F:EA60 0100007F:9C40 0A 00000000:00000000 00:00000000 00000000  1000        0 999999 1 00000000
";
        assert_eq!(
            parse_proc_net_tcp_inode(v4, 0x9C40, 0xEA60, false),
            Some(551234)
        );
        assert_eq!(parse_proc_net_tcp_inode(v4, 0xEA60, 0x9C40, false), None);

        let v6 = "\
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:C350 00000000000000000000000001000000:1F90 01 00000000:00000000 00:00000000 00000000  1000        0 778899 1 00000000
";
        assert_eq!(
            parse_proc_net_tcp_inode(v6, 0xC350, 0x1F90, true),
            Some(778899)
        );
    }

    #[test]
    fn parse_lsof_pids_extracts_unique_pids() {
        assert_eq!(
            parse_lsof_pids("p1234\nf10\np1234\np5678\n"),
            vec![1234, 5678]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_exited_without_being_reaped_is_not_running() {
        assert!(is_running(current_pid()));
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn child");
        let zombie = child.id();
        // It is a zombie from its exit until it is waited for, which is after this loop.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while is_running(zombie) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!is_running(zombie));
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn running_among_handles_self_missing_and_zombie() {
        let me = current_pid();
        let impossible = u32::MAX / 2;
        let alive = running_among(&[0, me, impossible, me]);
        assert_eq!(alive, vec![me]);

        // Fork an immediate-exit child without waiting yet so Linux keeps it as a zombie.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        let zpid = child.id();

        if Path::new("/proc").exists() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{zpid}/stat"))
                    && is_proc_stat_zombie(&stat)
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!is_pid_alive(zpid));
            assert_eq!(running_among(&[zpid, me]), vec![me]);
        }
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn walk_ancestors_finds_self_and_parent() {
        let chain = walk_ancestors(current_pid(), 16);
        assert!(!chain.is_empty());
        assert_eq!(chain[0].pid, current_pid());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_detached_and_signal_work() {
        let mut child = spawn_detached(SpawnDetachedSpec {
            program: OsStr::new("/bin/sh"),
            args: &[OsStr::new("-c"), OsStr::new("sleep 30")],
            cwd: None,
            env_clear: false,
            envs: &[],
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        })
        .expect("spawn detached");
        let pid = child.id();
        assert!(is_pid_alive(pid));
        terminate_pid(pid).expect("SIGTERM child");
        let status = child.wait().expect("wait child");
        assert!(!status.success());
    }

    #[cfg(unix)]
    #[test]
    fn loopback_peer_pid_resolves_current_process() {
        use std::net::TcpListener;
        use std::net::TcpStream;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let server_port = listener.local_addr().expect("listener addr").port();
        let client = TcpStream::connect(("127.0.0.1", server_port)).expect("connect loopback");
        let _accepted = listener.accept().expect("accept loopback");
        let client_port = client.local_addr().expect("client addr").port();

        if Path::new("/proc/net/tcp").exists() {
            assert_eq!(
                peer_pid_of_local_port(client_port, server_port),
                Some(current_pid())
            );
        }
    }

    #[test]
    fn parses_proc_net_tcp_established_inode_and_lsof_and_parent_table() {
        let proc_tcp = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:B8E4 0100007F:01BB 01 00000000:00000000 00:00000000 00000000  1000        0 998877 1
   1: 0100007F:01BB 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 112233 1\n";
        assert_eq!(
            parse_proc_net_tcp_established_inode(proc_tcp, 0xB8E4).as_deref(),
            Some("998877")
        );
        assert_eq!(parse_proc_net_tcp_established_inode(proc_tcp, 0x01BB), None);

        let lsof = "p100\nn127.0.0.1:443->127.0.0.1:50001\np200\nn[::1]:50001->[::1]:443\n";
        assert_eq!(pid_holding_local_port(lsof, 50001), Some(200));
        assert_eq!(pid_holding_local_port(lsof, 443), Some(100));
        assert_eq!(pid_holding_local_port(lsof, 9999), None);

        let ps = "  1   0\n 42   1\n 99  42\nbad line\n";
        let tree = parse_parent_table(ps);
        assert_eq!(tree.get(&1), Some(&0));
        assert_eq!(tree.get(&42), Some(&1));
        assert_eq!(tree.get(&99), Some(&42));
        assert_eq!(tree.len(), 3);
    }
}
