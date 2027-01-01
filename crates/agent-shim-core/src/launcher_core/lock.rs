//! Pure per-identity resync lock state machine (`identities/.<id>.lock`).

use std::fmt;

use serde_json::{Value, json};

use crate::path_join::join_path;
use crate::system_fault::SystemFault;

use super::farm::FarmFs;

/// How long an untouched lock sits before a later launch steals it (120 seconds).
pub const DEFAULT_STALE_AFTER_MS: f64 = 120_000.0;
/// Delay between lock acquisition retries (50 ms).
pub const DEFAULT_RETRY_DELAY_MS: u64 = 50;
/// Maximum lock retry attempts before reporting busy (200 * 50ms = 10s).
pub const DEFAULT_MAX_ATTEMPTS: usize = 200;

/// Returns `<dir>/.<identity>.lock`.
#[must_use]
pub fn identity_lock_path(dir: &str, identity: &str) -> String {
    join_path(dir, &format!(".{identity}.lock"))
}

#[derive(Clone, Debug, PartialEq)]
struct LockRecord {
    identity: String,
    pid: u32,
    token: String,
    acquired_at_ms: f64,
}

/// Errors returned by [`acquire_identity_lock`] and [`IdentityLockHandle::refresh`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityLockError {
    Busy {
        identity: String,
        lock_path: String,
        holder_pid: Option<u32>,
        message: String,
    },
    Lost {
        identity: String,
        message: String,
    },
    /// The system refused an operation on the lock file.
    Fs(SystemFault),
}

impl From<SystemFault> for IdentityLockError {
    fn from(fault: SystemFault) -> Self {
        Self::Fs(fault)
    }
}

impl fmt::Display for IdentityLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { message, .. } | Self::Lost { message, .. } => write!(f, "{message}"),
            Self::Fs(fault) => write!(f, "{fault}"),
        }
    }
}

impl std::error::Error for IdentityLockError {}

/// Held per-identity lock handle supporting staleness clock refresh and idempotent release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityLockHandle {
    pub path: String,
    pub token: String,
    pub identity: String,
}

impl IdentityLockHandle {
    /// Restarts the lock's staleness clock; fails if another process has taken over the lock.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityLockError::Lost`] when the lock file no longer holds this handle's token, or [`IdentityLockError::Fs`] when it cannot be read or written.
    pub fn refresh(&self, fs: &dyn FarmFs, now_ms: f64) -> Result<(), IdentityLockError> {
        let raw = fs.read_file_utf8(&self.path)?;
        let Some(current) = parse_lock_record(raw.as_deref()) else {
            return Err(IdentityLockError::Lost {
                identity: self.identity.clone(),
                message: format!(
                    "The lock on identity \"{}\" was taken over by another process while it was held, so nothing it guards can be assumed unchanged.",
                    self.identity
                ),
            });
        };
        if current.token != self.token {
            return Err(IdentityLockError::Lost {
                identity: self.identity.clone(),
                message: format!(
                    "The lock on identity \"{}\" was taken over by another process while it was held, so nothing it guards can be assumed unchanged.",
                    self.identity
                ),
            });
        }
        let body = json!({
            "identity": current.identity,
            "pid": current.pid,
            "token": current.token,
            "acquiredAtMs": now_ms,
        });
        fs.write_file_private(&self.path, &format!("{body}\n"), false)?;
        Ok(())
    }

    /// Releases the lock idempotently without disturbing a lock taken by another process.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityLockError::Fs`] when the lock file cannot be read or removed.
    pub fn release(&self, fs: &dyn FarmFs) -> Result<(), IdentityLockError> {
        let raw = fs.read_file_utf8(&self.path)?;
        if let Some(current) = parse_lock_record(raw.as_deref())
            && current.token != self.token
        {
            return Ok(());
        }
        fs.remove_recursive(&self.path)?;
        Ok(())
    }
}

/// Parameters for [`acquire_identity_lock`].
pub struct AcquireIdentityLockParams<'a> {
    pub identity: &'a str,
    pub dir: &'a str,
    pub fs: &'a dyn FarmFs,
    pub now_ms: &'a dyn Fn() -> f64,
    pub pid: u32,
    pub token: &'a str,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub sleep: &'a dyn Fn(u64),
    pub stale_after_ms: Option<f64>,
    pub retry_delay_ms: Option<u64>,
    pub max_attempts: Option<usize>,
}

fn parse_lock_record(raw: Option<&str>) -> Option<LockRecord> {
    let text = raw?;
    let parsed: Value = serde_json::from_str(text).ok()?;
    let obj = parsed.as_object()?;
    let identity = obj.get("identity")?.as_str()?.to_owned();
    let pid_f = obj.get("pid")?.as_f64()?;
    let pid = obj
        .get("pid")?
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| {
            if pid_f.is_finite()
                && pid_f >= 0.0
                && pid_f.fract() == 0.0
                && pid_f <= f64::from(u32::MAX)
            {
                Some(pid_f as u32)
            } else {
                None
            }
        })?;
    let token = obj.get("token")?.as_str()?.to_owned();
    let acquired_at_ms = obj
        .get("acquiredAtMs")?
        .as_f64()
        .filter(|n| n.is_finite())?;
    Some(LockRecord {
        identity,
        pid,
        token,
        acquired_at_ms,
    })
}

/// Acquires the exclusive per-identity resync lock, reaping dead or stale holders.
///
/// # Errors
///
/// Returns [`IdentityLockError::Busy`] if another live process holds the lock past the retry budget, or [`IdentityLockError::Fs`] when the system refuses an operation on its file.
pub fn acquire_identity_lock(
    params: &AcquireIdentityLockParams<'_>,
) -> Result<IdentityLockHandle, IdentityLockError> {
    let lock_path = identity_lock_path(params.dir, params.identity);
    let stale_after_ms = params.stale_after_ms.unwrap_or(DEFAULT_STALE_AFTER_MS);
    let retry_delay_ms = params.retry_delay_ms.unwrap_or(DEFAULT_RETRY_DELAY_MS);
    let max_attempts = params.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS);

    if params.fs.lstat(params.dir)?.is_none() {
        params.fs.mkdirp(params.dir)?;
    }

    let mut last_holder_pid: Option<u32> = None;
    for _attempt in 0..max_attempts {
        let record = json!({
            "identity": params.identity,
            "pid": params.pid,
            "token": params.token,
            "acquiredAtMs": (params.now_ms)(),
        });
        if params
            .fs
            .write_file_exclusive(&lock_path, &format!("{record}\n"))?
        {
            return Ok(IdentityLockHandle {
                path: lock_path,
                token: params.token.to_owned(),
                identity: params.identity.to_owned(),
            });
        }

        let Some(raw) = params.fs.read_file_utf8(&lock_path)? else {
            continue;
        };
        let mut existing = parse_lock_record(Some(&raw));
        if existing.is_none() {
            (params.sleep)(retry_delay_ms);
            let Some(again) = params.fs.read_file_utf8(&lock_path)? else {
                continue;
            };
            existing = parse_lock_record(Some(&again));
        }
        let Some(existing) = existing else {
            params.fs.remove_recursive(&lock_path)?;
            continue;
        };
        last_holder_pid = Some(existing.pid);
        let expired = (params.now_ms)() - existing.acquired_at_ms > stale_after_ms;
        if expired || !(params.is_running)(existing.pid) {
            params.fs.remove_recursive(&lock_path)?;
            continue;
        }
        (params.sleep)(retry_delay_ms);
    }

    let holder_suffix = last_holder_pid.map_or_else(String::new, |p| format!(" (pid {p})"));
    let message = format!(
        "Another agent-shim resync is already running for the identity stored under identities/{}{holder_suffix}. Its lock at {lock_path} was still held after the full retry budget; nothing was changed.",
        params.identity
    );
    Err(IdentityLockError::Busy {
        identity: params.identity.to_owned(),
        lock_path,
        holder_pid: last_holder_pid,
        message,
    })
}
