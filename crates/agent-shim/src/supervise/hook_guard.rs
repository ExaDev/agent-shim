//! Hook state-update serialization, pending announcement markers, and Stop hook summary transcript verification.

use agent_shim_core::iso_time::parse_iso_ms;
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::launcher_core::lock::{
    AcquireIdentityLockParams, IdentityLockError, IdentityLockHandle, acquire_identity_lock,
};
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::shape::is_instant;
use agent_shim_core::system_fault::SystemFault;
use serde_json::{Value, json};

use super::registry::{read_session_state, state_dir_of};

/// Dependencies for [`announce_hook`] (`HookGuardDeps`).
pub struct HookGuardDeps<'a> {
    pub fs: &'a dyn FarmFs,
    pub paths: &'a LayoutPaths,
    pub pid: u32,
    pub token: &'a str,
    pub now: &'a dyn Fn() -> f64,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub sleep: &'a dyn Fn(u64),
    pub max_attempts: Option<usize>,
}

fn prefix_of(session_id: &str) -> String {
    format!("{session_id}.hook.")
}

/// Returns whether `filename` inside the pool's state directory belongs to `session_id`
/// (`isSessionStateFile`).
#[must_use]
pub fn is_session_state_file(session_id: &str, state_file: &str, filename: &str) -> bool {
    let prefix = prefix_of(session_id);
    filename == state_file || (filename.starts_with(&prefix) && filename.ends_with(".json"))
}

/// Returns `true` when any hook announcement marker exists for `session_id` (`hooksPending`).
///
/// # Errors
///
/// Returns the fault of a state directory that cannot be listed.
pub fn hooks_pending(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
) -> Result<bool, SystemFault> {
    let prefix = prefix_of(session_id);
    Ok(fs
        .readdir(&state_dir_of(paths, pool))?
        .into_iter()
        .any(|name| name.starts_with(&prefix) && name.ends_with(".json")))
}

/// Returns the active conversation id when no hook is pending and the last mark succeeded
/// (`currentConversation`).
///
/// # Errors
///
/// Returns the fault of a state or a state directory that cannot be read.
pub fn current_conversation(
    fs: &dyn FarmFs,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
) -> Result<Option<String>, SystemFault> {
    let Some(state) = read_session_state(fs, paths, pool, session_id)? else {
        return Ok(None);
    };
    if state.unavailable || hooks_pending(fs, paths, pool, session_id)? {
        return Ok(None);
    }
    Ok(Some(
        state
            .conversation_id
            .unwrap_or_else(|| session_id.to_owned()),
    ))
}

/// Pre-stdin announcement created by [`announce_hook`].
pub struct HookAnnouncement<'a> {
    deps: HookGuardDeps<'a>,
    dir: String,
    session_id: String,
    marker: String,
    created: bool,
}

impl<'a> HookAnnouncement<'a> {
    /// Acquires the per-session mark lock after stdin has been read (`announceHook(...).acquire()`).
    ///
    /// # Errors
    ///
    /// Returns [`IdentityLockError`] if the per-session mark lock stays held past the retry budget.
    pub fn acquire(self) -> Result<HookGuard<'a>, IdentityLockError> {
        let identity = format!("mark-{}", self.session_id);
        let lock = acquire_identity_lock(&AcquireIdentityLockParams {
            identity: &identity,
            dir: &self.dir,
            fs: self.deps.fs,
            now_ms: self.deps.now,
            pid: self.deps.pid,
            token: self.deps.token,
            is_running: self.deps.is_running,
            sleep: self.deps.sleep,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: self.deps.max_attempts,
        })?;
        Ok(HookGuard {
            deps: self.deps,
            dir: self.dir,
            session_id: self.session_id,
            marker: self.marker,
            created: self.created,
            lock: Some(lock),
        })
    }
}

/// Held hook-state lock and pending marker (`HookGuard`).
pub struct HookGuard<'a> {
    deps: HookGuardDeps<'a>,
    dir: String,
    session_id: String,
    marker: String,
    created: bool,
    lock: Option<IdentityLockHandle>,
}

impl HookGuard<'_> {
    /// Completes the hook guard, cleaning up markers as appropriate and releasing the lock (`finish`).
    ///
    /// # Errors
    ///
    /// Returns the fault of a marker that could not be removed, with the lock released, or that of the lock.
    pub fn finish(mut self, success: bool, new_turn: bool) -> Result<(), IdentityLockError> {
        let cleared = self.clear_markers(success, new_turn);
        if let Some(lock) = self.lock.take() {
            lock.release(self.deps.fs)?;
        }
        Ok(cleared?)
    }

    fn clear_markers(&self, success: bool, new_turn: bool) -> Result<(), SystemFault> {
        if success && new_turn {
            let prefix = prefix_of(&self.session_id);
            for name in self.deps.fs.readdir(&self.dir)? {
                if !name.starts_with(&prefix) || !name.ends_with(".json") {
                    continue;
                }
                let pid_text = &name[prefix.len()..name.len() - ".json".len()];
                if let Ok(pid) = pid_text.parse::<u32>()
                    && pid > 0
                    && pid != self.deps.pid
                    && !(self.deps.is_running)(pid)
                {
                    self.deps
                        .fs
                        .remove_recursive(&join_path(&self.dir, &name))?;
                }
            }
        }
        if success && (self.created || new_turn) {
            self.deps.fs.remove_recursive(&self.marker)?;
        }
        Ok(())
    }
}

impl Drop for HookGuard<'_> {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            // Reached only when the hook is already failing with an error of its own; a lock left behind is taken over once this process has ended.
            let _ = lock.release(self.deps.fs);
        }
    }
}

/// Writes the hook announcement marker BEFORE reading stdin so concurrent supervisors know a hook
/// is in flight (`announceHook`).
///
/// # Errors
///
/// Returns the fault of a marker that cannot be written.
pub fn announce_hook<'a>(
    deps: HookGuardDeps<'a>,
    pool: &str,
    session_id: &str,
) -> Result<HookAnnouncement<'a>, SystemFault> {
    let dir = state_dir_of(deps.paths, pool);
    deps.fs.mkdir_private(&dir)?;
    let marker = join_path(&dir, &format!("{}{}.json", prefix_of(session_id), deps.pid));
    let body = format!("{}\n", json!({ "pid": deps.pid }));
    let created = deps.fs.write_file_exclusive(&marker, &body)?;
    Ok(HookAnnouncement {
        deps,
        dir,
        session_id: session_id.to_owned(),
        marker,
        created,
    })
}

/// Checks whether the transcript proves all `Stop` hooks finished cleanly at or after `marked_at` with no later conversation activity.
#[must_use]
pub fn stop_hooks_finished(text: &str, conversation_id: &str, marked_at: &str) -> bool {
    if !text.ends_with('\n') {
        return false;
    }
    let Some(marked_ms) = parse_iso_ms(marked_at) else {
        return false;
    };
    let mut lines = text.split('\n').collect::<Vec<_>>();
    // Drop the trailing empty slice after the closing '\n'.
    lines.pop();
    for line in lines.into_iter().rev() {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let Some(obj) = record.as_object() else {
            return false;
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return false;
        };
        if matches!(kind, "user" | "assistant" | "attachment") {
            return false;
        }
        if kind == "system"
            && obj.get("subtype").and_then(Value::as_str) == Some("stop_hook_summary")
        {
            let Some(sid) = obj.get("sessionId").and_then(Value::as_str) else {
                return false;
            };
            let Some(ts) = obj.get("timestamp").and_then(Value::as_str) else {
                return false;
            };
            if !is_instant(ts) {
                return false;
            }
            if obj.get("preventedContinuation") != Some(&Value::Bool(false)) {
                return false;
            }
            if obj.get("stopReason").and_then(Value::as_str) != Some("") {
                return false;
            }
            let Some(errors) = obj.get("hookErrors").and_then(Value::as_array) else {
                return false;
            };
            if !errors.is_empty() {
                return false;
            }
            let Some(ts_ms) = parse_iso_ms(ts) else {
                return false;
            };
            return sid == conversation_id && ts_ms >= marked_ms;
        }
    }
    false
}
