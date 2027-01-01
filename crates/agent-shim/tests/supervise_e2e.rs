//! End-to-end and unit tests for `agent_shim::supervise`:
//! transcript/goal/plugin-turn follower, registry/hook-guard/marks/stop-summary,
//! control plugin staging & IPC & door lookups, compaction decision & mover,
//! and the asynchronous `supervise()` loop with fakes.
//!
//! All tests isolate disk state strictly under `std::env::temp_dir()`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_shim::launcher::claude::{LaunchDecision, LaunchPlan, LaunchPlanCallbacks};
use agent_shim::launcher::pool::PoolLaunchResolution;
use agent_shim::launcher::real_ports::{RealConfigFs, RealFarmFs};
use agent_shim::launcher::{LogPort, RecordingLogPort};
use agent_shim::supervise::compaction::{
    CompactRequest, CompactionCandidate, CompactionController, CompactionDecision, CompactionInput,
    CompactionWiring, create_compaction_deps, decide_compaction,
};
use agent_shim::supervise::control::{
    LaunchControl, LaunchControlCandidate, LaunchedBridgeLookup, SESSION_CONTROL_PLUGIN_NAME,
    SessionControlConversation, SessionControlPluginPaths, SessionControlRequestOptions,
    compact_in_session, door_launched_rc_lookup_with, door_supervised_rc_lookup_with,
    launch_control_plugin_gate, launched_session_of_bridge, register_launch_control,
    run_goal_in_session, session_control_conversation, session_control_ready,
    session_control_version, stage_session_control_plugin, submit_turn_in_session,
    with_session_control_plugin,
};
use agent_shim::supervise::hook_guard::{
    HookGuardDeps, announce_hook, current_conversation, hooks_pending, is_session_state_file,
    stop_hooks_finished,
};
use agent_shim::supervise::launch::{
    parse_supervise_pool_policy, stage_supervised_settings, supervises_launch,
};
use agent_shim::supervise::marks::{
    HookInvocation, MarkContext, RecordMarkParams, SUPERVISE_MARK_COMMAND, mark_from_hook,
    mark_hooks_settings, record_mark, record_unknown,
};
use agent_shim::supervise::mover::{
    IdentityMoveRequest, MoveOutcome, MoveRequest, MoverDeps, QuotaHit, create_identity_mover,
    create_mover, quota_hit_of,
};
use agent_shim::supervise::ports::{
    ChildSignal, SignalPort, SpawnResult, SpawnedChildHandle, SupervisedSpawnPort, TimerHandle,
    TimerPort,
};
use agent_shim::supervise::registry::{
    SessionControl, SessionState, SupervisedBridgeLookup, SupervisedSession, TurnMark,
    committed_context_tokens, control_plugin_paths_of, live_supervised, read_model_move,
    read_session_control, read_session_state, register_supervised, remove_model_move,
    request_account_move, session_state_path, supervised_session_of_bridge, unregister_supervised,
    write_session_control, write_session_state,
};
use agent_shim::supervise::supervisor::{
    ClaimedModelMove, CompactionOutcome, CompactionPhase, LifecycleEvent, LifecycleRecorderParams,
    LiveCompactionPort, SupervisorCompaction, SupervisorDeps, create_lifecycle_recorder, supervise,
};
use agent_shim::supervise::transcript::{
    NO_PLUGIN_TURNS, PluginTurnLast, PluginTurns, RealTranscriptReadPort, TranscriptFollower,
    TranscriptGoal, TranscriptReadPort, active_goal_of_transcript, goal_after_line,
    plugin_turns_after_line,
};
use agent_shim_claude_print::{AbortHandle, CompactionResult};
use agent_shim_core::config_store::ConfigStoreError;
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::claude_session::{ClaudeConversation, SupervisedLaunch};
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::launcher_core::flags::{HoldOutcome, LAUNCH_CANCELLED_EXIT};
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::add_identity;
use agent_shim_core::stores::pools::{PoolPolicy, add_pool};
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::pool_pick::PoolDefinition;
use agent_shim_core::usage::rate_limit::{QuotaWindow, UnifiedRateLimit};
use agent_shim_core::usage::store::{UsageStore, read_usage_log, read_usage_snapshot};
use agent_shim_core::usage::windows::{RateLimitState, UsageRecord, UsageSnapshot};
use agent_shim_core::version_discovery::ClaudeCodeVersionGate;
use agent_shim_door::rc_session_commands::LocalTargetLookup;
use agent_shim_host::is_time_zone;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard {
    root: PathBuf,
}

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-sup-test-{name}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("create temp test dir");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }

    fn layout(&self) -> LayoutPaths {
        LayoutPaths::build(&self.root.to_string_lossy())
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn tokio_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

fn uuid_n(tag: u8) -> String {
    let h = format!("{tag:02x}");
    let p8 = h.repeat(4);
    let p4 = h.repeat(2);
    let p12 = h.repeat(6);
    format!("{p8}-{p4}-4{}-8{}-{p12}", &p4[..3], &p4[..3])
}

fn make_rate_limit(obs_ms: f64, util: f64, status: &str, resets_ms: f64) -> RateLimitState {
    RateLimitState {
        observed_at: iso_of(obs_ms).expect("obs iso"),
        headers: BTreeMap::new(),
        unified: Some(UnifiedRateLimit {
            status: Some(status.to_owned()),
            five_hour: Some(QuotaWindow {
                utilization: Some(util),
                resets_at: iso_of(resets_ms),
                status: Some(status.to_owned()),
                grace_utilization: None,
            }),
            reset_at: iso_of(resets_ms),
            ..Default::default()
        }),
        plan_windows_unavailable_at: None,
    }
}

fn record_snapshot_rate_limit(
    paths: &LayoutPaths,
    identity_id: &str,
    obs_ms: f64,
    util: f64,
    status: &str,
    resets_ms: f64,
) -> UsageSnapshot {
    let fs = RealConfigFs;
    let now = || obs_ms;
    let no_acct = |_: &str| Ok(None);
    let noop = |_: &str| {};
    let store = UsageStore::new(&fs, paths, std::process::id(), &now, &no_acct, &noop);
    store
        .record_rate_limit(
            identity_id,
            ANTHROPIC_PROVIDER,
            make_rate_limit(obs_ms, util, status, resets_ms),
        )
        .expect("record rate limit");
    read_usage_snapshot(&fs, Path::new(&paths.usage_snapshots_dir), identity_id)
        .expect("read snapshot")
        .expect("snapshot present")
}

fn write_exhausted_snapshot(
    paths: &LayoutPaths,
    identity_id: &str,
    identity_name: &str,
    obs_ms: f64,
    resets_ms: f64,
) {
    let obs_iso = iso_of(obs_ms).expect("obs iso");
    let reset_iso = iso_of(resets_ms).expect("reset iso");
    let snap_dir = Path::new(&paths.usage_snapshots_dir);
    std::fs::create_dir_all(snap_dir).expect("mkdir usage_snapshots_dir");
    let body = json!({
        "schemaVersion": 1,
        "identity": identity_name,
        "updatedAt": obs_iso,
        "providers": {
            "anthropic": {
                "lastRequestAt": obs_iso,
                "lastStatus": 429,
                "rateLimit": {
                    "observedAt": obs_iso,
                    "headers": {},
                    "unified": {
                        "status": "rejected",
                        "fiveHour": {
                            "utilization": 1.0,
                            "resetsAt": reset_iso,
                            "status": "rejected"
                        },
                        "resetAt": reset_iso
                    }
                },
                "lastLimit": {
                    "kind": "quota-exhausted",
                    "retryAfterSeconds": 120,
                    "resetAt": reset_iso,
                    "window": "five_hour",
                    "evidence": ["status:429"],
                    "observedAt": obs_iso,
                    "status": 429
                }
            }
        }
    });
    std::fs::write(
        snap_dir.join(format!("{identity_id}.json")),
        format!("{body}\n"),
    )
    .expect("write exhausted snapshot");
}

fn append_usage_log_jsonl(paths: &LayoutPaths, record: &Value) {
    let at = record
        .get("at")
        .and_then(Value::as_str)
        .expect("record has at");
    let day = &at[..10];
    let log_dir = Path::new(&paths.usage_log_dir);
    std::fs::create_dir_all(log_dir).expect("mkdir usage_log_dir");
    let file = log_dir.join(format!("{day}.{}.jsonl", std::process::id()));
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .expect("open usage log jsonl");
    writeln!(f, "{record}").expect("append usage record");
}

fn load_usage_records(paths: &LayoutPaths, since_ms: Option<f64>) -> Vec<UsageRecord> {
    read_usage_log(&RealConfigFs, Path::new(&paths.usage_log_dir), since_ms)
        .unwrap()
        .records
}

fn write_transcript_context(path: &str, tokens: u64, bridge_id: Option<&str>) {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent).expect("mkdir transcript parent");
    }
    let mut content = String::new();
    if let Some(bid) = bridge_id {
        content.push_str(&format!(
            "{}\n",
            json!({ "type": "bridge-session", "bridgeSessionId": bid })
        ));
    }
    content.push_str(&format!(
        "{}\n",
        json!({
            "type": "assistant",
            "message": {
                "usage": {
                    "input_tokens": tokens,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": 50
                }
            }
        })
    ));
    std::fs::write(path, content).expect("write transcript");
}

fn test_decision(identity_id: Option<&str>, identity_name: Option<&str>) -> LaunchDecision {
    LaunchDecision {
        identity: identity_name.map(str::to_owned),
        identity_id: identity_id.map(str::to_owned),
        identity_source: "test".to_owned(),
        pool: None,
        config_dir_escape_hatch: false,
        config_dir: None,
        config_profile: None,
        config_profile_source: "none".to_owned(),
        provider: None,
    }
}

fn noop_callbacks() -> LaunchPlanCallbacks {
    LaunchPlanCallbacks::default()
}

// ===========================================================================
// Group 1: Transcript, Goal, Plugin Turns, and TranscriptFollower
// ===========================================================================

#[test]
fn group1_goal_plugin_turns_and_transcript_follower() {
    // 1. goal_after_line & active_goal_of_transcript
    let start_sentinel = json!({
        "type": "attachment",
        "attachment": { "type": "goal_status", "condition": "tests pass", "sentinel": true, "met": false }
    })
    .to_string();
    let check_1 = json!({
        "type": "attachment",
        "attachment": { "type": "goal_status", "condition": "tests pass", "met": false, "reason": "2 remaining" }
    })
    .to_string();
    let other_cond = json!({
        "type": "attachment",
        "attachment": { "type": "goal_status", "condition": "unrelated", "met": false, "reason": "ignored" }
    })
    .to_string();
    let met_line = json!({
        "type": "attachment",
        "attachment": { "type": "goal_status", "condition": "tests pass", "met": true }
    })
    .to_string();
    let failed_line = json!({
        "type": "attachment",
        "attachment": { "type": "goal_status", "condition": "tests pass", "failed": true }
    })
    .to_string();
    let clear_sentinel = json!({
        "type": "attachment",
        "attachment": { "type": "goal_status", "condition": "tests pass", "sentinel": true, "met": true }
    })
    .to_string();

    let g = goal_after_line(None, &start_sentinel);
    assert_eq!(
        g,
        Some(TranscriptGoal {
            condition: "tests pass".to_owned(),
            iterations: 0,
            last_check: None,
        })
    );
    let g = goal_after_line(g, &check_1);
    assert_eq!(
        g,
        Some(TranscriptGoal {
            condition: "tests pass".to_owned(),
            iterations: 1,
            last_check: Some("2 remaining".to_owned()),
        })
    );
    let g_mismatch = goal_after_line(g.clone(), &other_cond);
    assert_eq!(g_mismatch, g);
    assert_eq!(goal_after_line(g.clone(), &met_line), None);
    assert_eq!(goal_after_line(g.clone(), &failed_line), None);
    assert_eq!(goal_after_line(g, &clear_sentinel), None);

    let full_transcript = format!("{start_sentinel}\n{check_1}\n");
    assert_eq!(
        active_goal_of_transcript(&full_transcript),
        Some(TranscriptGoal {
            condition: "tests pass".to_owned(),
            iterations: 1,
            last_check: Some("2 remaining".to_owned()),
        })
    );

    // 2. plugin_turns_after_line
    let u1 = uuid_n(0x11);
    let u2 = uuid_n(0x22);
    let valid_plugin_turn = json!({
        "type": "user",
        "uuid": u1,
        "origin": { "kind": "plugin", "name": SESSION_CONTROL_PLUGIN_NAME, "asUser": true },
        "message": { "content": "please run tests" }
    })
    .to_string();
    let not_as_user = json!({
        "type": "user",
        "uuid": u2,
        "origin": { "kind": "plugin", "name": SESSION_CONTROL_PLUGIN_NAME, "asUser": false },
        "message": { "content": "framed turn" }
    })
    .to_string();
    let other_origin = json!({
        "type": "user",
        "uuid": u2,
        "origin": { "kind": "cli", "asUser": true },
        "message": { "content": "cli turn" }
    })
    .to_string();

    let t = plugin_turns_after_line(NO_PLUGIN_TURNS, &valid_plugin_turn);
    assert_eq!(
        t,
        PluginTurns {
            count: 1,
            last: Some(PluginTurnLast {
                uuid: u1.clone(),
                text: "please run tests".to_owned(),
            }),
        }
    );
    assert_eq!(plugin_turns_after_line(t.clone(), &not_as_user), t);
    assert_eq!(plugin_turns_after_line(t.clone(), &other_origin), t);

    // 3. TranscriptFollower over RealTranscriptReadPort: split UTF-8, append, shrink, delete
    let tmp = TempDirGuard::new("follower");
    let tp = tmp.path().join("conv.jsonl");
    let tp_str = tp.to_string_lossy().into_owned();
    let rt = tokio_rt();
    let port: Arc<dyn TranscriptReadPort> = Arc::new(RealTranscriptReadPort);
    let follower = TranscriptFollower::new(port);

    rt.block_on(async {
        // Missing file -> None
        assert_eq!(follower.facts_of(&tp_str).await.unwrap(), None);

        // Initial lines with bridge-session + partial multi-byte UTF-8 'é' (0xC3 0xA9) split across writes.
        let line1 = format!(
            "{}\n{}\n",
            json!({ "type": "bridge-session", "bridgeSessionId": "cse_bridge1" }),
            start_sentinel
        );
        let turn_cafe = json!({
            "type": "user",
            "uuid": u1,
            "origin": { "kind": "plugin", "name": SESSION_CONTROL_PLUGIN_NAME, "asUser": true },
            "message": { "content": "café" }
        })
        .to_string();
        let turn_bytes = format!("{turn_cafe}\n").into_bytes();
        // Split right inside 'é': find byte 0xc3
        let split_idx = turn_bytes
            .iter()
            .position(|&b| b == 0xc3)
            .expect("contains UTF-8 c3")
            + 1;

        let mut initial = line1.into_bytes();
        initial.extend_from_slice(&turn_bytes[..split_idx]);
        std::fs::write(&tp, &initial).expect("write split chunk");

        let f1 = follower
            .facts_of(&tp_str)
            .await
            .unwrap()
            .expect("facts present");
        assert_eq!(f1.bridge_session_id.as_deref(), Some("cse_bridge1"));
        assert_eq!(
            f1.goal,
            Some(TranscriptGoal {
                condition: "tests pass".to_owned(),
                iterations: 0,
                last_check: None,
            })
        );
        assert_eq!(f1.plugin_turns.count, 0);

        // Append remaining UTF-8 byte + newline + goal iteration check
        let mut combined = initial;
        combined.extend_from_slice(&turn_bytes[split_idx..]);
        combined.extend_from_slice(format!("{check_1}\n").as_bytes());
        std::fs::write(&tp, &combined).expect("append remaining chunk");

        let f2 = follower.facts_of(&tp_str).await.unwrap().expect("appended");
        assert_eq!(f2.bridge_session_id.as_deref(), Some("cse_bridge1"));
        assert_eq!(f2.plugin_turns.count, 1);
        assert_eq!(
            f2.plugin_turns.last.as_ref().map(|l| l.text.as_str()),
            Some("café")
        );
        assert_eq!(f2.goal.as_ref().map(|g| g.iterations), Some(1));

        // Truncate/shrink resets follower cursor from byte 0
        let replaced = format!(
            "{}\n",
            json!({ "type": "bridge-session", "bridgeSessionId": "cse_new" })
        );
        std::fs::write(&tp, replaced.as_bytes()).expect("truncate and rewrite");
        let f3 = follower.facts_of(&tp_str).await.unwrap().expect("shrunk");
        assert_eq!(f3.bridge_session_id.as_deref(), Some("cse_new"));
        assert_eq!(f3.goal, None);
        assert_eq!(f3.plugin_turns.count, 0);

        // Delete file forgets cached facts
        std::fs::remove_file(&tp).expect("remove transcript");
        assert_eq!(follower.facts_of(&tp_str).await.unwrap(), None);
    });
}

// ===========================================================================
// Group 2: Marks, Hook Guard, Stop Summary, Registry & Bridge Lookup
// ===========================================================================

#[test]
fn group2_marks_hook_guard_stop_summary_and_registry() {
    let tmp = TempDirGuard::new("marks-reg");
    let paths = tmp.layout();
    let farm_fs = RealFarmFs::new();
    let tp_path = tmp.path().join("transcript.jsonl");
    let tp_str = tp_path.to_string_lossy().into_owned();
    let conv_a = uuid_n(0xa1);
    let conv_b = uuid_n(0xb2);
    let prompt_1 = uuid_n(0xc3);
    let prompt_2 = uuid_n(0xd4);

    // 1. mark_from_hook
    let start_hook = mark_from_hook(
        TurnMark::Busy,
        &json!({
            "hook_event_name": "SessionStart",
            "session_id": conv_a,
            "transcript_path": tp_str,
        }),
    )
    .expect("SessionStart valid");
    assert!(start_hook.session_start);
    assert_eq!(start_hook.mark, TurnMark::Busy);

    let prompt_hook = mark_from_hook(
        TurnMark::Busy,
        &json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": conv_a,
            "transcript_path": tp_str,
            "prompt_id": prompt_1,
        }),
    )
    .expect("UserPromptSubmit valid");
    assert!(!prompt_hook.session_start);
    assert_eq!(prompt_hook.prompt_id.as_deref(), Some(prompt_1.as_str()));

    let stop_hook = mark_from_hook(
        TurnMark::Idle,
        &json!({
            "hook_event_name": "Stop",
            "session_id": conv_a,
            "transcript_path": tp_str,
            "prompt_id": prompt_1,
            "background_tasks": [],
            "session_crons": [],
        }),
    )
    .expect("Stop valid");
    assert_eq!(stop_hook.mark, TurnMark::Idle);

    let stop_busy = mark_from_hook(
        TurnMark::Idle,
        &json!({
            "hook_event_name": "Stop",
            "session_id": conv_a,
            "transcript_path": tp_str,
            "prompt_id": prompt_1,
            "background_tasks": ["bg-1"],
            "session_crons": [],
        }),
    )
    .expect("Stop with bg tasks stays busy");
    assert_eq!(stop_busy.mark, TurnMark::Busy);

    assert!(
        mark_from_hook(
            TurnMark::Busy,
            &json!({
                "hook_event_name": "Stop",
                "session_id": conv_a,
                "transcript_path": tp_str,
            }),
        )
        .is_err()
    );
    assert!(
        mark_from_hook(
            TurnMark::Busy,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": "not-a-uuid",
                "transcript_path": tp_str,
            }),
        )
        .is_err()
    );
    assert!(
        mark_from_hook(
            TurnMark::Busy,
            &json!({
                "hook_event_name": "SessionStart",
                "session_id": conv_a,
                "transcript_path": "relative/transcript.jsonl",
            }),
        )
        .is_err()
    );
    assert_eq!(
        mark_from_hook(TurnMark::Busy, &json!([])),
        Err("[\n  {\n    \"expected\": \"object\",\n    \"code\": \"invalid_type\",\n    \"path\": [],\n    \"message\": \"Invalid input: expected object, received array\"\n  }\n]".to_owned())
    );

    // 2. mark_hooks_settings
    let inv = HookInvocation {
        command: "/usr/local/bin/agent-shim".to_owned(),
        args: vec!["--flag".to_owned()],
    };
    let settings_json = mark_hooks_settings(&inv, &paths.root, "team", &conv_a);
    let parsed_settings: Value = serde_json::from_str(&settings_json).expect("valid settings json");
    let start_cmd = parsed_settings["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .expect("SessionStart hook command");
    assert!(start_cmd.contains("AGENT_SHIM_HOME="));
    assert!(start_cmd.contains(SUPERVISE_MARK_COMMAND));
    assert!(start_cmd.contains("team"));

    // 3. announce_hook + HookGuard + pending marker + dead PID cleanup
    let sid = uuid_n(0x01);
    let alive_pid = std::process::id();
    let dead_pid = 999_991_u32;
    let t_now = 1_700_000_100_000.0;
    let is_running_fn = |p: u32| p == alive_pid;
    let sleep_no = |_: u64| {};

    // Dead PID leaves an orphaned marker that must be reaped when another hook finishes
    let now_dead = || t_now;
    let stale_ann = announce_hook(
        HookGuardDeps {
            fs: &farm_fs,
            paths: &paths,
            pid: dead_pid,
            token: "tok-dead",
            now: &now_dead,
            is_running: &is_running_fn,
            sleep: &sleep_no,
            max_attempts: Some(3),
        },
        "team",
        &sid,
    )
    .unwrap();
    drop(stale_ann);
    assert!(hooks_pending(&farm_fs, &paths, "team", &sid).unwrap());
    assert!(is_session_state_file(
        &sid,
        &format!("{sid}.json"),
        &format!("{sid}.hook.{dead_pid}.json")
    ));

    let now_alive = || t_now + 10.0;
    let ann = announce_hook(
        HookGuardDeps {
            fs: &farm_fs,
            paths: &paths,
            pid: alive_pid,
            token: "tok-alive",
            now: &now_alive,
            is_running: &is_running_fn,
            sleep: &sleep_no,
            max_attempts: Some(3),
        },
        "team",
        &sid,
    )
    .unwrap();
    // While hook pending, current_conversation returns None
    write_transcript_context(&tp_str, 4200, Some("cse_sup_1"));
    let mark_ctx = MarkContext {
        fs: &farm_fs,
        paths: &paths,
        now: &|| t_now + 20.0,
        config_dir: None,
        cwd: "/work",
    };
    record_mark(
        &mark_ctx,
        "team",
        &sid,
        TurnMark::Busy,
        &RecordMarkParams {
            conversation_id: Some(&conv_a),
            transcript_path: Some(&tp_str),
            prompt_id: Some(&prompt_1),
            ending: false,
            session_start: false,
        },
    )
    .expect("record busy");
    assert_eq!(
        current_conversation(&farm_fs, &paths, "team", &sid).unwrap(),
        None
    );

    let guard = ann.acquire().expect("acquire hook guard");
    guard.finish(true, false).unwrap();
    assert!(
        hooks_pending(&farm_fs, &paths, "team", &sid).unwrap(),
        "dead-PID orphaned marker stays until new_turn=true"
    );
    let sweep_ann = announce_hook(
        HookGuardDeps {
            fs: &farm_fs,
            paths: &paths,
            pid: alive_pid,
            token: "tok-sweep",
            now: &now_alive,
            is_running: &is_running_fn,
            sleep: &sleep_no,
            max_attempts: Some(3),
        },
        "team",
        &sid,
    )
    .unwrap();
    sweep_ann
        .acquire()
        .expect("acquire sweep guard")
        .finish(true, true)
        .unwrap();
    assert!(!hooks_pending(&farm_fs, &paths, "team", &sid).unwrap());
    assert_eq!(
        current_conversation(&farm_fs, &paths, "team", &sid)
            .unwrap()
            .as_deref(),
        Some(conv_a.as_str())
    );

    // 4. record_mark: stale prompt_id idle ignored; valid prompt_id sets Idle + reads context_tokens
    record_mark(
        &mark_ctx,
        "team",
        &sid,
        TurnMark::Idle,
        &RecordMarkParams {
            conversation_id: Some(&conv_a),
            transcript_path: Some(&tp_str),
            prompt_id: Some(&prompt_2),
            ending: true,
            session_start: false,
        },
    )
    .expect("stale prompt ignored");
    assert_eq!(
        read_session_state(&farm_fs, &paths, "team", &sid)
            .unwrap()
            .expect("state exists")
            .mark,
        TurnMark::Busy
    );

    record_mark(
        &mark_ctx,
        "team",
        &sid,
        TurnMark::Idle,
        &RecordMarkParams {
            conversation_id: Some(&conv_a),
            transcript_path: Some(&tp_str),
            prompt_id: Some(&prompt_1),
            ending: true,
            session_start: false,
        },
    )
    .expect("valid idle");
    let st_after = read_session_state(&farm_fs, &paths, "team", &sid)
        .unwrap()
        .expect("state");
    assert_eq!(st_after.mark, TurnMark::Idle);
    assert_eq!(st_after.context_tokens, Some(4200));

    // Preserves `compacted` on same conversation, clears it when conversation changes
    let compacted_st = SessionState {
        compacted: true,
        ..st_after
    };
    write_session_state(&farm_fs, &paths, "team", &sid, &compacted_st).unwrap();
    record_unknown(&mark_ctx, "team", &sid).unwrap();
    assert!(
        read_session_state(&farm_fs, &paths, "team", &sid)
            .unwrap()
            .expect("after record_unknown")
            .unavailable
    );
    assert!(
        read_session_state(&farm_fs, &paths, "team", &sid)
            .unwrap()
            .expect("still compacted")
            .compacted
    );
    record_mark(
        &mark_ctx,
        "team",
        &sid,
        TurnMark::Busy,
        &RecordMarkParams {
            conversation_id: Some(&conv_b),
            transcript_path: Some(&tp_str),
            prompt_id: Some(&prompt_2),
            ending: false,
            session_start: false,
        },
    )
    .expect("new conversation");
    assert!(
        !read_session_state(&farm_fs, &paths, "team", &sid)
            .unwrap()
            .expect("new conv clears compacted")
            .compacted
    );
    assert!(Path::new(&session_state_path(&paths, "team", &sid)).exists());

    // Restore conv_a + tp_str for bridge test below
    record_mark(
        &mark_ctx,
        "team",
        &sid,
        TurnMark::Busy,
        &RecordMarkParams {
            conversation_id: Some(&conv_a),
            transcript_path: Some(&tp_str),
            prompt_id: Some(&prompt_1),
            ending: false,
            session_start: false,
        },
    )
    .expect("restore conv_a");

    // 5. stop_hooks_finished
    let marked_iso = iso_of(t_now).unwrap();
    let summary_iso = iso_of(t_now + 5_000.0).unwrap();
    let clean_stop = format!(
        "{}\n{}\n",
        json!({ "type": "assistant", "message": {} }),
        json!({
            "type": "system",
            "subtype": "stop_hook_summary",
            "sessionId": conv_a,
            "timestamp": summary_iso,
            "preventedContinuation": false,
            "stopReason": "",
            "hookErrors": []
        })
    );
    assert!(stop_hooks_finished(&clean_stop, &conv_a, &marked_iso));
    assert!(!stop_hooks_finished(
        clean_stop.trim_end_matches('\n'),
        &conv_a,
        &marked_iso
    ));
    let with_trailing_user = format!(
        "{clean_stop}{}\n",
        json!({ "type": "user", "message": { "content": "hi" } })
    );
    assert!(!stop_hooks_finished(
        &with_trailing_user,
        &conv_a,
        &marked_iso
    ));
    let with_error = format!(
        "{}\n",
        json!({
            "type": "system",
            "subtype": "stop_hook_summary",
            "sessionId": conv_a,
            "timestamp": summary_iso,
            "preventedContinuation": false,
            "stopReason": "",
            "hookErrors": ["boom"]
        })
    );
    assert!(!stop_hooks_finished(&with_error, &conv_a, &marked_iso));

    // 6. committed_context_tokens
    let s1 = SupervisedSession {
        pid: alive_pid,
        session_id: sid.clone(),
        pool: "team".to_owned(),
        identity: "id-a".to_owned(),
        cwd: "/work".to_owned(),
        since: iso_of(t_now).unwrap(),
        carried_tokens: Some(15_000),
    };
    assert_eq!(
        committed_context_tokens(std::slice::from_ref(&s1), &[]).get("id-a"),
        Some(&15_000.0)
    );
    append_usage_log_jsonl(
        &paths,
        &json!({
            "schemaVersion": 1,
            "at": iso_of(t_now + 1_000.0).unwrap(),
            "identity": "id-a",
            "provider": "anthropic",
            "sessionId": sid,
            "route": "anthropic",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 200,
            "latencyMs": 5,
            "durationMs": 10,
            "outcome": "completed"
        }),
    );
    let recs = load_usage_records(&paths, None);
    assert!(committed_context_tokens(std::slice::from_ref(&s1), &recs).is_empty());

    // 7. request_account_move + supervised_session_of_bridge + launched_session_of_bridge
    register_supervised(&farm_fs, &paths, &s1).unwrap();
    assert_eq!(
        live_supervised(&farm_fs, &paths, "team", &is_running_fn)
            .unwrap()
            .len(),
        1
    );
    let ctrl = SessionControl {
        pid: alive_pid,
        directory: "/tmp/fake-ctrl".to_owned(),
    };
    write_session_control(&farm_fs, &paths, "team", &sid, &ctrl).unwrap();
    assert_eq!(
        read_session_control(&farm_fs, &paths, "team", &sid).unwrap(),
        Some(ctrl)
    );
    assert_eq!(
        control_plugin_paths_of(&SessionControl {
            pid: alive_pid,
            directory: "/tmp/fake-ctrl".to_owned(),
        })
        .ready,
        "/tmp/fake-ctrl/ready.json"
    );

    let rt = tokio_rt();
    rt.block_on(async {
        let mut run_set = |pids: Vec<u32>| {
            let valid: HashSet<u32> = pids.into_iter().filter(|&p| p == alive_pid).collect();
            async move { valid }
        };
        let id_lookup = |name: &str| Ok((name == "beta").then(|| "id-b".to_owned()));
        assert!(
            request_account_move(
                &farm_fs,
                &RealConfigFs,
                &paths,
                &mut run_set,
                &id_lookup,
                &|| t_now + 500.0,
                &sid,
                "beta",
                "acct:beta:claude-opus"
            )
            .await
            .expect("the request is written")
        );
        let mm = read_model_move(&farm_fs, &paths, &sid)
            .unwrap()
            .expect("model move written");
        assert_eq!(mm.to, "id-b");
        remove_model_move(&farm_fs, &paths, &sid).unwrap();
        assert_eq!(read_model_move(&farm_fs, &paths, &sid).unwrap(), None);

        assert!(
            !request_account_move(
                &farm_fs,
                &RealConfigFs,
                &paths,
                &mut run_set,
                &id_lookup,
                &|| t_now + 500.0,
                &sid,
                "missing",
                "acct:missing:claude"
            )
            .await
            .expect("nothing to write")
        );

        // A request that cannot be written is an error naming the system's code, never an answer that the session is moving.
        std::fs::write(&paths.model_moves_dir, "not a directory").unwrap_or_else(|_| {
            std::fs::remove_dir_all(&paths.model_moves_dir).expect("clear the moves directory");
            std::fs::write(&paths.model_moves_dir, "not a directory").expect("block the directory");
        });
        let unwritten = request_account_move(
            &farm_fs,
            &RealConfigFs,
            &paths,
            &mut run_set,
            &id_lookup,
            &|| t_now + 500.0,
            &sid,
            "beta",
            "acct:beta:claude-opus",
        )
        .await
        .expect_err("a file stands where the moves directory belongs");
        assert!(
            matches!(unwritten.io_code(), Some("ENOTDIR" | "EEXIST")),
            "{unwritten:?}"
        );
        std::fs::remove_file(&paths.model_moves_dir).expect("unblock the directory");

        let follower = TranscriptFollower::new(Arc::new(RealTranscriptReadPort));
        match supervised_session_of_bridge(&farm_fs, &paths, "cse_sup_1", &mut run_set, &follower)
            .await
            .unwrap()
        {
            SupervisedBridgeLookup::Found(found) => {
                assert_eq!(found.session.session_id, sid);
                assert!(found.control.is_some());
            }
            other => panic!("expected Found bridge, got {other:?}"),
        }
        assert_eq!(
            supervised_session_of_bridge(&farm_fs, &paths, "cse_missing", &mut run_set, &follower)
                .await
                .unwrap(),
            SupervisedBridgeLookup::None
        );

        // Register second session pointing at same bridge -> Ambiguous
        let sid2 = uuid_n(0x02);
        let s2 = SupervisedSession {
            pid: alive_pid,
            session_id: sid2.clone(),
            pool: "team".to_owned(),
            identity: "id-a".to_owned(),
            cwd: "/work".to_owned(),
            since: iso_of(t_now).unwrap(),
            carried_tokens: None,
        };
        register_supervised(&farm_fs, &paths, &s2).unwrap();
        write_session_state(
            &farm_fs,
            &paths,
            "team",
            &sid2,
            &SessionState {
                mark: TurnMark::Idle,
                conversation_id: Some(conv_b.clone()),
                transcript_path: Some(tp_str.clone()),
                prompt_id: None,
                unavailable: false,
                context_tokens: None,
                compacted: false,
                at: iso_of(t_now).unwrap(),
            },
        )
        .unwrap();
        match supervised_session_of_bridge(&farm_fs, &paths, "cse_sup_1", &mut run_set, &follower)
            .await
            .unwrap()
        {
            SupervisedBridgeLookup::Ambiguous(ids) => assert_eq!(ids.len(), 2),
            other => panic!("expected Ambiguous, got {other:?}"),
        }

        // Unsupervised launch control bridge lookup + dead PID reaping
        let plugin =
            stage_session_control_plugin(Some(tmp.path()), Some(alive_pid), Some(&is_running_fn))
                .expect("stage plugin");
        std::fs::write(
            &plugin.paths.session,
            json!({ "conversationId": conv_a, "transcriptPath": tp_str }).to_string(),
        )
        .expect("write session.json");
        let _unreg_dead = register_launch_control(
            Arc::new(RealFarmFs::new()),
            &paths.launch_control_dir,
            &LaunchControl {
                pid: dead_pid,
                directory: plugin.directory().to_owned(),
            },
            &|_p| true,
        )
        .unwrap();
        let unreg_live = register_launch_control(
            Arc::new(RealFarmFs::new()),
            &paths.launch_control_dir,
            &LaunchControl {
                pid: alive_pid,
                directory: plugin.directory().to_owned(),
            },
            &|_p| true,
        )
        .unwrap();
        match launched_session_of_bridge(&farm_fs, &paths, "cse_sup_1", &mut run_set, &follower)
            .await
            .unwrap()
        {
            LaunchedBridgeLookup::Found(found) => {
                assert_eq!(
                    found.conversation,
                    SessionControlConversation {
                        conversation_id: conv_a.clone(),
                        transcript_path: tp_str.clone(),
                    }
                );
            }
            other => panic!("expected LaunchedBridgeLookup::Found, got {other:?}"),
        }
        unreg_live();
        unregister_supervised(&farm_fs, &paths, "team", &sid).unwrap();
        unregister_supervised(&farm_fs, &paths, "team", &sid2).unwrap();
    });
}

// ===========================================================================
// Group 3: Control Plugin Staging, IPC Requests, and Door RC Lookups
// ===========================================================================

fn spawn_mock_plugin_responder(
    paths: SessionControlPluginPaths,
    conv_id: String,
    transcript_path: Option<PathBuf>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut seen = HashSet::<String>::new();
        while !stop.load(Ordering::Acquire) {
            if let Ok(entries) = std::fs::read_dir(&paths.requests) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.')
                        || !name.ends_with(".json")
                        || !seen.insert(name.clone())
                    {
                        continue;
                    }
                    let Ok(raw) = std::fs::read_to_string(entry.path()) else {
                        continue;
                    };
                    let Ok(req) = serde_json::from_str::<Value>(&raw) else {
                        continue;
                    };
                    let Some(id) = req.get("id").and_then(Value::as_str).map(str::to_owned) else {
                        continue;
                    };
                    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                    let res_path = Path::new(&paths.results).join(&name);

                    // Emit transient running state first
                    let _ = std::fs::write(
                        &res_path,
                        json!({ "id": id, "kind": "running", "op": op }).to_string(),
                    );
                    std::thread::sleep(Duration::from_millis(15));

                    if req.get("conversationId").and_then(Value::as_str) != Some(conv_id.as_str()) {
                        let _ = std::fs::write(
                            &res_path,
                            json!({ "id": id, "error": "wrong conversation" }).to_string(),
                        );
                        continue;
                    }

                    let reply = match op {
                        "compact" => {
                            let instr = req.get("instructions").and_then(Value::as_str);
                            if instr == Some("unchanged") {
                                json!({ "id": id, "kind": "unchanged", "skip": "already short" })
                            } else if instr == Some("fail") {
                                json!({ "id": id, "error": "compact boom" })
                            } else {
                                json!({ "id": id, "kind": "compacted", "tokensBefore": 20_000, "tokensAfter": 3_000 })
                            }
                        }
                        "goal" => {
                            let goal_args = req.get("args").and_then(Value::as_str).unwrap_or("");
                            if let Some(ref tp) = transcript_path {
                                use std::io::Write;
                                let mut f = std::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(tp)
                                    .expect("open transcript for goal");
                                if goal_args == "clear" {
                                    writeln!(
                                        f,
                                        "{}",
                                        json!({
                                            "type": "attachment",
                                            "attachment": { "type": "goal_status", "condition": "any", "sentinel": true, "met": true }
                                        })
                                    )
                                    .unwrap();
                                } else {
                                    writeln!(
                                        f,
                                        "{}",
                                        json!({
                                            "type": "attachment",
                                            "attachment": { "type": "goal_status", "condition": goal_args, "sentinel": true, "met": false }
                                        })
                                    )
                                    .unwrap();
                                }
                            }
                            json!({ "id": id, "kind": "ran", "text": format!("goal:{goal_args}") })
                        }
                        "turn" => {
                            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
                            let turn_uuid = uuid_n(0x77);
                            if let Some(ref tp) = transcript_path {
                                use std::io::Write;
                                let mut f = std::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(tp)
                                    .expect("open transcript for turn");
                                writeln!(
                                    f,
                                    "{}",
                                    json!({
                                        "type": "user",
                                        "uuid": turn_uuid,
                                        "origin": { "kind": "plugin", "name": SESSION_CONTROL_PLUGIN_NAME, "asUser": true },
                                        "message": { "content": text }
                                    })
                                )
                                .unwrap();
                            }
                            json!({
                                "id": id,
                                "kind": "submitted",
                                "text": text,
                                "origin": { "kind": "plugin", "name": SESSION_CONTROL_PLUGIN_NAME, "asUser": true }
                            })
                        }
                        _ => json!({ "id": id, "error": "unknown op" }),
                    };
                    let _ = std::fs::write(&res_path, reply.to_string());
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })
}

#[test]
fn group3_control_plugin_staging_ipc_and_door_lookups() {
    let tmp = TempDirGuard::new("control");
    let staging_parent = tmp.path().join("plugins");
    std::fs::create_dir_all(&staging_parent).unwrap();
    let dead_dir = staging_parent.join("agent-shim-control-999990-abandoned");
    std::fs::create_dir_all(&dead_dir).unwrap();
    let alive_other =
        staging_parent.join(format!("agent-shim-control-{}-keep", std::process::id()));
    std::fs::create_dir_all(&alive_other).unwrap();

    let me = std::process::id();
    let is_running = |p: u32| p == me;
    let plugin = stage_session_control_plugin(Some(&staging_parent), Some(me), Some(&is_running))
        .expect("stage plugin");

    assert!(!dead_dir.exists(), "dead-PID abandoned directory swept");
    assert!(alive_other.exists(), "live-PID sibling preserved");

    let reg_js = Path::new(plugin.directory())
        .join("hooks")
        .join("register.js");
    assert!(
        Path::new(plugin.directory())
            .join(".claude-plugin/plugin.json")
            .exists()
    );
    assert!(
        Path::new(plugin.directory())
            .join("hooks/hooks.json")
            .exists()
    );
    let js_text = std::fs::read_to_string(&reg_js).expect("read register.js");
    assert!(js_text.contains("export function register(on)"));
    assert!(js_text.contains("version: version.version"));

    #[cfg(unix)]
    {
        let dir_mode = std::fs::metadata(plugin.directory())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(&reg_js).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
    }

    // with_session_control_plugin
    assert_eq!(
        with_session_control_plugin(&["-p".to_owned(), "hi".to_owned()], "/p"),
        vec!["-p", "hi", "--plugin-dir", "/p"]
    );
    assert_eq!(
        with_session_control_plugin(&["-p".to_owned(), "--".to_owned(), "hi".to_owned()], "/p"),
        vec!["-p", "--plugin-dir", "/p", "--", "hi"]
    );

    // launch_control_plugin_gate
    assert_eq!(
        launch_control_plugin_gate(&LaunchControlCandidate {
            args: &[],
            version: Some("2.1.335"),
            starts_session: true,
            supervised: true,
        }),
        None
    );
    assert_eq!(
        launch_control_plugin_gate(&LaunchControlCandidate {
            args: &["--bare".to_owned()],
            version: Some("2.1.335"),
            starts_session: true,
            supervised: false,
        }),
        None
    );
    assert_eq!(
        launch_control_plugin_gate(&LaunchControlCandidate {
            args: &[],
            version: Some("2.0.0"),
            starts_session: true,
            supervised: false,
        }),
        None
    );
    assert!(matches!(
        launch_control_plugin_gate(&LaunchControlCandidate {
            args: &[],
            version: Some("2.1.335"),
            starts_session: true,
            supervised: false,
        }),
        Some(ClaudeCodeVersionGate::Verified)
    ));
    assert!(matches!(
        launch_control_plugin_gate(&LaunchControlCandidate {
            args: &[],
            version: Some("2.1.999"),
            starts_session: true,
            supervised: false,
        }),
        Some(ClaudeCodeVersionGate::UnverifiedPatch { .. })
    ));

    // Orphan result cleanup + IPC with mock responder
    let orphan = Path::new(&plugin.paths.results).join("orphan.json");
    std::fs::write(&orphan, "{\"id\":\"orphan\"}").unwrap();

    let conv_id = uuid_n(0x44);
    let tp = tmp.path().join("control-transcript.jsonl");
    write_transcript_context(&tp.to_string_lossy(), 1_000, Some("cse_rc_live"));

    // Write ready.json + session.json
    std::fs::write(
        &plugin.paths.ready,
        json!({ "ready": true, "version": "2.1.104" }).to_string(),
    )
    .unwrap();
    std::fs::write(
        &plugin.paths.session,
        json!({ "conversationId": conv_id, "transcriptPath": tp }).to_string(),
    )
    .unwrap();
    assert!(session_control_ready(&plugin.paths));
    assert_eq!(
        session_control_version(&plugin.paths).as_deref(),
        Some("2.1.104")
    );
    assert!(session_control_conversation(&plugin.paths).is_some());

    let stop = Arc::new(AtomicBool::new(false));
    let responder = spawn_mock_plugin_responder(
        plugin.paths.clone(),
        conv_id.clone(),
        Some(tp.clone()),
        Arc::clone(&stop),
    );

    let rt = tokio_rt();
    rt.block_on(async {
        let (_ah, sig) = AbortHandle::new();
        let compact_res = compact_in_session(
            &plugin.paths,
            &conv_id,
            SessionControlRequestOptions {
                abort: sig.clone(),
                expires_in_ms: 5_000,
                now_ms: None,
                poll_ms: Some(15),
            },
            None,
        )
        .await
        .expect("compact succeeds");
        assert!(!orphan.exists(), "orphan result swept");
        assert_eq!(
            compact_res,
            CompactionResult::Compacted {
                before_tokens: Some(20_000),
                after_tokens: Some(3_000),
            }
        );

        let unchanged = compact_in_session(
            &plugin.paths,
            &conv_id,
            SessionControlRequestOptions {
                abort: sig.clone(),
                expires_in_ms: 5_000,
                now_ms: None,
                poll_ms: Some(15),
            },
            Some("unchanged"),
        )
        .await
        .expect("unchanged result");
        assert_eq!(
            unchanged,
            CompactionResult::Unchanged {
                reason: "already short".to_owned(),
            }
        );

        let err = compact_in_session(
            &plugin.paths,
            &conv_id,
            SessionControlRequestOptions {
                abort: sig.clone(),
                expires_in_ms: 5_000,
                now_ms: None,
                poll_ms: Some(15),
            },
            Some("fail"),
        )
        .await
        .unwrap_err();
        assert_eq!(err, "compact boom");

        let goal_res = run_goal_in_session(
            &plugin.paths,
            &conv_id,
            "all green",
            SessionControlRequestOptions {
                abort: sig.clone(),
                expires_in_ms: 5_000,
                now_ms: None,
                poll_ms: Some(15),
            },
        )
        .await
        .expect("goal runs");
        assert_eq!(goal_res.as_deref(), Some("goal:all green"));

        let submitted = submit_turn_in_session(
            &plugin.paths,
            &conv_id,
            "continue work",
            SessionControlRequestOptions {
                abort: sig,
                expires_in_ms: 5_000,
                now_ms: None,
                poll_ms: Some(15),
            },
        )
        .await
        .expect("turn submitted");
        assert!(submitted.as_user);
        assert_eq!(submitted.text, "continue work");

        // Pre-aborted signal returns abort error and cleans up request files
        let (abort_now, abort_sig) = AbortHandle::new();
        abort_now.abort();
        let abort_err = compact_in_session(
            &plugin.paths,
            &conv_id,
            SessionControlRequestOptions {
                abort: abort_sig,
                expires_in_ms: 5_000,
                now_ms: None,
                poll_ms: Some(15),
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(abort_err.contains("aborted"));
        assert_eq!(
            std::fs::read_dir(&plugin.paths.requests).unwrap().count(),
            0
        );

        // door_supervised_rc_lookup_with & door_launched_rc_lookup_with
        let door_paths = tmp.layout();
        let farm_fs = RealFarmFs::new();
        let read_port: Arc<dyn TranscriptReadPort> = Arc::new(RealTranscriptReadPort);
        let follower = Arc::new(TranscriptFollower::new(Arc::clone(&read_port)));
        let sid_sup = uuid_n(0x55);
        register_supervised(
            &farm_fs,
            &door_paths,
            &SupervisedSession {
                pid: me,
                session_id: sid_sup.clone(),
                pool: "team".to_owned(),
                identity: "id-a".to_owned(),
                cwd: "/work".to_owned(),
                since: iso_of(1_700_000_000_000.0).unwrap(),
                carried_tokens: None,
            },
        )
        .unwrap();
        write_session_state(
            &farm_fs,
            &door_paths,
            "team",
            &sid_sup,
            &SessionState {
                mark: TurnMark::Idle,
                conversation_id: Some(conv_id.clone()),
                transcript_path: Some(tp.to_string_lossy().into_owned()),
                prompt_id: None,
                unavailable: false,
                context_tokens: None,
                compacted: false,
                at: iso_of(1_700_000_000_000.0).unwrap(),
            },
        )
        .unwrap();
        write_session_control(
            &farm_fs,
            &door_paths,
            "team",
            &sid_sup,
            &SessionControl {
                pid: me,
                directory: plugin.directory().to_owned(),
            },
        )
        .unwrap();

        let sup_lookup = door_supervised_rc_lookup_with(door_paths.clone(), Arc::clone(&follower));
        let mut found = sup_lookup(vec!["cse_missing".to_owned(), "cse_rc_live".to_owned()]).await;
        assert!(!found.contains_key("cse_missing"));
        let Some(LocalTargetLookup::Found(target)) = found.remove("cse_rc_live") else {
            panic!("expected LocalTargetLookup::Found for supervised RC");
        };
        assert_eq!(target.version(), Some("2.1.104"));
        target
            .run_goal("zero bugs", Some(5_000))
            .await
            .expect("run_goal");
        let rep = target.compact(None, Some(5_000)).await.expect("compact");
        assert_eq!(rep.trigger, "plugin");
        assert_eq!(rep.pre_tokens, Some(20_000.0));
        let turn_uuid = target
            .submit_turn("ship it", Some(5_000))
            .await
            .expect("submit_turn");
        assert_eq!(turn_uuid, uuid_n(0x77));

        let unreg_ctrl = register_launch_control(
            Arc::new(RealFarmFs::new()),
            &door_paths.launch_control_dir,
            &LaunchControl {
                pid: me,
                directory: plugin.directory().to_owned(),
            },
            &|_p| true,
        )
        .unwrap();
        let launched_lookup = door_launched_rc_lookup_with(door_paths.clone(), follower);
        assert!(matches!(
            launched_lookup(vec!["cse_rc_live".to_owned()])
                .await
                .remove("cse_rc_live"),
            Some(LocalTargetLookup::Found(_))
        ));
        unreg_ctrl();
        unregister_supervised(&farm_fs, &door_paths, "team", &sid_sup).unwrap();
    });

    stop.store(true, Ordering::Release);
    responder.join().expect("join mock responder");
    plugin.release();
    assert!(!Path::new(plugin.directory()).exists());
}

// ===========================================================================
// Group 4: Compaction Decision, Slot Locks, Quota Hit & Movers
// ===========================================================================

#[test]
fn group4_compaction_decision_slot_lock_quota_hit_and_movers() {
    let tmp = TempDirGuard::new("compaction-mover");
    let paths = tmp.layout();
    let cfg_fs = RealConfigFs;
    let farm_fs = Arc::new(RealFarmFs::new());

    let (id_a, _) = add_identity(
        &cfg_fs,
        &paths,
        "alpha",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "t1",
    )
    .unwrap();
    let (id_b, _) = add_identity(
        &cfg_fs,
        &paths,
        "beta",
        None,
        None,
        &BTreeSet::new(),
        None,
        &is_time_zone,
        10,
        "t2",
    )
    .unwrap();
    add_pool(
        &cfg_fs,
        &paths,
        "team",
        &[
            Value::String("alpha".to_owned()),
            Value::String("beta".to_owned()),
        ],
        &PoolPolicy::default(),
        &is_time_zone,
        10,
        "tp",
    )
    .unwrap();
    let pools = BTreeMap::from([(
        "team".to_owned(),
        PoolDefinition {
            identities: vec![
                Value::String("alpha".to_owned()),
                Value::String("beta".to_owned()),
            ],
            preference: agent_shim_core::usage::pick::RankPreference::Score,
        },
    )]);

    let t0 = 1_700_000_000_000.0;
    let sid_a = uuid_n(0x61);
    let sid_b = uuid_n(0x62);
    let snap =
        record_snapshot_rate_limit(&paths, &id_a, t0, 0.85, "allowed_warning", t0 + 3_600_000.0);

    // 1. decide_compaction: largest session first, ties by session_id, skips compacted/busy
    let mk_cand =
        |sid: &str, mark: TurnMark, tokens: Option<u64>, compacted: bool| CompactionCandidate {
            session_id: sid.to_owned(),
            state: Some(SessionState {
                mark,
                conversation_id: None,
                transcript_path: None,
                prompt_id: None,
                unavailable: false,
                context_tokens: tokens,
                compacted,
                at: iso_of(t0).unwrap(),
            }),
        };
    let no_recs = || Ok(Vec::new());

    // sid_b has more tokens than sid_a -> sid_a waits ("larger session compacts first")
    assert!(matches!(
        decide_compaction(&CompactionInput {
            at_utilisation: Some(80.0),
            snapshot: Some(&snap),
            records: &no_recs,
            sessions: &[
                mk_cand(&sid_a, TurnMark::Idle, Some(10_000), false),
                mk_cand(&sid_b, TurnMark::Idle, Some(20_000), false),
            ],
            session_id: &sid_a,
            now_ms: t0 + 1_000.0,
        }),
        Ok(CompactionDecision::No { .. })
    ));

    // Once sid_b is compacted, sid_a triggers compaction
    assert!(matches!(
        decide_compaction(&CompactionInput {
            at_utilisation: Some(80.0),
            snapshot: Some(&snap),
            records: &no_recs,
            sessions: &[
                mk_cand(&sid_a, TurnMark::Idle, Some(10_000), false),
                mk_cand(&sid_b, TurnMark::Idle, Some(20_000), true),
            ],
            session_id: &sid_a,
            now_ms: t0 + 1_000.0,
        }),
        Ok(CompactionDecision::Compact {
            context_tokens: 10_000,
            ..
        })
    ));

    // Dynamic burn-rate threshold (`at_utilisation: None`)
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let r_reset = format!("{}", ((t0 + 3_600_000.0) / 1000.0).round() as u64);
    append_usage_log_jsonl(
        &paths,
        &json!({
            "schemaVersion": 1,
            "at": iso_of(t0 - 2_000.0).unwrap(),
            "identity": id_a,
            "provider": "anthropic",
            "sessionId": sid_a,
            "route": "anthropic",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 200,
            "latencyMs": 5,
            "durationMs": 10,
            "outcome": "completed",
            "usage": { "inputTokens": 0 },
            "rateLimitHeaders": {
                "anthropic-ratelimit-unified-5h-utilization": "0.40",
                "anthropic-ratelimit-unified-5h-reset": r_reset
            }
        }),
    );
    append_usage_log_jsonl(
        &paths,
        &json!({
            "schemaVersion": 1,
            "at": iso_of(t0 - 1_000.0).unwrap(),
            "identity": id_a,
            "provider": "anthropic",
            "sessionId": sid_a,
            "route": "anthropic",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 200,
            "latencyMs": 5,
            "durationMs": 10,
            "outcome": "completed",
            "usage": { "inputTokens": 10_000 },
            "rateLimitHeaders": {
                "anthropic-ratelimit-unified-5h-utilization": "0.85",
                "anthropic-ratelimit-unified-5h-reset": r_reset
            }
        }),
    );
    let burn_recs = load_usage_records(&paths, None);
    let burn_decision = decide_compaction(&CompactionInput {
        at_utilisation: None,
        snapshot: Some(&snap),
        records: &|| Ok(burn_recs.clone()),
        sessions: &[mk_cand(&sid_a, TurnMark::Idle, Some(50_000), false)],
        session_id: &sid_a,
        now_ms: t0 + 1_000.0,
    })
    .unwrap();
    assert!(matches!(
        burn_decision,
        CompactionDecision::Compact {
            context_tokens: 50_000,
            ..
        }
    ));

    // 2. create_compaction_deps: should_compact checks hooks_finished + slot contention + mark_compacted
    let hooks_ok = Arc::new(AtomicBool::new(false));
    let hooks_ref = Arc::clone(&hooks_ok);
    let seq_tok = Arc::new(AtomicU64::new(1));
    let deps = create_compaction_deps(CompactionWiring {
        paths: paths.clone(),
        fs: farm_fs.clone(),
        pool: "team".to_owned(),
        compact_at_utilisation: Some(80.0),
        pid: std::process::id(),
        token_fn: Arc::new(move || format!("tok-{}", seq_tok.fetch_add(1, Ordering::Relaxed))),
        now_ms: Arc::new(move || t0 + 1_000.0),
        is_running: Arc::new(|p| p == std::process::id()),
        sleep_u64: Arc::new(|_| {}),
        hooks_finished: Arc::new(move |_, _| Ok(hooks_ref.load(Ordering::Acquire))),
        compact: Arc::new(|_, _| {
            Box::pin(async {
                Ok(CompactionResult::Compacted {
                    before_tokens: Some(10_000),
                    after_tokens: Some(2_000),
                })
            })
        }),
    });

    register_supervised(
        &*farm_fs,
        &paths,
        &SupervisedSession {
            pid: std::process::id(),
            session_id: sid_a.clone(),
            pool: "team".to_owned(),
            identity: id_a.clone(),
            cwd: "/work".to_owned(),
            since: iso_of(t0).unwrap(),
            carried_tokens: None,
        },
    )
    .unwrap();
    write_session_state(
        &*farm_fs,
        &paths,
        "team",
        &sid_a,
        &SessionState {
            mark: TurnMark::Idle,
            conversation_id: None,
            transcript_path: None,
            prompt_id: None,
            unavailable: false,
            context_tokens: Some(12_000),
            compacted: false,
            at: iso_of(t0).unwrap(),
        },
    )
    .unwrap();
    assert!(matches!(
        deps.should_compact(&id_a, &sid_a).unwrap(),
        CompactionDecision::No { .. }
    ));
    hooks_ok.store(true, Ordering::Release);
    assert!(matches!(
        deps.should_compact(&id_a, &sid_a).unwrap(),
        CompactionDecision::Compact { .. }
    ));

    // Slot mutual exclusion + release
    let mut slot = deps.acquire(&id_a).unwrap().expect("acquire slot 1");
    assert!(
        deps.acquire(&id_a).unwrap().is_none(),
        "second acquire sees slot busy"
    );
    slot.release();
    assert!(
        deps.acquire(&id_a).unwrap().is_some(),
        "re-acquired after release"
    );

    assert!(
        !deps
            .mark_compacted(&sid_a, true, Some("different-conv"))
            .unwrap()
    );
    assert!(deps.mark_compacted(&sid_a, true, Some(&sid_a)).unwrap());
    assert!(
        read_session_state(&*farm_fs, &paths, "team", &sid_a)
            .unwrap()
            .unwrap()
            .compacted
    );

    // 3. quota_hit_of
    let exhausted_sid = uuid_n(0x63);
    write_exhausted_snapshot(&paths, &id_a, "alpha", t0 + 2_000.0, t0 + 18_000_000.0);
    append_usage_log_jsonl(
        &paths,
        &json!({
            "schemaVersion": 1,
            "at": iso_of(t0 + 2_000.0).unwrap(),
            "identity": id_a,
            "provider": "anthropic",
            "sessionId": exhausted_sid,
            "route": "anthropic",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 429,
            "latencyMs": 5,
            "durationMs": 10,
            "outcome": "completed",
            "limit": {
                "kind": "quota-exhausted",
                "resetAt": iso_of(t0 + 18_000_000.0).unwrap(),
                "window": "five_hour",
                "evidence": ["status:429"]
            }
        }),
    );
    let qh = quota_hit_of(&*farm_fs, &paths, &id_a, &exhausted_sid, t0, t0 + 3_000.0)
        .expect("quota_hit_of ok")
        .expect("quota hit detected");
    assert_eq!(
        qh,
        QuotaHit {
            reason: qh.reason.clone(),
            reset_at: iso_of(t0 + 18_000_000.0),
        }
    );

    // 4. create_mover & create_identity_mover
    let tok_seq2 = Arc::new(AtomicU64::new(100));
    let mover_deps = Arc::new(MoverDeps {
        paths: paths.clone(),
        config_fs: Arc::new(RealConfigFs),
        farm_fs: farm_fs.clone(),
        pool: "team".to_owned(),
        pools,
        cwd: "/tmp/proj".to_owned(),
        pid: std::process::id(),
        token_fn: Arc::new(move || format!("m-{}", tok_seq2.fetch_add(1, Ordering::Relaxed))),
        now_ms: Arc::new(move || t0 + 4_000.0),
        is_running: Arc::new(|p| p == std::process::id()),
        sleep_u64: Arc::new(|_| {}),
        sleep_f64: Arc::new(|_| {}),
        pick_member: Arc::new(|_| {
            Ok(PoolLaunchResolution {
                identity: "beta".to_owned(),
                explanation: "beta has 0% used".to_owned(),
                reasons: Vec::new(),
                candidates: Vec::new(),
                moved_off: None,
                provider: None,
                last_ran_as: None,
            })
        }),
        log: Arc::new(RecordingLogPort::new()),
    });
    let mover = create_mover(Arc::clone(&mover_deps));
    let id_mover = create_identity_mover(mover_deps);

    // Without beta's project transcript history -> Stay
    let move_req = MoveRequest {
        session_id: exhausted_sid.clone(),
        conversation_id: None,
        from: id_a.clone(),
        context_tokens: Some(8_000),
    };
    assert!(matches!(
        mover(&move_req).unwrap(),
        MoveOutcome::Stay { .. }
    ));

    // Write transcript under beta's projects/<proj>/<sid>.jsonl -> Move + updates SupervisedSession
    let beta_proj_tp = format!(
        "{}/projects/-tmp-proj/{exhausted_sid}.jsonl",
        join_path(&paths.identities_dir, &id_b)
    );
    write_transcript_context(&beta_proj_tp, 8_000, None);
    match mover(&move_req).unwrap() {
        MoveOutcome::Move { to, explanation } => {
            assert_eq!(to, id_b);
            assert!(explanation.contains("beta"));
        }
        other => panic!("expected Move, got {other:?}"),
    }
    let live = live_supervised(&*farm_fs, &paths, "team", &|p| p == std::process::id()).unwrap();
    assert!(live.iter().any(|s| {
        s.session_id == exhausted_sid && s.identity == id_b && s.carried_tokens == Some(8_000)
    }));

    // Identities that cannot be listed are a fault, never an identity that is not there
    let aside = format!("{}.aside", paths.identities_dir);
    std::fs::rename(&paths.identities_dir, &aside).unwrap();
    std::fs::write(&paths.identities_dir, "").unwrap();
    let unlisted = id_mover(&IdentityMoveRequest {
        session_id: exhausted_sid.clone(),
        conversation_id: None,
        from: id_a.clone(),
        to: id_b.clone(),
        context_tokens: Some(8_000),
    });
    std::fs::remove_file(&paths.identities_dir).unwrap();
    std::fs::rename(&aside, &paths.identities_dir).unwrap();
    let reason = unlisted.expect_err("a move to an identity that could not be read");
    assert!(reason.contains("Not a directory"), "{reason}");

    // Identity mover: equals from -> Stay; to beta -> Move
    assert!(matches!(
        id_mover(&IdentityMoveRequest {
            session_id: exhausted_sid.clone(),
            conversation_id: None,
            from: id_a.clone(),
            to: id_a.clone(),
            context_tokens: Some(8_000),
        })
        .unwrap(),
        MoveOutcome::Stay { .. }
    ));
    assert!(matches!(
        id_mover(&IdentityMoveRequest {
            session_id: exhausted_sid.clone(),
            conversation_id: None,
            from: id_a,
            to: id_b.clone(),
            context_tokens: Some(8_000),
        }).unwrap(),
        MoveOutcome::Move { to, .. } if to == id_b
    ));

    unregister_supervised(&*farm_fs, &paths, "team", &sid_a).unwrap();
    unregister_supervised(&*farm_fs, &paths, "team", &exhausted_sid).unwrap();
}

// ===========================================================================
// Group 5: Asynchronous supervise() Loop & Lifecycle Recorder Fakes
// ===========================================================================

type SignalHookFn = Arc<dyn Fn(ChildSignal, mpsc::UnboundedSender<SpawnResult>) + Send + Sync>;
type WakeCallbackFn = Arc<dyn Fn() + Send + Sync>;
type WakeListCell = Arc<Mutex<Vec<WakeCallbackFn>>>;
type SignalHandlerEntry = (ChildSignal, WakeCallbackFn);
type MockCompactFn = Arc<
    dyn Fn(
            CompactRequest,
            agent_shim_claude_print::AbortSignal,
        ) -> Pin<Box<dyn Future<Output = Result<CompactionResult, String>> + Send>>
        + Send
        + Sync,
>;
type PreparePlanHook = Arc<
    dyn Fn(&SupervisedLaunch) -> Result<LaunchPlan, agent_shim::launcher::LaunchError>
        + Send
        + Sync,
>;

struct FakeChildSpec {
    pid: u32,
    auto_exit: Option<SpawnResult>,
    ignore_sigterm: bool,
    on_signal: Option<SignalHookFn>,
}

struct FakeSpawnPort {
    specs: Mutex<std::collections::VecDeque<FakeChildSpec>>,
    launches: Mutex<Vec<(String, Vec<String>)>>,
    signals_received: Arc<Mutex<Vec<(u32, ChildSignal)>>>,
}

impl FakeSpawnPort {
    fn new(specs: Vec<FakeChildSpec>) -> Self {
        Self {
            specs: Mutex::new(specs.into()),
            launches: Mutex::new(Vec::new()),
            signals_received: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl SupervisedSpawnPort for FakeSpawnPort {
    fn spawn(
        &self,
        bin: &str,
        args: &[String],
        _env: &BTreeMap<String, String>,
    ) -> SpawnedChildHandle {
        self.launches
            .lock()
            .unwrap()
            .push((bin.to_owned(), args.to_vec()));
        let spec = self
            .specs
            .lock()
            .unwrap()
            .pop_front()
            .expect("next FakeChildSpec");
        let pid = spec.pid;
        let (tx, mut rx) = mpsc::unbounded_channel::<SpawnResult>();
        if let Some(res) = spec.auto_exit {
            let _ = tx.send(res);
        }
        let log_sigs = Arc::clone(&self.signals_received);
        let ignore_term = spec.ignore_sigterm;
        let on_sig = spec.on_signal;
        let sig_tx = tx.clone();
        let signal_fn: Arc<dyn Fn(ChildSignal) + Send + Sync> = Arc::new(move |sig| {
            log_sigs.lock().unwrap().push((pid, sig));
            if let Some(ref custom) = on_sig {
                custom(sig, sig_tx.clone());
                return;
            }
            if sig == ChildSignal::SigKill || (!ignore_term && sig == ChildSignal::SigTerm) {
                let _ = sig_tx.send(SpawnResult {
                    status: None,
                    signal: Some(sig),
                    raw_signal: None,
                    error: None,
                });
            }
        });
        let exit = Box::pin(async move {
            rx.recv().await.unwrap_or(SpawnResult {
                status: Some(0),
                signal: None,
                raw_signal: None,
                error: None,
            })
        });
        SpawnedChildHandle::new(Some(pid), exit, signal_fn)
    }
}

struct FakeSignalPort {
    handlers: Mutex<Vec<SignalHandlerEntry>>,
}

impl FakeSignalPort {
    fn new() -> Self {
        Self {
            handlers: Mutex::new(Vec::new()),
        }
    }

    fn emit(&self, sig: ChildSignal) {
        let cbs: Vec<_> = self
            .handlers
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| *s == sig)
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for cb in cbs {
            cb();
        }
    }
}

impl SignalPort for FakeSignalPort {
    fn on(
        &self,
        sig: ChildSignal,
        handler: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send> {
        self.handlers.lock().unwrap().push((sig, handler));
        Box::new(|| {})
    }
}

struct FastTimerPort {
    delay_ms: u64,
}

impl TimerPort for FastTimerPort {
    fn after(&self, _ms: u64) -> TimerHandle {
        let ms = self.delay_ms;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let jh = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = tx.send(());
        });
        TimerHandle::new(
            Box::pin(async move {
                let _ = rx.await;
            }),
            Box::new(move || jh.abort()),
        )
    }
}

struct FakeCompactionController {
    decisions: Mutex<Vec<CompactionDecision>>,
    should_calls: AtomicUsize,
    compact_calls: AtomicUsize,
    marked_history: Mutex<Vec<(String, bool)>>,
    compact_handler: Mutex<Option<MockCompactFn>>,
    paths: LayoutPaths,
    fs: Arc<dyn FarmFs + Send + Sync>,
}

impl FakeCompactionController {
    fn new(paths: LayoutPaths, fs: Arc<dyn FarmFs + Send + Sync>) -> Self {
        Self {
            decisions: Mutex::new(Vec::new()),
            should_calls: AtomicUsize::new(0),
            compact_calls: AtomicUsize::new(0),
            marked_history: Mutex::new(Vec::new()),
            compact_handler: Mutex::new(None),
            paths,
            fs,
        }
    }
}

impl CompactionController for FakeCompactionController {
    fn should_compact(
        &self,
        _identity: &str,
        _session_id: &str,
    ) -> Result<CompactionDecision, String> {
        self.should_calls.fetch_add(1, Ordering::AcqRel);
        let next =
            self.decisions
                .lock()
                .unwrap()
                .first()
                .cloned()
                .unwrap_or(CompactionDecision::No {
                    reason: "none".to_owned(),
                });
        Ok(next)
    }

    fn acquire(
        &self,
        identity: &str,
    ) -> Result<Option<agent_shim::supervise::compaction::SlotLockGuard>, String> {
        let dir = format!("{}/slots", self.paths.supervise_dir);
        let fs = Arc::clone(&self.fs);
        let mut w = CompactionWiring {
            paths: self.paths.clone(),
            fs,
            pool: "team".to_owned(),
            compact_at_utilisation: None,
            pid: std::process::id(),
            token_fn: Arc::new(|| "s-tok".to_owned()),
            now_ms: Arc::new(|| 1_700_000_000_000.0),
            is_running: Arc::new(|_| true),
            sleep_u64: Arc::new(|_| {}),
            hooks_finished: Arc::new(|_, _| Ok(true)),
            compact: Arc::new(|_, _| Box::pin(async { unreachable!() })),
        };
        w.paths.supervise_dir = dir;
        create_compaction_deps(w).acquire(identity)
    }

    fn compact(
        &self,
        request: CompactRequest,
        abort: agent_shim_claude_print::AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<CompactionResult, String>> + Send>> {
        self.compact_calls.fetch_add(1, Ordering::AcqRel);
        let handler = self.compact_handler.lock().unwrap().clone();
        match handler {
            Some(h) => h(request, abort),
            None => Box::pin(async {
                Ok(CompactionResult::Compacted {
                    before_tokens: Some(12_000),
                    after_tokens: Some(2_000),
                })
            }),
        }
    }

    fn mark_compacted(
        &self,
        session_id: &str,
        compacted: bool,
        _conversation_id: Option<&str>,
    ) -> Result<bool, String> {
        self.marked_history
            .lock()
            .unwrap()
            .push((session_id.to_owned(), compacted));
        Ok(true)
    }
}

fn base_deps(
    spawn: Arc<dyn SupervisedSpawnPort>,
    signals: Arc<dyn SignalPort>,
    timer: Arc<dyn TimerPort>,
    prepare: PreparePlanHook,
    wake_tx_out: &mut Option<WakeListCell>,
) -> SupervisorDeps {
    let wakes = Arc::new(Mutex::new(Vec::<Arc<dyn Fn() + Send + Sync>>::new()));
    *wake_tx_out = Some(Arc::clone(&wakes));
    let names = Arc::new(Mutex::new(HashMap::from([
        ("id-a".to_owned(), "alpha".to_owned()),
        ("id-b".to_owned(), "beta".to_owned()),
    ])));
    SupervisorDeps {
        pool: "team".to_owned(),
        cwd: "/work".to_owned(),
        lifecycle: None,
        pid: std::process::id(),
        prepare,
        spawn,
        signals,
        timer,
        watch_changes: Arc::new(move |_id, cb| {
            wakes.lock().unwrap().push(cb);
            Box::new(|| {})
        }),
        quota_hit: Arc::new(|_, _, _| Ok(None)),
        decide_move: Arc::new(|req| {
            Box::pin(async move {
                Ok(MoveOutcome::Stay {
                    reason: format!("stay on {}", req.from),
                })
            })
        }),
        claim_model_move: Arc::new(|_| Ok(None)),
        decide_remodel: Arc::new(|_| {
            Ok(MoveOutcome::Stay {
                reason: "no remodel".to_owned(),
            })
        }),
        watch_model_moves: None,
        context_tokens: Arc::new(|_| Ok(Some(9_000))),
        current_conversation_id: Arc::new(|sid| Ok(Some(sid.to_owned()))),
        compaction: None,
        register: Arc::new(|_| Ok(())),
        unregister: Arc::new(|_| {}),
        reset_terminal: Arc::new(|| {}),
        now_ms: Arc::new(|| 1_700_000_000_000.0),
        log: Arc::new(RecordingLogPort::new()),
        name_of: Arc::new(move |id| Ok(names.lock().unwrap().get(id).cloned())),
    }
}

fn first_launch(sid: &str) -> SupervisedLaunch {
    SupervisedLaunch {
        session_id: sid.to_owned(),
        conversation_id: None,
        conversation: None,
        member: None,
        from: None,
        model: None,
        settings: None,
        settings_file: None,
    }
}

#[test]
fn group5_supervise_loop_normal_hold_cancel_move_sigkill_and_remodel() {
    let rt = tokio_rt();
    let sid = uuid_n(0x81);

    // 1. HoldOutcome::Cancelled prevents spawn and returns LAUNCH_CANCELLED_EXIT
    {
        let spawn = Arc::new(FakeSpawnPort::new(Vec::new()));
        let signals = Arc::new(FakeSignalPort::new());
        let timer = Arc::new(FastTimerPort { delay_ms: 5 });
        let unregistered = Arc::new(AtomicBool::new(false));
        let unreg_c = Arc::clone(&unregistered);
        let mut wake_holder = None;
        let mut deps = base_deps(
            spawn.clone(),
            signals,
            timer,
            Arc::new(|launch| {
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some("id-a"), Some("alpha")),
                    LaunchPlanCallbacks {
                        hold: Some(Box::new(|| HoldOutcome::Cancelled)),
                        mark_started: None,
                        releases: vec![],
                    },
                ))
            }),
            &mut wake_holder,
        );
        deps.unregister = Arc::new(move |_| {
            unreg_c.store(true, Ordering::Release);
        });
        let code = rt.block_on(supervise(&deps, first_launch(&sid))).unwrap();
        assert_eq!(code, LAUNCH_CANCELLED_EXIT);
        assert!(spawn.launches.lock().unwrap().is_empty());
        assert!(unregistered.load(Ordering::Acquire));
    }

    // 2. Normal exit runs hold() + register + unregister + lifecycle JSONL validation
    {
        let tmp = TempDirGuard::new("lifecycle");
        let paths = tmp.layout();
        let farm_fs = Arc::new(RealFarmFs::new());
        let log = Arc::new(RecordingLogPort::new());
        let lc_file_id = uuid_n(0x89);
        let lifecycle = create_lifecycle_recorder(LifecycleRecorderParams {
            fs: farm_fs,
            logs_dir: paths.logs_dir.clone(),
            file_id: lc_file_id.clone(),
            session_id: sid.clone(),
            supervisor_pid: std::process::id(),
            supervisor_version: "19.0.0".to_owned(),
            entrypoint_sha256_at_start: None,
            now_ms: Arc::new(|| 1_700_000_000_000.0),
            log: Arc::clone(&log) as Arc<dyn LogPort>,
        });
        // Invalid child_pid == Some(0) and invalid signal name emit single warning & skip line
        lifecycle(LifecycleEvent::ChildStarted { child_pid: Some(0) });
        lifecycle(LifecycleEvent::ChildSignal {
            child_pid: Some(10),
            signal: "bad".to_owned(),
        });
        assert_eq!(log.warnings().len(), 1);

        let holds = Arc::new(AtomicUsize::new(0));
        let holds_c = Arc::clone(&holds);
        let registered = Arc::new(AtomicUsize::new(0));
        let reg_c = Arc::clone(&registered);
        let spawn = Arc::new(FakeSpawnPort::new(vec![FakeChildSpec {
            pid: 5001,
            auto_exit: Some(SpawnResult {
                status: Some(0),
                signal: None,
                raw_signal: None,
                error: None,
            }),
            ignore_sigterm: false,
            on_signal: None,
        }]));
        let mut wake_holder = None;
        let mut deps = base_deps(
            spawn,
            Arc::new(FakeSignalPort::new()),
            Arc::new(FastTimerPort { delay_ms: 5 }),
            Arc::new(move |launch| {
                let h = Arc::clone(&holds_c);
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some("id-a"), Some("alpha")),
                    LaunchPlanCallbacks {
                        hold: Some(Box::new(move || {
                            h.fetch_add(1, Ordering::AcqRel);
                            HoldOutcome::Go
                        })),
                        mark_started: None,
                        releases: vec![],
                    },
                ))
            }),
            &mut wake_holder,
        );
        deps.lifecycle = Some(lifecycle);
        deps.register = Arc::new(move |_| {
            reg_c.fetch_add(1, Ordering::AcqRel);
            Ok(())
        });
        let code = rt.block_on(supervise(&deps, first_launch(&sid))).unwrap();
        assert_eq!(code, 0);
        assert_eq!(holds.load(Ordering::Acquire), 1);
        assert_eq!(registered.load(Ordering::Acquire), 1);

        let lc_path = Path::new(&paths.logs_dir)
            .join("supervisor")
            .join(format!("{lc_file_id}.jsonl"));
        let lines: Vec<Value> = std::fs::read_to_string(lc_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["kind"], "child_started");
        assert_eq!(lines[0]["schemaVersion"], 1);
        assert_eq!(lines[1]["kind"], "child_exited");
    }

    // 3. Quota hit -> unresponsive child -> grace timeout SIGKILL + reset_terminal -> resume on beta skipping hold()
    {
        let holds = Arc::new(AtomicUsize::new(0));
        let holds_c = Arc::clone(&holds);
        let reset_calls = Arc::new(AtomicUsize::new(0));
        let reset_c = Arc::clone(&reset_calls);
        let relaunches = Arc::new(Mutex::new(Vec::<SupervisedLaunch>::new()));
        let rel_c = Arc::clone(&relaunches);

        let spawn = Arc::new(FakeSpawnPort::new(vec![
            FakeChildSpec {
                pid: 6001,
                auto_exit: None,
                ignore_sigterm: true, // Forces SIGKILL escalation after grace timer
                on_signal: None,
            },
            FakeChildSpec {
                pid: 6002,
                auto_exit: Some(SpawnResult {
                    status: Some(0),
                    signal: None,
                    raw_signal: None,
                    error: None,
                }),
                ignore_sigterm: false,
                on_signal: None,
            },
        ]));
        let mut wake_holder = None;
        let mut deps = base_deps(
            spawn.clone(),
            Arc::new(FakeSignalPort::new()),
            Arc::new(FastTimerPort { delay_ms: 15 }),
            Arc::new(move |launch| {
                rel_c.lock().unwrap().push(launch.clone());
                let id = match launch.member.as_deref() {
                    Some("beta") => ("id-b", "beta"),
                    _ => ("id-a", "alpha"),
                };
                let h = Arc::clone(&holds_c);
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some(id.0), Some(id.1)),
                    LaunchPlanCallbacks {
                        hold: Some(Box::new(move || {
                            h.fetch_add(1, Ordering::AcqRel);
                            HoldOutcome::Go
                        })),
                        mark_started: None,
                        releases: vec![],
                    },
                ))
            }),
            &mut wake_holder,
        );
        deps.quota_hit = Arc::new(|id, _, _| {
            if id == "id-a" {
                Ok(Some(QuotaHit {
                    reason: "out of quota".to_owned(),
                    reset_at: None,
                }))
            } else {
                Ok(None)
            }
        });
        deps.decide_move = Arc::new(|_| {
            Box::pin(async {
                Ok(MoveOutcome::Move {
                    to: "id-b".to_owned(),
                    explanation: "beta fresh".to_owned(),
                })
            })
        });
        deps.reset_terminal = Arc::new(move || {
            reset_c.fetch_add(1, Ordering::AcqRel);
        });

        let wakes = wake_holder.take().unwrap();
        let sid_quota = sid.clone();
        rt.block_on(async move {
            let fut = supervise(&deps, first_launch(&sid_quota));
            tokio::pin!(fut);
            let trigger = tokio::spawn(async move {
                while wakes.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let cb = wakes.lock().unwrap().pop().unwrap();
                cb();
            });
            let code = fut.await.unwrap();
            trigger.await.unwrap();
            assert_eq!(code, 0);
        });

        assert_eq!(holds.load(Ordering::Acquire), 1, "hold skipped on relaunch");
        assert_eq!(
            reset_calls.load(Ordering::Acquire),
            1,
            "SIGKILL resets terminal"
        );
        assert_eq!(
            spawn.signals_received.lock().unwrap().as_slice(),
            &[(6001, ChildSignal::SigTerm), (6001, ChildSignal::SigKill)]
        );
        let launches = relaunches.lock().unwrap();
        assert_eq!(launches.len(), 2);
        assert_eq!(launches[1].conversation, Some(ClaudeConversation::Resume));
        assert_eq!(launches[1].member.as_deref(), Some("beta"));
        assert_eq!(launches[1].from.as_deref(), Some("alpha"));
    }

    // 4. Pending model_move -> decide_remodel -> relaunch with model: Some(...)
    for unreadable in [false, true] {
        let relaunches = Arc::new(Mutex::new(Vec::<SupervisedLaunch>::new()));
        let rel_c = Arc::clone(&relaunches);
        let pending = Arc::new(Mutex::new(Some(ClaimedModelMove {
            to: "id-b".to_owned(),
            model: "acct:beta:claude-opus-4-6".to_owned(),
        })));
        let spawn = Arc::new(FakeSpawnPort::new(vec![
            FakeChildSpec {
                pid: 7001,
                auto_exit: None,
                ignore_sigterm: false,
                on_signal: None,
            },
            FakeChildSpec {
                pid: 7002,
                auto_exit: Some(SpawnResult {
                    status: Some(0),
                    signal: None,
                    raw_signal: None,
                    error: None,
                }),
                ignore_sigterm: false,
                on_signal: None,
            },
        ]));
        let mut wake_holder = None;
        let mut deps = base_deps(
            spawn,
            Arc::new(FakeSignalPort::new()),
            Arc::new(FastTimerPort { delay_ms: 5 }),
            Arc::new(move |launch| {
                rel_c.lock().unwrap().push(launch.clone());
                let id = match launch.member.as_deref() {
                    Some("beta") => ("id-b", "beta"),
                    _ => ("id-a", "alpha"),
                };
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some(id.0), Some(id.1)),
                    noop_callbacks(),
                ))
            }),
            &mut wake_holder,
        );
        deps.claim_model_move = Arc::new(move |_| Ok(pending.lock().unwrap().take()));
        deps.decide_remodel = Arc::new(|req| {
            Ok(MoveOutcome::Move {
                to: req.to.clone(),
                explanation: "model move".to_owned(),
            })
        });
        if unreadable {
            deps.name_of = Arc::new(|_| {
                Err(ConfigStoreError::Io {
                    path: "identities".into(),
                    code: Some("EMFILE".to_owned()),
                    message: "too many open files".to_owned(),
                })
            });
        }

        let wakes = wake_holder.take().unwrap();
        let first = first_launch(&sid);
        rt.block_on(async move {
            let fut = supervise(&deps, first);
            tokio::spawn(async move {
                while wakes.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let cb = wakes.lock().unwrap().pop().unwrap();
                cb();
            });
            match fut.await {
                Ok(code) => assert!(code == 0 && !unreadable),
                // A name that cannot be read is that fault, never an identity that is gone.
                Err(error) => {
                    assert!(unreadable, "{error}");
                    assert!(error.to_string().contains("too many open files"), "{error}");
                }
            }
        });
        if unreadable {
            continue;
        }
        let launches = relaunches.lock().unwrap();
        assert_eq!(
            launches[1].model.as_deref(),
            Some("acct:beta:claude-opus-4-6")
        );
        assert_eq!(launches[1].member.as_deref(), Some("beta"));
    }
}

#[test]
fn group5_supervise_live_and_post_move_compaction_and_signal_forwarding() {
    let rt = tokio_rt();
    let sid = uuid_n(0x82);

    // 1. Live compaction Unchanged must NOT re-trigger should_compact until a fresh external wake;
    //    live CompactionResult::Compacted must skip after-move compaction on departure!
    {
        let tmp = TempDirGuard::new("live-compact");
        let paths = tmp.layout();
        let ctrl = Arc::new(FakeCompactionController::new(
            paths,
            Arc::new(RealFarmFs::new()),
        ));
        *ctrl.decisions.lock().unwrap() = vec![CompactionDecision::Compact {
            context_tokens: 40_000,
            reason: "window near full".to_owned(),
            conversation_id: Some(sid.clone()),
        }];

        let live_results = Arc::new(Mutex::new(std::collections::VecDeque::from([
            Ok(CompactionResult::Unchanged {
                reason: "short".to_owned(),
            }),
            Ok(CompactionResult::Compacted {
                before_tokens: Some(40_000),
                after_tokens: Some(5_000),
            }),
        ])));
        let lr_c = Arc::clone(&live_results);
        let live_calls = Arc::new(AtomicUsize::new(0));
        let lc_c = Arc::clone(&live_calls);
        let first_live_done = Arc::new(Notify::new());
        let first_live_done_c = Arc::clone(&first_live_done);
        let second_live_done = Arc::new(Notify::new());
        let second_live_done_c = Arc::clone(&second_live_done);

        let hit_quota = Arc::new(AtomicBool::new(false));
        let hq_c = Arc::clone(&hit_quota);

        let lifecycle_events = Arc::new(Mutex::new(Vec::<LifecycleEvent>::new()));
        let lc_events = Arc::clone(&lifecycle_events);

        let spawn = Arc::new(FakeSpawnPort::new(vec![
            FakeChildSpec {
                pid: 8001,
                auto_exit: None,
                ignore_sigterm: false,
                on_signal: None,
            },
            FakeChildSpec {
                pid: 8002,
                auto_exit: Some(SpawnResult {
                    status: Some(0),
                    signal: None,
                    raw_signal: None,
                    error: None,
                }),
                ignore_sigterm: false,
                on_signal: None,
            },
        ]));
        let mut wake_holder = None;
        let mut deps = base_deps(
            spawn,
            Arc::new(FakeSignalPort::new()),
            Arc::new(FastTimerPort { delay_ms: 5 }),
            Arc::new(|launch| {
                let id = match launch.member.as_deref() {
                    Some("beta") => ("id-b", "beta"),
                    _ => ("id-a", "alpha"),
                };
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some(id.0), Some(id.1)),
                    noop_callbacks(),
                ))
            }),
            &mut wake_holder,
        );
        deps.lifecycle = Some(Arc::new(move |ev| {
            lc_events.lock().unwrap().push(ev);
        }));
        deps.quota_hit = Arc::new(move |id, _, _| {
            if id == "id-a" && hq_c.load(Ordering::Acquire) {
                Ok(Some(QuotaHit {
                    reason: "spent".to_owned(),
                    reset_at: None,
                }))
            } else {
                Ok(None)
            }
        });
        deps.decide_move = Arc::new(|_| {
            Box::pin(async {
                Ok(MoveOutcome::Move {
                    to: "id-b".to_owned(),
                    explanation: "beta ready".to_owned(),
                })
            })
        });
        deps.compaction = Some(SupervisorCompaction {
            controller: Arc::clone(&ctrl) as Arc<dyn CompactionController>,
            live: Some(LiveCompactionPort {
                ready: Arc::new(|| true),
                compact: Arc::new(move |_conv, _abort| {
                    let n = lc_c.fetch_add(1, Ordering::AcqRel);
                    let res = lr_c.lock().unwrap().pop_front().unwrap();
                    let d1 = Arc::clone(&first_live_done_c);
                    let d2 = Arc::clone(&second_live_done_c);
                    Box::pin(async move {
                        if n == 0 {
                            d1.notify_one();
                        } else {
                            d2.notify_one();
                        }
                        res
                    })
                }),
            }),
        });

        let wakes = wake_holder.take().unwrap();
        let ctrl_c = Arc::clone(&ctrl);
        let sid_live = sid.clone();
        let code = rt.block_on(async move {
            let fut = supervise(&deps, first_launch(&sid_live));
            tokio::spawn(async move {
                while wakes.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let wake_cb = wakes.lock().unwrap()[0].clone();
                // Wake 1 -> Unchanged live compaction
                wake_cb();
                first_live_done.notified().await;
                tokio::time::sleep(Duration::from_millis(25)).await;
                assert_eq!(
                    live_calls.load(Ordering::Acquire),
                    1,
                    "must NOT re-trigger live compaction after Unchanged without a new wake"
                );
                // Wake 2 -> Compacted live compaction
                wake_cb();
                second_live_done.notified().await;
                tokio::time::sleep(Duration::from_millis(25)).await;
                // Wake 3 -> quota hit triggers move to beta
                hit_quota.store(true, Ordering::Release);
                wake_cb();
            });
            fut.await.unwrap()
        });
        assert_eq!(code, 0);
        // Since live compaction already compacted this conversation, after-move compaction is skipped!
        assert_eq!(ctrl_c.compact_calls.load(Ordering::Acquire), 0);
        assert!(
            lifecycle_events
                .lock()
                .unwrap()
                .contains(&LifecycleEvent::Compaction {
                    phase: CompactionPhase::AfterMove,
                    outcome: CompactionOutcome::NotAttempted,
                })
        );
    }

    // 2. Post-move compaction interrupted by SIGTERM returns 143, while normal post-move compaction marks compacted
    {
        let tmp = TempDirGuard::new("post-move-compact");
        let paths = tmp.layout();
        let ctrl = Arc::new(FakeCompactionController::new(
            paths.clone(),
            Arc::new(RealFarmFs::new()),
        ));
        let spawn = Arc::new(FakeSpawnPort::new(vec![
            FakeChildSpec {
                pid: 9001,
                auto_exit: None,
                ignore_sigterm: false,
                on_signal: None,
            },
            FakeChildSpec {
                pid: 9002,
                auto_exit: Some(SpawnResult {
                    status: Some(0),
                    signal: None,
                    raw_signal: None,
                    error: None,
                }),
                ignore_sigterm: false,
                on_signal: None,
            },
        ]));
        let mut wake_holder = None;
        let mut deps = base_deps(
            spawn,
            Arc::new(FakeSignalPort::new()),
            Arc::new(FastTimerPort { delay_ms: 5 }),
            Arc::new(|launch| {
                let id = match launch.member.as_deref() {
                    Some("beta") => ("id-b", "beta"),
                    _ => ("id-a", "alpha"),
                };
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some(id.0), Some(id.1)),
                    noop_callbacks(),
                ))
            }),
            &mut wake_holder,
        );
        deps.quota_hit = Arc::new(|id, _, _| {
            if id == "id-a" {
                Ok(Some(QuotaHit {
                    reason: "spent".to_owned(),
                    reset_at: None,
                }))
            } else {
                Ok(None)
            }
        });
        deps.decide_move = Arc::new(|_| {
            Box::pin(async {
                Ok(MoveOutcome::Move {
                    to: "id-b".to_owned(),
                    explanation: "beta fresh".to_owned(),
                })
            })
        });
        deps.compaction = Some(SupervisorCompaction {
            controller: Arc::clone(&ctrl) as Arc<dyn CompactionController>,
            live: None,
        });
        let wakes = wake_holder.take().unwrap();
        let sid_post = sid.clone();
        let code = rt.block_on(async move {
            let fut = supervise(&deps, first_launch(&sid_post));
            tokio::spawn(async move {
                while wakes.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let cb = wakes.lock().unwrap().pop().unwrap();
                cb();
            });
            fut.await.unwrap()
        });
        assert_eq!(code, 0);
        assert_eq!(ctrl.compact_calls.load(Ordering::Acquire), 1);
        assert!(
            ctrl.marked_history
                .lock()
                .unwrap()
                .contains(&(sid.clone(), true))
        );

        // SIGTERM during child run forwards SIGTERM -> returns 143
        let sigs_for_child = Arc::new(FakeSignalPort::new());
        let sigs_trigger = Arc::clone(&sigs_for_child);
        let spawn_sig = Arc::new(FakeSpawnPort::new(vec![FakeChildSpec {
            pid: 9101,
            auto_exit: None,
            ignore_sigterm: false,
            on_signal: None,
        }]));
        let mut wh2 = None;
        let deps_sig = base_deps(
            spawn_sig.clone(),
            sigs_for_child,
            Arc::new(FastTimerPort { delay_ms: 5 }),
            Arc::new(|launch| {
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some("id-a"), Some("alpha")),
                    noop_callbacks(),
                ))
            }),
            &mut wh2,
        );
        let sid_sig = sid.clone();
        let code_sig = rt.block_on(async move {
            let fut = supervise(&deps_sig, first_launch(&sid_sig));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                sigs_trigger.emit(ChildSignal::SigTerm);
            });
            fut.await.unwrap()
        });
        assert_eq!(code_sig, 143);
        assert_eq!(
            spawn_sig.signals_received.lock().unwrap().as_slice(),
            &[(9101, ChildSignal::SigTerm)]
        );

        // SIGTERM during post-move compaction aborts compaction and returns 143
        let ctrl_abort = Arc::new(FakeCompactionController::new(
            paths.clone(),
            Arc::new(RealFarmFs::new()),
        ));
        let compact_started = Arc::new(Notify::new());
        let cs_c = Arc::clone(&compact_started);
        *ctrl_abort.compact_handler.lock().unwrap() = Some(Arc::new(move |_req, mut abort| {
            let notify = Arc::clone(&cs_c);
            Box::pin(async move {
                notify.notify_one();
                abort.cancelled().await;
                Err("aborted".to_owned())
            })
        }));
        let sigs_post = Arc::new(FakeSignalPort::new());
        let sigs_post_trigger = Arc::clone(&sigs_post);
        let spawn_post = Arc::new(FakeSpawnPort::new(vec![FakeChildSpec {
            pid: 9201,
            auto_exit: None,
            ignore_sigterm: false,
            on_signal: None,
        }]));
        let mut wh3 = None;
        let mut deps_post = base_deps(
            spawn_post,
            sigs_post,
            Arc::new(FastTimerPort { delay_ms: 5 }),
            Arc::new(|launch| {
                let id = match launch.member.as_deref() {
                    Some("beta") => ("id-b", "beta"),
                    _ => ("id-a", "alpha"),
                };
                Ok(LaunchPlan::from_parts(
                    "claude".to_owned(),
                    vec![],
                    BTreeMap::new(),
                    launch.session_id.clone(),
                    test_decision(Some(id.0), Some(id.1)),
                    noop_callbacks(),
                ))
            }),
            &mut wh3,
        );
        deps_post.quota_hit = Arc::new(|id, _, _| {
            if id == "id-a" {
                Ok(Some(QuotaHit {
                    reason: "spent".to_owned(),
                    reset_at: None,
                }))
            } else {
                Ok(None)
            }
        });
        deps_post.decide_move = Arc::new(|_| {
            Box::pin(async {
                Ok(MoveOutcome::Move {
                    to: "id-b".to_owned(),
                    explanation: "beta fresh".to_owned(),
                })
            })
        });
        deps_post.compaction = Some(SupervisorCompaction {
            controller: ctrl_abort as Arc<dyn CompactionController>,
            live: None,
        });
        let w3 = wh3.take().unwrap();
        let code_post_sig = rt.block_on(async move {
            let fut = supervise(&deps_post, first_launch(&sid));
            tokio::spawn(async move {
                while w3.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let cb = w3.lock().unwrap().pop().unwrap();
                cb();
                compact_started.notified().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
                sigs_post_trigger.emit(ChildSignal::SigTerm);
            });
            fut.await.unwrap()
        });
        assert_eq!(code_post_sig, 143);

        // Policy parser + supervises_launch + settings staging cleanup
        let policy = parse_supervise_pool_policy(
            Some(&json!({
                "team": {
                    "resumeOnLimit": true,
                    "compactBeforeLimit": true,
                    "compactAtUtilisation": 75
                }
            })),
            "team",
        )
        .expect("parsed pool policy");
        assert!(supervises_launch(Some(&policy), &["--continue".to_owned()]));
        assert!(!supervises_launch(Some(&policy), &["mcp".to_owned()]));
        let staged = stage_supervised_settings(
            Arc::new(RealFarmFs::new()),
            &paths,
            "team",
            "sess-x",
            std::process::id(),
            "{\"hooks\":{}}",
        )
        .unwrap();
        assert!(Path::new(&staged.file).exists());
        staged.release();
        assert!(!Path::new(&staged.file).exists());
    }
}
