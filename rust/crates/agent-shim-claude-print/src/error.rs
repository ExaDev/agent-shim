//! Error types for the Claude Code `stream-json` subprocess client.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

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
            Self::Spawn { bin, source } => {
                write!(f, "failed to spawn {}: {source}", bin.display())
            }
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

impl std::error::Error for ClaudePrintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io(source) => Some(source),
            _ => None,
        }
    }
}
