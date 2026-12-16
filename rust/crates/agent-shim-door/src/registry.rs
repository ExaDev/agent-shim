//! In-memory capability & session registry cache backed by `frontdoor/sessions/`
//! matching `src/frontdoor/liveSessionRegistry.ts`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_shim_core::launcher_core::flags::is_live_capability;
use serde_json::Value;

use crate::state::{
    DoorFs, FileFingerprint, FrontDoorLaunch, FrontDoorSession, FrontDoorSessionSummary,
    is_session_record_name, launch_key_of, read_front_door_session_record, session_record_name,
    summary_of,
};

struct CachedEntry {
    stat: Option<FileFingerprint>,
    record: Option<FrontDoorSession>,
}

struct RegistryInner {
    known: HashMap<String, CachedEntry>,
    tokens: HashSet<String>,
    by_token: HashMap<String, FrontDoorSession>,
    by_session_id: HashMap<String, FrontDoorSession>,
    launches: HashSet<String>,
    by_launch: HashMap<String, FrontDoorSession>,
}

impl RegistryInner {
    fn new() -> Self {
        Self {
            known: HashMap::new(),
            tokens: HashSet::new(),
            by_token: HashMap::new(),
            by_session_id: HashMap::new(),
            launches: HashSet::new(),
            by_launch: HashMap::new(),
        }
    }

    fn rebuild_indexes(&mut self) {
        self.tokens.clear();
        self.by_token.clear();
        self.by_session_id.clear();
        self.launches.clear();
        self.by_launch.clear();
        for entry in self.known.values() {
            let Some(ref rec) = entry.record else {
                continue;
            };
            self.tokens.insert(rec.token.clone());
            self.by_token.insert(rec.token.clone(), rec.clone());
            if let Some(ref sid) = rec.session_id {
                self.by_session_id.insert(sid.clone(), rec.clone());
            }
            let key = launch_key_of(FrontDoorLaunch {
                pid: rec.pid,
                started_at: rec.started_at,
            });
            self.launches.insert(key.clone());
            self.by_launch.insert(key, rec.clone());
        }
    }
}

fn same_stat(recorded: Option<FileFingerprint>, current: FileFingerprint) -> bool {
    recorded.is_some_and(|r| r == current)
}

/// Thread-safe in-memory view over `<home>/frontdoor/sessions/` matching `LiveSessionRegistry`.
pub struct LiveSessionRegistry {
    fs: Arc<dyn DoorFs>,
    sessions_dir: PathBuf,
    inner: Mutex<RegistryInner>,
}

impl std::fmt::Debug for LiveSessionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSessionRegistry")
            .field("sessions_dir", &self.sessions_dir)
            .finish_non_exhaustive()
    }
}

impl LiveSessionRegistry {
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, sessions_dir: PathBuf) -> Self {
        Self {
            fs,
            sessions_dir,
            inner: Mutex::new(RegistryInner::new()),
        }
    }

    fn load_entry(&self, inner: &mut RegistryInner, name: &str, stat: FileFingerprint) {
        match read_front_door_session_record(self.fs.as_ref(), &self.sessions_dir, name, true) {
            Ok(record) => {
                inner.known.insert(
                    name.to_owned(),
                    CachedEntry {
                        stat: Some(stat),
                        record,
                    },
                );
            }
            Err(_) => {
                inner.known.remove(name);
            }
        }
    }

    fn reconcile(&self, inner: &mut RegistryInner) -> bool {
        let Ok(names_vec) = self.fs.readdir(&self.sessions_dir) else {
            return false;
        };
        let names: HashSet<String> = names_vec
            .into_iter()
            .filter(|n| is_session_record_name(n))
            .collect();
        let mut changed = false;

        let existing_keys: Vec<String> = inner.known.keys().cloned().collect();
        for key in existing_keys {
            if !names.contains(&key) {
                inner.known.remove(&key);
                changed = true;
            }
        }

        for name in &names {
            let held_stat = inner.known.get(name).and_then(|e| e.stat);
            let Ok(cur_stat) = self.fs.lstat_fingerprint(&self.sessions_dir.join(name)) else {
                continue;
            };
            match cur_stat {
                None => {
                    if inner.known.remove(name).is_some() {
                        changed = true;
                    }
                }
                Some(fp) => {
                    if !same_stat(held_stat, fp) {
                        self.load_entry(inner, name, fp);
                        changed = true;
                    }
                }
            }
        }

        if changed {
            inner.rebuild_indexes();
        }
        changed
    }

    /// Constant-time check whether `token` belongs to a registered live launch. Reconciles on miss
    /// so a just-launched session is admitted on its very first request.
    #[must_use]
    pub fn admits(&self, token: &str) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let check = |tokens: &HashSet<String>| {
            let live: Vec<&str> = tokens.iter().map(String::as_str).collect();
            is_live_capability(token, &live)
        };
        if check(&inner.tokens) {
            return true;
        }
        self.reconcile(&mut inner) && check(&inner.tokens)
    }

    /// Identity directory ID bound to `token` (reconciling on miss).
    #[must_use]
    pub fn identity_of(&self, token: &str) -> Option<String> {
        let mut inner = self.inner.lock().ok()?;
        if let Some(rec) = inner.by_token.get(token) {
            return rec.identity.clone();
        }
        if self.reconcile(&mut inner) {
            return inner.by_token.get(token).and_then(|r| r.identity.clone());
        }
        None
    }

    /// Resolved models override block for `session_id` (reconciling on miss).
    #[must_use]
    pub fn models_of(&self, session_id: &str) -> Option<Value> {
        let mut inner = self.inner.lock().ok()?;
        if let Some(rec) = inner.by_session_id.get(session_id) {
            return rec.models.clone();
        }
        if self.reconcile(&mut inner) {
            return inner
                .by_session_id
                .get(session_id)
                .and_then(|r| r.models.clone());
        }
        None
    }

    /// Live launch owning `token` when the session record specifies a `sessionId`.
    #[must_use]
    pub fn launch_of_token(&self, token: &str) -> Option<FrontDoorLaunch> {
        let mut inner = self.inner.lock().ok()?;
        let rec = if let Some(r) = inner.by_token.get(token) {
            r
        } else if self.reconcile(&mut inner) {
            inner.by_token.get(token)?
        } else {
            return None;
        };
        rec.session_id.as_ref().map(|_| FrontDoorLaunch {
            pid: rec.pid,
            started_at: rec.started_at,
        })
    }

    /// Whether `launch` still has an entry in the view/directory.
    #[must_use]
    pub fn holds_launch(&self, launch: FrontDoorLaunch) -> bool {
        let key = launch_key_of(launch);
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.launches.contains(&key) {
            return true;
        }
        self.reconcile(&mut inner) && inner.launches.contains(&key)
    }

    /// Recorded Claude Code binary version for `launch`, if any.
    #[must_use]
    pub fn claude_version_of(&self, launch: FrontDoorLaunch) -> Option<String> {
        let key = launch_key_of(launch);
        let mut inner = self.inner.lock().ok()?;
        if let Some(rec) = inner.by_launch.get(&key) {
            return rec.claude_version.clone();
        }
        if self.reconcile(&mut inner) {
            return inner
                .by_launch
                .get(&key)
                .and_then(|r| r.claude_version.clone());
        }
        None
    }

    /// Recorded configuration directory (`configDir`) for the launch presenting `token`.
    #[must_use]
    pub fn config_dir_of(&self, token: &str) -> Option<String> {
        let mut inner = self.inner.lock().ok()?;
        if let Some(rec) = inner.by_token.get(token) {
            return rec.config_dir.clone();
        }
        if self.reconcile(&mut inner) {
            return inner.by_token.get(token).and_then(|r| r.config_dir.clone());
        }
        None
    }

    /// Re-reads all session records in `sessions_dir`, replacing the cache and returning token-free
    /// summaries sorted ascending by PID.
    ///
    /// # Errors
    ///
    /// Returns any I/O error reading `sessions_dir`.
    pub fn rescan(&self) -> io::Result<Vec<FrontDoorSessionSummary>> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("registry lock poisoned"))?;
        inner.known.clear();
        for name in self.fs.readdir(&self.sessions_dir)? {
            if !is_session_record_name(&name) {
                continue;
            }
            if let Some(fp) = self.fs.lstat_fingerprint(&self.sessions_dir.join(&name))? {
                self.load_entry(&mut inner, &name, fp);
            }
        }
        inner.rebuild_indexes();
        let mut out: Vec<FrontDoorSessionSummary> = inner
            .known
            .values()
            .filter_map(|e| e.record.as_ref().map(summary_of))
            .collect();
        out.sort_by_key(|s| s.pid);
        Ok(out)
    }

    /// Drops `pids` synchronously so pruned capabilities stop being admitted immediately.
    pub fn forget(&self, pids: &[u32]) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        for &pid in pids {
            inner.known.remove(&session_record_name(pid));
        }
        inner.rebuild_indexes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{RealDoorFs, write_front_door_session};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("agent-shim-door-reg-{}-{n}", std::process::id()));
            let _ = std::fs::create_dir_all(&p);
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn registry_admits_reconciles_attributes_and_forgets() {
        let tmp = TempDir::new();
        let fs = Arc::new(RealDoorFs);
        let reg = LiveSessionRegistry::new(Arc::clone(&fs) as Arc<dyn DoorFs>, tmp.0.clone());

        assert!(!reg.admits("unknown"));

        write_front_door_session(
            fs.as_ref(),
            &tmp.0,
            &FrontDoorSession {
                pid: 201,
                started_at: 1000,
                token: "cap-201".to_owned(),
                supervisor_pid: Some(10),
                session_id: Some("sess-201".to_owned()),
                identity: Some("id-work".to_owned()),
                models: Some(json!({"hide": ["m1"]})),
                config_dir: Some("/home/u/.claude".to_owned()),
                claude_version: Some("2.1.50".to_owned()),
            },
        )
        .unwrap();

        // Newly written record is admitted immediately via reconcile without explicit rescan.
        assert!(reg.admits("cap-201"));
        assert_eq!(reg.identity_of("cap-201").as_deref(), Some("id-work"));
        assert_eq!(reg.models_of("sess-201"), Some(json!({"hide": ["m1"]})));
        assert_eq!(
            reg.launch_of_token("cap-201"),
            Some(FrontDoorLaunch {
                pid: 201,
                started_at: 1000
            })
        );
        assert!(reg.holds_launch(FrontDoorLaunch {
            pid: 201,
            started_at: 1000
        }));
        assert_eq!(
            reg.claude_version_of(FrontDoorLaunch {
                pid: 201,
                started_at: 1000
            })
            .as_deref(),
            Some("2.1.50")
        );
        assert_eq!(
            reg.config_dir_of("cap-201").as_deref(),
            Some("/home/u/.claude")
        );

        // Forget synchronously refuses token and drop launch tracking.
        reg.forget(&[201]);
        // (File still exists on disk until pruned; if removed on disk too, admits returns false)
        std::fs::remove_file(tmp.0.join("201.json")).unwrap();
        assert!(!reg.admits("cap-201"));
        assert!(reg.rescan().unwrap().is_empty());
    }
}
