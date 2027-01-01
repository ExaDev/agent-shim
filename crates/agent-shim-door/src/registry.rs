//! In-memory capability & session registry cache backed by `frontdoor/sessions/`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::capability::is_live_capability;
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

    /// Keeps a record's contents under its stat. One that could not be read just now is not kept, and fails the lookup it was read for.
    fn load_entry(
        &self,
        inner: &mut RegistryInner,
        name: &str,
        stat: FileFingerprint,
    ) -> io::Result<()> {
        match read_front_door_session_record(self.fs.as_ref(), &self.sessions_dir, name, true) {
            Ok(record) => {
                inner.known.insert(
                    name.to_owned(),
                    CachedEntry {
                        stat: Some(stat),
                        record,
                    },
                );
                Ok(())
            }
            Err(error) => {
                inner.known.remove(name);
                Err(error)
            }
        }
    }

    /// Brings the view up to the directory as it is now, and says whether that changed anything.
    ///
    /// # Errors
    ///
    /// Returns the error of a read that failed, which says nothing of which launches are live.
    fn reconcile(&self, inner: &mut RegistryInner) -> io::Result<bool> {
        let names: HashSet<String> = self
            .fs
            .readdir(&self.sessions_dir)?
            .into_iter()
            .filter(|n| is_session_record_name(n))
            .collect();
        let held = inner.known.len();
        inner.known.retain(|name, _| names.contains(name));
        let mut changed = inner.known.len() != held;
        let mut failed = None;
        for name in &names {
            let held_stat = inner.known.get(name).and_then(|e| e.stat);
            let loaded = match self.fs.lstat_fingerprint(&self.sessions_dir.join(name)) {
                Ok(None) => {
                    changed |= inner.known.remove(name).is_some();
                    Ok(())
                }
                Ok(Some(fp)) if same_stat(held_stat, fp) => Ok(()),
                Ok(Some(fp)) => {
                    changed = true;
                    self.load_entry(inner, name, fp)
                }
                Err(error) => Err(error),
            };
            failed = loaded.err().or(failed);
        }
        if changed {
            inner.rebuild_indexes();
        }
        // What was read stands, so one unreadable record hides no other launch for good.
        failed.map_or(Ok(changed), Err)
    }

    /// What `find` finds in the view, after one look at the directory when it finds nothing.
    fn found<T>(&self, find: impl Fn(&RegistryInner) -> Option<T>) -> io::Result<Option<T>> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("registry lock poisoned"))?;
        if let Some(found) = find(&inner) {
            return Ok(Some(found));
        }
        let reconciled = self.reconcile(&mut inner);
        match find(&inner) {
            Some(found) => Ok(Some(found)),
            None => reconciled.map(|_| None),
        }
    }

    /// Whether `token` belongs to a live launch, compared in constant time. A launch just registered is found on its first request.
    ///
    /// # Errors
    ///
    /// Returns the error of a registry that could not be read just now, when nothing already read holds the token.
    pub fn admits(&self, token: &str) -> io::Result<bool> {
        let found = self.found(|inner| {
            let live: Vec<&str> = inner.tokens.iter().map(String::as_str).collect();
            is_live_capability(token, &live).then_some(())
        })?;
        Ok(found.is_some())
    }

    fn session_of_token(&self, token: &str) -> io::Result<Option<FrontDoorSession>> {
        self.found(|inner| inner.by_token.get(token).cloned())
    }

    /// Identity directory id bound to `token`.
    ///
    /// # Errors
    ///
    /// As [`Self::admits`].
    pub fn identity_of(&self, token: &str) -> io::Result<Option<String>> {
        Ok(self.session_of_token(token)?.and_then(|r| r.identity))
    }

    /// The models block the launch of `session_id` resolved for itself.
    ///
    /// # Errors
    ///
    /// As [`Self::admits`].
    pub fn models_of(&self, session_id: &str) -> io::Result<Option<Value>> {
        let record = self.found(|inner| inner.by_session_id.get(session_id).cloned())?;
        Ok(record.and_then(|r| r.models))
    }

    /// The launch owning `token`, when its record names a session.
    ///
    /// # Errors
    ///
    /// As [`Self::admits`].
    pub fn launch_of_token(&self, token: &str) -> io::Result<Option<FrontDoorLaunch>> {
        Ok(self
            .session_of_token(token)?
            .filter(|r| r.session_id.is_some())
            .map(|r| FrontDoorLaunch {
                pid: r.pid,
                started_at: r.started_at,
            }))
    }

    /// Whether `launch` still has an entry.
    ///
    /// # Errors
    ///
    /// As [`Self::admits`].
    pub fn holds_launch(&self, launch: FrontDoorLaunch) -> io::Result<bool> {
        let key = launch_key_of(launch);
        let found = self.found(|inner| inner.launches.contains(&key).then_some(()))?;
        Ok(found.is_some())
    }

    /// The Claude Code version recorded for `launch`.
    ///
    /// # Errors
    ///
    /// As [`Self::admits`].
    pub fn claude_version_of(&self, launch: FrontDoorLaunch) -> io::Result<Option<String>> {
        let key = launch_key_of(launch);
        let record = self.found(|inner| inner.by_launch.get(&key).cloned())?;
        Ok(record.and_then(|r| r.claude_version))
    }

    /// The configuration directory recorded for the launch presenting `token`.
    ///
    /// # Errors
    ///
    /// As [`Self::admits`].
    pub fn config_dir_of(&self, token: &str) -> io::Result<Option<String>> {
        Ok(self.session_of_token(token)?.and_then(|r| r.config_dir))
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
                self.load_entry(&mut inner, &name, fp)?;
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

        assert!(!reg.admits("unknown").unwrap());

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
        assert!(reg.admits("cap-201").unwrap());
        assert_eq!(
            reg.identity_of("cap-201").unwrap().as_deref(),
            Some("id-work")
        );
        assert_eq!(
            reg.models_of("sess-201").unwrap(),
            Some(json!({"hide": ["m1"]}))
        );
        assert_eq!(
            reg.launch_of_token("cap-201").unwrap(),
            Some(FrontDoorLaunch {
                pid: 201,
                started_at: 1000
            })
        );
        assert!(
            reg.holds_launch(FrontDoorLaunch {
                pid: 201,
                started_at: 1000
            })
            .unwrap()
        );
        assert_eq!(
            reg.claude_version_of(FrontDoorLaunch {
                pid: 201,
                started_at: 1000
            })
            .unwrap()
            .as_deref(),
            Some("2.1.50")
        );
        assert_eq!(
            reg.config_dir_of("cap-201").unwrap().as_deref(),
            Some("/home/u/.claude")
        );

        // Forget synchronously refuses token and drop launch tracking.
        reg.forget(&[201]);
        // (File still exists on disk until pruned; if removed on disk too, admits returns false)
        std::fs::remove_file(tmp.0.join("201.json")).unwrap();
        assert!(!reg.admits("cap-201").unwrap());
        assert!(reg.rescan().unwrap().is_empty());
    }
}
