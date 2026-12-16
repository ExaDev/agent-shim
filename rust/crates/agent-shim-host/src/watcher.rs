//! Lightweight polling directory watcher (zero-dep replacement for `notify`).
//!
//! Uses metadata snapshots (`mtime`, `len`, inode, entry kind) and a background
//! thread with `Condvar` wakeup so `stop()` and `Drop` return immediately.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

/// Default interval between directory metadata polls (`50ms`).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Metadata fingerprint for one directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryStamp {
    /// Entry size in bytes.
    pub size: u64,
    /// Last modification timestamp in nanoseconds since Unix epoch.
    pub mtime_ns: i128,
    /// Inode number on Unix (`0` elsewhere).
    pub ino: u64,
    /// File kind tag (`1` file, `2` dir, `3` symlink, `4` other).
    pub kind_tag: u8,
}

/// Snapshot of matching filenames inside a watched directory.
pub type DirectorySnapshot = BTreeMap<String, EntryStamp>;

/// Collect metadata stamps for entries inside `dir` whose filename passes `filter`.
///
/// Returns `Ok(None)` when `dir` does not exist yet.
pub fn snapshot_directory(
    dir: &Path,
    filter: &dyn Fn(&str) -> bool,
) -> io::Result<Option<DirectorySnapshot>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut map = DirectorySnapshot::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !filter(&name) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let ft = meta.file_type();
        let kind_tag = if ft.is_file() {
            1
        } else if ft.is_dir() {
            2
        } else if ft.is_symlink() {
            3
        } else {
            4
        };
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(0));
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            meta.ino()
        };
        #[cfg(not(unix))]
        let ino = 0;

        map.insert(
            name,
            EntryStamp {
                size: meta.len(),
                mtime_ns,
                ino,
                kind_tag,
            },
        );
    }
    Ok(Some(map))
}

/// Background polling watcher for matching filenames in one directory.
pub struct DirectoryWatcher {
    stop_flag: Arc<AtomicBool>,
    signal: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl DirectoryWatcher {
    /// Start watching `dir`, tolerating its initial non-existence until created.
    pub fn watch_directory<F, C>(
        dir: PathBuf,
        poll_interval: Duration,
        filter: F,
        on_change: C,
    ) -> Self
    where
        F: Fn(&str) -> bool + Send + 'static,
        C: Fn() + Send + 'static,
    {
        let initial = snapshot_directory(&dir, &filter).ok().flatten();
        Self::spawn_loop(dir, poll_interval, initial, filter, on_change)
    }

    /// Start watching `dir`, returning an error immediately if `dir` does not
    /// exist or is not a directory.
    pub fn watch_existing_directory<F, C>(
        dir: PathBuf,
        poll_interval: Duration,
        filter: F,
        on_change: C,
    ) -> io::Result<Self>
    where
        F: Fn(&str) -> bool + Send + 'static,
        C: Fn() + Send + 'static,
    {
        let meta = std::fs::symlink_metadata(&dir)?;
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("watch target is not a directory: {}", dir.display()),
            ));
        }
        let initial = snapshot_directory(&dir, &filter)?;
        Ok(Self::spawn_loop(
            dir,
            poll_interval,
            initial,
            filter,
            on_change,
        ))
    }

    fn spawn_loop<F, C>(
        dir: PathBuf,
        poll_interval: Duration,
        mut last: Option<DirectorySnapshot>,
        filter: F,
        on_change: C,
    ) -> Self
    where
        F: Fn(&str) -> bool + Send + 'static,
        C: Fn() + Send + 'static,
    {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop_flag);
        let thread_signal = Arc::clone(&signal);
        let interval = poll_interval.max(Duration::from_millis(1));

        let handle = std::thread::spawn(move || {
            let (lock, cvar) = &*thread_signal;
            loop {
                {
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    if !*guard && !thread_stop.load(Ordering::Acquire) {
                        let res = cvar.wait_timeout(guard, interval);
                        guard = match res {
                            Ok((g, _)) => g,
                            Err(e) => e.into_inner().0,
                        };
                    }
                    if *guard || thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                }

                if let Ok(next) = snapshot_directory(&dir, &filter)
                    && next != last
                {
                    last = next;
                    on_change();
                }
            }
        });

        Self {
            stop_flag,
            signal,
            handle: Some(handle),
        }
    }

    /// Signal the background watcher thread to exit and wait for it to join.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.signal;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            *guard = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "agent-shim-host-watch-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&base);
        base
    }

    fn wait_for_at_least(counter: &AtomicUsize, target: usize) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if counter.load(Ordering::Acquire) >= target {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn watch_existing_detects_matching_changes_and_ignores_siblings() {
        let dir = temp_dir("existing");
        std::fs::create_dir_all(&dir).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let mut watcher = DirectoryWatcher::watch_existing_directory(
            dir.clone(),
            Duration::from_millis(10),
            |name| name == "target.json",
            move || {
                hits_clone.fetch_add(1, Ordering::AcqRel);
            },
        )
        .expect("watch existing");

        std::fs::write(dir.join("sibling.json"), b"ignored").unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(hits.load(Ordering::Acquire), 0);

        std::fs::write(dir.join("target.json"), b"v1").unwrap();
        assert!(wait_for_at_least(&hits, 1));

        std::fs::write(dir.join("target.json"), b"version-2-bigger").unwrap();
        assert!(wait_for_at_least(&hits, 2));

        std::fs::remove_file(dir.join("target.json")).unwrap();
        assert!(wait_for_at_least(&hits, 3));

        let stop_started = std::time::Instant::now();
        watcher.stop();
        assert!(stop_started.elapsed() < Duration::from_millis(200));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_directory_tolerates_missing_until_created_while_existing_fails() {
        let dir = temp_dir("deferred");
        assert!(
            DirectoryWatcher::watch_existing_directory(
                dir.clone(),
                Duration::from_millis(10),
                |_| true,
                || {},
            )
            .is_err()
        );

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let mut watcher = DirectoryWatcher::watch_directory(
            dir.clone(),
            Duration::from_millis(10),
            |name| name.ends_with(".state"),
            move || {
                hits_clone.fetch_add(1, Ordering::AcqRel);
            },
        );
        std::fs::create_dir_all(&dir).unwrap();
        assert!(wait_for_at_least(&hits, 1));

        std::fs::write(dir.join("a.state"), b"ready").unwrap();
        assert!(wait_for_at_least(&hits, 2));

        watcher.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
