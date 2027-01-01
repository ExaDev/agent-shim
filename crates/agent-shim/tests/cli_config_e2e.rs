//! End-to-end unit and integration tests for Commit #28a:
//! `parse` option value capture, `cli::parsers`, and native `identity`, `profile`, `pool`,
//! `rule`, and `route` command execution against isolated throwaway `temp_dir()` roots.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim::cli::dispatch_config_command;
use agent_shim::cli::error::{CliError, EXIT_FAILURE, EXIT_USAGE, report_fatal_error};
use agent_shim::cli::format::{CliContext, CliIo};
use agent_shim::cli::identity::{rename_with_sessions, select_identity_shortcut};
use agent_shim::cli::parsers::{
    CREDENTIAL_SOURCE_SYNTAX, CredentialCacheOpts, anchor_to_json, cache_change, collect_anchors,
    collect_bool_pairs, collect_credential_sources, collect_grant_features, collect_session_ids,
    collect_string_pairs, collect_tool_login_assignments, collect_tool_login_surfaces,
    invalid_argument, ordered_string_pairs, parse_bool, parse_bool_pair_list, parse_bool_word,
    parse_credential_source, parse_duration_literal, parse_duration_option, parse_env_bool,
    parse_pair, parse_utilisation_percent, parse_value,
};
use agent_shim::parse::{OptSource, OptValue, Outcome, parse};
use agent_shim_core::credentials::cache::{CacheMergeOutcome, CredentialCacheStore};
use agent_shim_core::identity_rename::{NoopSessionProbe, SessionProbePort, SessionProcess};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{GRANT_FEATURES, TOOL_SURFACES, read_active_identity};
use agent_shim_host::tty_prompts::{PromptOutcome, ScriptedAnswer, ScriptedPrompts};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempWorkspace {
    root: PathBuf,
    shim_home: PathBuf,
    user_home: PathBuf,
    claude_home: PathBuf,
    cwd: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-cli-e2e-{label}-{}-{id}",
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
        }
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.shim_home.to_string_lossy())
    }

    fn env_map(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "HOME".to_owned(),
            self.user_home.to_string_lossy().into_owned(),
        );
        env.insert(
            "USERPROFILE".to_owned(),
            self.user_home.to_string_lossy().into_owned(),
        );
        env.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            self.claude_home.to_string_lossy().into_owned(),
        );
        env.insert(
            "AGENT_SHIM_HOME".to_owned(),
            self.shim_home.to_string_lossy().into_owned(),
        );
        env
    }

    fn run_with(
        &self,
        argv: &[&str],
        interactive: bool,
        answers: Vec<ScriptedAnswer>,
    ) -> Result<(CliIo, bool), (CliError, CliIo)> {
        self.run_beside(&NoopSessionProbe, argv, interactive, answers)
    }

    /// Runs a command on a machine where `sessions` says what is running, since what runs on the one the tests run on must not decide whether an identity may move.
    fn run_beside(
        &self,
        sessions: &dyn SessionProbePort,
        argv: &[&str],
        interactive: bool,
        answers: Vec<ScriptedAnswer>,
    ) -> Result<(CliIo, bool), (CliError, CliIo)> {
        let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        let env = self.env_map();
        let parsed = match parse(&args, "18.0.0-test", &|k| env.get(k).cloned()) {
            Outcome::Command(p) => p,
            Outcome::Stopped { stderr, .. } => {
                return Err((CliError::Usage(stderr), CliIo::buffered()));
            }
        };
        let mut prompts = ScriptedPrompts::with_answers(answers);
        let io = CliIo::buffered();
        let mut ctx = CliContext {
            paths: self.paths(),
            env,
            cwd: self.cwd.clone(),
            home: self.user_home.clone(),
            version: "18.0.0-test".to_owned(),
            is_interactive: interactive,
            prompts: &mut prompts,
            io,
        };
        let outcome = if parsed.path.ends_with(&["identity", "rename"]) {
            rename_with_sessions(&parsed, &mut ctx, sessions).map(|()| true)
        } else {
            dispatch_config_command(&parsed, &mut ctx)
        };
        match outcome {
            Ok(handled) => Ok((ctx.io, handled)),
            Err(err) => Err((err, ctx.io)),
        }
    }

    fn run(&self, argv: &[&str]) -> (String, String) {
        let (io, handled) = self
            .run_with(argv, false, Vec::new())
            .unwrap_or_else(|(e, _)| panic!("command {argv:?} failed unexpectedly: {e}"));
        assert!(handled, "expected {argv:?} to be dispatched");
        (io.stdout_string(), io.stderr_string())
    }

    fn run_json(&self, argv: &[&str]) -> Value {
        let (stdout, _stderr) = self.run(argv);
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("invalid JSON stdout for {argv:?}: {e}\n{stdout}"))
    }

    fn run_err(&self, argv: &[&str]) -> CliError {
        match self.run_with(argv, false, Vec::new()) {
            Err((err, _)) => err,
            Ok(_) => panic!("expected command {argv:?} to fail"),
        }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn parse_cmd(argv: &[&str]) -> agent_shim::parse::Parsed {
    let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    match parse(&args, "18.0.0-test", &|_| None) {
        Outcome::Command(p) => p,
        Outcome::Stopped { stderr, .. } => panic!("unexpected parse stop on {argv:?}: {stderr}"),
    }
}

#[test]
fn parse_records_flags_tri_bools_negations_repeatables_and_variadic() {
    let p = parse_cmd(&[
        "profile",
        "set",
        "work",
        "--launch-headroom",
        "--no-launch-headroom",
        "--no-launch-pause",
        "--launch-pause",
        "--launch-proxy-bypass",
        "localhost",
        "--no-launch-proxy-bypass",
        "--category",
        "history=true",
        "--category",
        "knowledge=false",
        "--json",
    ]);
    assert_eq!(p.tri_bool("launchHeadroom"), Some(false));
    assert!(p.is_negated("launchHeadroom"));
    assert_eq!(p.tri_bool("launchPause"), Some(true));
    assert_eq!(p.opt_list_or_negated("launchProxyBypass"), Some(None));
    assert_eq!(
        p.str_list("category"),
        Some(&["history=true".to_owned(), "knowledge=false".to_owned()][..])
    );
    assert!(p.flag("json"));
    assert!(p.has_any_explicit_except(&["json"]));

    let only_json = parse_cmd(&["profile", "set", "work", "--json"]);
    assert!(only_json.flag("json"));
    assert!(!only_json.has_any_explicit_except(&["json"]));

    let p_id = parse_cmd(&[
        "identity",
        "set",
        "work",
        "--no-label",
        "--label",
        "Example Co",
    ]);
    assert_eq!(p_id.opt_str_or_negated("label"), Some(Some("Example Co")));
    assert_eq!(
        p_id.options.get("label").map(|r| r.source),
        Some(OptSource::Cli)
    );

    let p_ag = parse_cmd(&[
        "provider",
        "set",
        "ag",
        "--antigravity-command",
        "agy",
        "acp",
        "--antigravity-command=--port",
        "--antigravity-command",
        "9000",
    ]);
    assert_eq!(
        p_ag.options.get("antigravityCommand").map(|r| &r.value),
        Some(&OptValue::Values(vec![
            "agy".to_owned(),
            "acp".to_owned(),
            "--port".to_owned(),
            "9000".to_owned()
        ]))
    );
}

#[test]
fn cli_parsers_match_ts_contracts_and_never_echo_secrets() {
    // bool & envBool
    assert_eq!(parse_bool_word("true"), Some(true));
    assert_eq!(parse_bool_word("1"), Some(true));
    assert_eq!(parse_bool_word("false"), Some(false));
    assert_eq!(parse_bool_word("0"), Some(false));
    assert_eq!(parse_bool_word("True"), None);

    assert_eq!(parse_bool("true"), Ok(true));
    assert_eq!(parse_bool("0"), Ok(false));
    for bad in ["True", "FALSE", "yes", "no", "", " true", "2"] {
        let err = parse_bool(bad).expect_err("must reject");
        assert_eq!(err.exit_code(), EXIT_USAGE);
        assert!(
            err.to_string()
                .contains("Expected \"true\", \"false\", \"1\" or \"0\"")
        );
    }

    assert_eq!(parse_env_bool("AGENT_SHIM_HEADROOM", None), Ok(None));
    assert_eq!(parse_env_bool("AGENT_SHIM_HEADROOM", Some("")), Ok(None));
    assert_eq!(
        parse_env_bool("AGENT_SHIM_HEADROOM", Some("1")),
        Ok(Some(true))
    );
    let env_err = parse_env_bool("AGENT_SHIM_HEADROOM", Some("yes")).unwrap_err();
    assert_eq!(env_err.exit_code(), EXIT_USAGE);
    assert!(env_err.to_string().contains("AGENT_SHIM_HEADROOM"));

    // pairs & lists
    assert_eq!(parse_pair("history=true"), Ok(("history", "true")));
    assert_eq!(
        parse_pair("knowledge/skills/foo=bar=baz"),
        Ok(("knowledge/skills/foo", "bar=baz"))
    );
    assert_eq!(parse_pair("history="), Ok(("history", "")));
    assert!(
        parse_pair("history")
            .unwrap_err()
            .to_string()
            .contains("no \"=\" found")
    );
    assert!(
        parse_pair("=true")
            .unwrap_err()
            .to_string()
            .contains("non-empty key")
    );

    // Repeated pairs keep the order their keys were first given, a later value replacing an earlier one in place.
    let ordered = ordered_string_pairs(
        "--env <KEY=VALUE>",
        &["B=1".to_owned(), "A=2".to_owned(), "B=3".to_owned()],
    )
    .unwrap();
    assert_eq!(
        ordered,
        [
            ("B".to_owned(), "3".to_owned()),
            ("A".to_owned(), "2".to_owned())
        ]
    );
    let refused = ordered_string_pairs("--env <KEY=VALUE>", &["NOEQUALS".to_owned()]).unwrap_err();
    assert_eq!(
        refused,
        CliError::InvalidOptionArgument {
            flags: "--env <KEY=VALUE>".to_owned(),
            value: "NOEQUALS".to_owned(),
            message: "Expected \"<key>=<value>\", got \"NOEQUALS\" (no \"=\" found)".to_owned(),
        }
    );
    let mut said = Vec::new();
    let status = report_fatal_error(
        &invalid_argument("--at <spec>", "x", "is no anchor"),
        &mut |line| said.push(line.to_owned()),
    );
    assert_eq!(status, EXIT_USAGE);
    assert_eq!(
        said,
        ["error: option '--at <spec>' argument 'x' is invalid. is no anchor"]
    );
    assert_eq!(
        parse_value("--lead <duration>", "soon", parse_duration_literal).unwrap_err(),
        invalid_argument(
            "--lead <duration>",
            "soon",
            "\"soon\" is not a valid duration. Expected a count followed by ms, s, m, h, d, or w."
        )
    );

    let list_map = parse_bool_pair_list("history=true,history=false,knowledge=1").unwrap();
    assert_eq!(list_map.get("history"), Some(&false));
    assert_eq!(list_map.get("knowledge"), Some(&true));
    assert!(parse_bool_pair_list("").unwrap().is_empty());
    assert!(parse_bool_pair_list("history=yes").is_err());

    let toggle = |values: &[&str]| {
        let values: Vec<String> = values.iter().map(|&value| value.to_owned()).collect();
        collect_bool_pairs("--category <category=bool>", &values)
    };
    assert_eq!(
        toggle(&["history=true,knowledge=false"]).unwrap_err(),
        invalid_argument(
            "--category <category=bool>",
            "history=true,knowledge=false",
            "Expected \"true\", \"false\", \"1\" or \"0\", got \"true,knowledge=false\""
        )
    );
    // The order keys were first given in is the order they are written in.
    assert_eq!(
        toggle(&["settings=true", "history=false", "settings=0"]).unwrap(),
        [
            ("settings".to_owned(), false),
            ("history".to_owned(), false)
        ]
    );
    let sp = collect_string_pairs(&["A=1".to_owned(), "B=x=y".to_owned()]).unwrap();
    assert_eq!(sp.get("B").map(String::as_str), Some("x=y"));

    // anchors
    let anchors = collect_anchors(&["weekdays@08:30/Europe/London".to_owned()]).unwrap();
    assert_eq!(
        anchor_to_json(&anchors[0]),
        json!({
            "days": ["mon", "tue", "wed", "thu", "fri"],
            "time": "08:30",
            "timeZone": "Europe/London",
        })
    );
    assert!(collect_anchors(&["daily@24:00".to_owned()]).is_err());

    // tool logins (all 6 surfaces) & grant features (all 4 features)
    assert_eq!(TOOL_SURFACES.len(), 6);
    assert_eq!(GRANT_FEATURES.len(), 4);
    let tl_items: Vec<String> = TOOL_SURFACES
        .iter()
        .map(|s| format!("{s}=personal"))
        .collect();
    assert_eq!(collect_tool_login_assignments(&tl_items).unwrap().len(), 6);
    assert!(collect_tool_login_assignments(&["unknown=personal".to_owned()]).is_err());
    let sf_items: Vec<String> = TOOL_SURFACES.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(collect_tool_login_surfaces(&sf_items).unwrap().len(), 6);
    assert!(collect_tool_login_surfaces(&["nope".to_owned()]).is_err());

    let gf_items: Vec<String> = GRANT_FEATURES.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(collect_grant_features(&gf_items).unwrap().len(), 4);
    assert!(collect_grant_features(&["billing".to_owned()]).is_err());

    // session ids, percent, durations
    assert_eq!(
        collect_session_ids(&["cse_01Abc-XYZ".to_owned()]).unwrap(),
        vec!["cse_01Abc-XYZ"]
    );
    assert!(collect_session_ids(&["bad/id".to_owned()]).is_err());
    assert!(collect_session_ids(&[String::new()]).is_err());

    assert_eq!(parse_utilisation_percent("1"), Ok(1));
    assert_eq!(parse_utilisation_percent(" 85 "), Ok(85));
    assert_eq!(parse_utilisation_percent("100"), Ok(100));
    for bad_pct in ["", "0", "101", "50.5", "half"] {
        assert!(parse_utilisation_percent(bad_pct).is_err());
    }

    assert_eq!(parse_duration_literal("5s").unwrap(), "5s");
    assert_eq!(parse_duration_option("2h").unwrap(), 7_200_000.0);
    assert!(parse_duration_literal("soon").is_err());

    // credential sources + secret-free errors
    assert_eq!(
        parse_credential_source("env:MY_API_KEY").unwrap(),
        json!({ "env": "MY_API_KEY" })
    );
    assert_eq!(
        parse_credential_source("file:~/.config/tok").unwrap(),
        json!({ "file": "~/.config/tok" })
    );
    assert_eq!(
        parse_credential_source("command:security find-generic-password -w").unwrap(),
        json!({ "command": ["security", "find-generic-password", "-w"] })
    );
    assert_eq!(
        parse_credential_source("op:op://vault/item/tok").unwrap(),
        json!({ "op": "op://vault/item/tok" })
    );
    assert_eq!(
        parse_credential_source("keychain:my-svc").unwrap(),
        json!({ "keychain": { "service": "my-svc" } })
    );
    assert_eq!(
        parse_credential_source("keychain:my-svc:acct").unwrap(),
        json!({ "keychain": { "service": "my-svc", "account": "acct" } })
    );
    assert_eq!(
        parse_credential_source("literal:placeholder").unwrap(),
        json!({ "literal": "placeholder" })
    );
    assert!(
        collect_credential_sources(&[
            "env:PRIMARY".to_owned(),
            r#"{"op":"op://vault/item/tok","timeoutMs":5000}"#.to_owned(),
        ])
        .is_ok()
    );

    let secret = concat!("sk-", "ant-oat01-SUPER_SECRET_RAW_PASTE");
    let no_kind_err = parse_credential_source(secret).unwrap_err();
    assert_eq!(no_kind_err.exit_code(), EXIT_USAGE);
    assert!(no_kind_err.to_string().contains(CREDENTIAL_SOURCE_SYNTAX));
    assert!(!no_kind_err.to_string().contains("SUPER_SECRET_RAW_PASTE"));
    assert!(!no_kind_err.to_string().contains("sk-ant-oat01"));

    let bad_kind_err = parse_credential_source("bearer:SUPER_SECRET_VALUE").unwrap_err();
    assert!(!bad_kind_err.to_string().contains("SUPER_SECRET_VALUE"));

    // cache_change
    let cached = cache_change(
        &CredentialCacheOpts {
            ttl: Some("12h".to_owned()),
            store: Some("file".to_owned()),
            enabled: None,
        },
        None,
    )
    .unwrap();
    match cached {
        CacheMergeOutcome::Set(cfg) => {
            assert_eq!(cfg.ttl.as_deref(), Some("12h"));
            assert_eq!(cfg.store, Some(CredentialCacheStore::File));
        }
        other => panic!("expected Set, got {other:?}"),
    }
    assert!(
        cache_change(
            &CredentialCacheOpts {
                ttl: Some("bogus".to_owned()),
                store: None,
                enabled: None,
            },
            None,
        )
        .is_err()
    );
}

#[test]
fn profile_e2e_lifecycle() {
    let ws = TempWorkspace::new("profile");

    let created = ws.run_json(&[
        "profile",
        "add",
        "base",
        "--description",
        "Base rules",
        "--json",
    ]);
    assert_eq!(created["action"], "created");
    assert_eq!(created["kind"], "profile");
    assert_eq!(created["name"], "base");

    let derived = ws.run_json(&["profile", "add", "work", "--extends", "base", "--json"]);
    assert_eq!(derived["value"]["extends"], json!(["base"]));

    // Non-interactive `profile set` without options refuses with EXIT_USAGE.
    let no_opts_err = ws.run_err(&["profile", "set", "work", "--json"]);
    assert_eq!(no_opts_err.exit_code(), EXIT_USAGE);

    let updated = ws.run_json(&[
        "profile",
        "set",
        "work",
        "--category",
        "history=false",
        "--entry",
        "knowledge/skills/commit=true",
        "--launch-skip-permissions",
        "--launch-headroom",
        "--launch-track-usage",
        "--launch-delay",
        "5s",
        "--launch-pause",
        "--launch-explain",
        "--launch-proxy-bypass",
        "localhost",
        "--launch-proxy-bypass",
        ".corp.example",
        "--statusline",
        "git.enabled=true",
        "--statusline",
        "git.showDirty=false",
        "--json",
    ]);
    assert_eq!(updated["action"], "updated");
    assert_eq!(updated["value"]["categories"]["history"], json!(false));
    assert_eq!(
        updated["value"]["entries"]["knowledge/skills/commit"],
        json!(true)
    );
    assert_eq!(updated["value"]["launch"]["headroom"], json!(true));
    assert_eq!(updated["value"]["launch"]["delay"], json!("5s"));
    assert_eq!(
        updated["value"]["launch"]["proxyBypass"],
        json!(["localhost", ".corp.example"])
    );
    assert_eq!(
        updated["value"]["launch"]["statusline"]["git"]["enabled"],
        json!(true)
    );

    // Unset and clear fields cleanly.
    let cleared = ws.run_json(&[
        "profile",
        "set",
        "work",
        "--unset-statusline",
        "git.showDirty",
        "--no-launch-delay",
        "--no-launch-proxy-bypass",
        "--no-extends",
        "--json",
    ]);
    assert!(cleared["value"]["launch"].get("delay").is_none());
    assert!(cleared["value"]["launch"].get("proxyBypass").is_none());
    assert!(cleared["value"].get("extends").is_none());
    assert!(
        cleared["value"]["launch"]["statusline"]["git"]
            .get("showDirty")
            .is_none()
    );

    // Default profile selection and show/list.
    let used = ws.run_json(&["profile", "use", "work", "--json"]);
    assert_eq!(used["action"], "selected");

    let listed = ws.run_json(&["profile", "list", "--json"]);
    let arr = listed.as_array().expect("list array");
    assert_eq!(arr.len(), 2);
    assert!(
        arr.iter()
            .any(|p| p["name"] == "work" && p["globalDefault"] == true)
    );

    let (list_txt, _) = ws.run(&["profile", "list"]);
    assert!(list_txt.contains("* work"));
    assert!(list_txt.contains("  base"));

    let (show_txt, _) = ws.run(&["profile", "show", "work"]);
    assert!(show_txt.contains("Configuration profile: work (global default)"));

    // Non-interactive remove without --yes fails with MissingInput (EXIT_USAGE).
    let rem_err = ws.run_err(&["profile", "remove", "base"]);
    assert_eq!(rem_err.exit_code(), EXIT_USAGE);
    assert!(matches!(rem_err, CliError::MissingInput { .. }));

    // Interactive "keep" cancels with EXIT_FAILURE.
    let cancel_err = match ws.run_with(
        &["profile", "remove", "base"],
        true,
        vec![ScriptedAnswer::Select(PromptOutcome::Value(
            "keep".to_owned(),
        ))],
    ) {
        Err((err, _)) => err,
        Ok(_) => panic!("expected interactive keep to cancel"),
    };
    assert_eq!(cancel_err.exit_code(), EXIT_FAILURE);
    assert_eq!(cancel_err, CliError::PromptCancelled);

    // Removal with --yes succeeds.
    let removed = ws.run_json(&["profile", "remove", "base", "--yes", "--json"]);
    assert_eq!(removed["action"], "removed");
    assert_eq!(
        ws.run_json(&["profile", "list", "--json"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn rule_and_route_e2e_lifecycle() {
    let ws = TempWorkspace::new("rule-route");
    ws.run(&["profile", "add", "client", "--json"]);
    ws.run(&["identity", "add", "work", "--json"]);
    ws.run(&["pool", "add", "main-pool", "--identity", "work", "--json"]);

    // rule add (profile + identity), list, show, set, refuse empty rule, remove.
    let added = ws.run_json(&[
        "rule",
        "add",
        "~/work/acme",
        "--config-profile",
        "client",
        "--identity",
        "work",
        "--json",
    ]);
    assert_eq!(added["action"], "created");
    assert_eq!(added["value"]["configProfile"], "client");
    assert_eq!(added["value"]["identity"], "work");

    let added_pool_rule = ws.run_json(&[
        "rule",
        "add",
        "~/pool-dir",
        "--identity",
        "pool:main-pool",
        "--json",
    ]);
    assert_eq!(added_pool_rule["value"]["identity"], "pool:main-pool");

    assert_eq!(
        ws.run_json(&["rule", "list", "--json"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        ws.run_json(&["rule", "show", "~/work/acme", "--json"])["identity"],
        "work"
    );

    let updated = ws.run_json(&[
        "rule",
        "set",
        "~/work/acme",
        "--no-config-profile",
        "--json",
    ]);
    assert!(updated["value"].get("configProfile").is_none());
    assert_eq!(updated["value"]["identity"], "work");

    // Refuses clearing the sole remaining target.
    let empty_err = ws.run_err(&["rule", "set", "~/work/acme", "--no-identity"]);
    assert_eq!(empty_err.exit_code(), EXIT_FAILURE);

    let removed = ws.run_json(&["rule", "remove", "~/work/acme", "--yes", "--json"]);
    assert_eq!(removed["action"], "removed");

    // route set, conflicting scopes, unknown target refusal, list, remove.
    let r_global = ws.run_json(&[
        "route",
        "set",
        "opus",
        "anthropic/claude-opus-4-5",
        "--json",
    ]);
    assert_eq!(r_global["value"]["scope"], "global");

    let r_id = ws.run_json(&[
        "route",
        "set",
        "sonnet",
        "auto/main-pool/haiku",
        "--identity",
        "work",
        "--json",
    ]);
    assert_eq!(r_id["value"]["scope"], "identity:work");

    let r_sess = ws.run_json(&[
        "route",
        "set",
        "haiku",
        "acct:work/claude-haiku-4-5",
        "--session",
        "cse_01ABC",
        "--json",
    ]);
    assert_eq!(r_sess["value"]["scope"], "session:cse_01ABC");

    let conflict_err = ws.run_err(&[
        "route",
        "set",
        "opus",
        "sonnet",
        "--identity",
        "work",
        "--provider",
        "anthropic",
    ]);
    assert_eq!(conflict_err.exit_code(), EXIT_USAGE);

    let bad_target_err = ws.run_err(&["route", "set", "opus", "nonexistent/model"]);
    assert_eq!(bad_target_err.exit_code(), EXIT_USAGE);

    let overrides = ws.run_json(&["route", "list", "--json"]);
    assert_eq!(
        overrides,
        json!([
            {"scope": "session:cse_01ABC", "model": "haiku", "target": "acct:work/claude-haiku-4-5"},
            {"scope": "identity:work", "model": "sonnet", "target": "auto/main-pool/haiku"},
            {"scope": "global", "model": "opus", "target": "anthropic/claude-opus-4-5"},
        ])
    );

    let (route_txt, _) = ws.run(&["route", "list"]);
    assert_eq!(
        route_txt,
        "session:cse_01ABC  haiku -> acct:work/claude-haiku-4-5\nidentity:work  sonnet -> auto/main-pool/haiku\nglobal  opus -> anthropic/claude-opus-4-5\n"
    );

    let rem_route = ws.run_json(&[
        "route",
        "remove",
        "sonnet",
        "--identity",
        "work",
        "--yes",
        "--json",
    ]);
    assert_eq!(rem_route["action"], "removed");
}

#[test]
fn pool_e2e_lifecycle_and_pick_report_schema() {
    let ws = TempWorkspace::new("pool");
    ws.run(&["identity", "add", "alpha", "--json"]);
    ws.run(&["identity", "add", "beta", "--json"]);

    let added = ws.run_json(&[
        "pool",
        "add",
        "team",
        "--identity",
        "alpha",
        "--identity",
        "beta",
        "--preference",
        "listed",
        "--resume-on-limit",
        "--compact-before-limit",
        "--compact-at-utilisation",
        "80",
        "--json",
    ]);
    assert_eq!(added["action"], "created");
    assert_eq!(added["kind"], "pool");
    assert_eq!(added["value"]["compactAtUtilisation"], 80);

    let updated = ws.run_json(&[
        "pool",
        "set",
        "team",
        "--preference",
        "score",
        "--no-compact-at-utilisation",
        "--json",
    ]);
    assert_eq!(updated["value"]["preference"], "score");
    assert!(updated["value"].get("compactAtUtilisation").is_none());

    let used = ws.run_json(&["pool", "use", "team", "--json"]);
    assert_eq!(used["action"], "selected");

    let list = ws.run_json(&["pool", "list", "--json"]);
    assert_eq!(list[0]["name"], "team");
    assert_eq!(list[0]["active"], true);

    let (list_txt, _) = ws.run(&["pool", "list"]);
    assert!(list_txt.contains("* team: alpha, beta"));

    let pick = ws.run_json(&["pool", "pick", "team", "--json"]);
    assert_eq!(pick["pool"], "team");
    assert_eq!(pick["directory"], ws.cwd.to_string_lossy().as_ref());
    assert_eq!(pick["pick"], "alpha");
    assert_eq!(pick["missing"], json!([]));
    let candidates = pick["candidates"].as_array().expect("candidates array");
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["identity"], "alpha");
    assert_eq!(candidates[0]["feasible"], true);
    assert!(candidates[0]["plan"]["kind"].is_string());
    assert!(candidates[0]["reasons"].is_array());

    let (pick_txt, _) = ws.run(&["pool", "pick", "team"]);
    assert!(pick_txt.contains("would run as alpha"));
    assert!(pick_txt.contains("  1. alpha ["));

    let removed = ws.run_json(&["pool", "remove", "team", "--yes", "--json"]);
    assert_eq!(removed["action"], "removed");
}

#[test]
fn identity_e2e_all_eleven_verbs_and_shortcut() {
    let ws = TempWorkspace::new("identity");
    ws.run(&["profile", "add", "dev", "--json"]);

    // 1. add
    let added = ws.run_json(&["identity", "add", "work", "--json"]);
    assert_eq!(added["action"], "created");
    assert_eq!(added["value"]["name"], "work");
    assert_eq!(added["value"]["allowAmbientCredential"], false);
    ws.run(&["identity", "add", "personal", "--json"]);
    ws.run(&["pool", "add", "work-pool", "--identity", "work", "--json"]);
    ws.run(&["rule", "add", "~/w", "--identity", "work", "--json"]);

    // 2. list & 3. show
    let list = ws.run_json(&["identity", "list", "--json"]);
    assert_eq!(list.as_array().unwrap().len(), 2);
    let shown = ws.run_json(&["identity", "show", "work", "--json"]);
    assert_eq!(shown["name"], "work");

    // 4. set (including invalid label + --no-credential beside a target + anchors + tool-login)
    let bad_lbl = ws.run_err(&["identity", "set", "work", "--label", " padded "]);
    assert_eq!(bad_lbl.exit_code(), EXIT_USAGE);

    // The credential is cleared whatever else is said of it: a target for a credential that is gone is left unread.
    let cred_cleared = ws.run_json(&[
        "identity",
        "set",
        "work",
        "--no-credential",
        "--credential-target",
        "apiKey",
        "--json",
    ]);
    assert!(cred_cleared["value"].get("credential").is_none());

    let updated = ws.run_json(&[
        "identity",
        "set",
        "work",
        "--label",
        "Work Account",
        "--default-profile",
        "dev",
        "--allow-ambient-credential",
        "--credential",
        "env:ANTHROPIC_API_KEY",
        "--credential-target",
        "apiKey",
        "--credential-cache-ttl",
        "12h",
        "--credential-cache-store",
        "file",
        "--anchor",
        "mon-fri@09:00/Europe/London",
        "--tool-login",
        "design=personal",
        "--json",
    ]);
    assert_eq!(updated["value"]["label"], "Work Account");
    assert_eq!(updated["value"]["defaultConfigProfile"], "dev");
    assert_eq!(updated["value"]["allowAmbientCredential"], true);
    assert_eq!(updated["value"]["credential"]["target"], "apiKey");
    assert_eq!(updated["value"]["anchors"][0]["time"], "09:00");
    assert!(updated["value"]["toolLogins"]["design"].is_string());

    let cleared = ws.run_json(&[
        "identity",
        "set",
        "work",
        "--no-label",
        "--no-default-profile",
        "--no-allow-ambient-credential",
        "--no-credential",
        "--no-anchor",
        "--clear-tool-login",
        "design",
        "--json",
    ]);
    assert!(cleared["value"].get("label").is_none());
    assert!(cleared["value"].get("credential").is_none());
    assert!(cleared["value"].get("anchors").is_none());
    assert!(cleared["value"].get("toolLogins").is_none());

    // 5. grant & 6. revoke
    let session_conflict = ws.run_err(&[
        "identity",
        "grant",
        "personal",
        "--to",
        "work",
        "--feature",
        "remote-control",
        "--session",
        "cse_01",
        "--all-sessions",
    ]);
    assert_eq!(session_conflict.exit_code(), EXIT_USAGE);

    let granted = ws.run_json(&[
        "identity",
        "grant",
        "personal",
        "--to",
        "work",
        "--feature",
        "artifacts",
        "--feature",
        "remote-control",
        "--session",
        "cse_01ABC",
        "--json",
    ]);
    assert_eq!(
        granted["value"]["grants"][0]["features"],
        json!(["remote-control", "artifacts"])
    );

    let revoked = ws.run_json(&[
        "identity",
        "revoke",
        "personal",
        "--to",
        "work",
        "--feature",
        "artifacts",
        "--json",
    ]);
    assert_eq!(
        revoked["value"]["grants"][0]["features"],
        json!(["remote-control"])
    );

    // 7. use + @<name> shortcut
    let used = ws.run_json(&["identity", "use", "work", "--json"]);
    assert_eq!(used["action"], "selected");

    let env = ws.env_map();
    let mut prompts = ScriptedPrompts::with_answers(Vec::new());
    let mut shortcut_ctx = CliContext {
        paths: ws.paths(),
        env,
        cwd: ws.cwd.clone(),
        home: ws.user_home.clone(),
        version: "18.0.0-test".to_owned(),
        is_interactive: false,
        prompts: &mut prompts,
        io: CliIo::buffered(),
    };
    select_identity_shortcut("personal", &mut shortcut_ctx).unwrap();
    assert_eq!(
        read_active_identity(&agent_shim::launcher::real_ports::RealConfigFs, &ws.paths()).unwrap(),
        Some("personal".to_owned())
    );
    ws.run(&["identity", "use", "work", "--json"]);

    // 8. rename (dry-run -> in-place -> --move dry-run -> --move)
    let dry_in_place = ws.run_json(&["identity", "rename", "work", "work2", "--dry-run", "--json"]);
    assert_eq!(dry_in_place["action"], "planned");
    assert_eq!(dry_in_place["value"]["dryRun"], true);

    let renamed = ws.run_json(&["identity", "rename", "work", "work2", "--json"]);
    assert_eq!(renamed["action"], "renamed");
    assert_eq!(renamed["value"]["from"], "work");
    assert_eq!(renamed["value"]["to"], "work2");

    // References in pools and rules were rewritten cleanly!
    let pool_after = ws.run_json(&["pool", "show", "work-pool", "--json"]);
    assert_eq!(pool_after["identities"], json!(["work2"]));
    assert_eq!(
        ws.run_json(&["rule", "show", "~/w", "--json"])["identity"],
        "work2"
    );

    let dry_move = ws.run_json(&[
        "identity",
        "rename",
        "personal",
        "office",
        "--move",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry_move["action"], "planned");

    let moved = ws.run_json(&[
        "identity", "rename", "personal", "office", "--move", "--json",
    ]);
    assert_eq!(moved["action"], "renamed");
    assert!(
        Path::new(&ws.paths().identities_dir)
            .join("office/identity.json")
            .exists()
    );
    assert!(
        !Path::new(&ws.paths().identities_dir)
            .join("personal")
            .exists()
    );

    // 9. resync
    let resynced = ws.run_json(&["identity", "resync", "office", "--json"]);
    assert_eq!(resynced["action"], "resynced");
    assert_eq!(resynced["value"]["id"], "office");

    // 10. resolve-conflicts (clean + seeded conflict with ScriptedPrompts)
    let (no_conflicts_out, _) = ws.run(&["identity", "resolve-conflicts", "office"]);
    assert!(
        no_conflicts_out.contains("No superseded farm data to resolve for identity \"office\".")
    );

    let prev_dir = Path::new(&ws.paths().identities_dir)
        .join(".office.previous.9999.01234567-89ab-4def-8123-456789abcdef");
    fs::create_dir_all(prev_dir.join("skills")).unwrap();
    fs::write(prev_dir.join("skills/note.md"), "old copy").unwrap();
    let office_dir = Path::new(&ws.paths().identities_dir).join("office");
    fs::create_dir_all(office_dir.join("skills")).unwrap();
    fs::write(office_dir.join("skills/note.md"), "new copy").unwrap();

    let (resolved_io, handled) = match ws.run_with(
        &["identity", "resolve-conflicts", "office"],
        true,
        vec![ScriptedAnswer::Select(PromptOutcome::Value(
            "keep-old".to_owned(),
        ))],
    ) {
        Ok(res) => res,
        Err((err, _)) => panic!("resolve-conflicts failed unexpectedly: {err}"),
    };
    assert!(handled);
    assert!(resolved_io.stdout_string().contains("  skills: keep-old"));
    assert_eq!(
        fs::read_to_string(office_dir.join("skills/note.md")).unwrap(),
        "old copy"
    );

    // 11. remove + fatal reporter format check
    let mut err_line = String::new();
    let code = report_fatal_error(&CliError::Usage("bad option".to_owned()), &mut |msg| {
        err_line = msg.to_owned()
    });
    assert_eq!(code, EXIT_USAGE);
    assert_eq!(err_line, "agent-shim: bad option");

    let removed = ws.run_json(&["identity", "remove", "office", "--yes", "--json"]);
    assert_eq!(removed["action"], "removed");
    assert!(!office_dir.exists());
}

/// A machine whose process table cannot be read.
struct CannotTell;

impl SessionProbePort for CannotTell {
    fn sessions_on(&self, _: &str) -> Result<Vec<SessionProcess>, String> {
        Err("cannot tell".to_owned())
    }

    fn live_launches_on(&self, _: &str) -> Result<Vec<SessionProcess>, String> {
        Ok(Vec::new())
    }
}

/// A lock left by a process that has gone is cleared by the next command that takes it, and by no other.
#[test]
fn a_change_that_names_an_identity_is_made_under_the_names_lock() {
    /// Above the highest process id any supported system gives.
    const GONE: u32 = 2_147_483_647;
    let ws = TempWorkspace::new("names-lock");
    for name in ["work", "personal"] {
        ws.run(&["identity", "add", name]);
    }
    ws.run(&["pool", "add", "both", "--identity", "work"]);
    let lock = Path::new(&ws.paths().root).join(".identity-names.lock");
    for argv in [
        &["identity", "use", "work"][..],
        &["pool", "use", "both"],
        &[
            "identity",
            "grant",
            "work",
            "--to",
            "personal",
            "--feature",
            "connectors",
        ],
        &["identity", "revoke", "work", "--to", "personal"],
        &[
            "identity",
            "set",
            "personal",
            "--tool-login",
            "web-search=work",
        ],
        &[
            "identity",
            "set",
            "personal",
            "--clear-tool-login",
            "web-search",
        ],
    ] {
        let left = serde_json::json!({ "identity": "identity-names", "pid": GONE, "token": "gone", "acquiredAtMs": 0 });
        fs::write(&lock, left.to_string()).unwrap();
        ws.run(argv);
        assert!(!lock.exists(), "{argv:?}");
    }
}

#[test]
fn a_move_is_refused_when_what_is_running_cannot_be_told() {
    let ws = TempWorkspace::new("cannot-tell");
    ws.run(&["identity", "add", "work"]);
    let argv = ["identity", "rename", "work", "job", "--move"];
    let Err((error, _)) = ws.run_beside(&CannotTell, &argv, false, Vec::new()) else {
        panic!("the move went ahead");
    };
    assert_eq!(error, CliError::Failure("cannot tell".to_owned()));
    let identities = PathBuf::from(ws.paths().identities_dir);
    assert!(identities.join("work/identity.json").exists());
    assert!(!identities.join("job").exists());
}

#[test]
fn a_relative_rule_applies_to_the_directory_the_command_runs_in() {
    use agent_shim_core::launcher_core::identity::{
        LoadCascadeSourcesParams, load_cascade_sources,
    };
    let ws = TempWorkspace::new("relative-rule");
    ws.run(&["profile", "add", "quiet", "--description", "Quiet"]);
    ws.run(&["rule", "add", ".", "--config-profile", "quiet"]);
    let here = std::env::current_dir().expect("a working directory");
    let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &agent_shim::launcher::real_ports::RealConfigFs,
        paths: &ws.paths(),
        home: &ws.user_home.to_string_lossy(),
        cwd: &here.to_string_lossy(),
        is_time_zone: &agent_shim_host::is_time_zone,
        is_readable: &|_| true,
        base_config_profile: None,
        cli_override: None,
    })
    .expect("loads");
    assert_eq!(
        loaded.directory_selections().config_profile.as_deref(),
        Some("quiet")
    );
}
