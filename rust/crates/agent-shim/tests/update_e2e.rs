//! Integration and end-to-end tests for `agent_shim::update`:
//! semver & release tag parsing, native `agent-shim-macos-x64` asset selection,
//! install-channel detection, PID lock/reaper, verified atomic replacement, 24h cooldown
//! launch hook with suppression, `config.json` `--mode` patching, `--restart-door`,
//! and real loopback HTTP redirect download verification via `RealUpdateHttpPort` + `RealUpdateFsPort`.
//!
//! All disk state is isolated strictly under `std::env::temp_dir()`.

use std::cmp::Ordering as SemverOrdering;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim::launcher::claude::LaunchUpdateNotice;
use agent_shim::update::commands::{
    RealUpdateFsPort, RealUpdateHttpPort, UpdateCommandOptions, format_update_report,
    run_update_command,
};
use agent_shim::update::launch_hook::{
    UPDATE_CHECK_COOLDOWN_MS, UpdateLaunchPort, UpdateMode, resolve_update_mode,
    run_launch_update_check, update_check_due, update_notify_line,
};
use agent_shim::update::self_update::{
    DOWNLOAD_BASE_URL, EXECUTABLE_MODE, LATEST_RELEASE_URL, NpmChannelReason, SelfUpdateOptions,
    UpdateAction, UpdateChannel, UpdateError, UpdateFsPort, UpdateFuture, UpdateHttpPort,
    UpdatePorts, acquire_update_lock, channel_refusal_message, compare_versions, detect_channel,
    release_tag_from_url, run_self_update, select_asset,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_door::ensure::RestartFrontDoorResult;
use agent_shim_net::http_client::{ListenSource, full_body};
use agent_shim_net::http_server::{HttpServerHandler, start_http_server};
use http::header::LOCATION;
use http::{Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Notify;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shim-update-e2e-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.path.to_string_lossy())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn semver_tag_asset_and_channel_classification_match_contract() {
    // Numeric semver comparison (never lexicographic `1.9` vs `1.10`).
    assert_eq!(
        compare_versions("1.10.0", "1.9.0"),
        Ok(SemverOrdering::Greater)
    );
    assert_eq!(
        compare_versions("2.0.0", "1.99.99"),
        Ok(SemverOrdering::Greater)
    );
    assert_eq!(
        compare_versions("19.0.0", "19.0.0"),
        Ok(SemverOrdering::Equal)
    );
    assert_eq!(compare_versions("1.2.3", "1.2.4"), Ok(SemverOrdering::Less));
    assert!(compare_versions("v1.2.3", "1.2.3").is_err());
    assert!(compare_versions("1.2", "1.2.3").is_err());
    assert!(compare_versions("1.2.3-rc1", "1.2.3").is_err());

    // Release redirect URL parsing.
    assert_eq!(
        release_tag_from_url("https://github.com/ExaDev/agent-shim/releases/tag/v19.0.0"),
        Some("19.0.0".to_owned())
    );
    assert_eq!(
        release_tag_from_url("https://github.com/ExaDev/agent-shim/releases/tag/v1.2.3?foo=bar"),
        Some("1.2.3".to_owned())
    );
    assert_eq!(
        release_tag_from_url("https://github.com/ExaDev/agent-shim/releases/latest"),
        None
    );
    assert_eq!(
        release_tag_from_url("https://github.com/ExaDev/agent-shim/releases/tag/v19.0.0-beta.1"),
        None
    );

    // Asset table: first-class native macOS x64 + arm64 + Linux arm64/x64.
    assert_eq!(
        select_asset("darwin", "arm64"),
        Some("agent-shim-macos-arm64")
    );
    assert_eq!(
        select_asset("macos", "aarch64"),
        Some("agent-shim-macos-arm64")
    );
    assert_eq!(select_asset("darwin", "x64"), Some("agent-shim-macos-x64"));
    assert_eq!(
        select_asset("macos", "x86_64"),
        Some("agent-shim-macos-x64")
    );
    assert_eq!(select_asset("linux", "x64"), Some("agent-shim-linux-x64"));
    assert_eq!(
        select_asset("linux", "x86_64"),
        Some("agent-shim-linux-x64")
    );
    assert_eq!(
        select_asset("linux", "arm64"),
        Some("agent-shim-linux-arm64")
    );
    assert_eq!(
        select_asset("linux", "aarch64"),
        Some("agent-shim-linux-arm64")
    );
    assert_eq!(select_asset("win32", "x64"), None);
    assert_eq!(select_asset("linux", "ppc64le"), None);

    // Channel classification ordering matches `src/update/update.ts`.
    assert_eq!(
        detect_channel(
            "darwin",
            "arm64",
            "/opt/homebrew/Cellar/agent-shim/1.0.0/libexec/node_modules/.bin/agent-shim",
            None
        ),
        UpdateChannel::Brew
    );
    assert_eq!(
        detect_channel(
            "darwin",
            "arm64",
            "/opt/homebrew/lib/node_modules/@exadev/agent-shim/bin/agent-shim.js",
            None
        ),
        UpdateChannel::Npm(NpmChannelReason::NodeModules)
    );
    assert_eq!(
        detect_channel("linux", "x64", "/usr/local/bin/agent-shim", Some("#!")),
        UpdateChannel::Npm(NpmChannelReason::Script)
    );
    assert_eq!(
        detect_channel("win32", "x64", r"C:\scoop\shims\agent-shim.exe", Some("MZ")),
        UpdateChannel::Scoop
    );
    assert_eq!(
        detect_channel(
            "darwin",
            "x64",
            "/Users/alice/.local/bin/agent-shim",
            Some("\u{00cf}\u{00fa}")
        ),
        UpdateChannel::SelfManaged
    );
    assert_eq!(
        detect_channel(
            "darwin",
            "arm64",
            "/Users/alice/.local/bin/agent-shim",
            Some("\u{00cf}\u{00fa}")
        ),
        UpdateChannel::SelfManaged
    );
    assert_eq!(
        detect_channel(
            "linux",
            "x86_64",
            "/home/alice/.local/bin/agent-shim",
            Some("\u{007f}E")
        ),
        UpdateChannel::SelfManaged
    );

    assert_eq!(channel_refusal_message(UpdateChannel::SelfManaged), None);
    assert!(
        channel_refusal_message(UpdateChannel::Brew)
            .expect("brew msg")
            .contains("brew upgrade agent-shim")
    );
    assert!(
        channel_refusal_message(UpdateChannel::Npm(NpmChannelReason::Script))
            .expect("script msg")
            .contains("npm install -g agent-shim@latest")
    );
    assert!(
        channel_refusal_message(UpdateChannel::Scoop)
            .expect("scoop msg")
            .contains("scoop update agent-shim")
    );
}

#[derive(Default)]
struct MemoryUpdateState {
    files: BTreeMap<String, Vec<u8>>,
    symlinks: BTreeMap<String, String>,
    modes: BTreeMap<String, u32>,
    temp_dirs: Vec<String>,
    removed: Vec<String>,
    temp_seq: usize,
}

#[derive(Default)]
struct MemoryUpdateFs {
    state: Mutex<MemoryUpdateState>,
}

impl MemoryUpdateFs {
    fn put_file(&self, path: &str, bytes: &[u8]) {
        self.state
            .lock()
            .expect("lock")
            .files
            .insert(path.to_owned(), bytes.to_vec());
    }

    fn get_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.state.lock().expect("lock").files.get(path).cloned()
    }

    fn mode_of(&self, path: &str) -> Option<u32> {
        self.state.lock().expect("lock").modes.get(path).copied()
    }

    fn contains(&self, path: &str) -> bool {
        self.state.lock().expect("lock").files.contains_key(path)
    }
}

impl UpdateFsPort for MemoryUpdateFs {
    fn realpath(&self, target: &str) -> Result<String, String> {
        let guard = self.state.lock().expect("lock");
        Ok(guard
            .symlinks
            .get(target)
            .cloned()
            .unwrap_or_else(|| target.to_owned()))
    }

    fn read_file_utf8(&self, file_path: &str) -> Result<Option<String>, String> {
        let guard = self.state.lock().expect("lock");
        Ok(guard
            .files
            .get(file_path)
            .map(|b| String::from_utf8_lossy(b).into_owned()))
    }

    fn read_file_bytes(&self, file_path: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(self
            .state
            .lock()
            .expect("lock")
            .files
            .get(file_path)
            .cloned())
    }

    fn read_file_head(&self, file_path: &str, length: usize) -> Result<Option<String>, String> {
        let guard = self.state.lock().expect("lock");
        let Some(bytes) = guard.files.get(file_path) else {
            return Ok(None);
        };
        let end = length.min(bytes.len());
        Ok(Some(bytes[..end].iter().map(|&b| char::from(b)).collect()))
    }

    fn write_file_utf8(&self, file_path: &str, contents: &str) -> Result<(), String> {
        self.write_file_bytes(file_path, contents.as_bytes())
    }

    fn write_file_bytes(&self, file_path: &str, contents: &[u8]) -> Result<(), String> {
        self.state
            .lock()
            .expect("lock")
            .files
            .insert(file_path.to_owned(), contents.to_vec());
        Ok(())
    }

    fn write_file_exclusive(&self, file_path: &str, contents: &str) -> Result<bool, String> {
        let mut guard = self.state.lock().expect("lock");
        if guard.files.contains_key(file_path) {
            return Ok(false);
        }
        guard
            .files
            .insert(file_path.to_owned(), contents.as_bytes().to_vec());
        Ok(true)
    }

    fn unlink(&self, file_path: &str) -> Result<(), String> {
        let mut guard = self.state.lock().expect("lock");
        guard.files.remove(file_path);
        guard.modes.remove(file_path);
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        let mut guard = self.state.lock().expect("lock");
        let data = guard
            .files
            .remove(from)
            .ok_or_else(|| format!("ENOENT renaming {from}"))?;
        guard.files.insert(to.to_owned(), data);
        if let Some(m) = guard.modes.remove(from) {
            guard.modes.insert(to.to_owned(), m);
        }
        Ok(())
    }

    fn chmod(&self, file_path: &str, mode: u32) -> Result<(), String> {
        let mut guard = self.state.lock().expect("lock");
        if !guard.files.contains_key(file_path) {
            return Err(format!("ENOENT chmod {file_path}"));
        }
        guard.modes.insert(file_path.to_owned(), mode);
        Ok(())
    }

    fn mkdtemp(&self) -> Result<String, String> {
        let mut guard = self.state.lock().expect("lock");
        guard.temp_seq += 1;
        let dir = format!("/tmp/mock-update-{}", guard.temp_seq);
        guard.temp_dirs.push(dir.clone());
        Ok(dir)
    }

    fn rm_recursive(&self, target_path: &str) -> Result<(), String> {
        let mut guard = self.state.lock().expect("lock");
        guard.removed.push(target_path.to_owned());
        let prefix = format!("{target_path}/");
        guard
            .files
            .retain(|k, _| !k.starts_with(&prefix) && k != target_path);
        Ok(())
    }
}

struct MockUpdateHttp {
    effective: Result<String, String>,
    downloads: BTreeMap<String, Result<Vec<u8>, String>>,
    effective_calls: AtomicUsize,
    download_urls: Mutex<Vec<String>>,
}

impl UpdateHttpPort for MockUpdateHttp {
    fn effective_url<'a>(&'a self, _url: &'a str) -> UpdateFuture<'a, Result<String, String>> {
        self.effective_calls.fetch_add(1, Ordering::SeqCst);
        let res = self.effective.clone();
        Box::pin(async move { res })
    }

    fn download<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<Vec<u8>, String>> {
        self.download_urls
            .lock()
            .expect("lock")
            .push(url.to_owned());
        let res = self
            .downloads
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(format!("unexpected download URL {url}")));
        Box::pin(async move { res })
    }
}

#[test]
fn update_lock_handles_live_stale_corrupt_and_drop_cleanup() {
    let fs = MemoryUpdateFs::default();
    let lock_path = "/state/update.lock";

    // Acquire fresh lock and release explicitly.
    {
        let guard = acquire_update_lock(&fs, &|_| true, 100, lock_path).expect("acquire");
        assert_eq!(
            fs.read_file_utf8(lock_path).expect("read").as_deref(),
            Some("100\n")
        );
        guard.release();
        assert!(!fs.contains(lock_path));
    }

    // Refuse when another live PID holds lock.
    fs.put_file(lock_path, b"222\n");
    let conflict = acquire_update_lock(&fs, &|pid| pid == 222, 100, lock_path)
        .err()
        .expect("live lock must fail");
    assert!(matches!(conflict, UpdateError::Conflict(msg) if msg.contains("222")));

    // Reap stale dead-PID lock, then verify Drop unlocks automatically.
    {
        let _guard = acquire_update_lock(&fs, &|_| false, 101, lock_path).expect("reap dead");
        assert_eq!(
            fs.read_file_utf8(lock_path).expect("read").as_deref(),
            Some("101\n")
        );
    }
    assert!(!fs.contains(lock_path));

    // Reap corrupt non-numeric lock.
    fs.put_file(lock_path, b"not-a-pid");
    let guard = acquire_update_lock(&fs, &|_| true, 102, lock_path).expect("reap corrupt");
    assert_eq!(
        fs.read_file_utf8(lock_path).expect("read").as_deref(),
        Some("102\n")
    );
    drop(guard);
    assert!(!fs.contains(lock_path));
}

#[tokio::test]
async fn run_self_update_covers_current_check_only_install_mismatch_refusal_and_conflict() {
    let exe_link = "/usr/local/bin/claude-use";
    let exe_real = "/usr/local/bin/agent-shim";
    let lock_path = "/state/update.lock";
    let asset = "agent-shim-macos-x64";
    let asset_url = format!("{DOWNLOAD_BASE_URL}/{asset}");
    let sha_url = format!("{asset_url}.sha256");

    let new_bytes = b"\xcf\xfa\xed\xfe-native-macos-x64-binary";
    let digest = hex(&sha256(new_bytes));
    let sidecar = format!("{digest}  {asset}\n");

    let fs = MemoryUpdateFs::default();
    fs.state
        .lock()
        .expect("lock")
        .symlinks
        .insert(exe_link.to_owned(), exe_real.to_owned());
    fs.put_file(exe_real, b"\xcf\xfa\xed\xfe-old");

    let base_opts = |check_only: bool, current: &str| SelfUpdateOptions {
        current_version: current.to_owned(),
        platform: "darwin".to_owned(),
        arch: "x64".to_owned(),
        executable_path: exe_link.to_owned(),
        lock_path: lock_path.to_owned(),
        check_only,
        pid: 4242,
    };

    // 1. Current or ahead never downgrades and never downloads.
    let http_equal = MockUpdateHttp {
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v18.0.0".to_owned()),
        downloads: BTreeMap::new(),
        effective_calls: AtomicUsize::new(0),
        download_urls: Mutex::new(Vec::new()),
    };
    let ports_eq = UpdatePorts {
        http: &http_equal,
        fs: &fs,
        is_process_alive: &|_| false,
    };
    let rep_ahead = run_self_update(&ports_eq, &base_opts(false, "19.0.0"))
        .await
        .expect("ahead");
    assert_eq!(rep_ahead.action, UpdateAction::Current);
    assert_eq!(rep_ahead.latest, "19.0.0");
    assert!(http_equal.download_urls.lock().expect("lock").is_empty());

    // 2. --check reports Available without downloading or touching lock.
    let http_newer = MockUpdateHttp {
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v20.0.0".to_owned()),
        downloads: BTreeMap::from([
            (asset_url.clone(), Ok(new_bytes.to_vec())),
            (sha_url.clone(), Ok(sidecar.as_bytes().to_vec())),
        ]),
        effective_calls: AtomicUsize::new(0),
        download_urls: Mutex::new(Vec::new()),
    };
    let ports_newer = UpdatePorts {
        http: &http_newer,
        fs: &fs,
        is_process_alive: &|_| false,
    };
    let rep_avail = run_self_update(&ports_newer, &base_opts(true, "19.0.0"))
        .await
        .expect("check available");
    assert_eq!(rep_avail.action, UpdateAction::Available);
    assert_eq!(rep_avail.latest, "20.0.0");
    assert!(http_newer.download_urls.lock().expect("lock").is_empty());

    // 3. Full update installs atomically over realpath target with 0o755 mode & cleans temp/lock.
    let rep_updated = run_self_update(&ports_newer, &base_opts(false, "19.0.0"))
        .await
        .expect("full update");
    assert_eq!(rep_updated.action, UpdateAction::Updated);
    assert_eq!(fs.get_bytes(exe_real).as_deref(), Some(&new_bytes[..]));
    assert_eq!(fs.mode_of(exe_real), Some(EXECUTABLE_MODE));
    assert!(!fs.contains(lock_path));
    assert!(!fs.state.lock().expect("lock").removed.is_empty());
    assert_eq!(
        *http_newer.download_urls.lock().expect("lock"),
        vec![asset_url.clone(), sha_url.clone()]
    );

    // 4. Checksum mismatch leaves target binary untouched and cleans temp & lock.
    fs.put_file(exe_real, b"\xcf\xfa\xed\xfe-preserved");
    let http_bad_sha = MockUpdateHttp {
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v21.0.0".to_owned()),
        downloads: BTreeMap::from([
            (asset_url, Ok(new_bytes.to_vec())),
            (
                sha_url,
                Ok(
                    b"0000000000000000000000000000000000000000000000000000000000000000  asset\n"
                        .to_vec(),
                ),
            ),
        ]),
        effective_calls: AtomicUsize::new(0),
        download_urls: Mutex::new(Vec::new()),
    };
    let ports_bad_sha = UpdatePorts {
        http: &http_bad_sha,
        fs: &fs,
        is_process_alive: &|_| false,
    };
    let err = run_self_update(&ports_bad_sha, &base_opts(false, "19.0.0"))
        .await
        .expect_err("bad sha fails");
    assert!(matches!(err, UpdateError::Download(msg) if msg.contains("checksum mismatch")));
    assert_eq!(
        fs.get_bytes(exe_real).as_deref(),
        Some(&b"\xcf\xfa\xed\xfe-preserved"[..])
    );
    assert!(!fs.contains(lock_path));

    // 5. Channel refusal happens before any network lookup; live lock fails with Conflict.
    let brew_opts = SelfUpdateOptions {
        executable_path: "/opt/homebrew/Cellar/agent-shim/19.0.0/bin/agent-shim".to_owned(),
        ..base_opts(false, "19.0.0")
    };
    fs.put_file(&brew_opts.executable_path, b"ELF");
    let http_count_check = MockUpdateHttp {
        effective: Ok(LATEST_RELEASE_URL.to_owned()),
        downloads: BTreeMap::new(),
        effective_calls: AtomicUsize::new(0),
        download_urls: Mutex::new(Vec::new()),
    };
    let ports_count = UpdatePorts {
        http: &http_count_check,
        fs: &fs,
        is_process_alive: &|pid| pid == 777,
    };
    let ch_err = run_self_update(&ports_count, &brew_opts)
        .await
        .expect_err("brew channel rejected");
    assert!(matches!(ch_err, UpdateError::Channel(msg) if msg.contains("brew upgrade agent-shim")));
    assert_eq!(http_count_check.effective_calls.load(Ordering::SeqCst), 0);

    fs.put_file(lock_path, b"777\n");
    let ports_conflict = UpdatePorts {
        http: &http_newer,
        fs: &fs,
        is_process_alive: &|pid| pid == 777,
    };
    let conflict_res = run_self_update(&ports_conflict, &base_opts(false, "19.0.0"))
        .await
        .expect_err("live lock");
    assert!(matches!(conflict_res, UpdateError::Conflict(_)));
}

#[derive(Default)]
struct MockLaunchState {
    events: Vec<String>,
    stamp: Option<String>,
    detached: Vec<Vec<String>>,
    errs: Vec<String>,
}

struct MockLaunchPort {
    now_ms: f64,
    effective: Result<String, String>,
    gate: Option<Arc<Notify>>,
    state: Mutex<MockLaunchState>,
}

impl UpdateLaunchPort for MockLaunchPort {
    fn effective_url<'a>(
        &'a self,
        _url: &'a str,
    ) -> agent_shim::update::launch_hook::LaunchUpdateFuture<'a> {
        Box::pin(async move {
            self.state
                .lock()
                .expect("lock")
                .events
                .push("http".to_owned());
            if let Some(ref gate) = self.gate {
                gate.notified().await;
            }
            self.effective.clone()
        })
    }

    fn read_stamp(&self, _file_path: &str) -> Result<Option<String>, String> {
        Ok(self.state.lock().expect("lock").stamp.clone())
    }

    fn write_stamp(&self, _file_path: &str, contents: &str) -> Result<(), String> {
        let mut g = self.state.lock().expect("lock");
        g.events.push("write_stamp".to_owned());
        g.stamp = Some(contents.to_owned());
        Ok(())
    }

    fn now_ms(&self) -> f64 {
        self.now_ms
    }

    fn spawn_detached(&self, args: &[&str]) {
        self.state
            .lock()
            .expect("lock")
            .detached
            .push(args.iter().map(|s| (*s).to_owned()).collect());
    }

    fn write_err(&self, line: &str) {
        self.state.lock().expect("lock").errs.push(line.to_owned());
    }
}

#[tokio::test]
async fn launch_update_hook_enforces_cooldown_stamps_early_suppresses_late_and_spawns_auto() {
    assert_eq!(resolve_update_mode(None), UpdateMode::Off);
    assert_eq!(
        resolve_update_mode(Some(&json!({ "update": { "mode": "notify" } }))),
        UpdateMode::Notify
    );
    assert_eq!(
        resolve_update_mode(Some(&json!({ "update": { "mode": "auto" } }))),
        UpdateMode::Auto
    );
    assert_eq!(
        resolve_update_mode(Some(&json!({ "update": { "mode": "weird" } }))),
        UpdateMode::Off
    );

    let now = 1_776_000_000_000.0;
    assert!(update_check_due(None, now, None));
    assert!(update_check_due(Some("   "), now, None));
    assert!(update_check_due(Some("garbage"), now, None));
    // Future stamp or expired stamp -> due; recent stamp -> not due.
    assert!(update_check_due(
        Some(&agent_shim_core::iso_time::iso_of(now + 60_000.0).expect("iso")),
        now,
        None
    ));
    assert!(update_check_due(
        Some(&agent_shim_core::iso_time::iso_of(now - UPDATE_CHECK_COOLDOWN_MS).expect("iso")),
        now,
        None
    ));
    assert!(!update_check_due(
        Some(&agent_shim_core::iso_time::iso_of(now - 60_000.0).expect("iso")),
        now,
        None
    ));

    // Off mode does nothing at all.
    let off_port = Arc::new(MockLaunchPort {
        now_ms: now,
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v99.0.0".to_owned()),
        gate: None,
        state: Mutex::new(MockLaunchState::default()),
    });
    let _n: LaunchUpdateNotice = run_launch_update_check(
        UpdateMode::Off,
        "/tmp/stamp",
        "19.0.0",
        Some(off_port.clone()),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(off_port.state.lock().expect("lock").events.is_empty());

    // Fresh stamp skips HTTP lookup.
    let fresh_port = Arc::new(MockLaunchPort {
        now_ms: now,
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v99.0.0".to_owned()),
        gate: None,
        state: Mutex::new(MockLaunchState {
            stamp: Some(agent_shim_core::iso_time::iso_of(now - 10_000.0).expect("iso")),
            ..MockLaunchState::default()
        }),
    });
    let _ = run_launch_update_check(
        UpdateMode::Notify,
        "/tmp/stamp",
        "19.0.0",
        Some(fresh_port.clone()),
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(fresh_port.state.lock().expect("lock").events.is_empty());

    // Due notify writes stamp BEFORE HTTP resolves, and prints notice line when child hasn't started.
    let notify_port = Arc::new(MockLaunchPort {
        now_ms: now,
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v20.1.0".to_owned()),
        gate: None,
        state: Mutex::new(MockLaunchState::default()),
    });
    let _ = run_launch_update_check(
        UpdateMode::Notify,
        "/tmp/stamp",
        "19.0.0",
        Some(notify_port.clone()),
    );
    assert_eq!(
        notify_port
            .state
            .lock()
            .expect("lock")
            .events
            .first()
            .map(String::as_str),
        Some("write_stamp")
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let st = notify_port.state.lock().expect("lock");
        assert_eq!(st.events, vec!["write_stamp", "http"]);
        assert_eq!(st.errs, vec![update_notify_line("19.0.0", "20.1.0")]);
        assert!(st.detached.is_empty());
    }

    // Calling mark_child_started before HTTP completes suppresses stderr noise while still
    // running auto detached update!
    let gate = Arc::new(Notify::new());
    let auto_port = Arc::new(MockLaunchPort {
        now_ms: now,
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v20.2.0".to_owned()),
        gate: Some(Arc::clone(&gate)),
        state: Mutex::new(MockLaunchState::default()),
    });
    let handle = run_launch_update_check(
        UpdateMode::Auto,
        "/tmp/stamp",
        "19.0.0",
        Some(auto_port.clone()),
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    (handle.mark_child_started)();
    gate.notify_one();
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let st = auto_port.state.lock().expect("lock");
        assert!(st.errs.is_empty(), "stderr suppressed after child start");
        assert_eq!(
            st.detached,
            vec![vec!["update".to_owned(), "--restart-door".to_owned()]]
        );
    }

    // Network failure is completely invisible.
    let err_port = Arc::new(MockLaunchPort {
        now_ms: now,
        effective: Err("offline".to_owned()),
        gate: None,
        state: Mutex::new(MockLaunchState::default()),
    });
    let _ = run_launch_update_check(
        UpdateMode::Auto,
        "/tmp/stamp",
        "19.0.0",
        Some(err_port.clone()),
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let st = err_port.state.lock().expect("lock");
        assert!(st.errs.is_empty());
        assert!(st.detached.is_empty());
    }
}

struct LocalhostRewriteHttp {
    base_url: String,
    inner: RealUpdateHttpPort,
}

impl LocalhostRewriteHttp {
    fn rewrite(&self, url: &str) -> String {
        if let Some(rest) = url.strip_prefix("https://github.com/ExaDev/agent-shim") {
            format!("{}{rest}", self.base_url)
        } else {
            url.to_owned()
        }
    }
}

impl UpdateHttpPort for LocalhostRewriteHttp {
    fn effective_url<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<String, String>> {
        let rewritten = self.rewrite(url);
        Box::pin(async move { self.inner.effective_url(&rewritten).await })
    }

    fn download<'a>(&'a self, url: &'a str) -> UpdateFuture<'a, Result<Vec<u8>, String>> {
        let rewritten = self.rewrite(url);
        Box::pin(async move { self.inner.download(&rewritten).await })
    }
}

#[tokio::test]
async fn update_command_patches_mode_restarts_only_on_updated_and_completes_real_http_redirect_e2e()
{
    let dir = TempDir::new("cmd-e2e");
    let paths = dir.paths();

    let dummy_http = MockUpdateHttp {
        effective: Ok("https://github.com/ExaDev/agent-shim/releases/tag/v19.0.0".to_owned()),
        downloads: BTreeMap::new(),
        effective_calls: AtomicUsize::new(0),
        download_urls: Mutex::new(Vec::new()),
    };
    let dummy_fs = MemoryUpdateFs::default();
    let dummy_ports = UpdatePorts {
        http: &dummy_http,
        fs: &dummy_fs,
        is_process_alive: &|_| false,
    };
    let dummy_self_opts = SelfUpdateOptions {
        current_version: "19.0.0".to_owned(),
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        executable_path: "/opt/bin/agent-shim".to_owned(),
        lock_path: "/tmp/unused.lock".to_owned(),
        check_only: false,
        pid: 1,
    };

    // Missing config creates exact `{ "update": { "mode": "notify" } }` with no extra keys.
    let mode_text = run_update_command(
        &paths,
        UpdateCommandOptions {
            mode: Some(UpdateMode::Notify),
            ..UpdateCommandOptions::default()
        },
        &dummy_self_opts,
        &dummy_ports,
        None,
    )
    .await
    .expect("set mode notify");
    assert_eq!(mode_text, "update mode set to notify");
    let created: Value = serde_json::from_str(
        &std::fs::read_to_string(&paths.global_config_file).expect("read created config"),
    )
    .expect("parse created");
    assert_eq!(created, json!({ "update": { "mode": "notify" } }));

    // Seed sibling config fields (including an unknown top-level key) and replace mode cleanly.
    std::fs::write(
        &paths.global_config_file,
        serde_json::to_string_pretty(&json!({
            "defaultConfigProfile": "base",
            "customNote": "keep",
            "update": { "mode": "notify" }
        }))
        .expect("json"),
    )
    .expect("seed config");

    let mode_json = run_update_command(
        &paths,
        UpdateCommandOptions {
            mode: Some(UpdateMode::Auto),
            json: true,
            ..UpdateCommandOptions::default()
        },
        &dummy_self_opts,
        &dummy_ports,
        None,
    )
    .await
    .expect("set mode auto json");
    let parsed_mode: Value = serde_json::from_str(&mode_json).expect("mode json");
    assert_eq!(parsed_mode["action"], "updated");
    assert_eq!(parsed_mode["value"]["mode"], "auto");

    let persisted: Value = serde_json::from_str(
        &std::fs::read_to_string(&paths.global_config_file).expect("read patched config"),
    )
    .expect("parse config");
    assert_eq!(persisted["defaultConfigProfile"], "base");
    assert_eq!(persisted["customNote"], "keep");
    assert_eq!(persisted["update"], json!({ "mode": "auto" }));

    // Verify `format_update_report` strings.
    assert_eq!(
        format_update_report(&agent_shim::update::self_update::UpdateReport {
            current: "19.0.0".to_owned(),
            latest: "19.0.0".to_owned(),
            action: UpdateAction::Current,
        }),
        "already at the latest release (19.0.0)"
    );
    assert_eq!(
        format_update_report(&agent_shim::update::self_update::UpdateReport {
            current: "19.0.0".to_owned(),
            latest: "20.0.0".to_owned(),
            action: UpdateAction::Available,
        }),
        "update available: 19.0.0 -> 20.0.0 (run `agent-shim update` to install it)"
    );
    assert_eq!(
        format_update_report(&agent_shim::update::self_update::UpdateReport {
            current: "19.0.0".to_owned(),
            latest: "20.0.0".to_owned(),
            action: UpdateAction::Updated,
        }),
        "updated agent-shim: 19.0.0 -> 20.0.0"
    );

    // Prepare throwaway target binary & loopback HTTP redirect server (`v19.0.0` -> `v99.0.0`).
    let target_bin = dir.path.join("bin").join("agent-shim");
    std::fs::create_dir_all(target_bin.parent().expect("bin parent")).expect("create bin dir");
    std::fs::write(&target_bin, b"\x7fELF-old-binary").expect("write old binary");

    let expected_asset = select_asset("linux", "x64").expect("linux x64 asset");
    let new_payload = b"\x7fELF-new-v99-binary-payload-0123456789".to_vec();
    let payload_sha = format!("{}  {expected_asset}\n", hex(&sha256(&new_payload)));
    let payload_for_srv = new_payload.clone();

    let handler: HttpServerHandler = Arc::new(move |req, _peer, _cancel| {
        let asset_bytes = payload_for_srv.clone();
        let sha_text = payload_sha.clone();
        Box::pin(async move {
            let path = req.uri().path();
            if path == "/releases/latest" {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(LOCATION, "/releases/tag/v99.0.0")
                    .body(full_body(""))
                    .expect("302 tag")
            } else if path == "/releases/tag/v99.0.0" {
                Response::builder()
                    .status(StatusCode::OK)
                    .body(full_body("<html>v99.0.0</html>"))
                    .expect("200 tag")
            } else if path == format!("/releases/latest/download/{expected_asset}") {
                Response::builder()
                    .status(StatusCode::TEMPORARY_REDIRECT)
                    .header(LOCATION, format!("/cdn/{expected_asset}"))
                    .body(full_body(""))
                    .expect("307 asset")
            } else if path == format!("/cdn/{expected_asset}") {
                Response::builder()
                    .status(StatusCode::OK)
                    .body(full_body(asset_bytes))
                    .expect("200 asset")
            } else if path == format!("/releases/latest/download/{expected_asset}.sha256") {
                Response::builder()
                    .status(StatusCode::OK)
                    .body(full_body(sha_text))
                    .expect("200 sha")
            } else {
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(full_body("not found"))
                    .expect("404")
            }
        })
    });

    let server = start_http_server(ListenSource::PreferredPort(None), None, handler)
        .await
        .expect("start loopback redirect server");
    let http = LocalhostRewriteHttp {
        base_url: format!("http://127.0.0.1:{}", server.port()),
        inner: RealUpdateHttpPort::new("19.0.0"),
    };
    let fs = RealUpdateFsPort;
    let ports = UpdatePorts {
        http: &http,
        fs: &fs,
        is_process_alive: &|pid| pid == std::process::id(),
    };
    let lock_in_fresh_subdir = dir.path.join("fresh-state").join("update.lock");
    let mut self_opts = SelfUpdateOptions {
        current_version: "19.0.0".to_owned(),
        platform: "linux".to_owned(),
        arch: "x64".to_owned(),
        executable_path: target_bin.to_string_lossy().into_owned(),
        lock_path: lock_in_fresh_subdir.to_string_lossy().into_owned(),
        check_only: true,
        pid: std::process::id(),
    };

    let restart_calls = Arc::new(AtomicUsize::new(0));
    let restart_cb = {
        let c = Arc::clone(&restart_calls);
        move |_paths: &LayoutPaths| {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(RestartFrontDoorResult::Restarted {
                previous_pid: 111,
                pid: 222,
            })
        }
    };

    // `--check --restart-door` must NOT restart door because action == Available.
    let check_out = run_update_command(
        &paths,
        UpdateCommandOptions {
            check: true,
            restart_door: true,
            mode: None,
            json: false,
        },
        &self_opts,
        &ports,
        Some(&restart_cb),
    )
    .await
    .expect("check command");
    assert!(check_out.contains("19.0.0 -> 99.0.0"));
    assert_eq!(restart_calls.load(Ordering::SeqCst), 0);

    // Full update with `--restart-door --json` follows HTTP redirects, atomically swaps binary,
    // chmods 0o755, cleans lock, and triggers door restart.
    self_opts.check_only = false;
    let updated_json = run_update_command(
        &paths,
        UpdateCommandOptions {
            check: false,
            restart_door: true,
            mode: None,
            json: true,
        },
        &self_opts,
        &ports,
        Some(&restart_cb),
    )
    .await
    .expect("full update e2e");
    let parsed_update: Value = serde_json::from_str(&updated_json).expect("update json");
    assert_eq!(parsed_update["action"], "updated");
    assert_eq!(parsed_update["current"], "19.0.0");
    assert_eq!(parsed_update["latest"], "99.0.0");
    assert_eq!(parsed_update["frontdoor"]["action"], "restarted");
    assert_eq!(parsed_update["frontdoor"]["previousPid"], 111);
    assert_eq!(parsed_update["frontdoor"]["pid"], 222);
    assert_eq!(restart_calls.load(Ordering::SeqCst), 1);

    assert_eq!(
        std::fs::read(&target_bin).expect("read replaced binary"),
        new_payload
    );
    #[cfg(unix)]
    {
        let meta = std::fs::metadata(&target_bin).expect("stat binary");
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
    }
    assert!(!lock_in_fresh_subdir.exists());

    // Re-running once already on v99.0.0 with `--restart-door` leaves door alone (`Current`).
    self_opts.current_version = "99.0.0".to_owned();
    let current_text = run_update_command(
        &paths,
        UpdateCommandOptions {
            check: false,
            restart_door: true,
            mode: None,
            json: false,
        },
        &self_opts,
        &ports,
        Some(&restart_cb),
    )
    .await
    .expect("already current");
    assert_eq!(current_text, "already at the latest release (99.0.0)");
    assert_eq!(restart_calls.load(Ordering::SeqCst), 1);

    // One more real update without `--json` exercises human restart output line.
    self_opts.current_version = "19.0.0".to_owned();
    let updated_text = run_update_command(
        &paths,
        UpdateCommandOptions {
            check: false,
            restart_door: true,
            mode: None,
            json: false,
        },
        &self_opts,
        &ports,
        Some(&restart_cb),
    )
    .await
    .expect("updated text output");
    assert_eq!(
        updated_text,
        "updated agent-shim: 19.0.0 -> 99.0.0\nfront door restarted: pid 111 -> 222"
    );
    assert_eq!(restart_calls.load(Ordering::SeqCst), 2);

    server.close().await;
}
