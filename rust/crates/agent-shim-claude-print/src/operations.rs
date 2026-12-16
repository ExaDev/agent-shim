//! High-level headless operations built over [`crate::ClaudePrintSession`]:
//! - [`probe_usage`] / [`probe_usage_raw`] (`src/usage/realAnthropicUsageProbe.ts`)
//! - [`open_window`] (`src/usage/realWindowOpener.ts`)
//! - [`run_job`] (`src/usage/realJobRunner.ts`)
//! - [`compact_session`] (`src/supervise/realCompact.ts`)

use std::time::Duration;

use agent_shim_core::claude_print_protocol::{
    CliArgsOptions, CompactBoundary, GetUsageSummary, StdoutFrame, ThinkingMode,
    encode_get_usage_request, evaluate_sdk_result, extract_get_usage,
};
use agent_shim_core::usage::rate_limit::UnifiedRateLimit;
use tokio::time::Instant;

use crate::abort::AbortSignal;
use crate::error::ClaudePrintError;
use crate::session::{ClaudePrintLaunch, ClaudePrintSession};
use crate::usage::unified_from_reported_limits;

/// Extra agent-shim launch flags passed for usage probing (`PROBE_LAUNCH_FLAGS`).
pub const PROBE_LAUNCH_FLAGS: &[&str] = &["--no-headroom", "--no-remote-control"];
/// Extra agent-shim launch flags passed for opening a 5h window (`OPENER_LAUNCH_FLAGS`).
pub const OPENER_LAUNCH_FLAGS: &[&str] = &["--no-headroom", "--no-remote-control", "--track-usage"];
/// Extra agent-shim launch flags passed for unattended job execution (`JOB_LAUNCH_FLAGS`).
pub const JOB_LAUNCH_FLAGS: &[&str] = &["--no-headroom", "--no-remote-control", "--track-usage"];
/// Extra agent-shim launch flags passed for session compaction (`COMPACT_LAUNCH_FLAGS`).
pub const COMPACT_LAUNCH_FLAGS: &[&str] =
    &["--no-headroom", "--no-remote-control", "--track-usage"];
/// Setting sources loaded during unattended jobs and `/compact` (`JOB_ISOLATION_OPTIONS.settingSources`).
pub const JOB_ISOLATION_SETTING_SOURCES: &[&str] = &["user"];

/// Model alias used when opening a 5-hour quota window (`WINDOW_OPENING_MODEL`).
pub const WINDOW_OPENING_MODEL: &str = "haiku";
/// Minimal user turn text sent when opening a 5-hour window (`WINDOW_OPENING_PROMPT`).
pub const WINDOW_OPENING_PROMPT: &str = "ok";
/// System prompt passed in `initialize` when opening a 5-hour window (`WINDOW_OPENING_SYSTEM_PROMPT`).
pub const WINDOW_OPENING_SYSTEM_PROMPT: &str = "Reply with one word.";
/// Default deadline (`60s`) for opening a 5-hour window (`WINDOW_OPEN_TIMEOUT_MS`).
pub const WINDOW_OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// Default deadline (`900s`) for `/compact` (`COMPACT_TIMEOUT_MS`).
pub const COMPACT_TIMEOUT: Duration = Duration::from_secs(900);

/// Result returned by [`compact_session`] matching `CompactionResult` in `src/supervise/realCompact.ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionResult {
    /// A `system/compact_boundary` frame was emitted before the turn finished cleanly.
    Compacted {
        /// Token count before compaction, if reported.
        before_tokens: Option<u64>,
        /// Token count after compaction, if reported.
        after_tokens: Option<u64>,
    },
    /// No `compact_boundary` was emitted (for example, not enough messages to compact).
    Unchanged {
        /// Explanation text returned by Claude Code, or `"nothing was compacted"` when empty.
        reason: String,
    },
}

/// Parameters for executing an unattended scheduled job via [`run_job`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunJobOptions {
    /// User prompt for the single unattended turn.
    pub prompt: String,
    /// Optional model override.
    pub model: Option<String>,
    /// Optional allowed-tool whitelist.
    pub allowed_tools: Option<Vec<String>>,
    /// Total deadline covering spawn, initialize, and turn completion.
    pub timeout: Duration,
}

/// Queries the `get_usage` control endpoint (`skip_behaviors: true`) on a headless `claude` child
/// process without sending any model turn, returning the raw parsed [`GetUsageSummary`] when plan
/// windows are available.
///
/// # Errors
///
/// Returns [`ClaudePrintError`] if spawning, initializing, requesting usage, parsing the payload,
/// or staying within `timeout`/`abort` fails.
pub async fn probe_usage_raw(
    launch: &ClaudePrintLaunch,
    timeout: Duration,
    mut abort: AbortSignal,
) -> Result<Option<GetUsageSummary>, ClaudePrintError> {
    let deadline = Instant::now() + timeout;
    let cli_options = CliArgsOptions {
        tools: Some(Vec::new()),
        setting_sources: Some(Vec::new()),
        strict_mcp_config: true,
        permission_mode: Some("dontAsk".to_owned()),
        persist_session: Some(false),
        ..CliArgsOptions::default()
    };

    let mut session = ClaudePrintSession::spawn(launch, &cli_options)?;
    let res = async {
        session
            .initialize(None, deadline, timeout, &mut abort)
            .await?;
        let req = encode_get_usage_request("req_2", true);
        let payload = session
            .send_control_request("req_2", &req, deadline, timeout, &mut abort)
            .await?
            .ok_or_else(|| {
                ClaudePrintError::Protocol("get_usage control_response missing payload".to_owned())
            })?;
        extract_get_usage(&payload).map_err(ClaudePrintError::Protocol)
    }
    .await;
    session.close().await;
    res
}

/// Fetches an account's Anthropic quota windows and extra-usage state via [`probe_usage_raw`] and
/// normalizes them into [`UnifiedRateLimit`].
///
/// # Errors
///
/// Propagates any [`ClaudePrintError`] from [`probe_usage_raw`].
pub async fn probe_usage(
    launch: &ClaudePrintLaunch,
    timeout: Duration,
    abort: AbortSignal,
) -> Result<Option<UnifiedRateLimit>, ClaudePrintError> {
    let raw = probe_usage_raw(launch, timeout, abort).await?;
    Ok(raw.as_ref().and_then(unified_from_reported_limits))
}

/// Opens a five-hour quota window by sending one minimal Haiku turn (`ok`) with tools disabled,
/// zero setting sources, strict MCP config, and `--no-session-persistence`.
///
/// # Errors
///
/// Returns [`ClaudePrintError`] on transport, protocol, turn-error, missing-result, timeout,
/// or abort failure.
pub async fn open_window(
    launch: &ClaudePrintLaunch,
    timeout: Duration,
    mut abort: AbortSignal,
) -> Result<String, ClaudePrintError> {
    let deadline = Instant::now() + timeout;
    let cli_options = CliArgsOptions {
        thinking: Some(ThinkingMode::Disabled),
        max_turns: Some(1),
        model: Some(WINDOW_OPENING_MODEL.to_owned()),
        tools: Some(Vec::new()),
        setting_sources: Some(Vec::new()),
        strict_mcp_config: true,
        permission_mode: Some("dontAsk".to_owned()),
        persist_session: Some(false),
        ..CliArgsOptions::default()
    };

    let mut session = ClaudePrintSession::spawn(launch, &cli_options)?;
    let res = run_single_user_turn(
        &mut session,
        Some(WINDOW_OPENING_SYSTEM_PROMPT),
        WINDOW_OPENING_PROMPT,
        "the opening request ended without a result",
        deadline,
        timeout,
        &mut abort,
    )
    .await;
    session.close().await;
    res
}

/// Executes an unattended scheduled job isolated to user settings (`--setting-sources=user`,
/// `--strict-mcp-config`, `--permission-mode=dontAsk`).
///
/// # Errors
///
/// Returns [`ClaudePrintError`] on transport, protocol, turn-error, missing-result, timeout,
/// or abort failure.
pub async fn run_job(
    launch: &ClaudePrintLaunch,
    options: &RunJobOptions,
    mut abort: AbortSignal,
) -> Result<String, ClaudePrintError> {
    let deadline = Instant::now() + options.timeout;
    let cli_options = CliArgsOptions {
        model: options.model.clone(),
        allowed_tools: options.allowed_tools.clone(),
        setting_sources: Some(
            JOB_ISOLATION_SETTING_SOURCES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        ),
        strict_mcp_config: true,
        permission_mode: Some("dontAsk".to_owned()),
        ..CliArgsOptions::default()
    };

    let mut session = ClaudePrintSession::spawn(launch, &cli_options)?;
    let res = run_single_user_turn(
        &mut session,
        None,
        &options.prompt,
        "the run ended without a result",
        deadline,
        options.timeout,
        &mut abort,
    )
    .await;
    session.close().await;
    res
}

/// Resumes `session_id` with `--setting-sources=user --strict-mcp-config` (keeping session
/// persistence enabled so the compaction boundary writes to the transcript) and sends `/compact`.
///
/// # Errors
///
/// Returns [`ClaudePrintError`] on transport, protocol, turn-error, missing-result, timeout,
/// or abort failure.
pub async fn compact_session(
    launch: &ClaudePrintLaunch,
    session_id: &str,
    timeout: Duration,
    mut abort: AbortSignal,
) -> Result<CompactionResult, ClaudePrintError> {
    let deadline = Instant::now() + timeout;
    let cli_options = CliArgsOptions {
        resume: Some(session_id.to_owned()),
        setting_sources: Some(
            JOB_ISOLATION_SETTING_SOURCES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        ),
        strict_mcp_config: true,
        ..CliArgsOptions::default()
    };

    let mut session = ClaudePrintSession::spawn(launch, &cli_options)?;
    let res = async {
        session
            .initialize(None, deadline, timeout, &mut abort)
            .await?;
        session.send_user_and_close_stdin("/compact").await?;

        let mut boundary: Option<CompactBoundary> = None;
        loop {
            match session.next_frame(deadline, timeout, &mut abort).await? {
                Some(StdoutFrame::CompactBoundary(b)) => boundary = Some(b),
                Some(StdoutFrame::Result(turn)) => {
                    let text = evaluate_sdk_result(&turn).map_err(ClaudePrintError::TurnFailed)?;
                    return Ok(match boundary {
                        Some(b) => CompactionResult::Compacted {
                            before_tokens: Some(b.pre_tokens),
                            after_tokens: b.post_tokens,
                        },
                        None => CompactionResult::Unchanged {
                            reason: if text.is_empty() {
                                "nothing was compacted".to_owned()
                            } else {
                                text
                            },
                        },
                    });
                }
                Some(_) => {}
                None => {
                    return Err(session
                        .eof_result_error("the compaction ended without a result")
                        .await);
                }
            }
        }
    }
    .await;
    session.close().await;
    res
}

async fn run_single_user_turn(
    session: &mut ClaudePrintSession,
    system_prompt: Option<&str>,
    user_text: &str,
    missing_msg: &'static str,
    deadline: Instant,
    timeout: Duration,
    abort: &mut AbortSignal,
) -> Result<String, ClaudePrintError> {
    session
        .initialize(system_prompt, deadline, timeout, abort)
        .await?;
    session.send_user_and_close_stdin(user_text).await?;
    loop {
        match session.next_frame(deadline, timeout, abort).await? {
            Some(StdoutFrame::Result(turn)) => {
                return evaluate_sdk_result(&turn).map_err(ClaudePrintError::TurnFailed);
            }
            Some(_) => {}
            None => return Err(session.eof_result_error(missing_msg).await),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::abort::AbortHandle;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "agent-shim-claude-print-{name}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let script = dir.join(name);
        fs::write(&script, body).expect("write mock script");
        let mut perms = fs::metadata(&script).expect("stat script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).expect("chmod +x script");
        script
    }

    fn base_launch(dir: &TempDir, script: PathBuf) -> ClaudePrintLaunch {
        ClaudePrintLaunch {
            bin: script,
            cwd: dir.path().to_path_buf(),
            env: BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("NODE_OPTIONS".to_owned(), "--inspect=9999".to_owned()),
                ("DEBUG".to_owned(), "1".to_owned()),
            ]),
        }
    }

    #[tokio::test]
    async fn probe_usage_verifies_args_env_banner_tolerance_unavailable_and_control_error() {
        let dir = TempDir::new("probe");
        let args_log = dir.path().join("args.log");
        let env_log = dir.path().join("env.log");
        let stdin_log = dir.path().join("stdin.log");
        let script = write_mock_script(
            dir.path(),
            "mock-claude",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
env | sort > "{}"
: > "{}"
echo "Non-JSON banner from mock binary"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"req_1","response":{{}}}}}}'
      ;;
    *'"subtype":"get_usage"'*)
      printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"req_2","response":{{"rate_limits_available":true,"rate_limits":{{"five_hour":{{"utilization":24,"resets_at":"2026-10-08T10:59:58.695666+00:00"}},"seven_day":{{"utilization":16,"resets_at":"2026-10-11T12:59:58.695696+01:00"}}}},"subscription_type":"max"}}}}}}'
      ;;
  esac
done
"#,
                args_log.display(),
                env_log.display(),
                stdin_log.display(),
                stdin_log.display(),
            ),
        );

        let unified = probe_usage(
            &base_launch(&dir, script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect("probe_usage succeeds")
        .expect("Some unified rate limit");

        assert_eq!(
            unified.five_hour.as_ref().and_then(|w| w.utilization),
            Some(0.24)
        );
        assert_eq!(
            unified
                .seven_day
                .as_ref()
                .and_then(|w| w.resets_at.as_deref()),
            Some("2026-10-11T11:59:58.695Z")
        );

        let recorded_args: Vec<String> = fs::read_to_string(&args_log)
            .expect("read args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            recorded_args,
            vec![
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--tools=",
                "--setting-sources=",
                "--strict-mcp-config",
                "--permission-mode=dontAsk",
                "--no-session-persistence",
            ]
        );
        let env_text = fs::read_to_string(&env_log).expect("read env");
        assert!(!env_text.contains("NODE_OPTIONS="));
        assert!(!env_text.contains("DEBUG="));
        assert!(env_text.contains("CLAUDE_AGENT_SDK_VERSION=0.3.319"));
        assert!(env_text.contains("CLAUDE_CODE_ENTRYPOINT=sdk-ts"));
        assert!(env_text.contains("CLAUDE_CODE_SDK_READS_SESSION_STATE=1"));

        let stdin_lines: Vec<String> = fs::read_to_string(&stdin_log)
            .expect("read stdin")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(stdin_lines.len(), 2);
        assert!(stdin_lines[0].contains(r#""subtype":"initialize""#));
        assert!(stdin_lines[1].contains(r#""subtype":"get_usage""#));
        assert!(stdin_lines[1].contains(r#""skip_behaviors":true"#));

        // Unavailable branch
        let unavail_script = write_mock_script(
            dir.path(),
            "mock-unavail",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"subtype":"get_usage"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_2","response":{"rate_limits_available":false,"rate_limits":null,"subscription_type":null}}}'
      ;;
  esac
done
"#,
        );
        let unavail = probe_usage(
            &base_launch(&dir, unavail_script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect("unavailable succeeds with None");
        assert_eq!(unavail, None);

        // Control error branch
        let err_script = write_mock_script(
            dir.path(),
            "mock-ctrl-err",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"subtype":"get_usage"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"error","request_id":"req_2","error":"not authenticated","error_code":"auth_required"}}'
      ;;
  esac
done
"#,
        );
        let err = probe_usage(
            &base_launch(&dir, err_script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect_err("control error");
        assert!(matches!(
            err,
            ClaudePrintError::ControlError {
                ref request_id,
                ref error,
                error_code: Some(ref code),
            } if request_id == "req_2" && error == "not authenticated" && code == "auth_required"
        ));
    }

    #[tokio::test]
    async fn open_window_verifies_args_system_prompt_user_turn_and_failure_modes() {
        let dir = TempDir::new("window");
        let args_log = dir.path().join("args.log");
        let stdin_log = dir.path().join("stdin.log");
        let script = write_mock_script(
            dir.path(),
            "mock-window",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
: > "{}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"req_1","response":{{}}}}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{{"type":"system","subtype":"init"}}'
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"OK","errors":[]}}'
      ;;
  esac
done
"#,
                args_log.display(),
                stdin_log.display(),
                stdin_log.display(),
            ),
        );

        let reply = open_window(
            &base_launch(&dir, script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect("open_window ok");
        assert_eq!(reply, "OK");

        let args: Vec<String> = fs::read_to_string(&args_log)
            .expect("read args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            args,
            vec![
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--thinking=disabled",
                "--max-turns=1",
                "--model=haiku",
                "--tools=",
                "--setting-sources=",
                "--strict-mcp-config",
                "--permission-mode=dontAsk",
                "--no-session-persistence",
            ]
        );
        let stdin_lines: Vec<String> = fs::read_to_string(&stdin_log)
            .expect("read stdin")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(stdin_lines.len(), 2);
        assert!(stdin_lines[0].contains(r#""systemPrompt":["Reply with one word."]"#));
        assert!(stdin_lines[1].contains(r#""text":"ok""#));

        // API error in result frame
        let err_script = write_mock_script(
            dir.path(),
            "mock-window-err",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":true,"result":"rate limited","errors":[]}'
      ;;
  esac
done
"#,
        );
        let err = open_window(
            &base_launch(&dir, err_script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect_err("is_error fails");
        assert_eq!(err.to_string(), "the run ended on an error: rate limited");

        // Clean EOF without result
        let eof_script = write_mock_script(
            dir.path(),
            "mock-window-eof",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"type":"user"'*)
      exit 0
      ;;
  esac
done
"#,
        );
        let eof_err = open_window(
            &base_launch(&dir, eof_script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect_err("missing result fails");
        assert_eq!(
            eof_err.to_string(),
            "the opening request ended without a result"
        );
    }

    #[tokio::test]
    async fn run_job_verifies_isolation_args_and_max_turns_error() {
        let dir = TempDir::new("job");
        let args_log = dir.path().join("args.log");
        let stdin_log = dir.path().join("stdin.log");
        let script = write_mock_script(
            dir.path(),
            "mock-job",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
: > "{}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"req_1","response":{{}}}}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"job complete","errors":[]}}'
      ;;
  esac
done
"#,
                args_log.display(),
                stdin_log.display(),
                stdin_log.display(),
            ),
        );

        let result = run_job(
            &base_launch(&dir, script),
            &RunJobOptions {
                prompt: "Run daily report".to_owned(),
                model: Some("sonnet".to_owned()),
                allowed_tools: Some(vec!["Read".to_owned(), "Grep".to_owned()]),
                timeout: Duration::from_secs(5),
            },
            AbortSignal::never(),
        )
        .await
        .expect("run_job ok");
        assert_eq!(result, "job complete");

        let args: Vec<String> = fs::read_to_string(&args_log)
            .expect("read args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            args,
            vec![
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--model=sonnet",
                "--allowedTools=Read,Grep",
                "--setting-sources=user",
                "--strict-mcp-config",
                "--permission-mode=dontAsk",
            ]
        );
        let stdin_lines: Vec<String> = fs::read_to_string(&stdin_log)
            .expect("read stdin")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(stdin_lines.len(), 2);
        assert!(stdin_lines[1].contains(r#""text":"Run daily report""#));

        // error_max_turns failure
        let max_turns_script = write_mock_script(
            dir.path(),
            "mock-job-max",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"result","subtype":"error_max_turns","is_error":false,"result":null,"errors":[]}'
      ;;
  esac
done
"#,
        );
        let max_err = run_job(
            &base_launch(&dir, max_turns_script),
            &RunJobOptions {
                prompt: "loop".to_owned(),
                model: None,
                allowed_tools: None,
                timeout: Duration::from_secs(5),
            },
            AbortSignal::never(),
        )
        .await
        .expect_err("error_max_turns fails");
        assert_eq!(max_err.to_string(), "the run ended as error_max_turns");
    }

    #[tokio::test]
    async fn compact_session_handles_compacted_and_unchanged_outcomes() {
        let dir = TempDir::new("compact");
        let args_log = dir.path().join("args.log");
        let stdin_log = dir.path().join("stdin.log");
        let script = write_mock_script(
            dir.path(),
            "mock-compact",
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
: > "{}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{}"
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"req_1","response":{{}}}}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{{"type":"system","subtype":"compact_boundary","compact_metadata":{{"trigger":"manual","pre_tokens":42000,"post_tokens":11000}}}}'
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"Compacted","errors":[]}}'
      ;;
  esac
done
"#,
                args_log.display(),
                stdin_log.display(),
                stdin_log.display(),
            ),
        );

        let compacted = compact_session(
            &base_launch(&dir, script),
            "sess_abc",
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect("compacted ok");
        assert_eq!(
            compacted,
            CompactionResult::Compacted {
                before_tokens: Some(42_000),
                after_tokens: Some(11_000),
            }
        );

        let args: Vec<String> = fs::read_to_string(&args_log)
            .expect("read args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(!args.iter().any(|a| a == "--no-session-persistence"));
        assert!(args.iter().any(|a| a == "--resume=sess_abc"));
        assert!(args.iter().any(|a| a == "--setting-sources=user"));
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        let stdin_text = fs::read_to_string(&stdin_log).expect("read stdin");
        assert!(stdin_text.contains(r#""text":"/compact""#));

        // Unchanged with custom reason and unchanged with empty reason
        let unchanged_script = write_mock_script(
            dir.path(),
            "mock-unchanged",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Not enough messages to compact","errors":[]}'
      ;;
  esac
done
"#,
        );
        let unchanged = compact_session(
            &base_launch(&dir, unchanged_script),
            "sess_abc",
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect("unchanged ok");
        assert_eq!(
            unchanged,
            CompactionResult::Unchanged {
                reason: "Not enough messages to compact".to_owned(),
            }
        );

        let empty_script = write_mock_script(
            dir.path(),
            "mock-empty",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"req_1","response":{}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"","errors":[]}'
      ;;
  esac
done
"#,
        );
        let empty_unchanged = compact_session(
            &base_launch(&dir, empty_script),
            "sess_abc",
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect("empty unchanged ok");
        assert_eq!(
            empty_unchanged,
            CompactionResult::Unchanged {
                reason: "nothing was compacted".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn handles_timeout_abort_and_non_zero_process_exit_with_stderr() {
        let dir = TempDir::new("errors");

        let slow_script = write_mock_script(
            dir.path(),
            "mock-slow",
            r#"#!/bin/sh
sleep 5
"#,
        );
        let timed_out = probe_usage(
            &base_launch(&dir, slow_script.clone()),
            Duration::from_millis(80),
            AbortSignal::never(),
        )
        .await
        .expect_err("should time out");
        assert!(matches!(timed_out, ClaudePrintError::TimedOut(_)));

        let (abort_handle, abort_sig) = AbortHandle::new();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            abort_handle.abort();
        });
        let aborted = probe_usage(
            &base_launch(&dir, slow_script),
            Duration::from_secs(5),
            abort_sig,
        )
        .await
        .expect_err("should abort");
        assert!(matches!(aborted, ClaudePrintError::Aborted));

        let crash_script = write_mock_script(
            dir.path(),
            "mock-crash",
            r#"#!/bin/sh
echo "fatal authentication error" >&2
exit 42
"#,
        );
        let exited = open_window(
            &base_launch(&dir, crash_script),
            Duration::from_secs(5),
            AbortSignal::never(),
        )
        .await
        .expect_err("should surface exit code + stderr");
        assert!(matches!(
            exited,
            ClaudePrintError::ProcessExited {
                code: Some(42),
                ref stderr,
            } if stderr.contains("fatal authentication error")
        ));
    }
}
