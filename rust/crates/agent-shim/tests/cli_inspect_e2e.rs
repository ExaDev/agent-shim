//! End-to-end integration tests for Commit #28c:
//! native `completion`, `shim`, `session`, `usage`, and `account` CLI handlers
//! against isolated temp roots (no real HOME, `~/.agent-shim`, PATH, or network).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim::cli::completion::handle_completion;
use agent_shim::cli::dispatch_config_command;
use agent_shim::cli::error::{CliError, EXIT_FAILURE, EXIT_USAGE};
use agent_shim::cli::format::{CliContext, CliIo};
use agent_shim::cli::session::handle_session;
use agent_shim::cli::shim::{RealShimFs, ShimCommandPorts, handle_shim_with_ports};
use agent_shim::cli::usage::{
    UsageCommandPorts, format_money, handle_account_with_ports, handle_usage_with_ports,
};
use agent_shim::launcher::real_ports::find_executable_in_dir;
use agent_shim::parse::{Outcome, parse};
use agent_shim_core::check_report::{CommandRunPort, CommandRunResult};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::require_identity_id;
use agent_shim_core::usage::USAGE_SCHEMA_VERSION;
use agent_shim_host::tty_prompts::ScriptedPrompts;
use serde_json::{Value, json};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

static SEQ: AtomicU64 = AtomicU64::new(1);

const NOW_MS: f64 = 1_768_500_000_000.0;
const HOUR_MS: f64 = 3_600_000.0;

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
            "agent-shim-cli-28c-{label}-{}-{id}",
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

    fn parse_argv(&self, argv: &[&str]) -> agent_shim::parse::Parsed {
        let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        let env = self.env_map();
        match parse(&args, "18.0.0-test", &|k| env.get(k).cloned()) {
            Outcome::Command(p) => p,
            Outcome::Stopped { stderr, .. } => {
                panic!("unexpected parse stop on {argv:?}: {stderr}");
            }
        }
    }

    fn run_dispatch(&self, argv: &[&str]) -> Result<(CliIo, bool), CliError> {
        let parsed = self.parse_argv(argv);
        let env = self.env_map();
        let mut prompts = ScriptedPrompts::with_answers(Vec::new());
        let io = CliIo::buffered();
        let mut ctx = CliContext {
            paths: self.paths(),
            env,
            cwd: self.cwd.clone(),
            home: self.user_home.clone(),
            version: "18.0.0-test".to_owned(),
            is_interactive: false,
            prompts: &mut prompts,
            io,
        };
        let handled = dispatch_config_command(&parsed, &mut ctx)?;
        Ok((ctx.io, handled))
    }

    fn run(&self, argv: &[&str]) -> (String, String) {
        let (io, handled) = self
            .run_dispatch(argv)
            .unwrap_or_else(|e| panic!("command {argv:?} failed unexpectedly: {e}"));
        assert!(handled, "expected {argv:?} to be dispatched");
        (io.stdout_string(), io.stderr_string())
    }

    fn run_json(&self, argv: &[&str]) -> Value {
        let (stdout, _stderr) = self.run(argv);
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("invalid JSON stdout for {argv:?}: {e}\n{stdout}"))
    }

    fn with_ctx<F, R>(&self, argv: &[&str], f: F) -> Result<(CliIo, R), CliError>
    where
        F: FnOnce(&agent_shim::parse::Parsed, &mut CliContext<'_>) -> Result<R, CliError>,
    {
        let parsed = self.parse_argv(argv);
        let env = self.env_map();
        let mut prompts = ScriptedPrompts::with_answers(Vec::new());
        let io = CliIo::buffered();
        let mut ctx = CliContext {
            paths: self.paths(),
            env,
            cwd: self.cwd.clone(),
            home: self.user_home.clone(),
            version: "18.0.0-test".to_owned(),
            is_interactive: false,
            prompts: &mut prompts,
            io,
        };
        let res = f(&parsed, &mut ctx)?;
        Ok((ctx.io, res))
    }

    fn with_ctx_err<F, R>(&self, argv: &[&str], f: F) -> CliError
    where
        F: FnOnce(&agent_shim::parse::Parsed, &mut CliContext<'_>) -> Result<R, CliError>,
    {
        match self.with_ctx(argv, f) {
            Err(err) => err,
            Ok(_) => panic!("expected command {argv:?} to fail"),
        }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct StubRunPort {
    status: Option<i32>,
}

impl CommandRunPort for StubRunPort {
    fn run(&self, _program: &str, _args: &[&str]) -> CommandRunResult {
        CommandRunResult {
            status: self.status,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

fn identity_dir(ws: &TempWorkspace, name: &str) -> PathBuf {
    let fs = agent_shim::launcher::real_ports::RealConfigFs;
    let id = require_identity_id(&fs, &ws.paths(), name).expect("identity id");
    PathBuf::from(ws.paths().identities_dir).join(id)
}

fn make_executable(path: &Path, body: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir bin");
    }
    fs::write(path, body).expect("write bin");
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod");
    }
}

#[test]
fn completion_e2e_bash_zsh_fish_and_invalid_shell() {
    let ws = TempWorkspace::new("completion");

    let (bash_out, bash_err) = ws.run(&["completion", "bash"]);
    assert!(bash_err.is_empty());
    assert!(bash_out.starts_with(
        "# agent-shim bash completion. Load with: source <(agent-shim completion bash)\n"
    ));
    assert!(bash_out.contains("'root:completion') node='root/completion' ;;"));
    assert!(bash_out.contains("'root/run') candidates='--identity --config-profile"));
    assert!(bash_out.contains("complete -o default -F _agent_shim agent-shim claude-use"));
    assert!(!bash_out.contains("__headroom-supervisor"));
    assert!(!bash_out.contains("__open-window"));
    assert!(!bash_out.contains("__identity-lock-v1"));

    let (zsh_out, _) = ws.run(&["completion", "zsh"]);
    assert!(zsh_out.starts_with("#compdef agent-shim claude-use\n"));
    assert!(zsh_out.contains("'root/identity') candidates=("));
    assert!(zsh_out.contains("\\:"));
    assert!(zsh_out.contains("'\\''"));
    assert!(zsh_out.contains("compdef _agent_shim agent-shim claude-use"));
    assert!(!zsh_out.contains("__headroom-supervisor"));

    let (fish_out, _) = ws.run(&["completion", "fish"]);
    assert!(fish_out.starts_with(
        "# agent-shim fish completion. Load with: agent-shim completion fish | source\n"
    ));
    assert!(fish_out.contains("complete -c agent-shim -f"));
    assert!(
        fish_out.contains(
            "complete -c agent-shim -n 'test (__agent_shim_node) = root/run' -l 'identity' -d 'agent-shim launch flag'"
        )
    );
    assert!(fish_out.contains("complete -c claude-use -n 'test (__agent_shim_node) = root'"));
    assert!(!fish_out.contains("__headroom-supervisor"));

    let err = ws.with_ctx_err(&["completion", "pwsh"], handle_completion);
    assert_eq!(err.exit_code(), EXIT_USAGE);
    assert_eq!(
        err.to_string(),
        "Unsupported shell \"pwsh\". Supported shells: bash, zsh, fish."
    );
}

#[test]
fn shim_e2e_enable_disable_shadow_and_foreign_guard() {
    let ws = TempWorkspace::new("shim");
    let bin_dir = ws.root.join("own-bin");
    let earlier_dir = ws.root.join("earlier-bin");
    let own_exec = bin_dir.join("agent-shim");
    make_executable(&own_exec, b"#!/bin/sh\necho fake-rust-v1\n");

    let path_env = bin_dir.to_string_lossy().into_owned();
    let own_exec_str = own_exec.to_string_lossy().into_owned();

    // 1. Enable on PATH -> Installed (hardlink), empty stderr
    let mut env1 = ws.env_map();
    env1.insert("PATH".to_owned(), path_env);
    let find1 = |d: &Path, n: &str| find_executable_in_dir(d, n, &env1);
    let ports1 = ShimCommandPorts {
        fs: &RealShimFs,
        is_windows: false,
        own_executable_path: own_exec_str.clone(),
        content_source_path: own_exec_str.clone(),
        env: env1.clone(),
        find_executable_in_dir: &find1,
        now_ms: NOW_MS,
    };
    let (io1, ()) = ws
        .with_ctx(&["shim", "enable"], |p, c| {
            handle_shim_with_ports(p, c, &ports1)
        })
        .expect("enable");
    assert_eq!(
        io1.stdout_string(),
        format!(
            "Installed `claude` at {} (hardlink).\n",
            bin_dir.join("claude").display()
        )
    );
    assert!(io1.stderr_string().is_empty());
    assert!(Path::new(&ws.paths().claude_shim_file).exists());

    // 2. Re-enable idempotently while shadowed by an earlier directory on PATH
    let shadow_claude = earlier_dir.join("claude");
    make_executable(&shadow_claude, b"#!/bin/sh\necho real-claude\n");
    let mut env2 = ws.env_map();
    env2.insert(
        "PATH".to_owned(),
        format!("{}:{}", earlier_dir.display(), bin_dir.display()),
    );
    let find2 = |d: &Path, n: &str| find_executable_in_dir(d, n, &env2);
    let ports2 = ShimCommandPorts {
        fs: &RealShimFs,
        is_windows: false,
        own_executable_path: own_exec_str.clone(),
        content_source_path: own_exec_str.clone(),
        env: env2.clone(),
        find_executable_in_dir: &find2,
        now_ms: NOW_MS + 1000.0,
    };
    let (io2, ()) = ws
        .with_ctx(&["shim", "enable"], |p, c| {
            handle_shim_with_ports(p, c, &ports2)
        })
        .expect("reenable shadowed");
    assert!(io2.stdout_string().starts_with("Reinstalled `claude` at "));
    assert!(
        io2.stderr_string().contains(&format!(
            "warning: 'claude' on PATH currently resolves to {}, not {}.",
            shadow_claude.display(),
            bin_dir.join("claude").display()
        )),
        "stderr was: {}",
        io2.stderr_string()
    );

    // 3. Relative --dir resolved against ctx.cwd + not-on-PATH warning (empty PATH)
    let mut env3 = ws.env_map();
    env3.insert("PATH".to_owned(), String::new());
    let find3 = |d: &Path, n: &str| find_executable_in_dir(d, n, &env3);
    let ports3 = ShimCommandPorts {
        fs: &RealShimFs,
        is_windows: false,
        own_executable_path: own_exec_str.clone(),
        content_source_path: own_exec_str,
        env: env3.clone(),
        find_executable_in_dir: &find3,
        now_ms: NOW_MS + 2000.0,
    };
    let (io3, ()) = ws
        .with_ctx(&["shim", "enable", "--dir", "rel-bin"], |p, c| {
            handle_shim_with_ports(p, c, &ports3)
        })
        .expect("enable rel-bin");
    let rel_target = ws.cwd.join("rel-bin").join("claude");
    assert_eq!(
        io3.stdout_string(),
        format!(
            "Installed `claude` at {} (hardlink).\n",
            rel_target.display()
        )
    );
    assert!(io3.stderr_string().contains("is not on PATH"));
    assert!(rel_target.exists());

    // 4. Foreign entry guard refused without --force, overwritten with --force
    let foreign_dir = ws.root.join("foreign-bin");
    let foreign_target = foreign_dir.join("claude");
    make_executable(&foreign_target, b"#!/bin/sh\necho foreign\n");
    let foreign_str = foreign_dir.to_string_lossy().into_owned();

    let err_foreign = ws.with_ctx_err(&["shim", "enable", "--dir", &foreign_str], |p, c| {
        handle_shim_with_ports(p, c, &ports1)
    });
    assert_eq!(err_foreign.exit_code(), EXIT_FAILURE);
    assert!(err_foreign.to_string().contains("--force"));
    assert_eq!(
        fs::read(&foreign_target).expect("read foreign"),
        b"#!/bin/sh\necho foreign\n"
    );

    let (io4, ()) = ws
        .with_ctx(
            &["shim", "enable", "--dir", &foreign_str, "--force"],
            |p, c| handle_shim_with_ports(p, c, &ports1),
        )
        .expect("force enable");
    assert!(io4.stdout_string().starts_with("Reinstalled `claude` at "));
    assert_eq!(
        fs::read(&foreign_target).expect("read overwritten"),
        b"#!/bin/sh\necho fake-rust-v1\n"
    );

    // 5. Disable removes target + marker, repeated disable becomes no-op
    let (io5, ()) = ws
        .with_ctx(&["shim", "disable"], |p, c| {
            handle_shim_with_ports(p, c, &ports1)
        })
        .expect("disable");
    assert_eq!(
        io5.stdout_string(),
        format!("Removed `claude` at {}.\n", foreign_target.display())
    );
    assert!(!foreign_target.exists());
    assert!(!Path::new(&ws.paths().claude_shim_file).exists());

    let (io6, ()) = ws
        .with_ctx(&["shim", "disable"], |p, c| {
            handle_shim_with_ports(p, c, &ports1)
        })
        .expect("disable fallback hardlink");
    assert_eq!(
        io6.stdout_string(),
        format!(
            "Removed `claude` at {}.\n",
            bin_dir.join("claude").display()
        )
    );
    assert!(!bin_dir.join("claude").exists());

    let (io7, ()) = ws
        .with_ctx(&["shim", "disable"], |p, c| {
            handle_shim_with_ports(p, c, &ports1)
        })
        .expect("disable noop");
    assert!(
        io7.stdout_string()
            .contains("No `claude` command enabled at ")
    );
}

#[test]
fn session_e2e_list_and_show_with_shared_store() {
    let ws = TempWorkspace::new("session");
    ws.run(&["identity", "add", "personal"]);
    ws.run(&["identity", "add", "work"]);
    ws.run(&["identity", "add", "solo"]);

    let work_dir = identity_dir(&ws, "work");
    #[cfg(unix)]
    let personal_dir = identity_dir(&ws, "personal");
    let work_proj = work_dir.join("projects").join("-repo");

    // Rich session s1 with teammate node, invalid meta problem, workflow run, and task
    let s1 = "aaaa1111";
    let s1_dir = work_proj.join(s1);
    fs::create_dir_all(s1_dir.join("subagents")).expect("mkdir subagents");
    fs::create_dir_all(s1_dir.join("workflows")).expect("mkdir workflows");
    fs::create_dir_all(work_dir.join("tasks").join(s1)).expect("mkdir tasks");
    fs::write(work_proj.join(format!("{s1}.jsonl")), "{}\n").expect("write transcript");
    fs::write(
        s1_dir.join("subagents").join("agent-a1.meta.json"),
        json!({
            "agentType": "Plan",
            "name": "scout",
            "model": "claude-opus",
            "spawnDepth": 1,
            "requestShape": "background",
            "teamName": "alpha",
            "stoppedByUser": true,
            "description": "find things",
            "workflowPhase": "plan"
        })
        .to_string(),
    )
    .expect("write meta");
    fs::write(s1_dir.join("subagents").join("agent-bad.meta.json"), "{").expect("write bad meta");
    fs::write(
        s1_dir.join("workflows").join("wf_r1.json"),
        json!({
            "runId": "wf_r1",
            "workflowName": "deploy",
            "status": "running",
            "startTime": NOW_MS,
            "phases": [{ "title": "Plan" }, { "title": "Do" }],
            "summary": "almost"
        })
        .to_string(),
    )
    .expect("write workflow");
    fs::write(
        work_dir.join("tasks").join(s1).join("1.json"),
        json!({
            "id": "1",
            "subject": "ship it",
            "status": "in_progress",
            "owner": "scout"
        })
        .to_string(),
    )
    .expect("write task");

    // Empty session hidden unless --all
    fs::write(work_proj.join("aaaa9999.jsonl"), "{}\n").expect("write empty");

    // Superseded session s2
    let s2 = "bbbb2222";
    let s2_wf = work_proj
        .join(format!("{s2}.superseded-1"))
        .join("workflows");
    fs::create_dir_all(&s2_wf).expect("mkdir superseded wf");
    fs::write(
        s2_wf.join("wf_r2.json"),
        json!({ "runId": "wf_r2", "phases": [] }).to_string(),
    )
    .expect("write s2 wf");

    // Share personal/projects -> work/projects on Unix
    #[cfg(unix)]
    {
        fs::create_dir_all(&personal_dir).expect("mkdir personal");
        std::os::unix::fs::symlink(work_dir.join("projects"), personal_dir.join("projects"))
            .expect("symlink projects");
    }

    // session list (hides empty session)
    let (list_out, _) = ws.run(&["session", "list"]);
    assert!(list_out.contains("aaaa1111"));
    assert!(list_out.contains("agents=2 runs=1"));
    assert!(list_out.contains("bbbb2222"));
    assert!(list_out.contains("agents=0 runs=1 superseded"));
    assert!(!list_out.contains("aaaa9999"));
    #[cfg(unix)]
    assert!(list_out.contains("personal +1  "), "got: {list_out}");

    // session list --all includes empty session
    let (all_out, _) = ws.run(&["session", "list", "--all"]);
    assert!(all_out.contains("aaaa9999"));

    // session list --identity solo -> empty placeholder
    let (solo_out, _) = ws.run(&["session", "list", "--identity", "solo"]);
    assert_eq!(solo_out, "no sessions with agents or workflow runs found\n");

    // session list --identity missing -> error exit 1
    let bad_id_err = ws.with_ctx_err(&["session", "list", "--identity", "ghost"], handle_session);
    assert_eq!(bad_id_err.exit_code(), EXIT_FAILURE);

    // session list --json
    let list_json = ws.run_json(&["session", "list", "--json"]);
    assert_eq!(list_json.as_array().expect("arr").len(), 2);

    // session show with prefix match + exact ordering & format
    let (show_out, _) = ws.run(&["session", "show", "aaaa1111"]);
    let show_lines: Vec<&str> = show_out.lines().collect();
    #[cfg(unix)]
    assert_eq!(
        show_lines[0],
        "session aaaa1111  identities personal,work  project -repo"
    );
    assert!(
        show_lines
            .contains(&"  - [teammate] Plan a1  find things  (background, plan, alpha, stopped)")
    );
    assert!(show_lines.contains(&"  wf_r1  deploy  running  phases: Plan > Do"));

    // Selecting --identity work uses work/tasks/aaaa1111 and places workflow runs before tasks
    let (work_show_out, _) = ws.run(&["session", "show", "aaaa1111", "--identity", "work"]);
    let work_show_lines: Vec<&str> = work_show_out.lines().collect();
    assert_eq!(
        work_show_lines[0],
        "session aaaa1111  identities work  project -repo"
    );
    assert!(work_show_lines.contains(&"  [in_progress] 1  ship it"));
    let wf_pos = work_show_lines
        .iter()
        .position(|&l| l == "workflow runs:")
        .expect("workflow runs section");
    let tasks_pos = work_show_lines
        .iter()
        .position(|&l| l == "tasks:")
        .expect("tasks section");
    let prob_pos = work_show_lines
        .iter()
        .position(|&l| l == "problems:")
        .expect("problems section");
    assert!(wf_pos < tasks_pos && tasks_pos < prob_pos);

    // session show superseded dash placeholders
    let (s2_out, _) = ws.run(&["session", "show", "bbbb"]);
    assert!(s2_out.contains("session bbbb2222 (superseded)"));
    assert!(s2_out.contains("agents: none"));
    assert!(s2_out.contains("  wf_r2  -  -  phases: -"));

    // session show --json
    let show_json = ws.run_json(&["session", "show", "aaaa1111", "--json"]);
    assert_eq!(show_json["sessionId"], "aaaa1111");
    assert_eq!(show_json["agents"].as_array().expect("agents").len(), 1);
    assert_eq!(show_json["workflowRuns"].as_array().expect("runs").len(), 1);

    // Ambiguous prefix "aaaa" (matches aaaa1111 + aaaa9999) fails with EXIT_FAILURE
    let amb_err = ws.with_ctx_err(&["session", "show", "aaaa"], handle_session);
    assert_eq!(amb_err.exit_code(), EXIT_FAILURE);
    assert!(amb_err.to_string().contains("aaaa1111"));
    assert!(amb_err.to_string().contains("aaaa9999"));
}

#[allow(clippy::too_many_lines)]
#[test]
fn usage_and_account_e2e_reports_resets_money_and_signin() {
    let ws = TempWorkspace::new("usage");
    let stub_run = StubRunPort { status: Some(1) };
    let no_refresh_ports = UsageCommandPorts {
        now_ms: NOW_MS,
        run_port: &stub_run,
        refresh: None,
    };

    // 1. account show when empty -> "no identities"
    let (empty_acct_io, ()) = ws
        .with_ctx(&["account", "show"], |p, c| {
            handle_account_with_ports(p, c, &no_refresh_ports)
        })
        .expect("empty account show");
    assert_eq!(empty_acct_io.stdout_string(), "no identities\n");

    // Seed identities: personal (with .credentials.json), work (with env credential + .claude.json)
    ws.run(&["identity", "add", "personal"]);
    ws.run(&["identity", "add", "work"]);
    ws.run(&[
        "identity",
        "set",
        "work",
        "--credential",
        "env:WORK_SECRET_TOK",
    ]);
    let work_id = identity_dir(&ws, "work")
        .file_name()
        .expect("work id")
        .to_string_lossy()
        .into_owned();
    let personal_id = identity_dir(&ws, "personal")
        .file_name()
        .expect("personal id")
        .to_string_lossy()
        .into_owned();

    fs::write(
        identity_dir(&ws, "personal").join(".credentials.json"),
        "{}",
    )
    .expect("write credentials");
    fs::write(
        identity_dir(&ws, "work").join(".claude.json"),
        json!({
            "oauthAccount": {
                "emailAddress": "me@example.com",
                "organizationName": "Example Org",
                "organizationType": "claude_team",
                "billingType": "stripe_subscription",
                "seatTier": "team_standard",
                "organizationRateLimitTier": "default_claude_max_5x",
                "userRateLimitTier": "default_claude_max_20x",
                "hasExtraUsageEnabled": false
            }
        })
        .to_string(),
    )
    .expect("write .claude.json");

    // 2. account show single & all (text + JSON)
    let (acct_work_io, ()) = ws
        .with_ctx(&["account", "show", "work"], |p, c| {
            handle_account_with_ports(p, c, &no_refresh_ports)
        })
        .expect("account show work");
    let acct_work_stdout = acct_work_io.stdout_string();
    let work_lines: Vec<&str> = acct_work_stdout.lines().collect();
    assert_eq!(
        work_lines,
        vec![
            "Identity: work",
            "Sign-in: token (supplies its own credential through a credential block, so a stored login is not what a launch uses)",
            "Account: me@example.com (Example Org, claude_team)",
            "Plan: billing stripe_subscription, seat tier team_standard",
            "Rate-limit tier: organisation default_claude_max_5x, user default_claude_max_20x",
            "Extra usage: disabled",
            "Usage: nothing recorded yet",
        ]
    );

    let (acct_all_io, ()) = ws
        .with_ctx(&["account", "show"], |p, c| {
            handle_account_with_ports(p, c, &no_refresh_ports)
        })
        .expect("account show all");
    assert!(
        acct_all_io
            .stdout_string()
            .contains("Sign-in: signed in (a login is stored in .credentials.json)")
    );
    assert!(
        acct_all_io
            .stdout_string()
            .contains("Usage: nothing recorded yet\n\nIdentity: work")
    );

    let (acct_one_json_io, ()) = ws
        .with_ctx(&["account", "show", "work", "--json"], |p, c| {
            handle_account_with_ports(p, c, &no_refresh_ports)
        })
        .expect("account show work json");
    let one_json: Value =
        serde_json::from_str(&acct_one_json_io.stdout_string()).expect("work json");
    assert_eq!(one_json["identity"], "work");
    assert_eq!(one_json["signIn"]["state"], "token");

    let (acct_all_json_io, ()) = ws
        .with_ctx(&["account", "show", "--json"], |p, c| {
            handle_account_with_ports(p, c, &no_refresh_ports)
        })
        .expect("account show all json");
    let all_json: Value =
        serde_json::from_str(&acct_all_json_io.stdout_string()).expect("all json");
    assert_eq!(all_json.as_array().expect("arr").len(), 2);

    // 3. Corrupt .claude.json reports failure
    let corrupt_claude = identity_dir(&ws, "personal").join(".claude.json");
    fs::write(&corrupt_claude, "{broken").expect("corrupt claude.json");
    let corrupt_err = ws.with_ctx_err(&["account", "show", "personal"], |p, c| {
        handle_account_with_ports(p, c, &no_refresh_ports)
    });
    assert_eq!(corrupt_err.exit_code(), EXIT_FAILURE);
    assert!(corrupt_err.to_string().contains("not valid JSON"));
    fs::remove_file(&corrupt_claude).expect("cleanup corrupt claude.json");

    // 4. Empty usage log placeholder
    let (empty_usage_io, ()) = ws
        .with_ctx(&["usage"], |p, c| {
            handle_usage_with_ports(p, c, &no_refresh_ports)
        })
        .expect("empty usage");
    assert!(empty_usage_io.stdout_string().contains("no usage recorded"));

    // 5. Populate log segments (old 10h ago + recent 1h/2h ago + corrupt trailing line) and snapshots
    let paths = ws.paths();
    fs::create_dir_all(&paths.usage_log_dir).expect("mkdir usage_log_dir");
    fs::create_dir_all(&paths.usage_snapshots_dir).expect("mkdir usage_snapshots_dir");
    let recent_iso_2h = iso_of(NOW_MS - 2.0 * HOUR_MS).expect("iso 2h");
    let recent_iso_1h = iso_of(NOW_MS - HOUR_MS).expect("iso 1h");
    let stale_iso_10h = iso_of(NOW_MS - 10.0 * HOUR_MS).expect("iso 10h");
    let resets_iso = iso_of(NOW_MS + 2.0 * HOUR_MS).expect("iso reset");
    let jpy_resets_iso = iso_of(NOW_MS + HOUR_MS).expect("iso jpy reset");

    let seg_day = &recent_iso_1h[..10];
    let log_file = Path::new(&paths.usage_log_dir).join(format!("{seg_day}.31337.jsonl"));
    let log_lines = format!(
        "{}\n{}\n{}\n{}\n{{corrupt line}}\n",
        json!({
            "schemaVersion": USAGE_SCHEMA_VERSION,
            "at": stale_iso_10h,
            "identity": work_id,
            "provider": "anthropic",
            "route": "passthrough",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 200,
            "latencyMs": 10,
            "durationMs": 20,
            "outcome": "completed"
        }),
        json!({
            "schemaVersion": USAGE_SCHEMA_VERSION,
            "at": recent_iso_2h,
            "identity": work_id,
            "provider": "anthropic",
            "route": "passthrough",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 200,
            "latencyMs": 10,
            "durationMs": 20,
            "outcome": "completed",
            "model": "claude-test",
            "usage": { "inputTokens": 100, "outputTokens": 40, "cacheReadInputTokens": 7, "cacheCreationInputTokens": 3 }
        }),
        json!({
            "schemaVersion": USAGE_SCHEMA_VERSION,
            "at": recent_iso_1h,
            "identity": work_id,
            "provider": "anthropic",
            "route": "passthrough",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 429,
            "latencyMs": 10,
            "durationMs": 20,
            "outcome": "completed",
            "limit": { "kind": "quota-exhausted", "evidence": [] },
            "usage": { "inputTokens": 5 }
        }),
        json!({
            "schemaVersion": USAGE_SCHEMA_VERSION,
            "at": recent_iso_1h,
            "identity": personal_id,
            "provider": "z",
            "route": "passthrough",
            "method": "POST",
            "endpoint": "/v1/messages",
            "status": 200,
            "latencyMs": 10,
            "durationMs": 20,
            "outcome": "completed"
        }),
    );
    fs::write(&log_file, log_lines).expect("write usage log");

    fs::write(
        Path::new(&paths.usage_snapshots_dir).join(format!("{work_id}.json")),
        json!({
            "schemaVersion": USAGE_SCHEMA_VERSION,
            "identity": work_id,
            "updatedAt": recent_iso_1h,
            "providers": {
                "anthropic": {
                    "lastRequestAt": recent_iso_1h,
                    "lastStatus": 200,
                    "rateLimit": {
                        "observedAt": recent_iso_1h,
                        "headers": { "anthropic-ratelimit-unified-status": "allowed_warning" },
                        "unified": {
                            "status": "allowed_warning",
                            "fiveHour": { "utilization": 0.99, "status": "allowed_warning", "graceUtilization": 0.34, "resetsAt": resets_iso },
                            "fallbackAvailable": true,
                            "overageStatus": "rejected",
                            "overageDisabledReason": "out_of_credits",
                            "overageInUse": true,
                            "extraUsageSpend": { "usedMinor": 84_900, "limitMinor": 200_000, "currency": "USD" }
                        }
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("write work snapshot");

    fs::write(
        Path::new(&paths.usage_snapshots_dir).join(format!("{personal_id}.json")),
        json!({
            "schemaVersion": USAGE_SCHEMA_VERSION,
            "identity": personal_id,
            "updatedAt": recent_iso_1h,
            "providers": {
                "z": {
                    "lastRequestAt": recent_iso_1h,
                    "lastStatus": 200,
                    "quota": {
                        "observedAt": recent_iso_1h,
                        "source": "z.ai",
                        "level": "max",
                        "windows": [
                            { "measures": "tokens", "periodMs": 5 * 3_600_000_u64, "utilization": 0.13, "resetsAt": jpy_resets_iso },
                            { "measures": "tool-calls", "periodMs": 30 * 24 * 3_600_000_u64, "utilization": 0.01, "used": 61, "limit": 4000, "resetsAt": resets_iso },
                            { "measures": "tokens", "period": "unit 9 x 2", "utilization": 0.5 }
                        ]
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("write personal snapshot");

    // 6. Verify text report formatting (totals, grace, fallback, USD money, quota 43-space align, warning)
    let (usage_io, ()) = ws
        .with_ctx(&["usage"], |p, c| {
            handle_usage_with_ports(p, c, &no_refresh_ports)
        })
        .expect("usage text");
    let uout = usage_io.stdout_string();
    assert!(uout.starts_with(&format!(
        "usage over the retained log ({})",
        paths.usage_log_dir
    )));
    assert!(
        uout.contains(
            "work / anthropic: 3 request(s), 1 failed, 0 rate-limited, 1 quota-exhausted"
        )
    );
    assert!(uout.contains("  tokens: 105 in, 40 out, 7 cache read, 3 cache write"));
    assert!(uout.contains("  models: claude-test"));
    assert!(uout.contains("5h 99% used, in grace, 34% of the allowance used"));
    assert!(uout.contains("fallback available"));
    assert!(uout.contains("extra usage spend US$849.00 of US$2,000.00"));
    assert!(uout.contains("served on extra usage"));
    assert!(uout.contains("extra usage disabled: out_of_credits"));
    assert!(uout.contains(&format!(
        "  quota via z.ai (max), observed {recent_iso_1h}: tokens 5h 13% used, resets {jpy_resets_iso}"
    )));
    assert!(uout.contains(&format!(
        "                                             tool-calls 30d 1% used, 61 of 4000, resets {resets_iso}"
    )));
    assert!(uout.contains("tokens unit 9 x 2 50% used"));
    assert!(
        uout.contains("warning: 1 log line(s) could not be read as usage records and were skipped")
    );

    // Verify additional currency parity helper coverage directly
    assert_eq!(format_money(1_500.0, "JPY"), "JP¥1,500");
    assert_eq!(format_money(123_456.0, "EUR"), "€1,234.56");
    assert_eq!(format_money(123_456.0, "GBP"), "£1,234.56");

    // 7. --since filters out the 10h old request and prints JSON `since`
    let (since_io, ()) = ws
        .with_ctx(
            &["usage", "--since", "5h", "--identity", "work", "--json"],
            |p, c| handle_usage_with_ports(p, c, &no_refresh_ports),
        )
        .expect("usage --since --json");
    let since_json: Value = serde_json::from_str(&since_io.stdout_string()).expect("since json");
    assert!(since_json.get("since").is_some());
    assert_eq!(since_json["invalidLines"], 1);
    assert_eq!(since_json["summaries"][0]["requests"], 2);

    // An invalid --since is refused as commander refuses an option value its parser rejects: its own wording, as a usage error
    let bad_since = ws.with_ctx_err(&["usage", "--since", "soon"], |p, c| {
        handle_usage_with_ports(p, c, &no_refresh_ports)
    });
    assert_eq!(bad_since.exit_code(), EXIT_USAGE);
    assert!(
        bad_since
            .to_string()
            .starts_with("error: option '--since <duration>' argument 'soon' is invalid. "),
        "{bad_since}"
    );

    // Unknown --identity returns EXIT_FAILURE (1)
    let bad_ident = ws.with_ctx_err(&["usage", "--identity", "ghost"], |p, c| {
        handle_usage_with_ports(p, c, &no_refresh_ports)
    });
    assert_eq!(bad_ident.exit_code(), EXIT_FAILURE);

    // 8. --resets soonest first + --resets --json + --refresh warning forwarding
    let refresh_stub = |_paths: &LayoutPaths,
                        ident: Option<&str>,
                        prov: Option<&str>|
     -> Result<Vec<String>, CliError> {
        Ok(vec![format!(
            "warning: simulated refresh ({}/{})",
            ident.unwrap_or("*"),
            prov.unwrap_or("*")
        )])
    };
    let refresh_ports = UsageCommandPorts {
        now_ms: NOW_MS,
        run_port: &stub_run,
        refresh: Some(&refresh_stub),
    };
    let (resets_io, ()) = ws
        .with_ctx(&["usage", "--resets", "--refresh"], |p, c| {
            handle_usage_with_ports(p, c, &refresh_ports)
        })
        .expect("usage resets");
    assert!(
        resets_io
            .stderr_string()
            .contains("warning: simulated refresh (*/*)")
    );
    let resets_stdout = resets_io.stdout_string();
    let reset_lines: Vec<&str> = resets_stdout.lines().collect();
    assert!(reset_lines[0].starts_with("personal / z: tokens 5h"));
    assert!(
        reset_lines
            .iter()
            .any(|l| l.starts_with("work / anthropic: 5h"))
    );

    let (resets_json_io, ()) = ws
        .with_ctx(&["usage", "--resets", "--json"], |p, c| {
            handle_usage_with_ports(p, c, &no_refresh_ports)
        })
        .expect("usage resets json");
    let rjson: Value = serde_json::from_str(&resets_json_io.stdout_string()).expect("resets json");
    assert!(!rjson["resets"].as_array().expect("resets arr").is_empty());

    // 9. account show reflects updated usage snapshot for work + refresh warning
    let (acct_after_io, ()) = ws
        .with_ctx(&["account", "show", "work", "--refresh"], |p, c| {
            handle_account_with_ports(p, c, &refresh_ports)
        })
        .expect("account after usage");
    assert!(
        acct_after_io
            .stderr_string()
            .contains("warning: simulated refresh (work/*)")
    );
    assert!(
        acct_after_io
            .stdout_string()
            .contains("Usage via anthropic: last request")
    );
}
