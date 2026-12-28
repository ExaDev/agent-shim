//! CLI handlers for `agent-shim headroom status|enable|disable` matching `src/headroom/commands.ts` and `src/headroom/routingCommands.ts`.

use crate::headroom::commands::{
    HeadroomRoutingError, HeadroomRoutingOptions, format_headroom_status,
    run_headroom_routing_command, run_headroom_status_command, run_headroom_supervisor_command,
};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};

/// Runs `__headroom-supervisor` until the daemon it supervises is no longer wanted.
///
/// # Errors
///
/// Returns [`CliError::Failure`] when the global configuration cannot be read and the supervisor's own status when it ends on one.
pub fn supervise_headroom(ctx: &CliContext<'_>) -> Result<(), CliError> {
    match run_headroom_supervisor_command(&ctx.paths)? {
        0 => Ok(()),
        code => Err(CliError::SilentExit(u8::try_from(code).unwrap_or(1))),
    }
}

/// Runs a `headroom` command this build answers. Returns `Ok(false)` for any other.
///
/// # Errors
///
/// Returns [`CliError::Failure`] when the global configuration is damaged, [`CliError::Usage`] when `enable` is asked for while no front door is serving, and [`CliError::Failure`] when the routing setting cannot be read or written or the daemon cannot be brought up.
pub fn handle_headroom(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    let json = parsed.flag("json");
    match parsed.path.get(2).copied() {
        Some("status") => {
            let status = run_headroom_status_command(&ctx.paths)?;
            if json {
                print_json(&mut ctx.io, &status.to_json());
            } else {
                for line in format_headroom_status(&status) {
                    ctx.io.out_line(&line);
                }
            }
            Ok(true)
        }
        Some(verb @ ("enable" | "disable")) => {
            let options = HeadroomRoutingOptions {
                session: parsed.str_opt("session").map(str::to_owned),
                now: parsed.flag("now"),
                json,
            };
            let result = run_headroom_routing_command(&ctx.paths, verb == "enable", &options)
                .map_err(|error| match error {
                    HeadroomRoutingError::Usage(message) => CliError::Usage(message),
                    other => CliError::Failure(other.to_string()),
                })?;
            if json {
                print_json(&mut ctx.io, &result.to_json());
            } else {
                ctx.io.out_line(&result.format_line());
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}
