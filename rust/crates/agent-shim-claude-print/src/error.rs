//! Error types for the Claude Code `stream-json` subprocess client.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_shim_core::spawn_fault;

/// Errors returned by [`crate::ClaudePrintSession`] and high-level `claude --print` operations.
#[derive(Debug)]
pub enum ClaudePrintError {
    /// Failed to spawn the `claude` executable.
    Spawn {
        /// Path or command name passed to `Command::new`.
        bin: PathBuf,
        /// Underlying OS spawn error.
        source: io::Error,
    },
    /// I/O error reading from or writing to child stdio pipes.
    Io(io::Error),
    /// Malformed or unexpected JSONL protocol frame on stdout.
    Protocol(String),
    /// Claude Code ended successfully before answering a control request.
    ClosedEarly,
    /// Claude CLI returned a `control_response` with `subtype == "error"`.
    ControlError {
        /// Request ID whose control request failed.
        request_id: String,
        /// Error message returned by Claude Code.
        error: String,
        /// Optional structured error code returned by Claude Code.
        error_code: Option<String>,
    },
    /// Claude CLI returned a terminal `result` frame indicating failure (`subtype != "success"` or `is_error == true`).
    TurnFailed(String),
    /// Claude CLI closed stdout cleanly without emitting the expected terminal `result` frame.
    MissingResult(&'static str),
    /// Operation exceeded its configured deadline.
    TimedOut(Duration),
    /// Caller cancelled the operation via [`crate::AbortHandle`].
    Aborted,
    /// Child process exited with a non-zero status or signal before completing.
    ProcessExited {
        /// Exit code when exited normally; `None` if terminated by signal.
        code: Option<i32>,
        /// Captured tail of stderr output (trimmed).
        stderr: String,
    },
}

impl fmt::Display for ClaudePrintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { bin, source } => f.write_str(&launch_failure(bin, source)),
            Self::Io(err) => write!(f, "claude stream-json I/O failed: {err}"),
            Self::Protocol(detail) => write!(f, "claude stream-json protocol error: {detail}"),
            Self::ClosedEarly => write!(f, "Query closed before response received"),
            Self::ControlError {
                request_id,
                error,
                error_code,
            } => match error_code {
                Some(code) => write!(f, "control request {request_id} failed ({code}): {error}"),
                None => write!(f, "control request {request_id} failed: {error}"),
            },
            Self::TurnFailed(detail) => f.write_str(detail),
            Self::MissingResult(msg) => f.write_str(msg),
            Self::TimedOut(dur) => {
                write!(f, "claude operation timed out after {}ms", dur.as_millis())
            }
            Self::Aborted => f.write_str("claude operation aborted"),
            Self::ProcessExited { code, stderr } => {
                let status = code.map_or_else(|| "signal".to_owned(), |c| format!("exit {c}"));
                if stderr.is_empty() {
                    write!(f, "claude exited with {status}")
                } else {
                    write!(f, "claude exited with {status}: {stderr}")
                }
            }
        }
    }
}

/// The Claude Agent SDK's words for a `claude` that could not be started, which is what a job, a usage probe and a compaction report.
fn launch_failure(bin: &Path, source: &io::Error) -> String {
    let shown = bin.display().to_string();
    let code = spawn_fault::code(source);
    // The codes the SDK reads as the executable itself being at fault.
    if !matches!(
        code,
        Some("ENOENT" | "EACCES" | "EPERM" | "ENOTDIR" | "ELOOP" | "ENAMETOOLONG" | "EROFS")
    ) {
        let cause = spawn_fault::failure("spawn", &shown, source);
        return format!("Failed to spawn Claude Code process: {cause}");
    }
    let script = bin
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| matches!(extension, "js" | "mjs" | "tsx" | "ts" | "jsx"));
    match (bin.exists(), script) {
        (true, false) => format!(
            "Claude Code native binary at {shown} exists but failed to launch. This usually means the binary does not match this system's libc \u{2014} e.g. spawning a musl-linked binary on a glibc Linux host fails because the musl dynamic loader (/lib/ld-musl-*) is missing. Specify a matching binary with options.pathToClaudeCodeExecutable."
        ),
        (true, true) => format!("Claude Code executable at {shown} exists but failed to launch."),
        (false, false) => format!(
            "Claude Code native binary not found at {shown}. Please ensure Claude Code is installed via native installer or specify a valid path with options.pathToClaudeCodeExecutable."
        ),
        (false, true) => format!(
            "Claude Code executable not found at {shown}. Is options.pathToClaudeCodeExecutable set?"
        ),
    }
}

impl std::error::Error for ClaudePrintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io(source) => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_client_is_named_as_the_agent_sdk_names_it() {
        let error = ClaudePrintError::Spawn {
            bin: PathBuf::from("/nowhere/claude"),
            source: io::Error::from(io::ErrorKind::NotFound),
        };
        assert_eq!(
            error.to_string(),
            "Claude Code native binary not found at /nowhere/claude. Please ensure Claude Code is installed via native installer or specify a valid path with options.pathToClaudeCodeExecutable."
        );
    }

    #[test]
    fn a_start_refused_for_want_of_resources_is_not_blamed_on_the_client() {
        let error = ClaudePrintError::Spawn {
            bin: PathBuf::from("/bin/claude"),
            source: io::Error::from(io::ErrorKind::WouldBlock),
        };
        assert_eq!(
            error.to_string(),
            "Failed to spawn Claude Code process: spawn /bin/claude EAGAIN"
        );
    }
}
