//! Native Rust CLI command handlers, error taxonomy, custom parsers, and output formatters.

pub mod error;
pub mod format;
pub mod identity;
pub mod parsers;
pub mod pool;
pub mod profile;
pub mod route;
pub mod rule;

use crate::parse::Parsed;

use self::error::CliError;
use self::format::CliContext;

/// Dispatches native configuration commands (`identity`, `profile`, `pool`, `rule`, `route`).
///
/// Returns `Ok(true)` if handled cleanly or `Ok(false)` when `parsed` targets a command outside this layer.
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
        _ => Ok(false),
    }
}
