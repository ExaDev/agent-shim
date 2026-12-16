//! Local headroom daemon orchestration, allowlist verification, log rotation, and routing commands.

use std::path::Path;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::capture::append_log_text;

pub mod commands;
pub mod ensure;
pub mod log_rotation;
pub mod settings;
pub mod supervisor;

pub use agent_shim_core::doctor::HEADROOM_ALLOWLIST_FILE_FLAG;

/// Default headroom package specification installed via `uv tool install`.
pub const HEADROOM_DEFAULT_SOURCE: &str = "headroom-ai[proxy] @ git+https://github.com/ExaDev/headroom@77d2522aff4b2f6772980511af811a755602dc02";

/// Default idle timeout in minutes before the headroom supervisor stops an unused daemon.
pub const HEADROOM_DEFAULT_IDLE_SHUTDOWN_MINUTES: u64 = 15;

/// Hidden CLI subcommand that runs the detached headroom supervisor loop.
pub const HEADROOM_SUPERVISOR_ARGUMENT: &str = "__headroom-supervisor";

/// Headroom's additive CA bundle environment variable.
pub const HEADROOM_CA_BUNDLE: &str = "HEADROOM_CA_BUNDLE";

/// `uv tool` distribution name under which headroom is installed.
pub const HEADROOM_TOOL_NAME: &str = "headroom-ai";

/// Best-effort append to the shared headroom supervisor/daemon log.
pub fn append_headroom_log(paths: &LayoutPaths, text: &str) {
    append_log_text(
        Path::new(&paths.logs_dir),
        Path::new(&paths.headroom_log_path),
        text,
        false,
    );
}
