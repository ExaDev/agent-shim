//! Live per-launch ownership records (`launches/<pid>.<token>.json`) protecting active launches during renames.

use std::path::Path;

use serde_json::{Value, json};

use crate::config_store::{ConfigFs, ConfigStoreError, io_error_with_code};
use crate::iso_time::{iso_of, parse_iso_ms};
use crate::path_join::join_path;
use crate::system_fault::SystemFault;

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

/// Every launch record in `directory`; a file that holds no record is none.
fn read_records(fs: &dyn ConfigFs, directory: &str) -> Result<Vec<LaunchRecord>, ConfigStoreError> {
    let listed = fs
        .list_dir(Path::new(directory))
        .map_err(|error| io_error_with_code(Path::new(directory), fs, error))?;
    let mut records = Vec::new();
    for name in listed.unwrap_or_default() {
        if !name.ends_with(RECORD_SUFFIX) {
            continue;
        }
        let file = join_path(directory, &name);
        let raw = fs
            .read_utf8(Path::new(&file))
            .map_err(|error| io_error_with_code(Path::new(&file), fs, error))?;
        records.extend(raw.as_deref().and_then(record_of));
    }
    Ok(records)
}

fn record_of(raw: &str) -> Option<LaunchRecord> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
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
///
/// # Errors
///
/// Returns the fault of a record that cannot be read or written: an unrecorded launch could have its identity removed from under it.
pub fn register_launch(
    fs: &dyn FarmFs,
    directory: &str,
    owner: &LaunchRecordOwner,
    is_running: &dyn Fn(u32) -> bool,
) -> Result<String, SystemFault> {
    fs.mkdir_private(directory)?;
    for name in fs.readdir(directory)? {
        let file = join_path(directory, &name);
        if name.ends_with(RECORD_SUFFIX)
            && let Some(record) = fs.read_file_utf8(&file)?.as_deref().and_then(record_of)
            && !is_running(record.pid)
        {
            fs.remove_recursive(&file)?;
        }
    }
    let file = record_file(directory, owner.pid, &owner.token);
    let started_at = iso_of(owner.started_at_ms);
    let body = json!({
        "pid": owner.pid,
        "identity": owner.identity,
        "startedAt": started_at,
    });
    fs.write_file_private(&file, &format!("{body}\n"), false)?;
    Ok(file)
}

/// Idempotently removes a launch record previously returned by [`register_launch`].
///
/// # Errors
///
/// Returns the fault of a record that cannot be removed.
pub fn unregister_launch(fs: &dyn FarmFs, record_path: &str) -> Result<(), SystemFault> {
    fs.remove_recursive(record_path)
}

/// Sorted PIDs of currently running launchers operating on `identity` (ignores stale records cleanly).
///
/// # Errors
///
/// Returns the fault of a record, or of the directory, that cannot be read: whose launch it is cannot be told, so it may be this identity's.
pub fn live_launches_on(
    fs: &dyn ConfigFs,
    directory: &str,
    identity: &str,
    is_running: &dyn Fn(u32) -> bool,
) -> Result<Vec<u32>, ConfigStoreError> {
    let mut pids: Vec<u32> = read_records(fs, directory)?
        .into_iter()
        .filter(|record| record.identity == identity && is_running(record.pid))
        .map(|record| record.pid)
        .collect();
    pids.sort_unstable();
    Ok(pids)
}

/// Returns the identity IDs held in active launch records owned by launcher `pid`.
///
/// # Errors
///
/// Returns the fault of a record, or of the directory, that cannot be read.
pub fn launch_identities_of(
    fs: &dyn ConfigFs,
    directory: &str,
    pid: u32,
) -> Result<Vec<String>, ConfigStoreError> {
    Ok(read_records(fs, directory)?
        .into_iter()
        .filter(|record| record.pid == pid)
        .map(|record| record.identity)
        .collect())
}
