//! Persistent MCP server permission store and directory watcher matching
//! `src/mcp/permissions.ts`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::config_read::{ConfigRead, read_config_text};
use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_host::{DEFAULT_POLL_INTERVAL, DirectoryWatcher};
use serde_json::{Value, json};

use crate::launcher::real_ports::RealConfigFs;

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

    /// Strictly validates a parsed JSON value matching `StoredMcpPermissionsSchema`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable validation error if unknown keys are present or any field has an
    /// invalid type.
    pub fn from_json_strict(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "MCP permissions must be a JSON object".to_owned())?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "writes" | "remoteControl" | "history" | "directives"
            ) {
                return Err(format!("unknown key \"{key}\" in MCP permissions"));
            }
        }
        let writes = obj
            .get("writes")
            .and_then(Value::as_bool)
            .ok_or_else(|| "MCP permissions field \"writes\" must be a boolean".to_owned())?;
        let remote_control = obj
            .get("remoteControl")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                "MCP permissions field \"remoteControl\" must be a boolean".to_owned()
            })?;
        let history = match obj.get("history") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| "MCP permissions field \"history\" must be a boolean".to_owned())?,
        };
        let directives = match obj.get("directives") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                "MCP permissions field \"directives\" must be a boolean".to_owned()
            })?,
        };
        Ok(Self {
            writes,
            remote_control,
            history,
            directives,
        })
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
            Self::NotJson { path, message } => {
                write!(f, "{}: {message}", path.display())
            }
            Self::Validation { path, message } => {
                write!(f, "{}: {message}", path.display())
            }
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for McpPermissionsError {}

/// Reads the stored permissions (`readStoredMcpPermissions`).
///
/// Missing file returns [`McpPermissions::NONE`]. Damaged or invalid JSON files fail loudly rather
/// than silently granting or denying tools.
///
/// # Errors
///
/// Returns [`McpPermissionsError`] on I/O, JSON syntax, or strict schema validation failures.
pub fn read_stored_mcp_permissions(
    paths: &LayoutPaths,
) -> Result<McpPermissions, McpPermissionsError> {
    let path = Path::new(&paths.mcp_permissions_file);
    let fs = RealConfigFs;
    let Some(raw) = fs
        .read_utf8(path)
        .map_err(|err| McpPermissionsError::Io(err.to_string()))?
    else {
        return Ok(McpPermissions::NONE);
    };
    match read_config_text(&raw) {
        ConfigRead::Absent => Ok(McpPermissions::NONE),
        ConfigRead::NotJson => Err(McpPermissionsError::NotJson {
            path: path.to_path_buf(),
            message: "is not valid JSON".to_owned(),
        }),
        ConfigRead::Value { value, .. } => {
            McpPermissions::from_json_strict(&value).map_err(|message| {
                McpPermissionsError::Validation {
                    path: path.to_path_buf(),
                    message,
                }
            })
        }
    }
}

/// Writes `permissions` atomically and owner-only (`0o600` on Unix) (`writeStoredMcpPermissions`).
///
/// # Errors
///
/// Returns [`McpPermissionsError::Io`] if writing or applying permissions fails.
pub fn write_stored_mcp_permissions(
    paths: &LayoutPaths,
    permissions: &McpPermissions,
) -> Result<(), McpPermissionsError> {
    let path = Path::new(&paths.mcp_permissions_file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| McpPermissionsError::Io(err.to_string()))?;
    }
    let fs = RealConfigFs;
    let pretty = serde_json::to_string_pretty(&permissions.to_json())
        .map_err(|err| McpPermissionsError::Io(err.to_string()))?;
    let serialized = format!("{pretty}\n");
    fs.write_private(path, &serialized, true)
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
