//! Subprocess session manager speaking Claude Code's `stream-json` JSONL protocol.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_shim_core::claude_print_protocol::{
    CliArgsOptions, StdoutFrame, apply_child_env_defaults, build_cli_args,
    encode_initialize_request, encode_user_message, parse_stdout_line,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};

use crate::abort::AbortSignal;
use crate::error::ClaudePrintError;

const MAX_STDERR_BYTES: usize = 16 * 1024;
const CLOSE_GRACE_PERIOD: Duration = Duration::from_millis(250);

/// Resolved executable path, working directory, and environment for spawning `claude`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudePrintLaunch {
    /// Path (or binary name on `PATH`) of the `claude` CLI executable.
    pub bin: PathBuf,
    /// Working directory passed to the child process.
    pub cwd: PathBuf,
    /// Planned launch environment before SDK defaults/scrubbing are applied.
    pub env: BTreeMap<String, String>,
}

/// Active child `claude` process communicating via `stream-json` stdin/stdout JSONL.
pub struct ClaudePrintSession {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_task: Option<JoinHandle<()>>,
    closed: bool,
}

impl std::fmt::Debug for ClaudePrintSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudePrintSession")
            .field("pid", &self.child.id())
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl ClaudePrintSession {
    /// Spawns `claude` with `cli_options` and scrubbed SDK defaults over `launch.env`.
    ///
    /// # Errors
    ///
    /// Returns [`ClaudePrintError::Spawn`] if starting the subprocess fails.
    pub fn spawn(
        launch: &ClaudePrintLaunch,
        cli_options: &CliArgsOptions,
    ) -> Result<Self, ClaudePrintError> {
        let args = build_cli_args(cli_options);
        let child_env = apply_child_env_defaults(&launch.env);

        let mut cmd = Command::new(&launch.bin);
        cmd.args(&args)
            .current_dir(&launch.cwd)
            .env_clear()
            .envs(&child_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        const MAX_SPAWN_ATTEMPTS: usize = 5;
        let mut attempt = 0;
        let mut child = loop {
            attempt += 1;
            match cmd.spawn() {
                Ok(child) => break child,
                Err(source)
                    if source.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && attempt < MAX_SPAWN_ATTEMPTS =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(source) => {
                    return Err(ClaudePrintError::Spawn {
                        bin: launch.bin.clone(),
                        source,
                    });
                }
            }
        };
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ClaudePrintError::Protocol("missing piped stdout".to_owned()))?;
        let stderr = child.stderr.take();
        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let stderr_task = stderr.map(|mut pipe| {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut guard = tail.lock().await;
                            guard.extend_from_slice(&buf[..n]);
                            if guard.len() > MAX_STDERR_BYTES {
                                let excess = guard.len() - MAX_STDERR_BYTES;
                                guard.drain(..excess);
                            }
                        }
                    }
                }
            })
        });

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            stderr_tail,
            stderr_task,
            closed: false,
        })
    }

    /// Sends the initial `initialize` control request (`req_1`) and awaits its `control_response`.
    ///
    /// # Errors
    ///
    /// Returns [`ClaudePrintError`] if writing fails, the handshake fails or returns a control error,
    /// the deadline expires, or the abort signal fires.
    pub async fn initialize(
        &mut self,
        system_prompt: Option<&str>,
        deadline: Instant,
        op_timeout: Duration,
        abort: &mut AbortSignal,
    ) -> Result<(), ClaudePrintError> {
        let req = encode_initialize_request("req_1", system_prompt);
        let _ = self
            .send_control_request("req_1", &req, deadline, op_timeout, abort)
            .await?;
        Ok(())
    }

    /// Writes a JSONL control request line on stdin and waits until the matching
    /// `control_response` arrives on stdout.
    ///
    /// # Errors
    ///
    /// Returns [`ClaudePrintError`] on I/O, protocol, control-error, exit, timeout, or abort failure.
    pub async fn send_control_request(
        &mut self,
        request_id: &str,
        payload: &Value,
        deadline: Instant,
        op_timeout: Duration,
        abort: &mut AbortSignal,
    ) -> Result<Option<Value>, ClaudePrintError> {
        self.write_json_line(payload, false).await?;
        loop {
            match self.next_frame(deadline, op_timeout, abort).await? {
                Some(StdoutFrame::ControlSuccess {
                    request_id: id,
                    response,
                }) if id == request_id => return Ok(response),
                Some(StdoutFrame::ControlError {
                    request_id: id,
                    error,
                    error_code,
                }) if id == request_id => {
                    return Err(ClaudePrintError::ControlError {
                        request_id: id,
                        error,
                        error_code,
                    });
                }
                Some(_) => {}
                None => {
                    return Err(self.eof_control_error(request_id).await);
                }
            }
        }
    }

    /// Writes a single-turn `user` message frame on stdin and closes stdin cleanly to signal EOF.
    ///
    /// # Errors
    ///
    /// Returns [`ClaudePrintError`] if encoding or writing stdin fails.
    pub async fn send_user_and_close_stdin(&mut self, text: &str) -> Result<(), ClaudePrintError> {
        let msg = encode_user_message(text);
        self.write_json_line(&msg, true).await
    }

    /// Reads the next recognized JSONL frame from stdout under `deadline` and `abort`.
    /// Blank lines and non-JSON stdout banners are skipped; returns `Ok(None)` on stdout EOF.
    ///
    /// # Errors
    ///
    /// Returns [`ClaudePrintError`] on timeout, abort, read failure, or malformed JSONL frame.
    pub async fn next_frame(
        &mut self,
        deadline: Instant,
        op_timeout: Duration,
        abort: &mut AbortSignal,
    ) -> Result<Option<StdoutFrame>, ClaudePrintError> {
        let mut line = String::new();
        loop {
            if abort.is_aborted() {
                return Err(ClaudePrintError::Aborted);
            }
            line.clear();
            let read_res = tokio::select! {
                biased;
                () = abort.cancelled() => return Err(ClaudePrintError::Aborted),
                () = sleep_until(deadline) => return Err(ClaudePrintError::TimedOut(op_timeout)),
                res = self.stdout.read_line(&mut line) => res,
            };
            match read_res {
                Ok(0) => return Ok(None),
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    // Agent SDK ProcessTransport ignores non-JSON lines written to stdout.
                    if serde_json::from_str::<Value>(trimmed).is_err() {
                        continue;
                    }
                    if let Some(frame) =
                        parse_stdout_line(trimmed).map_err(ClaudePrintError::Protocol)?
                    {
                        return Ok(Some(frame));
                    }
                }
                Err(err) => return Err(ClaudePrintError::Io(err)),
            }
        }
    }

    /// Determines the error when stdout hits EOF cleanly before a terminal turn `result`.
    /// Returns [`ClaudePrintError::ProcessExited`] when the child exited non-zero/signaled,
    /// otherwise [`ClaudePrintError::MissingResult`].
    pub async fn eof_result_error(&mut self, missing_msg: &'static str) -> ClaudePrintError {
        if let Some(exited) = self.collect_non_zero_exit().await {
            return exited;
        }
        ClaudePrintError::MissingResult(missing_msg)
    }

    /// Closes stdin, gives the child process a short grace window to exit cleanly, terminates it
    /// on Unix via `SIGTERM` then `SIGKILL` if necessary, and reaps the child to avoid zombies.
    pub async fn close(mut self) {
        self.close_in_place().await;
    }

    async fn close_in_place(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        drop(self.stdin.take());

        if timeout(CLOSE_GRACE_PERIOD, self.child.wait())
            .await
            .is_err()
        {
            #[cfg(unix)]
            if let Some(pid) = self.child.id() {
                let _ = agent_shim_os::process::terminate_pid(pid);
            }
            if timeout(CLOSE_GRACE_PERIOD, self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
            }
        }
        if let Some(task) = self.stderr_task.take() {
            let _ = timeout(Duration::from_millis(50), task).await;
        }
    }

    async fn write_json_line(
        &mut self,
        payload: &Value,
        close_after: bool,
    ) -> Result<(), ClaudePrintError> {
        let mut encoded = serde_json::to_string(payload).map_err(|err| {
            ClaudePrintError::Protocol(format!("failed to serialize frame: {err}"))
        })?;
        encoded.push('\n');

        let Some(stdin) = self.stdin.as_mut() else {
            return Err(ClaudePrintError::Protocol(
                "stdin was already closed".to_owned(),
            ));
        };
        if let Err(err) = stdin.write_all(encoded.as_bytes()).await {
            if let Some(exited) = self.collect_non_zero_exit().await {
                return Err(exited);
            }
            return Err(ClaudePrintError::Io(err));
        }
        if let Err(err) = stdin.flush().await {
            if let Some(exited) = self.collect_non_zero_exit().await {
                return Err(exited);
            }
            return Err(ClaudePrintError::Io(err));
        }
        if close_after {
            drop(self.stdin.take());
        }
        Ok(())
    }

    async fn eof_control_error(&mut self, request_id: &str) -> ClaudePrintError {
        if let Some(exited) = self.collect_non_zero_exit().await {
            return exited;
        }
        ClaudePrintError::Protocol(format!(
            "stdout closed waiting for control_response to {request_id}"
        ))
    }

    async fn collect_non_zero_exit(&mut self) -> Option<ClaudePrintError> {
        let status = timeout(CLOSE_GRACE_PERIOD, self.child.wait())
            .await
            .ok()?
            .ok()?;
        if status.success() {
            return None;
        }
        if let Some(task) = self.stderr_task.take() {
            let _ = timeout(Duration::from_millis(100), task).await;
        }
        let stderr = {
            let guard = self.stderr_tail.lock().await;
            String::from_utf8_lossy(&guard).trim().to_owned()
        };
        Some(ClaudePrintError::ProcessExited {
            code: status.code(),
            stderr,
        })
    }
}
