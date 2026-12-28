//! CLI handler for `agent-shim update` matching `src/update/commands.ts`.

use agent_shim_door::real_port::run_async_sync;

use crate::parse::Parsed;
use crate::update::commands::{UpdateCommandOptions, run_real_update_command};
use crate::update::launch_hook::UpdateMode;
use crate::update::self_update::UpdateError;

use super::error::CliError;
use super::format::CliContext;

/// Runs `agent-shim update [--check] [--restart-door] [--mode <mode>] [--json]`.
///
/// # Errors
///
/// Returns [`CliError::Failure`] for a refused channel, a concurrent update, a release that could not be fetched or verified and a configuration that cannot be written.
pub fn handle_update(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    let options = UpdateCommandOptions {
        check: parsed.flag("check"),
        restart_door: parsed.flag("restartDoor"),
        mode: parsed.str_opt("mode").and_then(UpdateMode::parse),
        json: parsed.flag("json"),
    };
    let paths = ctx.paths.clone();
    let version = ctx.version.clone();
    let output =
        run_async_sync(
            move || async move { run_real_update_command(&paths, &version, options).await },
        )
        .map_err(|error: UpdateError| CliError::Failure(error.to_string()))?;
    ctx.io.out_line(&output);
    Ok(true)
}
