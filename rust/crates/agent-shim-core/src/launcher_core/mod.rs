//! Pure launcher state machines, argv/override/session parsing, identity & cascade
//! loading, picker & model-picker logic, catalogue models, reports, locks, and farm resync.

pub mod argv;
pub mod catalogue;
pub mod claude_session;
pub mod claude_subcommand;
pub mod cli_override;
pub mod farm;
pub mod flags;
pub mod identity;
pub mod launch_records;
pub mod lock;
pub mod model_picker;
pub mod picker;
pub mod report;

#[cfg(test)]
mod tests;

pub use crate::check_report::{
    AMBIENT_CREDENTIAL_VARS, CODEX_AMBIENT_CREDENTIALS, CUSTOM_HEADERS_ENV, INJECTED_ENV,
    InjectionRecorder, ambient_credential_finding, detect_ambient_credential,
    evaluate_ambient_credential_guard, format_ambient_credential_guard_message, launch_environment,
    without_injected,
};
pub use crate::codex_core::identity::codex_credential_guard;
