//! Native Rust CLI command handlers, error taxonomy, custom parsers, and output formatters.

pub mod check;
pub mod codex;
pub mod completion;
pub mod configure;
pub mod credential;
pub mod doctor;
pub mod error;
pub mod format;
pub mod frontdoor;
pub mod headroom;
pub mod identity;
pub mod job;
pub mod mcp;
pub mod model;
pub mod parsers;
pub mod pool;
pub mod profile;
pub mod provider;
pub mod route;
pub mod rule;
pub mod session;
pub mod shim;
pub mod statusline;
pub mod update;
pub mod usage;

use crate::parse::Parsed;

use self::error::CliError;
use self::format::CliContext;

/// Dispatches the native CLI commands: configuration, catalogue, job, credential, inspection and the read-only and settings commands of the daemons.
///
/// Returns `Ok(true)` if handled cleanly or `Ok(false)` when `parsed` targets a command, or a verb of one, outside this layer.
///
/// # Errors
///
/// Propagates [`CliError`] emitted by the invoked handler.
pub fn dispatch_config_command(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
) -> Result<bool, CliError> {
    match parsed.path.get(1).copied() {
        Some("identity") => {
            identity::handle_identity(parsed, ctx)?;
            Ok(true)
        }
        Some("profile") => {
            profile::handle_profile(parsed, ctx)?;
            Ok(true)
        }
        Some("pool") => {
            pool::handle_pool(parsed, ctx)?;
            Ok(true)
        }
        Some("rule") => {
            rule::handle_rule(parsed, ctx)?;
            Ok(true)
        }
        Some("route") => {
            route::handle_route(parsed, ctx)?;
            Ok(true)
        }
        Some("provider") => {
            provider::handle_provider(parsed, ctx)?;
            Ok(true)
        }
        Some("model") => {
            model::handle_model(parsed, ctx)?;
            Ok(true)
        }
        Some("job") => {
            job::handle_job(parsed, ctx)?;
            Ok(true)
        }
        Some("credential") => {
            credential::handle_credential(parsed, ctx)?;
            Ok(true)
        }
        Some("__open-window") => {
            job::handle_open_window(parsed, ctx)?;
            Ok(true)
        }
        Some("__run-job") => {
            job::handle_run_job(parsed, ctx)?;
            Ok(true)
        }
        Some("__identity-lock-v1") => {
            credential::handle_identity_lock_v1(parsed, ctx)?;
            Ok(true)
        }
        Some("completion") => {
            completion::handle_completion(parsed, ctx)?;
            Ok(true)
        }
        Some("shim") => {
            shim::handle_shim(parsed, ctx)?;
            Ok(true)
        }
        Some("session") => {
            session::handle_session(parsed, ctx)?;
            Ok(true)
        }
        Some("usage") => {
            usage::handle_usage(parsed, ctx)?;
            Ok(true)
        }
        Some("account") => {
            usage::handle_account(parsed, ctx)?;
            Ok(true)
        }
        Some("check") => {
            check::handle_check(parsed, ctx)?;
            Ok(true)
        }
        Some("doctor") => {
            doctor::handle_doctor(parsed, ctx)?;
            Ok(true)
        }
        Some("configure") => {
            configure::handle_configure(parsed, ctx)?;
            Ok(true)
        }
        Some("statusline") => statusline::handle_statusline(parsed, ctx),
        Some("headroom") => headroom::handle_headroom(parsed, ctx),
        Some("codex") => codex::handle_codex(parsed, ctx),
        Some("mcp") => mcp::handle_mcp(parsed, ctx),
        Some("update") => update::handle_update(parsed, ctx),
        Some("frontdoor") => frontdoor::handle_frontdoor(parsed, ctx),
        _ => Ok(false),
    }
}
