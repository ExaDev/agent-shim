//! Persistent MCP server permission store and directory watcher matching
//! `src/mcp/permissions.ts`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::config_store::{
    ConfigStoreError, IgnoredKeys, read_json_file, restore_ignored_text, write_text_file_atomic,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::runtime_shapes::mcp_permissions_result;
use agent_shim_host::{DEFAULT_POLL_INTERVAL, DirectoryWatcher};
use serde_json::{Value, json};

use crate::launcher::real_ports::{RealConfigFs, next_token};

#[cfg(unix)]
const OWNER_ONLY_MODE: u32 = 0o600;

/// Permission flags controlling which sensitive door operations are projected into MCP tools
/// (`McpPermissions`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McpPermissions {
    /// Expose write operations changing door configuration and lifecycle.
    pub writes: bool,
    /// Expose Remote Control operations acting on other sessions.
    pub remote_control: bool,
    /// Expose cross-identity session history reads (`agent-trees`).
    pub history: bool,
    /// Expose Remote Control directives (`goalSet`, `compactWithInstructions`, `turn`).
    pub directives: bool,
}

impl McpPermissions {
    /// Reads-only default granting zero elevated tool permissions.
    pub const NONE: Self = Self {
        writes: false,
        remote_control: false,
        history: false,
        directives: false,
    };

    /// Serializes to the stored JSON representation matching `StoredMcpPermissionsSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "writes": self.writes,
            "remoteControl": self.remote_control,
            "history": self.history,
            "directives": self.directives,
        })
    }

    /// The permissions a document that `mcp_permissions_result` accepted grants: an absent `history` or `directives` is not allowed.
    fn from_validated(value: &Value) -> Self {
        let granted = |name: &str| value.get(name).and_then(Value::as_bool).unwrap_or(false);
        Self {
            writes: granted("writes"),
            remote_control: granted("remoteControl"),
            history: granted("history"),
            directives: granted("directives"),
        }
    }
}

/// Errors raised reading or writing `mcp-permissions.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpPermissionsError {
    NotJson { path: PathBuf, message: String },
    Validation { path: PathBuf, message: String },
    Io(String),
}

impl fmt::Display for McpPermissionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJson { message, .. }
            | Self::Validation { message, .. }
            | Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for McpPermissionsError {}

/// What reading the permission file found: the permissions and the settings a newer release put there, which a write puts back.
fn read_stored(
    paths: &LayoutPaths,
) -> Result<(McpPermissions, Vec<IgnoredKeys>), McpPermissionsError> {
    let path = Path::new(&paths.mcp_permissions_file);
    match read_json_file(&RealConfigFs, path, &mcp_permissions_result) {
        Ok(None) => Ok((McpPermissions::NONE, Vec::new())),
        Ok(Some(outcome)) => Ok((
            McpPermissions::from_validated(&outcome.value),
            outcome.ignored,
        )),
        Err(error @ ConfigStoreError::NotJson { .. }) => Err(McpPermissionsError::NotJson {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
        Err(error @ ConfigStoreError::Validation { .. }) => Err(McpPermissionsError::Validation {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
        Err(other) => Err(McpPermissionsError::Io(other.to_string())),
    }
}

/// Reads the stored permissions (`readStoredMcpPermissions`).
///
/// Missing file returns [`McpPermissions::NONE`]. Damaged or invalid JSON files fail loudly rather
/// than silently granting or denying tools, and a setting a newer release wrote is ignored.
///
/// # Errors
///
/// Returns [`McpPermissionsError`] on I/O, JSON syntax, or schema validation failures.
pub fn read_stored_mcp_permissions(
    paths: &LayoutPaths,
) -> Result<McpPermissions, McpPermissionsError> {
    read_stored(paths).map(|(permissions, _)| permissions)
}

/// Writes `permissions` atomically and owner-only (`0o600` on Unix) (`writeStoredMcpPermissions`), keeping the settings a newer release put in the file.
///
/// # Errors
///
/// Returns [`McpPermissionsError::Io`] if writing or applying permissions fails.
pub fn write_stored_mcp_permissions(
    paths: &LayoutPaths,
    permissions: &McpPermissions,
) -> Result<(), McpPermissionsError> {
    let path = Path::new(&paths.mcp_permissions_file);
    // A file that cannot be read is about to be replaced, so it has nothing to keep.
    let ignored = read_stored(paths).map_or_else(|_| Vec::new(), |(_, ignored)| ignored);
    let pretty = format!(
        "{}\n",
        agent_shim_core::config_store::json_pretty(&permissions.to_json())
    );
    let text = if ignored.is_empty() {
        pretty
    } else {
        restore_ignored_text(&pretty, &ignored).map_or(pretty, |restored| {
            format!("{}\n", restored.trim_end_matches('\n'))
        })
    };
    write_text_file_atomic(
        &RealConfigFs,
        path,
        &text,
        std::process::id(),
        &next_token(),
    )
    .map_err(|err| McpPermissionsError::Io(err.to_string()))?;
    #[cfg(unix)]
    agent_shim_os::fs::chmod_mode(path, OWNER_ONLY_MODE)
        .map_err(|err| McpPermissionsError::Io(err.to_string()))?;
    Ok(())
}

/// Returns the permissions in force: the logical OR of CLI startup flags and stored file grants
/// (`effectiveMcpPermissions`).
#[must_use]
pub const fn effective_mcp_permissions(
    flags: McpPermissions,
    stored: McpPermissions,
) -> McpPermissions {
    McpPermissions {
        writes: flags.writes || stored.writes,
        remote_control: flags.remote_control || stored.remote_control,
        history: flags.history || stored.history,
        directives: flags.directives || stored.directives,
    }
}

/// Watches `mcp_permissions_file`'s parent directory and invokes `on_change` whenever the file is
/// created or rewritten, until the returned stop callback runs (`watchMcpPermissions`).
pub fn watch_mcp_permissions(
    paths: &LayoutPaths,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> Box<dyn FnOnce() + Send> {
    let target = Path::new(&paths.mcp_permissions_file);
    let directory = target
        .parent()
        .unwrap_or_else(|| Path::new(&paths.root))
        .to_path_buf();
    let filename = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = std::fs::create_dir_all(&directory);
    let mut watcher = DirectoryWatcher::watch_directory(
        directory,
        DEFAULT_POLL_INTERVAL,
        move |entry_name| entry_name == filename,
        move || on_change(),
    );
    Box::new(move || watcher.stop())
}
