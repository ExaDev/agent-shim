//! CLI handlers for `agent-shim mcp permissions show|allow|deny` matching `src/mcp/command.ts`.

use crate::mcp::command::{McpPermissionName, run_mcp_permissions_set, run_mcp_permissions_show};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::CliContext;

/// Runs an `mcp permissions` command. Returns `Ok(false)` for the MCP server itself, which serves on standard input and output and is handed over.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a permission name it does not know and [`CliError::Failure`] when the stored permissions cannot be read or written.
pub fn handle_mcp(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    if parsed.path.get(2).copied() != Some("permissions") {
        return Ok(false);
    }
    match parsed.path.get(3).copied() {
        Some("show") => {
            let text = run_mcp_permissions_show(&ctx.paths, parsed.flag("json"))
                .map_err(CliError::Failure)?;
            ctx.io.out_line(&text);
            Ok(true)
        }
        Some(verb @ ("allow" | "deny")) => {
            let permission = parsed.args.first().map(String::as_str).ok_or_else(|| {
                CliError::Usage("Missing required argument <permission>.".to_owned())
            })?;
            McpPermissionName::parse(permission).map_err(CliError::Usage)?;
            let line = run_mcp_permissions_set(&ctx.paths, permission, verb == "allow")
                .map_err(CliError::Failure)?;
            ctx.io.out_line(&line);
            Ok(true)
        }
        _ => Ok(false),
    }
}
