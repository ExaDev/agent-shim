//! Shared CLI execution context, stdout/stderr capture (`CliIo`), JSON/mutation output formatting,
//! and interactive removal confirmation matching `src/cli/commandDeps.ts`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_host::tty_prompts::{PromptOption, PromptOutcome, PromptsPort, SelectParams};
use serde_json::{Map, Value};

use super::error::CliError;

enum IoSink {
    Stdio,
    Buffered {
        stdout: Rc<RefCell<Vec<u8>>>,
        stderr: Rc<RefCell<Vec<u8>>>,
    },
}

/// Output target for CLI commands (real process stdio or inspectable in-memory test buffers).
pub struct CliIo {
    sink: IoSink,
}

impl CliIo {
    /// Writes directly to process `stdout` and `stderr` (ignoring broken-pipe write errors).
    #[must_use]
    pub const fn stdio() -> Self {
        Self {
            sink: IoSink::Stdio,
        }
    }

    /// Captures all stdout and stderr output into in-memory UTF-8 buffers for testing.
    #[must_use]
    pub fn buffered() -> Self {
        Self {
            sink: IoSink::Buffered {
                stdout: Rc::new(RefCell::new(Vec::new())),
                stderr: Rc::new(RefCell::new(Vec::new())),
            },
        }
    }

    /// Appends a raw line plus trailing `\n` to stdout.
    pub fn out_line(&mut self, line: &str) {
        self.out_raw(line.as_bytes());
        self.out_raw(b"\n");
    }

    /// Appends raw bytes to stdout without an extra newline.
    pub fn out_raw(&mut self, bytes: &[u8]) {
        match &self.sink {
            IoSink::Stdio => {
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(bytes);
                let _ = stdout.flush();
            }
            IoSink::Buffered { stdout, .. } => {
                stdout.borrow_mut().extend_from_slice(bytes);
            }
        }
    }

    /// Appends a raw line plus trailing `\n` to stderr.
    pub fn err_line(&mut self, line: &str) {
        self.err_raw(line.as_bytes());
        self.err_raw(b"\n");
    }

    /// Appends raw bytes to stderr without an extra newline.
    pub fn err_raw(&mut self, bytes: &[u8]) {
        match &self.sink {
            IoSink::Stdio => {
                let mut stderr = std::io::stderr().lock();
                let _ = stderr.write_all(bytes);
                let _ = stderr.flush();
            }
            IoSink::Buffered { stderr, .. } => {
                stderr.borrow_mut().extend_from_slice(bytes);
            }
        }
    }

    /// Returns buffered stdout text when constructed via [`Self::buffered`].
    #[must_use]
    pub fn stdout_string(&self) -> String {
        match &self.sink {
            IoSink::Stdio => String::new(),
            IoSink::Buffered { stdout, .. } => {
                String::from_utf8_lossy(&stdout.borrow()).into_owned()
            }
        }
    }

    /// Returns buffered stderr text when constructed via [`Self::buffered`].
    #[must_use]
    pub fn stderr_string(&self) -> String {
        match &self.sink {
            IoSink::Stdio => String::new(),
            IoSink::Buffered { stderr, .. } => {
                String::from_utf8_lossy(&stderr.borrow()).into_owned()
            }
        }
    }
}

/// Shared execution environment injected into every native CLI command handler (`CommandDeps`).
pub struct CliContext<'a> {
    pub paths: LayoutPaths,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub version: String,
    pub is_interactive: bool,
    pub prompts: &'a mut dyn PromptsPort,
    pub io: CliIo,
}

/// Action verbs reported by mutating `--json` responses (`MutationReport["action"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationAction {
    Created,
    Updated,
    Removed,
    Renamed,
    Selected,
    Planned,
    Resynced,
}

impl MutationAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Removed => "removed",
            Self::Renamed => "renamed",
            Self::Selected => "selected",
            Self::Planned => "planned",
            Self::Resynced => "resynced",
        }
    }
}

/// Structured mutation outcome serialized by `--json` (`MutationReport`).
#[derive(Clone, Debug, PartialEq)]
pub struct MutationReport {
    pub action: MutationAction,
    pub kind: &'static str,
    pub name: String,
    pub value: Option<Value>,
    pub removed: Option<Vec<String>>,
}

impl MutationReport {
    /// Serializes the report matching TS `MutationReport` (omitting `None` fields).
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "action".to_owned(),
            Value::String(self.action.as_str().to_owned()),
        );
        obj.insert("kind".to_owned(), Value::String(self.kind.to_owned()));
        obj.insert("name".to_owned(), Value::String(self.name.clone()));
        if let Some(val) = &self.value {
            obj.insert("value".to_owned(), val.clone());
        }
        if let Some(removed) = &self.removed {
            obj.insert(
                "removed".to_owned(),
                Value::Array(removed.iter().cloned().map(Value::String).collect()),
            );
        }
        Value::Object(obj)
    }
}

/// Prints `value` as 2-space pretty-printed JSON with a trailing newline (`printJson`).
pub fn print_json(io: &mut CliIo, value: &Value) {
    let rendered = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_owned());
    io.out_line(&rendered);
}

/// Reports a mutating command as [`MutationReport`] under `--json`, or invokes `print_text` (`reportMutation`).
pub fn report_mutation<F>(io: &mut CliIo, json_flag: bool, report: &MutationReport, print_text: F)
where
    F: FnOnce(&mut CliIo),
{
    if json_flag {
        print_json(io, &report.to_json());
    } else {
        print_text(io);
    }
}

/// Shared destructive-removal confirmation (`confirmRemoval`): `--yes` bypasses prompting;
/// TTYs get a Keep/Remove select defaulting to Keep; non-TTYs fail with [`CliError::MissingInput`].
///
/// # Errors
///
/// Returns [`CliError::MissingInput`] when non-interactive without `--yes`, [`CliError::PromptCancelled`]
/// on cancellation or `"keep"`, or [`CliError::Failure`] if terminal prompting fails.
pub fn confirm_removal(
    ctx: &mut CliContext<'_>,
    yes: bool,
    description: &str,
) -> Result<(), CliError> {
    if yes {
        return Ok(());
    }
    if !ctx.is_interactive {
        return Err(CliError::MissingInput {
            option: "--yes".to_owned(),
            what: format!("Confirmation to remove {description}"),
        });
    }
    let choice = ctx
        .prompts
        .select(&SelectParams {
            message: format!("Remove {description}?"),
            options: vec![
                PromptOption::new("remove", "Remove it"),
                PromptOption::new("keep", "Keep it"),
            ],
            initial_value: Some("keep".to_owned()),
        })
        .map_err(|err| CliError::Failure(err.to_string()))?;
    match choice {
        PromptOutcome::Value(v) if v == "remove" => Ok(()),
        PromptOutcome::Value(_) | PromptOutcome::Cancelled => Err(CliError::PromptCancelled),
    }
}
