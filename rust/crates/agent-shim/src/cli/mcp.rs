//! CLI handlers for `agent-shim mcp` and `mcp permissions show|allow|deny` matching `src/mcp/command.ts`.

use crate::mcp::command::{
    McpPermissionName, McpServeFlags, run_mcp_permissions_set, run_mcp_permissions_show,
    run_mcp_serve,
};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::CliContext;

/// Serves the MCP server on standard input and output until the input ends.
fn serve(parsed: &Parsed, ctx: &CliContext<'_>) -> Result<(), CliError> {
    let flags = McpServeFlags {
        writes: parsed.flag("allowWrites"),
        remote_control: parsed.flag("allowRemoteControl"),
        directives: parsed.flag("allowRemoteControlDirectives"),
        history: parsed.flag("allowHistory"),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Failure(error.to_string()))?;
    runtime
        .block_on(run_mcp_serve(ctx.paths.clone(), &ctx.version, flags))
        .map_err(CliError::Failure)
}

/// Runs `mcp` and `mcp permissions` commands.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a permission name it does not know and [`CliError::Failure`] when the stored permissions cannot be read or written.
pub fn handle_mcp(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    if parsed.path.get(2).copied() != Some("permissions") {
        serve(parsed, ctx)?;
        return Ok(true);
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
