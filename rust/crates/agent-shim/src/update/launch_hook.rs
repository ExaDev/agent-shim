//! Launch-time non-blocking 24-hour update cooldown stamp and background check hook matching
//! `src/update/launchHook.ts`.

use std::cmp::Ordering;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use agent_shim_core::iso_time::{iso_of, parse_iso_ms};
use agent_shim_core::paths::LayoutPaths;
use serde_json::Value;

use crate::launcher::claude::{LaunchUpdateNotice, UpdateCheckHook};

use super::commands::real_launch_update_port;
use super::self_update::{LATEST_RELEASE_URL, compare_versions, release_tag_from_url};

/// Cooldown between automatic launch-time release checks (`86_400_000 ms` = 24h).
pub const UPDATE_CHECK_COOLDOWN_MS: f64 = 86_400_000.0;

/// Configured `update.mode` setting in global config (`UpdateMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateMode {
    #[default]
    Off,
    Notify,
    Auto,
}

impl UpdateMode {
    /// Parses `"off"`, `"notify"`, or `"auto"`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "off" => Some(Self::Off),
            "notify" => Some(Self::Notify),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Auto => "auto",
        }
    }
}

/// Resolves `update.mode` from parsed `config.json`, defaulting to [`UpdateMode::Off`]
/// (`resolveUpdateMode`).
#[must_use]
pub fn resolve_update_mode(global_config: Option<&Value>) -> UpdateMode {
    global_config
        .and_then(|c| c.get("update"))
        .and_then(|u| u.get("mode"))
        .and_then(Value::as_str)
        .and_then(UpdateMode::parse)
        .unwrap_or(UpdateMode::Off)
}

/// Returns `true` when the cooldown stamp `contents` is absent, unparseable, in the future, or
/// at least `cooldown_ms` older than `now_ms` (`updateCheckDue`).
#[must_use]
pub fn update_check_due(contents: Option<&str>, now_ms: f64, cooldown_ms: Option<f64>) -> bool {
    let Some(raw) = contents else {
        return true;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some(checked_at) = parse_iso_ms(trimmed) else {
        return true;
    };
    let window = cooldown_ms.unwrap_or(UPDATE_CHECK_COOLDOWN_MS);
    let age = now_ms - checked_at;
    age < 0.0 || age >= window
}

/// Line emitted to stderr when `update.mode` is `notify` or `auto` before the child starts
/// (`updateNotifyLine`).
#[must_use]
pub fn update_notify_line(current_version: &str, latest: &str) -> String {
    format!(
        "agent-shim: update available: {current_version} -> {latest} (run `agent-shim update` to install it)"
    )
}

/// Boxed `Send` future returned by [`UpdateLaunchPort::effective_url`].
pub type LaunchUpdateFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

/// Injected host port for [`run_launch_update_check`] (`UpdateLaunchPort`).
pub trait UpdateLaunchPort: Send + Sync {
    /// Follows redirects on `url` to resolve the newest release tag URL.
    fn effective_url<'a>(&'a self, url: &'a str) -> LaunchUpdateFuture<'a>;
    /// Reads the stamp file, or `Ok(None)` when absent.
    ///
    /// # Errors
    ///
    /// Returns an error string when reading fails unexpectedly.
    fn read_stamp(&self, file_path: &str) -> Result<Option<String>, String>;
    /// Atomically writes the new ISO timestamp into `file_path`.
    ///
    /// # Errors
    ///
    /// Returns an error string when writing fails.
    fn write_stamp(&self, file_path: &str, contents: &str) -> Result<(), String>;
    /// Current wall-clock epoch milliseconds.
    fn now_ms(&self) -> f64;
    /// Re-invokes this binary detached with `args` and ignored stdio.
    fn spawn_detached(&self, args: &[&str]);
    /// Writes one notice line to stderr before the child owns the terminal.
    fn write_err(&self, line: &str);
}

fn spawn_background_check<F>(fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(fut);
    } else {
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(fut);
            }
        });
    }
}

/// Executes the launch-time non-blocking update check (`runLaunchUpdateCheck`):
/// stamps `check_path` synchronously before firing the async release lookup so concurrent launches
/// skip rather than stampeding, and suppresses stderr output once `mark_child_started` fires.
#[must_use]
pub fn run_launch_update_check(
    mode: UpdateMode,
    check_path: &str,
    current_version: &str,
    port: Option<Arc<dyn UpdateLaunchPort>>,
) -> LaunchUpdateNotice {
    let noop = || LaunchUpdateNotice {
        mark_child_started: Box::new(|| {}),
    };
    if mode == UpdateMode::Off {
        return noop();
    }
    let Some(port) = port else {
        return noop();
    };

    let Ok(existing) = port.read_stamp(check_path) else {
        return noop();
    };
    let now = port.now_ms();
    if !update_check_due(existing.as_deref(), now, None) {
        return noop();
    }
    let Some(stamp_iso) = iso_of(now) else {
        return noop();
    };
    if port.write_stamp(check_path, &stamp_iso).is_err() {
        return noop();
    }

    let child_started = Arc::new(AtomicBool::new(false));
    let child_started_bg = Arc::clone(&child_started);
    let current = current_version.to_owned();

    spawn_background_check(async move {
        let Ok(url) = port.effective_url(LATEST_RELEASE_URL).await else {
            return;
        };
        let Some(latest) = release_tag_from_url(&url) else {
            return;
        };
        let Ok(ord) = compare_versions(&latest, &current) else {
            return;
        };
        if ord != Ordering::Greater {
            return;
        }
        if mode == UpdateMode::Auto {
            port.spawn_detached(&["update", "--restart-door"]);
        }
        if !child_started_bg.load(AtomicOrdering::Acquire) {
            port.write_err(&update_notify_line(&current, &latest));
        }
    });

    LaunchUpdateNotice {
        mark_child_started: Box::new(move || {
            child_started.store(true, AtomicOrdering::Release);
        }),
    }
}

/// Builds the production [`UpdateCheckHook`] wired by [`crate::launcher::claude::run_claude`].
#[must_use]
pub fn real_update_check_hook(paths: LayoutPaths, current_version: String) -> UpdateCheckHook {
    Arc::new(move |mode_str: &str, check_path: &Path| {
        let mode = UpdateMode::parse(mode_str).unwrap_or(UpdateMode::Off);
        if mode == UpdateMode::Off {
            return LaunchUpdateNotice {
                mark_child_started: Box::new(|| {}),
            };
        }
        let port = real_launch_update_port(paths.clone(), current_version.clone());
        let check_path_str = check_path.to_string_lossy();
        run_launch_update_check(mode, &check_path_str, &current_version, Some(port))
    })
}
