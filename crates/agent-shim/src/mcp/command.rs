//! CLI backing logic for `agent-shim mcp` and `agent-shim mcp permissions` matching
//! `src/mcp/command.ts`.

use std::sync::{Arc, Mutex};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::door_client::{
    DoorClient, FrontDoorClientError, read_front_door_control_material,
};
use agent_shim_door::state::RealDoorFs;
use serde_json::Value;

use super::permissions::{
    McpPermissions, effective_mcp_permissions, read_stored_mcp_permissions, watch_mcp_permissions,
    write_stored_mcp_permissions,
};
use super::server::{
    BoxMcpFuture, McpServerIdentity, McpServerPorts, ServeMcpOptions, serve_mcp_stdio,
};
use super::tools::{McpToolSpec, tools_from_openapi_document};

/// Startup permission floor flags parsed from `agent-shim mcp` options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McpServeFlags {
    pub writes: bool,
    pub remote_control: bool,
    pub directives: bool,
    pub history: bool,
}

impl From<McpServeFlags> for McpPermissions {
    fn from(flags: McpServeFlags) -> Self {
        Self {
            writes: flags.writes,
            remote_control: flags.remote_control,
            history: flags.history,
            directives: flags.directives,
        }
    }
}

/// Permission names accepted by `agent-shim mcp permissions allow|deny <permission>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpPermissionName {
    Writes,
    RemoteControl,
    History,
    Directives,
}

impl McpPermissionName {
    /// Parses a permission argument (`writes`, `remote-control`, `remote-control-directives`, `history`)
    /// matching `permissionName` in `src/mcp/command.ts`.
    ///
    /// # Errors
    ///
    /// Returns an exact usage error naming the valid permission identifiers on unknown input.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "writes" => Ok(Self::Writes),
            "remote-control" => Ok(Self::RemoteControl),
            "history" => Ok(Self::History),
            "remote-control-directives" => Ok(Self::Directives),
            _ => Err(format!(
                "unknown permission \"{value}\": expected writes, remote-control, remote-control-directives or history"
            )),
        }
    }

    /// Canonical CLI name matching this permission variant.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Writes => "writes",
            Self::RemoteControl => "remote-control",
            Self::History => "history",
            Self::Directives => "remote-control-directives",
        }
    }
}

/// Production [`McpServerPorts`] backed by the serving front door's control material, OpenAPI spec,
/// and CA-pinned [`DoorClient`] (`doorMcpPorts`).
pub struct DoorMcpPorts {
    paths: LayoutPaths,
    permissions: Arc<dyn Fn() -> Result<McpPermissions, String> + Send + Sync>,
    cached: Mutex<Option<(String, Arc<DoorClient>)>>,
}

impl DoorMcpPorts {
    /// Creates a [`DoorMcpPorts`] instance resolving live control material on every request.
    #[must_use]
    pub fn new(
        paths: LayoutPaths,
        permissions: Arc<dyn Fn() -> Result<McpPermissions, String> + Send + Sync>,
    ) -> Self {
        Self {
            paths,
            permissions,
            cached: Mutex::new(None),
        }
    }

    fn current_client(&self) -> Result<Arc<DoorClient>, String> {
        let material = read_front_door_control_material(&RealDoorFs, &self.paths, "the MCP server")
            .map_err(|e| e.to_string())?;
        let key = format!("{}:{}", material.port, material.token);
        let mut guard = self
            .cached
            .lock()
            .map_err(|_| "MCP DoorClient cache lock poisoned".to_owned())?;
        if let Some((ref cached_key, ref client)) = *guard
            && *cached_key == key
        {
            return Ok(Arc::clone(client));
        }
        let client = Arc::new(DoorClient::new(material.port, material.ca, material.token));
        *guard = Some((key, Arc::clone(&client)));
        Ok(client)
    }
}

impl McpServerPorts for DoorMcpPorts {
    fn list_tools(&self) -> BoxMcpFuture<'_, Result<Vec<McpToolSpec>, String>> {
        Box::pin(async move {
            let client = self.current_client()?;
            let permissions = (self.permissions)()?;
            let doc = client.fetch_openapi().await.map_err(|e| failure_text(&e))?;
            tools_from_openapi_document(&doc, permissions)
        })
    }

    fn call_procedure(
        &self,
        procedure: Vec<String>,
        input: Value,
    ) -> BoxMcpFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let client = self.current_client()?;
            let rpc_path = procedure.join("/");
            client
                .call_rpc(&rpc_path, Some(&input))
                .await
                .map_err(|e| failure_text(&e))
        })
    }
}

/// A failed call in the words the TypeScript's client raises it: one that got no answer is `fetch failed`.
fn failure_text(error: &FrontDoorClientError) -> String {
    match error {
        FrontDoorClientError::Transport(_) => "fetch failed".to_owned(),
        other => other.to_string(),
    }
}

/// Formats human-readable `agent-shim mcp permissions show` lines.
#[must_use]
pub fn format_mcp_permissions_show(perms: McpPermissions) -> String {
    let label = |b: bool| if b { "allowed" } else { "not allowed" };
    format!(
        "writes: {}\nremote-control: {}\nhistory: {}\nremote-control-directives: {}",
        label(perms.writes),
        label(perms.remote_control),
        label(perms.history),
        label(perms.directives),
    )
}

/// Executes `agent-shim mcp permissions show [--json]`.
///
/// # Errors
///
/// Returns an error string if the stored permissions file is corrupt or fails strict validation.
pub fn run_mcp_permissions_show(paths: &LayoutPaths, json_output: bool) -> Result<String, String> {
    let stored = read_stored_mcp_permissions(paths).map_err(|e| e.to_string())?;
    if json_output {
        Ok(agent_shim_core::config_store::json_pretty(
            &stored.to_json(),
        ))
    } else {
        Ok(format_mcp_permissions_show(stored))
    }
}

/// Executes `agent-shim mcp permissions allow|deny <permission>`.
///
/// # Errors
///
/// Returns an error string on unknown permission name, corrupt existing file, or write failure.
pub fn run_mcp_permissions_set(
    paths: &LayoutPaths,
    permission: &str,
    allowed: bool,
) -> Result<String, String> {
    let kind = McpPermissionName::parse(permission)?;
    let mut current = read_stored_mcp_permissions(paths).map_err(|e| e.to_string())?;
    match kind {
        McpPermissionName::Writes => current.writes = allowed,
        McpPermissionName::RemoteControl => current.remote_control = allowed,
        McpPermissionName::History => current.history = allowed,
        McpPermissionName::Directives => current.directives = allowed,
    }
    write_stored_mcp_permissions(paths, &current).map_err(|e| e.to_string())?;
    Ok(format!(
        "{}: {}",
        kind.as_str(),
        if allowed { "allowed" } else { "not allowed" }
    ))
}

/// Runs the `agent-shim mcp` stdio server against `paths` until stdin closes.
///
/// # Errors
///
/// Returns an error string if the server I/O loop fails.
pub async fn run_mcp_serve(
    paths: LayoutPaths,
    version: &str,
    flags: McpServeFlags,
) -> Result<(), String> {
    let floor = McpPermissions::from(flags);
    let paths_perm = paths.clone();
    let in_force: Arc<dyn Fn() -> Result<McpPermissions, String> + Send + Sync> =
        Arc::new(move || {
            let stored = read_stored_mcp_permissions(&paths_perm).map_err(|e| e.to_string())?;
            Ok(effective_mcp_permissions(floor, stored))
        });
    let ports: Arc<dyn McpServerPorts> = Arc::new(DoorMcpPorts::new(paths.clone(), in_force));
    let identity = McpServerIdentity {
        name: "agent-shim".to_owned(),
        version: version.to_owned(),
    };
    let options = ServeMcpOptions {
        while_connected: Some(Box::new(move |announce| {
            watch_mcp_permissions(&paths, announce)
        })),
    };
    serve_mcp_stdio(identity, ports, options)
        .await
        .map_err(|e| e.to_string())
}
