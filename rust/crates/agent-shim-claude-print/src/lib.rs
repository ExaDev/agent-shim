//! Async stream-json client over `claude --input-format stream-json --output-format stream-json`,
//! replacing `@anthropic-ai/claude-agent-sdk` for headless usage probes, 5h window opening,
//! unattended scheduled jobs, and live `/compact` invocations.

pub mod abort;
pub mod error;
pub mod operations;
pub mod session;
pub mod usage;

pub use abort::{AbortHandle, AbortSignal};
pub use error::ClaudePrintError;
pub use operations::{
    COMPACT_LAUNCH_FLAGS, COMPACT_TIMEOUT, CompactionResult, JOB_ISOLATION_SETTING_SOURCES,
    JOB_LAUNCH_FLAGS, OPENER_LAUNCH_FLAGS, PROBE_LAUNCH_FLAGS, RunJobOptions, WINDOW_OPEN_TIMEOUT,
    WINDOW_OPENING_MODEL, WINDOW_OPENING_PROMPT, WINDOW_OPENING_SYSTEM_PROMPT, compact_session,
    open_window, probe_usage, probe_usage_raw, run_job,
};
pub use session::{ClaudePrintLaunch, ClaudePrintSession};
pub use usage::{
    ANTHROPIC_USAGE_FRESHNESS_MS, NO_PLAN_WINDOWS_FRESHNESS_MS, QUOTA_REQUEST_TIMEOUT,
    unified_from_reported_limits,
};
