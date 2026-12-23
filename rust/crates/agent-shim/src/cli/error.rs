//! CLI error taxonomy, exit status mapping, and fatal error reporter matching
//! `src/cliError.ts` and `src/cliReport.ts`.

use std::fmt;

use agent_shim_core::config_store::ConfigStoreError;
use agent_shim_core::identity_rename::IdentityRenameError;

use crate::launcher::LaunchError;

/// Exit status for operational failures (`EXIT_FAILURE`).
pub const EXIT_FAILURE: u8 = 1;

/// Exit status for malformed invocations or non-interactive missing input (`EXIT_USAGE`).
pub const EXIT_USAGE: u8 = 2;

/// Exit status when an explicit credential block yields no usable token (`CREDENTIAL_UNAVAILABLE_EXIT`).
pub const EXIT_CREDENTIAL_UNAVAILABLE: u8 = 64;

/// Typed CLI failure carrying exact `EXIT_*` exit codes and user-facing `agent-shim: ...` text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliError {
    Failure(String),
    Usage(String),
    MissingInput {
        option: String,
        what: String,
    },
    PromptCancelled,
    CredentialUnavailable(String),
    SilentExit(u8),
    /// An option's value that its own parser refused, which commander reports in its own words, without the tool's name, as a usage error.
    InvalidOptionArgument {
        flags: String,
        value: String,
        message: String,
    },
}

impl CliError {
    /// Returns the documented process exit status for this failure.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Failure(_) | Self::PromptCancelled => EXIT_FAILURE,
            Self::Usage(_) | Self::MissingInput { .. } | Self::InvalidOptionArgument { .. } => {
                EXIT_USAGE
            }
            Self::CredentialUnavailable(_) => EXIT_CREDENTIAL_UNAVAILABLE,
            Self::SilentExit(code) => *code,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failure(msg) | Self::Usage(msg) | Self::CredentialUnavailable(msg) => {
                f.write_str(msg)
            }
            Self::MissingInput { option, what } => write!(
                f,
                "{what} is required: pass {option} (standard input is not a terminal, so there is nothing to prompt on)."
            ),
            Self::PromptCancelled => f.write_str("Cancelled."),
            Self::SilentExit(code) => write!(f, "exited with code {code}"),
            Self::InvalidOptionArgument {
                flags,
                value,
                message,
            } => write!(
                f,
                "error: option '{flags}' argument '{value}' is invalid. {message}"
            ),
        }
    }
}

impl std::error::Error for CliError {}

impl From<ConfigStoreError> for CliError {
    fn from(err: ConfigStoreError) -> Self {
        match err {
            ConfigStoreError::Usage(message) | ConfigStoreError::KindMismatch(message) => {
                Self::Usage(message)
            }
            other => Self::Failure(other.to_string()),
        }
    }
}

impl From<IdentityRenameError> for CliError {
    fn from(err: IdentityRenameError) -> Self {
        if err.exit_code() == 2 {
            Self::Usage(err.to_string())
        } else {
            Self::Failure(err.to_string())
        }
    }
}

impl From<LaunchError> for CliError {
    fn from(err: LaunchError) -> Self {
        match err {
            LaunchError::Refused { message, exit_code } => match exit_code {
                64 => Self::CredentialUnavailable(message),
                2 => Self::Usage(message),
                _ => Self::Failure(message),
            },
            LaunchError::Reported { exit_code } => {
                Self::SilentExit(u8::try_from(exit_code).unwrap_or(EXIT_FAILURE))
            }
            LaunchError::PromptCancelled | LaunchError::IdentityPickerCancelled => {
                Self::PromptCancelled
            }
            LaunchError::Usage(msg) | LaunchError::NoIdentityToPick(msg) => Self::Usage(msg),
            LaunchError::IdentityNotFound(msg) | LaunchError::Store(msg) | LaunchError::Io(msg) => {
                Self::Failure(msg)
            }
        }
    }
}

/// Prints `agent-shim: <message>` (except [`CliError::SilentExit`]) and returns the exit status
/// (`reportFatalError`).
pub fn report_fatal_error(err: &CliError, write_err: &mut dyn FnMut(&str)) -> u8 {
    if let CliError::SilentExit(code) = err {
        return *code;
    }
    if matches!(err, CliError::InvalidOptionArgument { .. }) {
        write_err(&err.to_string());
    } else {
        write_err(&format!("agent-shim: {err}"));
    }
    err.exit_code()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_option_value_is_reported_as_commander_reports_it() {
        let error = CliError::InvalidOptionArgument {
            flags: "--since <duration>".to_owned(),
            value: "bad".to_owned(),
            message: "\"bad\" is not a valid duration.".to_owned(),
        };
        let mut written = Vec::new();
        let status = report_fatal_error(&error, &mut |line| written.push(line.to_owned()));
        assert_eq!(status, EXIT_USAGE);
        assert_eq!(
            written,
            [
                "error: option '--since <duration>' argument 'bad' is invalid. \"bad\" is not a valid duration."
            ]
        );
    }
}
