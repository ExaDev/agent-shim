//! Live per-launch ownership records (`launches/<pid>.<token>.json`) protecting active launches during renames.

use serde_json::{Value, json};

use crate::iso_time::{iso_of, parse_iso_ms};
use crate::path_join::join_path;

use super::farm::FarmFs;

const RECORD_SUFFIX: &str = ".json";

/// Persisted ownership record written around resync-to-child-exit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRecord {
    pub pid: u32,
    pub identity: String,
    pub started_at: String,
}

/// Caller metadata required to register a live launch.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchRecordOwner {
    pub pid: u32,
    pub identity: String,
    pub started_at_ms: f64,
    pub token: String,
}

fn record_file(directory: &str, pid: u32, token: &str) -> String {
    join_path(directory, &format!("{pid}.{token}{RECORD_SUFFIX}"))
}

fn read_record(fs: &dyn FarmFs, directory: &str, name: &str) -> Option<LaunchRecord> {
    if !name.ends_with(RECORD_SUFFIX) {
        return None;
    }
    let raw = fs.read_file_utf8(&join_path(directory, name))?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let obj = parsed.as_object()?;
    if obj.len() != 3 {
        return None;
    }
    let pid_u64 = obj.get("pid")?.as_u64()?;
    if pid_u64 == 0 {
        return None;
    }
    let pid = u32::try_from(pid_u64).ok()?;
    let identity = obj.get("identity")?.as_str()?;
    if identity.is_empty() {
        return None;
    }
    let started_at = obj.get("startedAt")?.as_str()?;
    if !started_at.ends_with('Z') || parse_iso_ms(started_at).is_none() {
        return None;
    }
    Some(LaunchRecord {
        pid,
        identity: identity.to_owned(),
        started_at: started_at.to_owned(),
    })
}

/// Registers an active launch after reaping dead-PID records; returns the created record path for [`unregister_launch`].
pub fn register_launch(
    fs: &dyn FarmFs,
    directory: &str,
    owner: &LaunchRecordOwner,
    is_running: &dyn Fn(u32) -> bool,
) -> String {
    fs.mkdir_private(directory);
    for name in fs.readdir(directory) {
        if let Some(record) = read_record(fs, directory, &name)
            && !is_running(record.pid)
        {
            fs.remove_recursive(&join_path(directory, &name));
        }
    }
    let file = record_file(directory, owner.pid, &owner.token);
    let started_at = iso_of(owner.started_at_ms);
    let body = json!({
        "pid": owner.pid,
        "identity": owner.identity,
        "startedAt": started_at,
    });
    fs.write_file_private(&file, &format!("{body}\n"), false);
    file
}

/// Idempotently removes a launch record previously returned by [`register_launch`].
pub fn unregister_launch(fs: &dyn FarmFs, record_path: &str) {
    fs.remove_recursive(record_path);
}

/// Sorted PIDs of currently running launchers operating on `identity` (ignores stale records cleanly).
#[must_use]
pub fn live_launches_on(
    fs: &dyn FarmFs,
    directory: &str,
    identity: &str,
    is_running: &dyn Fn(u32) -> bool,
) -> Vec<u32> {
    let mut pids: Vec<u32> = fs
        .readdir(directory)
        .into_iter()
        .filter_map(|name| {
            let record = read_record(fs, directory, &name)?;
            (record.identity == identity && is_running(record.pid)).then_some(record.pid)
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// Returns the identity IDs held in active launch records owned by launcher `pid`.
#[must_use]
pub fn launch_identities_of(fs: &dyn FarmFs, directory: &str, pid: u32) -> Vec<String> {
    let prefix = format!("{pid}.");
    fs.readdir(directory)
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .filter_map(|name| {
            let record = read_record(fs, directory, &name)?;
            (record.pid == pid).then_some(record.identity)
        })
        .collect()
}
