//! End-to-end integration tests for Commit #28d:
//! native `check`, `doctor`, and `configure` CLI handlers
//! against isolated temp roots (no real HOME, `~/.agent-shim`, PATH, or network).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim::cli::check::{CheckCommandPorts, handle_check_with_ports};
use agent_shim::cli::configure::{handle_configure, literal_classification_pattern};
use agent_shim::cli::dispatch_config_command;
use agent_shim::cli::doctor::{DoctorCommandPorts, handle_doctor_with_ports};
use agent_shim::cli::error::{CliError, EXIT_FAILURE, EXIT_USAGE};
use agent_shim::cli::format::{CliContext, CliIo};
use agent_shim::parse::{Outcome, parse};
use agent_shim_core::check_report::{CommandRunPort, CommandRunResult, ListenerVerdict};
use agent_shim_core::doctor::{DoctorBinaryDiscovery, FrontDoorSupervisorListing};
use agent_shim_core::paths::LayoutPaths;
#[cfg(unix)]
use agent_shim_core::stores::identities::require_identity_id;
use agent_shim_core::version_discovery::{DiscoveredClaudeBinary, VersionSource};
use agent_shim_door::supervisor::FrontDoorLiveness;
use agent_shim_host::tty_prompts::{PromptOutcome, ScriptedAnswer, ScriptedPrompts};
use serde_json::{Value, json};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempWorkspace {
    root: PathBuf,
    shim_home: PathBuf,
    user_home: PathBuf,
    claude_home: PathBuf,
    cwd: PathBuf,
    extra_env: BTreeMap<String, String>,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-cli-28d-{label}-{}-{id}",
            std::process::id()
        ));
        let shim_home = root.join("shim-home");
        let user_home = root.join("user-home");
        let claude_home = user_home.join(".claude");
        let cwd = root.join("project");
        fs::create_dir_all(&shim_home).expect("mkdir shim_home");
        fs::create_dir_all(&claude_home).expect("mkdir claude_home");
        fs::create_dir_all(&cwd).expect("mkdir cwd");
        Self {
            root,
            shim_home,
            user_home,
            claude_home,
            cwd,
            extra_env: BTreeMap::new(),
        }
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.shim_home.to_string_lossy())
    }

    fn env_map(&self) -> BTreeMap<String, String> {
        let mut env = self.extra_env.clone();
        env.insert(
            "HOME".to_owned(),
            self.user_home.to_string_lossy().into_owned(),
        );
        env.insert(
            "AGENT_SHIM_HOME".to_owned(),
            self.shim_home.to_string_lossy().into_owned(),
        );
        env.insert(
            "AGENT_SHIM_CLAUDE_HOME".to_owned(),
            self.claude_home.to_string_lossy().into_owned(),
        );
        env
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct NoopCommandRun;

impl CommandRunPort for NoopCommandRun {
    fn run(&self, _program: &str, _args: &[&str]) -> CommandRunResult {
        CommandRunResult {
            status: Some(1),
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

fn parse_cmd(args: &[&str]) -> agent_shim::parse::Parsed {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    match parse(&owned, "18.14.0", &|_| None) {
        Outcome::Command(p) => p,
        other => panic!("expected command parse for {args:?}, got {other:?}"),
    }
}

fn run_native(ws: &TempWorkspace, args: &[&str]) -> Result<String, CliError> {
    let parsed = parse_cmd(args);
    let mut prompts = ScriptedPrompts::default();
    let mut ctx = CliContext {
        paths: ws.paths(),
        env: ws.env_map(),
        cwd: ws.cwd.clone(),
        home: ws.user_home.clone(),
        version: "18.14.0".to_owned(),
        is_interactive: false,
        prompts: &mut prompts,
        io: CliIo::buffered(),
    };
    let handled = dispatch_config_command(&parsed, &mut ctx)?;
    assert!(handled, "command {args:?} should be dispatched");
    Ok(ctx.io.stdout_string())
}

fn make_executable_file(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir bin");
    }
    fs::write(path, "#!/bin/sh\nexit 0\n").expect("write exec");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(path).expect("stat").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod 755");
    }
}

#[test]
fn check_e2e_claude_codex_pool_strict_and_ghost() {
    let ws = TempWorkspace::new("check");
    fs::create_dir_all(ws.claude_home.join("projects/repo-a")).expect("mkdir projects");
    fs::write(
        ws.claude_home.join("settings.json"),
        r#"{"env":{"MY_FLAG":"1"}}"#,
    )
    .expect("write settings");

    run_native(&ws, &["profile", "add", "work-prof", "--json"]).expect("profile add");
    run_native(
        &ws,
        &[
            "provider",
            "add",
            "z",
            "--display-name",
            "Z Provider",
            "--base-url",
            "https://provider.invalid/v1",
            "--credential",
            "env:Z_API_KEY",
            "--json",
        ],
    )
    .expect("provider add");
    run_native(&ws, &["identity", "add", "work", "--json"]).expect("identity work");
    run_native(
        &ws,
        &[
            "identity",
            "set",
            "work",
            "--default-profile",
            "work-prof",
            "--provider",
            "z",
            "--json",
        ],
    )
    .expect("set work");
    run_native(
        &ws,
        &["identity", "add", "cx", "--agent", "codex", "--json"],
    )
    .expect("identity cx");
    run_native(&ws, &["identity", "use", "work", "--json"]).expect("use work");
    run_native(&ws, &["pool", "add", "p1", "--identity", "work", "--json"]).expect("pool p1");

    let run_check = |ws_ref: &TempWorkspace, args: &[&str], ok_probe: bool| {
        let parsed = parse_cmd(args);
        let mut prompts = ScriptedPrompts::default();
        let mut ctx = CliContext {
            paths: ws_ref.paths(),
            env: ws_ref.env_map(),
            cwd: ws_ref.cwd.clone(),
            home: ws_ref.user_home.clone(),
            version: "18.14.0".to_owned(),
            is_interactive: false,
            prompts: &mut prompts,
            io: CliIo::buffered(),
        };
        let probe = |_: &str, _: u64| {
            if ok_probe {
                ListenerVerdict::Ok
            } else {
                ListenerVerdict::Err("connection refused".to_owned())
            }
        };
        let ports = CheckCommandPorts {
            command_run: &NoopCommandRun,
            probe_base_url: &probe,
            is_darwin: false,
        };
        let res = handle_check_with_ports(&parsed, &mut ctx, &ports);
        (res, ctx.io.stdout_string())
    };

    // Clean check JSON & text output.
    let (res_json, out_json) = run_check(&ws, &["check", "--json"], true);
    assert!(res_json.is_ok(), "clean check --json failed: {res_json:?}");
    let v: Value = serde_json::from_str(&out_json).expect("valid check json");
    assert_eq!(v["identity"]["name"], json!("work"));
    assert_eq!(v["identity"]["source"], json!("active-identity-file"));
    assert_eq!(v["configProfile"]["name"], json!("work-prof"));
    assert_eq!(v["providerReachability"]["ok"], json!(true));
    assert_eq!(v["settingsExposure"][0]["envKeyNames"], json!(["MY_FLAG"]));
    assert!(v.get("routeOverrides").is_some());

    let (res_text, out_text) = run_check(&ws, &["check"], true);
    assert!(res_text.is_ok());
    assert!(out_text.contains("Identity: work (active-identity-file)"));
    assert!(out_text.contains("Configuration profile: work-prof (identity-default)"));
    assert!(out_text.contains("Provider z: https://provider.invalid/v1 accepts connections"));

    // Clean --strict exits 0.
    let (res_strict_ok, _) = run_check(&ws, &["check", "--strict"], true);
    assert!(res_strict_ok.is_ok());

    // Unreachable provider fails --strict silently (exit 1).
    let (res_strict_fail, out_strict_fail) = run_check(&ws, &["check", "--strict"], false);
    assert_eq!(res_strict_fail, Err(CliError::SilentExit(EXIT_FAILURE)));
    assert!(out_strict_fail.contains("[FAIL] provider z could not connect"));

    // Ambient credential triggers strict failure.
    let mut ws_amb = TempWorkspace::new("check-ambient");
    run_native(&ws_amb, &["identity", "add", "solo", "--json"]).expect("solo");
    ws_amb
        .extra_env
        .insert("ANTHROPIC_API_KEY".to_owned(), "sk-secret-raw".to_owned());
    let (res_amb, out_amb) = run_check(&ws_amb, &["check", "--identity", "solo", "--strict"], true);
    assert_eq!(res_amb, Err(CliError::SilentExit(EXIT_FAILURE)));
    assert!(!out_amb.contains("sk-secret-raw"));

    // Missing config profile is tolerated as diagnostic, fails only with --strict.
    run_native(&ws_amb, &["profile", "add", "tmp-p", "--json"]).expect("tmp-p");
    run_native(
        &ws_amb,
        &[
            "identity",
            "set",
            "solo",
            "--default-profile",
            "tmp-p",
            "--json",
        ],
    )
    .expect("set default profile");
    fs::remove_file(ws_amb.paths().config_profiles_dir.clone() + "/tmp-p.json").expect("rm prof");
    let (res_missing_prof, out_missing_prof) =
        run_check(&ws_amb, &["check", "--identity", "solo", "--json"], true);
    assert!(
        res_missing_prof.is_ok(),
        "missing profile check should still exit 0"
    );
    let v_mp: Value = serde_json::from_str(&out_missing_prof).expect("json");
    assert!(
        !v_mp["diagnostics"].as_array().expect("diags").is_empty(),
        "expected missing profile diagnostic"
    );

    // --agent codex ignores CLAUDE_CONFIG_DIR and emits routeOverrides, omitting claudeVersion.
    let mut ws_cx = TempWorkspace::new("check-codex");
    ws_cx.extra_env.insert(
        "CLAUDE_CONFIG_DIR".to_owned(),
        "/tmp/should-be-ignored".to_owned(),
    );
    let (res_cx, out_cx) = run_check(&ws_cx, &["check", "--agent", "codex", "--json"], true);
    assert!(res_cx.is_ok());
    let v_cx: Value = serde_json::from_str(&out_cx).expect("codex json");
    assert_eq!(v_cx["identity"]["source"], json!("none"));
    assert!(v_cx.get("routeOverrides").is_some());
    assert!(v_cx.get("claudeVersion").is_none());

    // Mismatched agent refuses with EXIT_USAGE (2).
    let (res_mismatch, _) = run_check(
        &ws,
        &["check", "--identity", "work", "--agent", "codex"],
        true,
    );
    assert!(matches!(res_mismatch, Err(ref e) if e.exit_code() == EXIT_USAGE));

    // Ghost identity does NOT abort: returns Ok with name="ghost".
    let (res_ghost, out_ghost) = run_check(&ws, &["check", "--identity", "ghost", "--json"], true);
    assert!(res_ghost.is_ok(), "ghost check failed: {res_ghost:?}");
    let v_ghost: Value = serde_json::from_str(&out_ghost).expect("ghost json");
    assert_eq!(v_ghost["identity"]["name"], json!("ghost"));
    assert_eq!(v_ghost["identity"]["source"], json!("argv"));

    // Pool check emits pool pick object.
    let (res_pool, out_pool) = run_check(&ws, &["check", "--identity", "pool:p1", "--json"], true);
    assert!(res_pool.is_ok(), "pool check failed: {res_pool:?}");
    let v_pool: Value = serde_json::from_str(&out_pool).expect("pool json");
    assert_eq!(v_pool["pool"]["pool"], json!("p1"));
    assert_eq!(v_pool["pool"]["pick"], json!("work"));
}

#[test]
fn doctor_e2e_clean_broken_json_and_path_shadow() {
    let mut ws = TempWorkspace::new("doctor");
    let clean_bin_dir = ws.root.join("clean-bin");
    let own_bin = clean_bin_dir.join("agent-shim");
    make_executable_file(&own_bin);
    ws.extra_env.insert(
        "PATH".to_owned(),
        clean_bin_dir.to_string_lossy().into_owned(),
    );

    run_native(&ws, &["profile", "add", "base", "--json"]).expect("profile add");
    run_native(&ws, &["identity", "add", "alice", "--json"]).expect("identity alice");
    run_native(
        &ws,
        &[
            "identity",
            "set",
            "alice",
            "--default-profile",
            "base",
            "--json",
        ],
    )
    .expect("set alice");

    let run_doctor_isolated = |ws_ref: &TempWorkspace, args: &[&str]| {
        let parsed = parse_cmd(args);
        let mut prompts = ScriptedPrompts::default();
        let mut ctx = CliContext {
            paths: ws_ref.paths(),
            env: ws_ref.env_map(),
            cwd: ws_ref.cwd.clone(),
            home: ws_ref.user_home.clone(),
            version: "18.14.0".to_owned(),
            is_interactive: false,
            prompts: &mut prompts,
            io: CliIo::buffered(),
        };
        let noop_probe = |targets: &[(&str, u64)]| vec![ListenerVerdict::Ok; targets.len()];
        let is_running = |_: u32| false;
        let cmdline = |_: u32| None;
        let liveness = |_: &[u32]| FrontDoorLiveness::default();
        let sup_list = |_: u32| FrontDoorSupervisorListing::Ok { pids: Vec::new() };
        let listeners = |_: &LayoutPaths| Vec::new();
        let ports = DoctorCommandPorts {
            command_run: &NoopCommandRun,
            probe_base_urls: Some(&noop_probe),
            is_running: &is_running,
            process_command_line: &cmdline,
            front_door_liveness: &liveness,
            front_door_supervisors: Some(&sup_list),
            serving_door_listeners: Some(&listeners),
            binary_discovery: Some(DoctorBinaryDiscovery::Ok(DiscoveredClaudeBinary {
                path: "/opt/claude/versions/2.1.335".to_owned(),
                source: VersionSource::VersionsDir,
                version: Some("2.1.335".to_owned()),
            })),
            own_executable_path: Some(own_bin.to_string_lossy().into_owned()),
            platform: "linux",
            uid: Some(1000),
        };
        let res = handle_doctor_with_ports(&parsed, &mut ctx, &ports);
        (res, ctx.io.stdout_string())
    };

    let (res_ok, out_ok) = run_doctor_isolated(&ws, &["doctor"]);
    assert!(res_ok.is_ok(), "clean doctor failed: {res_ok:?}\n{out_ok}");
    assert!(out_ok.contains("All checks passed."));

    let (res_json_ok, out_json_ok) = run_doctor_isolated(&ws, &["doctor", "--json"]);
    assert!(res_json_ok.is_ok());
    let v_ok: Value = serde_json::from_str(&out_json_ok).expect("doctor json");
    assert_eq!(v_ok["ok"], json!(true));

    // Introduce: corrupt config.json, dangling active-identity, shadowed PATH, dangling farm link.
    fs::write(ws.paths().global_config_file, "{not json").expect("corrupt config.json");
    fs::write(ws.paths().active_identity_file, "missing-id\n").expect("bad active identity");

    let shadow_dir = ws.root.join("shadow-bin");
    let shadow_bin = shadow_dir.join("agent-shim");
    make_executable_file(&shadow_bin);
    let mut path_val = shadow_dir.to_string_lossy().into_owned();
    path_val.push(if cfg!(windows) { ';' } else { ':' });
    path_val.push_str(&clean_bin_dir.to_string_lossy());
    ws.extra_env.insert("PATH".to_owned(), path_val);

    #[cfg(unix)]
    {
        let alice_id = require_identity_id(
            &agent_shim::launcher::real_ports::RealConfigFs,
            &ws.paths(),
            "alice",
        )
        .expect("alice id");
        let farm_dir = PathBuf::from(&ws.paths().identities_dir).join(alice_id);
        std::os::unix::fs::symlink("/nonexistent/dangling-target", farm_dir.join("projects"))
            .expect("create dangling link");
    }

    let (res_fail, out_fail) = run_doctor_isolated(&ws, &["doctor", "--json"]);
    assert_eq!(res_fail, Err(CliError::SilentExit(EXIT_FAILURE)));
    let v_fail: Value = serde_json::from_str(&out_fail).expect("doctor fail json");
    assert_eq!(v_fail["ok"], json!(false));

    let (_res_text_fail, text_fail) = run_doctor_isolated(&ws, &["doctor"]);
    assert!(text_fail.contains("is not valid JSON"));
    assert!(text_fail.contains("missing-id"));
    assert!(text_fail.contains(&shadow_bin.to_string_lossy().into_owned()));
    #[cfg(unix)]
    assert!(text_fail.contains("projects is a farm link that leads nowhere"));
}

#[test]
fn configure_e2e_classify_three_tier_targets_and_entries_mode() {
    assert_eq!(
        literal_classification_pattern("notes[a]"),
        "notes\\[a\\]".to_owned()
    );

    let ws = TempWorkspace::new("configure");
    fs::create_dir_all(ws.claude_home.join("projects/repo-1")).expect("mkdir repo-1");

    // Non-TTY fails with EXIT_USAGE.
    let err_non_tty = run_native(&ws, &["configure"]).expect_err("non-tty must fail");
    assert_eq!(err_non_tty.exit_code(), EXIT_USAGE);

    let run_cfg =
        |ws_ref: &TempWorkspace, cwd: &Path, args: &[&str], answers: Vec<ScriptedAnswer>| {
            let parsed = parse_cmd(args);
            let mut prompts = ScriptedPrompts::with_answers(answers);
            let mut ctx = CliContext {
                paths: ws_ref.paths(),
                env: ws_ref.env_map(),
                cwd: cwd.to_path_buf(),
                home: ws_ref.user_home.clone(),
                version: "18.14.0".to_owned(),
                is_interactive: true,
                prompts: &mut prompts,
                io: CliIo::buffered(),
            };
            let res = handle_configure(&parsed, &mut ctx);
            (res, ctx.io.stdout_string())
        };

    // Pool identity refuses with EXIT_USAGE.
    run_native(&ws, &["identity", "add", "work", "--json"]).expect("add work");
    run_native(&ws, &["pool", "add", "p1", "--identity", "work", "--json"]).expect("add p1");
    run_native(&ws, &["pool", "use", "p1", "--json"]).expect("use p1");
    let (res_pool, _) = run_cfg(&ws, &ws.cwd, &["configure"], vec![]);
    assert_eq!(
        res_pool.expect_err("pool must fail").exit_code(),
        EXIT_USAGE
    );

    // Identity without any resolved profile fails with EXIT_FAILURE.
    run_native(&ws, &["identity", "use", "work", "--json"]).expect("use work");
    let (res_no_prof, _) = run_cfg(&ws, &ws.cwd, &["configure"], vec![]);
    assert_eq!(
        res_no_prof.expect_err("no profile must fail").exit_code(),
        EXIT_FAILURE
    );

    // Create default profile for work + add unknown entry `custom[a]` to classify.
    run_native(&ws, &["profile", "add", "work-prof", "--json"]).expect("add work-prof");
    run_native(
        &ws,
        &[
            "identity",
            "set",
            "work",
            "--default-profile",
            "work-prof",
            "--json",
        ],
    )
    .expect("set default profile");
    fs::write(ws.claude_home.join("custom[a]"), "hello\n").expect("write unknown entry");

    // Step A (Tier 3 config-profile + classification into categories.local.json):
    // Classify "custom[a]" -> "knowledge", then select "toggle", toggle off "history" (keep runtime=false, knowledge=true, settings=true).
    let tier3_dir = ws.root.join("plain-dir");
    fs::create_dir_all(&tier3_dir).expect("mkdir tier3");
    let (res_tier3, out_tier3) = run_cfg(
        &ws,
        &tier3_dir,
        &["configure"],
        vec![
            ScriptedAnswer::Select(PromptOutcome::Value("knowledge".to_owned())),
            ScriptedAnswer::Select(PromptOutcome::Value("toggle".to_owned())),
            ScriptedAnswer::Multiselect(PromptOutcome::Value(vec![
                "knowledge".to_owned(),
                "settings".to_owned(),
            ])),
        ],
    );
    assert!(res_tier3.is_ok(), "tier3 failed: {res_tier3:?}");
    assert!(out_tier3.contains("Updated the local category map."));
    assert!(out_tier3.contains("configuration profile \"work-prof\""));

    let cat_local: Value = serde_json::from_str(
        &fs::read_to_string(&ws.paths().categories_local_file).expect("read categories.local.json"),
    )
    .expect("parse categories.local.json");
    assert_eq!(cat_local["knowledge"], json!(["custom\\[a\\]"]));

    let prof_json: Value = serde_json::from_str(
        &fs::read_to_string(PathBuf::from(&ws.paths().config_profiles_dir).join("work-prof.json"))
            .expect("read profile"),
    )
    .expect("parse profile");
    assert_eq!(prof_json["categories"]["history"], json!(false));

    // Step B (Tier 2 directory-rule):
    let rule_dir = ws.root.join("rule-project");
    fs::create_dir_all(&rule_dir).expect("mkdir rule-project");
    run_native(
        &ws,
        &[
            "rule",
            "add",
            &rule_dir.to_string_lossy(),
            "--config-profile",
            "work-prof",
            "--json",
        ],
    )
    .expect("rule add");
    let (res_tier2, out_tier2) = run_cfg(
        &ws,
        &rule_dir,
        &["configure"],
        vec![
            ScriptedAnswer::Select(PromptOutcome::Value("toggle".to_owned())),
            // Toggle knowledge off too (remaining shared: settings only).
            ScriptedAnswer::Multiselect(PromptOutcome::Value(vec!["settings".to_owned()])),
        ],
    );
    assert!(res_tier2.is_ok(), "tier2 failed: {res_tier2:?}");
    assert!(out_tier2.contains("directory rule for"));
    let rules_doc: Value = serde_json::from_str(
        &fs::read_to_string(&ws.paths().directory_rules_file).expect("read directory rules"),
    )
    .expect("parse directory rules");
    assert_eq!(
        rules_doc["rules"][0]["categories"]["knowledge"],
        json!(false)
    );

    // Step C (Tier 1 portable-local + unknown key preservation + entries mode via DescendPolicy::with_target):
    let portable_root = ws.root.join("portable-proj");
    let portable_sub = portable_root.join("sub");
    fs::create_dir_all(&portable_sub).expect("mkdir portable sub");
    fs::write(portable_root.join(".agent-shim.json"), "{}\n").expect("write portable");
    fs::write(
        portable_root.join(".agent-shim.local.json"),
        "{\n  \"customUnknown\": true\n}\n",
    )
    .expect("write local unknown");

    let (res_tier1, out_tier1) = run_cfg(
        &ws,
        &portable_sub,
        &["configure", "projects"],
        vec![ScriptedAnswer::Multiselect(PromptOutcome::Value(vec![
            "projects/repo-1".to_owned(),
        ]))],
    );
    assert!(res_tier1.is_ok(), "tier1 entries failed: {res_tier1:?}");
    assert!(out_tier1.contains("local override file"));
    let local_doc: Value = serde_json::from_str(
        &fs::read_to_string(portable_root.join(".agent-shim.local.json")).expect("read local"),
    )
    .expect("parse local");
    assert_eq!(local_doc["customUnknown"], json!(true));
    assert_eq!(local_doc["entries"]["history/projects/repo-1"], json!(true));

    // Step D (Direct profile mode):
    let (res_direct, out_direct) = run_cfg(
        &ws,
        &tier3_dir,
        &["configure"],
        vec![
            ScriptedAnswer::Select(PromptOutcome::Value("profile".to_owned())),
            ScriptedAnswer::Select(PromptOutcome::Value("work-prof".to_owned())),
            ScriptedAnswer::Multiselect(PromptOutcome::Value(vec![
                "history".to_owned(),
                "knowledge".to_owned(),
                "settings".to_owned(),
            ])),
        ],
    );
    assert!(res_direct.is_ok(), "direct profile failed: {res_direct:?}");
    assert!(out_direct.contains("Updated configuration profile \"work-prof\"."));
}
