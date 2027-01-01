//! File-backed identity resync and identity-names locks over [`ConfigFs`].
//!
//! : exclusive atomic creation, double-read tolerance for concurrent writes, stale-lock reaping on dead PID or timeout, deterministic lexicographical lock acquisition across pairs, and token-checked refresh/release so an expired lock stolen by another process is detected.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config_store::{ConfigFs, ConfigStoreError, io_error_with_code, remove_file_if_there};
use crate::paths::LayoutPaths;
use crate::stores::identities::identity_lock_path;

use super::IdentityRenameError;

/// Default staleness age (`120_000` ms) for per-identity resync locks.
pub const DEFAULT_STALE_MS: u64 = 120_000;
/// Default delay between lock retry attempts.
pub const DEFAULT_RETRY_DELAY_MS: u64 = 50;
/// Default retry attempt count before reporting busy.
pub const DEFAULT_MAX_ATTEMPTS: usize = 200;
/// Filename base of the serialized identity-names lock under `paths.root`.
pub const IDENTITY_NAMES_LOCK_NAME: &str = "identity-names";

/// Clock, process-liveness, and backoff ports needed by lock acquisition.
pub trait LockPorts {
    fn now_ms(&self) -> u64;
    fn pid(&self) -> u32;
    fn is_running(&self, pid: u32) -> bool;
    fn sleep_ms(&self, ms: u64);
}

/// Options governing retry and staleness policy for one lock acquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockOptions {
    /// Maximum age without refresh before a lock with a live PID may be reaped
    /// (`None` means live-PID locks never expire by age, e.g. `identity-names`).
    pub stale_ms: Option<u64>,
    pub retry_delay_ms: u64,
    pub max_attempts: usize,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self {
            stale_ms: Some(DEFAULT_STALE_MS),
            retry_delay_ms: DEFAULT_RETRY_DELAY_MS,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }
}

/// An acquired lockfile guard verified by per-acquisition token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcquiredLock {
    pub path: PathBuf,
    pub identity: String,
    pub pid: u32,
    pub token: String,
    pub acquired_at_ms: u64,
    pub is_names_lock: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedLockRecord {
    pid: Option<u32>,
    token: Option<String>,
    timestamp_ms: Option<u64>,
}

fn lock_body(identity: &str, pid: u32, token: &str, acquired_at_ms: u64, now_ms: u64) -> String {
    let val = json!({
        "identity": identity,
        "pid": pid,
        "token": token,
        "acquiredAtMs": acquired_at_ms,
        "refreshedAtMs": now_ms,
    });
    format!("{}\n", serde_json::to_string(&val).unwrap_or_default())
}

fn parse_lock_record(raw: &str) -> Option<ParsedLockRecord> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let pid = obj
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let token = obj.get("token").and_then(Value::as_str).map(str::to_owned);
    let refreshed = obj.get("refreshedAtMs").and_then(Value::as_u64);
    let acquired = obj.get("acquiredAtMs").and_then(Value::as_u64);
    Some(ParsedLockRecord {
        pid,
        token,
        timestamp_ms: refreshed.or(acquired),
    })
}

/// The text of the lock file and the record in it, or none when there is no file.
fn read_lock_stable(
    fs: &dyn ConfigFs,
    path: &Path,
) -> Result<Option<(String, Option<ParsedLockRecord>)>, ConfigStoreError> {
    let read = || {
        fs.read_utf8(path)
            .map_err(|error| io_error_with_code(path, fs, error))
    };
    let Some(first) = read()? else {
        return Ok(None);
    };
    if let Some(parsed) = parse_lock_record(&first) {
        return Ok(Some((first, Some(parsed))));
    }
    // Second read guards against catching a concurrent writer mid-write.
    let Some(second) = read()? else {
        return Ok(None);
    };
    let parsed = parse_lock_record(&second);
    Ok(Some((second, parsed)))
}

impl AcquiredLock {
    /// Updates the lock's refresh timestamp if we still own the lockfile token.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::LockLost`] when missing or stolen, or
    /// wrapped IO failure.
    pub fn refresh(&self, fs: &dyn ConfigFs, now_ms: u64) -> Result<(), IdentityRenameError> {
        let Some((_, Some(current))) = read_lock_stable(fs, &self.path)? else {
            return Err(IdentityRenameError::LockLost {
                name: self.identity.clone(),
                path: self.path.clone(),
                is_names_lock: self.is_names_lock,
            });
        };
        if current.token.as_deref() != Some(self.token.as_str()) {
            return Err(IdentityRenameError::LockLost {
                name: self.identity.clone(),
                path: self.path.clone(),
                is_names_lock: self.is_names_lock,
            });
        }
        let body = lock_body(
            &self.identity,
            self.pid,
            &self.token,
            self.acquired_at_ms,
            now_ms,
        );
        fs.write_file_private(&self.path, &body, false)
            .map_err(|err| {
                IdentityRenameError::from(ConfigStoreError::Io {
                    path: self.path.clone(),
                    code: fs.fault_code(&err),
                    message: err.to_string(),
                })
            })
    }

    /// Removes the lockfile if and only if we still own its token.
    pub fn release(&self, fs: &dyn ConfigFs) {
        if let Ok(Some((_, Some(current)))) = read_lock_stable(fs, &self.path)
            && current.token.as_deref() == Some(self.token.as_str())
        {
            let _ = fs.remove_file(&self.path);
        }
    }
}

/// Acquires `<dir>/.<name>.lock` atomically, reaping dead-PID or stale locks.
///
/// # Errors
///
/// Returns [`IdentityRenameError::LockBusy`] when held past `max_attempts`, or
/// wrapped filesystem errors.
pub fn acquire_identity_lock(
    fs: &dyn ConfigFs,
    dir: &Path,
    name: &str,
    lock_ports: &dyn LockPorts,
    options: LockOptions,
    token_seed: &str,
    is_names_lock: bool,
) -> Result<AcquiredLock, IdentityRenameError> {
    // Only created when genuinely absent, so a lock taken in a directory that is there changes nothing about it.
    let io_fault = |err: std::io::Error| ConfigStoreError::Io {
        path: dir.to_path_buf(),
        code: fs.fault_code(&err),
        message: err.to_string(),
    };
    if fs.lstat_kind(dir).map_err(io_fault)?.is_none() {
        fs.create_dir_all(dir).map_err(io_fault)?;
    }

    let lock_path = identity_lock_path(dir, name);
    let pid = lock_ports.pid();
    let max_attempts = options.max_attempts.max(1);
    let mut last_holder: Option<u32> = None;

    for attempt in 0..max_attempts {
        let now_ms = lock_ports.now_ms();
        let token = format!("{token_seed}-{pid}-{attempt}");
        let body = lock_body(name, pid, &token, now_ms, now_ms);

        match fs.write_exclusive(&lock_path, &body) {
            Ok(true) => {
                return Ok(AcquiredLock {
                    path: lock_path,
                    identity: name.to_owned(),
                    pid,
                    token,
                    acquired_at_ms: now_ms,
                    is_names_lock,
                });
            }
            Ok(false) => {
                let mut reaped = false;
                if let Some((raw, parsed)) = read_lock_stable(fs, &lock_path)? {
                    match parsed {
                        Some(rec) => {
                            last_holder = rec.pid;
                            let dead = rec.pid.is_none_or(|p| !lock_ports.is_running(p));
                            let expired = options.stale_ms.is_some_and(|limit| {
                                rec.timestamp_ms.is_some_and(|ts| {
                                    lock_ports.now_ms().saturating_sub(ts) >= limit
                                })
                            });
                            if dead || expired {
                                let now = read_lock_stable(fs, &lock_path)?;
                                if now.is_some_and(|(text, _)| text == raw) {
                                    remove_file_if_there(fs, &lock_path)?;
                                }
                                reaped = true;
                            }
                        }
                        None => {
                            if raw.trim().is_empty() || attempt > 0 {
                                remove_file_if_there(fs, &lock_path)?;
                                reaped = true;
                            }
                        }
                    }
                } else {
                    reaped = true;
                }
                if reaped {
                    continue;
                }
                if attempt + 1 < max_attempts {
                    lock_ports.sleep_ms(options.retry_delay_ms);
                }
            }
            Err(err) => {
                return Err(IdentityRenameError::from(ConfigStoreError::Io {
                    path: lock_path,
                    code: fs.fault_code(&err),
                    message: err.to_string(),
                }));
            }
        }
    }

    Err(IdentityRenameError::LockBusy {
        name: name.to_owned(),
        path: lock_path,
        holder_pid: last_holder,
        is_names_lock,
    })
}

/// Acquires `<paths.root>/.identity-names.lock` with infinite stale threshold.
///
/// # Errors
///
/// Returns [`IdentityRenameError::LockBusy`] or filesystem errors.
pub fn acquire_identity_names_lock(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    lock_ports: &dyn LockPorts,
    options: LockOptions,
    token_seed: &str,
) -> Result<AcquiredLock, IdentityRenameError> {
    let opts = LockOptions {
        stale_ms: None,
        ..options
    };
    acquire_identity_lock(
        fs,
        Path::new(&paths.root),
        IDENTITY_NAMES_LOCK_NAME,
        lock_ports,
        opts,
        token_seed,
        true,
    )
}

/// Locks held across an identity rename or journal discard, plus any value computed
/// under the `identity-names` lock before taking per-identity resync locks.
pub struct HeldRenameLocks<T> {
    names_lock: AcquiredLock,
    resync_locks: Vec<AcquiredLock>,
    pub value: T,
}

impl<T> HeldRenameLocks<T> {
    /// Refreshes the names lock and every resync lock, failing if any was lost.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::LockLost`] or wrapped IO errors.
    pub fn refresh(&self, fs: &dyn ConfigFs, now_ms: u64) -> Result<(), IdentityRenameError> {
        self.names_lock.refresh(fs, now_ms)?;
        for lock in &self.resync_locks {
            lock.refresh(fs, now_ms)?;
        }
        Ok(())
    }

    /// Releases every resync lock (in reverse order) and then the names lock.
    pub fn release(&self, fs: &dyn ConfigFs) {
        for lock in self.resync_locks.iter().rev() {
            lock.release(fs);
        }
        self.names_lock.release(fs);
    }
}

/// Takes `identity-names`, evaluates `plan_under_names_lock` to choose which
/// identity/id resync locks are needed, sorts and deduplicates them to prevent
/// deadlocks, and acquires each resync lock. On any failure every lock already
/// held is released before returning.
///
/// # Errors
///
/// Propagates errors from `plan_under_names_lock` or lock acquisition.
pub fn hold_locks<T, F>(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    lock_ports: &dyn LockPorts,
    lock_options: LockOptions,
    token_seed: &str,
    plan_under_names_lock: F,
) -> Result<HeldRenameLocks<T>, IdentityRenameError>
where
    F: FnOnce() -> Result<(Vec<String>, T), IdentityRenameError>,
{
    let names_lock = acquire_identity_names_lock(fs, paths, lock_ports, lock_options, token_seed)?;
    let (names_to_lock, value) = match plan_under_names_lock() {
        Ok(res) => res,
        Err(err) => {
            names_lock.release(fs);
            return Err(err);
        }
    };

    let unique_sorted: BTreeSet<String> = names_to_lock.into_iter().collect();
    let identities_dir = Path::new(&paths.identities_dir);
    let mut resync_locks = Vec::with_capacity(unique_sorted.len());

    for name in unique_sorted {
        match acquire_identity_lock(
            fs,
            identities_dir,
            &name,
            lock_ports,
            lock_options,
            token_seed,
            false,
        ) {
            Ok(lock) => resync_locks.push(lock),
            Err(err) => {
                for held in resync_locks.iter().rev() {
                    held.release(fs);
                }
                names_lock.release(fs);
                return Err(err);
            }
        }
    }

    Ok(HeldRenameLocks {
        names_lock,
        resync_locks,
        value,
    })
}
