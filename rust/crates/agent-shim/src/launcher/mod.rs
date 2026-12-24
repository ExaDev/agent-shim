//! Claude and Codex launch orchestration, farm disk I/O, credential/hold/lock ports,
//! pool usage refresh, interactive identity picker, and setup wizards.

pub mod claude;
pub mod codex;
pub mod picker;
pub mod pool;
pub mod provider;
pub mod real_ports;
pub mod wizards;

use std::fmt;
use std::io::Write as _;
use std::sync::{Arc, Mutex};

use agent_shim_core::launcher_core::cli_override::CliOverrideError;
use agent_shim_core::launcher_core::flags::LAUNCH_CANCELLED_EXIT;
use agent_shim_core::launcher_core::report::{
    ReportRow, TextFormat, ansi_style, plain_style, render_report, styled_diagnostic,
};

/// Unified error type surfaced by launcher orchestration, preserving exact CLI exit codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchError {
    /// Launch was refused with an explicit message and process exit code (1, 64, 130, etc.).
    Refused { message: String, exit_code: i32 },
    /// Invalid CLI flag or usage error (exit code 2).
    Usage(String),
    /// The launch already said why it is refused; only the exit status is left to give.
    Reported { exit_code: i32 },
    /// Named identity was not found (exit code 1).
    IdentityNotFound(String),
    /// User cancelled an interactive setup wizard (exit code 130).
    PromptCancelled,
    /// Interactive identity picker needed options, but no identities or pools exist (exit code 2).
    NoIdentityToPick(String),
    /// User cancelled at the interactive identity picker (exit code 130).
    IdentityPickerCancelled,
    /// Configuration store / schema / duplicate identity error (exit code 1).
    Store(String),
    /// Filesystem or OS spawn error (exit code 1).
    Io(String),
}

impl From<CliOverrideError> for LaunchError {
    /// A value that does not parse is a usage error; one that parses and names something a launch may not toggle is refused.
    fn from(error: CliOverrideError) -> Self {
        match error {
            CliOverrideError::Usage(message) => Self::Usage(message),
            CliOverrideError::InvalidCategory(_) | CliOverrideError::InvalidEntryKey(_) => {
                Self::refused(error.to_string())
            }
        }
    }
}

impl LaunchError {
    /// Exit code this error maps to at the CLI boundary.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Refused { exit_code, .. } | Self::Reported { exit_code } => *exit_code,
            Self::Usage(_) | Self::NoIdentityToPick(_) => 2,
            Self::IdentityPickerCancelled => LAUNCH_CANCELLED_EXIT,
            Self::PromptCancelled | Self::IdentityNotFound(_) | Self::Store(_) | Self::Io(_) => 1,
        }
    }

    /// Convenience constructor for a generic exit-1 refusal.
    #[must_use]
    pub fn refused(message: impl Into<String>) -> Self {
        Self::Refused {
            message: message.into(),
            exit_code: 1,
        }
    }
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { message, .. }
            | Self::Usage(message)
            | Self::IdentityNotFound(message)
            | Self::NoIdentityToPick(message)
            | Self::Store(message)
            | Self::Io(message) => f.write_str(message),
            Self::Reported { .. } => Ok(()),
            Self::PromptCancelled => f.write_str("Cancelled."),
            Self::IdentityPickerCancelled => {
                f.write_str("launch cancelled at the identity picker: no identity was chosen.")
            }
        }
    }
}

impl std::error::Error for LaunchError {}

/// Output sinks used across launch orchestration (`src/launcher/ports.ts`).
pub trait LogPort: Send + Sync {
    fn info(&self, message: &str);
    fn report(&self, rows: &[ReportRow]);
    fn warn(&self, message: &str);
    fn error(&self, message: &str);
}

fn colour_allowed(stream_is_tty: bool) -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if std::env::var_os("FORCE_COLOR").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    stream_is_tty
}

/// Real CLI log port: every line goes to stderr so stdout remains clean for piped commands
/// (`claude --print`), matching `src/logStyle.ts` (`createLogPort`) and `src/realPorts.ts`
/// (`realLogPort`).
#[derive(Clone, Copy, Debug, Default)]
pub struct StdioLogPort {
    pub stderr_is_tty: bool,
}

impl StdioLogPort {
    /// Inspects the host process's stderr TTY state.
    #[must_use]
    pub fn detect() -> Self {
        #[cfg(unix)]
        let stderr_is_tty = agent_shim_os::tty::isatty_fd(std::io::stderr());
        #[cfg(windows)]
        let stderr_is_tty = agent_shim_win::console::is_console_stdout();
        Self { stderr_is_tty }
    }
}

impl LogPort for StdioLogPort {
    fn info(&self, message: &str) {
        let style_fn = if colour_allowed(self.stderr_is_tty) {
            ansi_style
        } else {
            plain_style
        };
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{}", style_fn(&[TextFormat::Dim], message));
    }

    fn report(&self, rows: &[ReportRow]) {
        let style_fn = if colour_allowed(self.stderr_is_tty) {
            ansi_style
        } else {
            plain_style
        };
        let mut stderr = std::io::stderr().lock();
        for line in render_report(rows, &style_fn) {
            let _ = writeln!(stderr, "{line}");
        }
    }

    fn warn(&self, message: &str) {
        let style_fn = if colour_allowed(self.stderr_is_tty) {
            ansi_style
        } else {
            plain_style
        };
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "{}",
            styled_diagnostic(&style_fn, TextFormat::Yellow, message)
        );
    }

    fn error(&self, message: &str) {
        let style_fn = if colour_allowed(self.stderr_is_tty) {
            ansi_style
        } else {
            plain_style
        };
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "{}",
            styled_diagnostic(&style_fn, TextFormat::Red, message)
        );
    }
}

/// Silent [`LogPort`] useful in headless helpers.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuietLogPort;

impl LogPort for QuietLogPort {
    fn info(&self, _message: &str) {}
    fn report(&self, _rows: &[ReportRow]) {}
    fn warn(&self, _message: &str) {}
    fn error(&self, _message: &str) {}
}

/// Captured [`LogPort`] messages for deterministic testing and headless refusal reporting.
#[derive(Clone, Debug, Default)]
pub struct RecordingLogPort {
    pub info_lines: Arc<Mutex<Vec<String>>>,
    pub report_rows: Arc<Mutex<Vec<ReportRow>>>,
    pub report_lines: Arc<Mutex<Vec<String>>>,
    pub warn_lines: Arc<Mutex<Vec<String>>>,
    pub error_lines: Arc<Mutex<Vec<String>>>,
}

impl RecordingLogPort {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn errors(&self) -> Vec<String> {
        self.error_lines
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        self.warn_lines
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn infos(&self) -> Vec<String> {
        self.info_lines
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn reports(&self) -> Vec<String> {
        self.report_lines
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl LogPort for RecordingLogPort {
    fn info(&self, message: &str) {
        if let Ok(mut g) = self.info_lines.lock() {
            g.push(message.to_owned());
        }
    }

    fn report(&self, rows: &[ReportRow]) {
        if let Ok(mut g) = self.report_rows.lock() {
            g.extend(rows.iter().cloned());
        }
        if let Ok(mut g) = self.report_lines.lock() {
            g.extend(render_report(rows, &plain_style));
        }
    }

    fn warn(&self, message: &str) {
        if let Ok(mut g) = self.warn_lines.lock() {
            g.push(message.to_owned());
        }
    }

    fn error(&self, message: &str) {
        if let Ok(mut g) = self.error_lines.lock() {
            g.push(message.to_owned());
        }
    }
}

/// Why `bin` could not be started, as Node words the failure of its `call` (`spawn` or `spawnSync`): the error code where it has one.
pub(crate) fn spawn_failure(call: &str, bin: &str, error: &std::io::Error) -> String {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        _ => return format!("{call} {bin}: {error}"),
    };
    format!("{call} {bin} {code}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_client_that_cannot_be_started_is_reported_as_node_reports_it() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            super::spawn_failure("spawnSync", "/bin/claude", &missing),
            "spawnSync /bin/claude ENOENT"
        );
    }

    use super::*;

    #[test]
    fn an_override_that_names_what_may_not_be_toggled_fails_and_an_unreadable_one_is_usage() {
        let category = CliOverrideError::InvalidCategory("secret".to_owned());
        let entry = CliOverrideError::InvalidEntryKey("bare".to_owned());
        let usage = CliOverrideError::Usage("unreadable".to_owned());
        assert_eq!(LaunchError::from(category).exit_code(), 1);
        assert_eq!(LaunchError::from(entry).exit_code(), 1);
        assert_eq!(LaunchError::from(usage).exit_code(), 2);
    }
}
