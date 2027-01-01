//! End-to-end integration tests for Commit #28b:
//! native `provider`, `model`, `job` (+ `__open-window` / `__run-job`), and
//! `credential` (+ `__identity-lock-v1`) CLI handlers against isolated temp roots.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use agent_shim::cli::credential::{
    CredentialCommandPorts, REMOTE_LOCK_FRAME, REMOTE_REPLY_FRAME, SshResult,
    handle_credential_with_ports, handle_identity_lock_v1_with_ports,
};
use agent_shim::cli::dispatch_config_command;
use agent_shim::cli::error::{CliError, EXIT_CREDENTIAL_UNAVAILABLE, EXIT_USAGE};
use agent_shim::cli::format::{CliContext, CliIo};
use agent_shim::launcher::real_ports::{RealConfigFs, RealCredentialCachePort, RealCredentialPort};
use agent_shim::parse::{Outcome, parse};
use agent_shim_core::credentials::CredentialSource;
use agent_shim_core::credentials::cache::{
    CachedCredential, CredentialCachePort as _, CredentialCacheStore, identity_entry_after_owner,
    parse_cached_credential,
};
use agent_shim_core::launcher_core::catalogue::catalogue_cache_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{
    identity_cache_key, identity_id_of, identity_token_path,
};
use agent_shim_core::stores::providers::{add_provider, read_provider_aliases};
use agent_shim_core::usage::store::snapshot_path;
use agent_shim_host::parse_url;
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
            "agent-shim-cli-28b-{label}-{}-{id}",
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

    fn run_with(
        &self,
        argv: &[&str],
        interactive: bool,
        answers: Vec<ScriptedAnswer>,
    ) -> Result<(CliIo, bool), (CliError, CliIo)> {
        let parsed = self.parse_argv(argv);
        let env = self.env_map();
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
        match dispatch_config_command(&parsed, &mut ctx) {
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

fn spawn_catalogue_server(body: &'static str) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local_addr").port();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (port, handle)
}

#[test]
fn provider_e2e_lifecycle_all_verbs() {
    let mut ws = TempWorkspace::new("provider");
    ws.extra_env
        .insert("Z_API_SECRET".to_owned(), "super-secret-z-token".to_owned());

    let (port, srv) = spawn_catalogue_server(
        r#"{"data":[{"id":"z-opus","name":"Z Opus"},{"id":"z-sonnet","name":"Z Sonnet"},{"id":"z-beta","name":"Z Beta"}]}"#,
    );
    let base_url = format!("http://127.0.0.1:{port}");

    // 1. Add HTTP, Codex, Antigravity, and Router providers.
    let added_http = ws.run_json(&[
        "provider",
        "add",
        "z",
        "--display-name",
        "Z Provider",
        "--base-url",
        &base_url,
        "--connect-timeout",
        "3s",
        "--credential",
        "env:Z_API_SECRET",
        "--picker-model",
        "z-opus=opus",
        "--env",
        "Z_MODE=fast",
        "--catalogue-tier",
        "sonnet",
        "--catalogue-include",
        "z-*",
        "--catalogue-exclude",
        "*-beta",
        "--json",
    ]);
    assert_eq!(added_http["action"], "created");
    assert_eq!(added_http["value"]["name"], "z");
    assert_eq!(
        added_http["value"]["credential"]["sources"][0]["kind"],
        "env"
    );

    let added_codex = ws.run_json(&[
        "provider",
        "add",
        "cx",
        "--kind",
        "codex",
        "--display-name",
        "Codex",
        "--credential",
        "literal:codex",
        "--codex-login",
        "codex-cli",
        "--codex-default-model",
        "gpt-5",
        "--codex-model",
        "sonnet=gpt-5-codex",
        "--codex-effort",
        "high",
        "--json",
    ]);
    assert_eq!(added_codex["action"], "created");
    assert_eq!(added_codex["value"]["kind"], "codex");

    let added_agy = ws.run_json(&[
        "provider",
        "add",
        "agy",
        "--kind",
        "antigravity",
        "--display-name",
        "Antigravity",
        "--credential",
        "env:GEMINI_API_KEY",
        "--antigravity-mode",
        "cloud",
        "--antigravity-default-model",
        "gemini-2.5-pro",
        "--antigravity-model",
        "sonnet=gemini-2.5-flash",
        "--antigravity-effort",
        "high",
        "--no-antigravity-degrade-down-tiers",
        "--antigravity-project-id",
        "proj-1",
        "--json",
    ]);
    assert_eq!(added_agy["action"], "created");
    assert_eq!(added_agy["value"]["kind"], "antigravity");

    let added_router = add_provider(
        &RealConfigFs,
        &ws.paths(),
        "rt",
        &json!({ "kind": "router", "displayName": "Router", "sources": [] }),
        &parse_url,
        std::process::id(),
        "test-rt",
    )
    .expect("seed router provider");
    assert_eq!(added_router["kind"], "router");

    // 2. List & Show.
    let listed = ws.run_json(&["provider", "list", "--json"]);
    let arr = listed.as_array().expect("provider list array");
    assert_eq!(arr.len(), 4);
    let (list_text, _) = ws.run(&["provider", "list"]);
    assert!(list_text.contains("Z Provider"));
    assert!(!list_text.contains("super-secret-z-token"));

    let shown = ws.run_json(&["provider", "show", "z", "--json"]);
    assert_eq!(shown["displayName"], "Z Provider");

    // 3. Cached catalogue missing before refresh; then live `--refresh`; then cached read.
    let uncached_err = ws.run_err(&["provider", "models", "z"]);
    assert_eq!(uncached_err.exit_code(), EXIT_USAGE);
    assert!(uncached_err.to_string().contains("--refresh"));

    let refreshed = ws.run_json(&["provider", "models", "z", "--refresh", "--json"]);
    srv.join().expect("catalogue server join");
    assert_eq!(refreshed["listed"], json!(["z-opus", "z-sonnet"]));
    assert_eq!(refreshed["models"].as_array().map(Vec::len), Some(3));

    let cached = ws.run_json(&["provider", "models", "z", "--json"]);
    assert_eq!(cached["listed"], json!(["z-opus", "z-sonnet"]));

    // 4. Set provider fields (preserve credential cache TTL + unset env + change displayName).
    let updated = ws.run_json(&[
        "provider",
        "set",
        "z",
        "--display-name",
        "Z Updated",
        "--unset-env",
        "Z_MODE",
        "--credential-cache-ttl",
        "6h",
        "--credential-cache-store",
        "file",
        "--json",
    ]);
    assert_eq!(updated["action"], "updated");
    assert_eq!(updated["value"]["displayName"], "Z Updated");
    assert!(updated["value"].get("env").is_none());

    // Refresh again? After updating `credential.cache`, settings changed so unrefreshed `models` warns:
    let stale_err = ws.run_err(&["provider", "models", "z"]);
    assert_eq!(stale_err.exit_code(), EXIT_USAGE);

    // 5. Rename provider + verify snapshot & catalogue migration + aliases + unalias.
    ws.run(&["identity", "add", "work", "--json"]);
    let work_id = identity_id_of(&RealConfigFs, &ws.paths(), "work")
        .unwrap()
        .unwrap();
    let snap_p = snapshot_path(Path::new(&ws.paths().usage_snapshots_dir), &work_id).unwrap();
    fs::create_dir_all(snap_p.parent().unwrap()).unwrap();
    fs::write(
        &snap_p,
        json!({
            "schemaVersion": 1,
            "identity": work_id,
            "updatedAt": "2026-01-01T00:00:00.000Z",
            "providers": {
                "z": {
                    "lastRequestAt": "2026-01-01T00:00:00.000Z"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let renamed = ws.run_json(&["provider", "rename", "z", "z2", "--json"]);
    assert_eq!(renamed["action"], "renamed");
    assert_eq!(renamed["value"]["from"], "z");
    assert_eq!(renamed["value"]["to"], "z2");
    assert!(
        Path::new(&catalogue_cache_path(&ws.paths().catalogue_dir, "z2", None)).exists(),
        "renamed provider catalogue file should exist"
    );
    let snap_after: Value = serde_json::from_str(&fs::read_to_string(&snap_p).unwrap()).unwrap();
    assert!(snap_after["providers"].get("z2").is_some());
    assert!(snap_after["providers"].get("z").is_none());

    let aliases = read_provider_aliases(&RealConfigFs, &ws.paths()).unwrap();
    assert_eq!(aliases.get("z").map(String::as_str), Some("z2"));

    let unaliased = ws.run_json(&["provider", "unalias", "z", "--json"]);
    assert_eq!(unaliased["action"], "removed");
    assert!(
        read_provider_aliases(&RealConfigFs, &ws.paths())
            .unwrap()
            .is_empty()
    );

    // 6. Interactive confirmation cancel and `--yes` removal.
    let (_io, handled) = match ws.run_with(
        &["provider", "remove", "rt"],
        true,
        vec![ScriptedAnswer::Select(PromptOutcome::Value(
            "keep".to_owned(),
        ))],
    ) {
        Err((CliError::PromptCancelled, io)) => (io, true),
        Err((err, _)) => panic!("expected PromptCancelled, got {err}"),
        Ok(_) => panic!("expected PromptCancelled, got Ok"),
    };
    assert!(handled);

    for p in ["rt", "agy", "cx", "z2"] {
        let removed = ws.run_json(&["provider", "remove", p, "--yes", "--json"]);
        assert_eq!(removed["action"], "removed");
    }
    assert_eq!(ws.run_json(&["provider", "list", "--json"]), json!([]));
}

#[test]
fn a_rename_that_cannot_move_the_provider_state_fails() {
    let ws = TempWorkspace::new("rename-state");
    ws.run(&[
        "provider",
        "add",
        "z",
        "--display-name",
        "Z",
        "--base-url",
        "https://z.example",
        "--credential",
        "env:Z_TOKEN",
    ]);
    let from = catalogue_cache_path(&ws.paths().catalogue_dir, "z", None);
    fs::create_dir_all(Path::new(&from).parent().unwrap()).unwrap();
    fs::write(&from, "{}").unwrap();
    let to = catalogue_cache_path(&ws.paths().catalogue_dir, "y", None);
    fs::create_dir_all(Path::new(&to).join("keep")).unwrap();

    let renamed = ws.run_with(&["provider", "rename", "z", "y"], false, Vec::new());
    assert!(renamed.is_err(), "the catalogue left behind is reported");
}

#[test]
fn model_e2e_lifecycle_and_explain() {
    let ws = TempWorkspace::new("model");
    ws.run(&["identity", "add", "personal", "--json"]);
    ws.run(&[
        "provider",
        "add",
        "z",
        "--display-name",
        "Z",
        "--base-url",
        "https://api.example.invalid/v1",
        "--credential",
        "literal:tok",
        "--picker-model",
        "z-opus=opus",
        "--picker-model",
        "z-sonnet=sonnet",
        "--env",
        "ANTHROPIC_DEFAULT_OPUS_MODEL=z-opus",
        "--json",
    ]);

    ws.run(&[
        "provider",
        "add",
        "m",
        "--display-name",
        "M",
        "--base-url",
        "https://api-m.example.invalid/v1",
        "--credential",
        "literal:tok",
        "--picker-model",
        "m-opus=opus",
        "--json",
    ]);

    // 1. Virtual model add & set.
    let (added_out, _) = ws.run(&[
        "model",
        "add",
        "fast",
        "--mode",
        "ordered",
        "--member",
        "z/z-opus",
        "--member",
        "z/z-sonnet",
    ]);
    assert!(added_out.contains("fast"));
    assert!(added_out.contains("ordered"));

    let (updated_out, _) = ws.run(&[
        "model",
        "set",
        "fast",
        "--mode",
        "cheapest",
        "--member",
        "z/z-sonnet",
        "--member",
        "z/z-opus",
    ]);
    assert!(updated_out.contains("fast"));
    assert!(updated_out.contains("cheapest"));

    // 2. Tier & price & assertions & family.
    let (tiered_out, _) = ws.run(&["model", "tier", "opus", "--ref", "z/z-opus"]);
    assert!(tiered_out.contains("opus"));

    let (priced_out, _) = ws.run(&[
        "model", "price", "z/z-opus", "--input", "3", "--output", "15",
    ]);
    assert!(priced_out.contains("z/z-opus"));

    let (same_out, _) = ws.run(&["model", "same", "z/z-opus", "m/m-opus"]);
    assert!(same_out.contains("z/z-opus"));

    let (distinct_out, _) = ws.run(&["model", "distinct", "z/z-sonnet", "m/m-opus"]);
    assert!(distinct_out.contains("z/z-sonnet"));

    let (fam_out, _) = ws.run(&[
        "model",
        "family",
        "custom-opus",
        "--mode",
        "spread",
        "--name",
        "opus",
        "--context",
        "200000",
        "--vision",
        "--tools",
        "--no-thinking",
    ]);
    assert!(fam_out.contains("custom-opus"));

    // 3. List, Match & Explain.
    let list_json = ws.run_json(&["model", "list", "--json"]);
    assert_eq!(list_json["virtual"]["fast"]["mode"], "cheapest");
    let (list_text, _) = ws.run(&["model", "list"]);
    assert!(list_text.contains("fast"));
    assert!(list_text.contains("custom-opus"));

    let matched = ws.run_json(&["model", "match", "--json"]);
    assert!(
        matched["same"]
            .as_array()
            .is_some_and(|groups| !groups.is_empty()),
        "expected asserted same group in match: {matched}"
    );

    let explained = ws.run_json(&[
        "model",
        "explain",
        "fast",
        "--identity",
        "personal",
        "--json",
    ]);
    assert_eq!(explained["name"], "fast");
    assert_eq!(explained["mode"], "cheapest");
    let (explain_text, _) = ws.run(&["model", "explain", "fast", "--identity", "personal"]);
    assert!(explain_text.contains("fast (cheapest) chooses"));

    let explain_sel_json = ws.run_json(&["model", "explain", "auto/z/opus", "--json"]);
    let (explain_sel, _) = ws.run(&["model", "explain", "auto/z/opus"]);
    assert!(
        explain_sel.contains("auto/z/opus selects") || explain_sel_json.get("routedAs").is_some(),
        "unexpected explain output: text={explain_sel:?} json={explain_sel_json}"
    );
    let (explain_exact, _) = ws.run(&["model", "explain", "auto/z/z-opus"]);
    assert!(
        explain_exact.contains("z/z-opus"),
        "unexpected exact selector output: {explain_exact:?}"
    );

    // 4. Unassert, clear family, and remove virtual model.
    ws.run(&["model", "unassert", "z/z-opus"]);
    let (fam_cleared_out, _) = ws.run(&["model", "family", "custom-opus", "--clear"]);
    assert!(fam_cleared_out.contains("Removed") || fam_cleared_out.contains("custom-opus"));

    let removed = ws.run_json(&["model", "remove", "fast", "--yes", "--json"]);
    assert_eq!(removed["action"], "removed");
    assert!(matches!(
        ws.run_err(&["model", "explain", "missing-virtual"]),
        CliError::Usage(_)
    ));
}

#[test]
fn job_e2e_lifecycle_and_headless() {
    let ws = TempWorkspace::new("job");
    ws.run(&["identity", "add", "work", "--json"]);
    ws.run(&["pool", "add", "main", "--identity", "work", "--json"]);

    let added_id = ws.run_json(&[
        "job",
        "add",
        "daily-ping",
        "--identity",
        "work",
        "--at",
        "daily@09:00",
        "--prompt",
        "Say hello",
        "--cwd",
        ".",
        "--timeout",
        "30s",
        "--model",
        "sonnet",
        "--allowed-tool",
        "Read",
        "--json",
    ]);
    assert_eq!(added_id["action"], "created");
    assert_eq!(added_id["value"]["target"]["identity"], "work");
    assert_eq!(added_id["value"]["prompt"], "Say hello");

    let added_pool = ws.run_json(&[
        "job",
        "add",
        "reset-prep",
        "--pool",
        "main",
        "--before-reset",
        "fiveHour",
        "--lead",
        "15m",
        "--timeout",
        "10m",
        "--prompt",
        "Prepare reset",
        "--json",
    ]);
    assert_eq!(added_pool["action"], "created");
    assert_eq!(added_pool["value"]["target"]["pool"], "main");
    assert_eq!(added_pool["value"]["trigger"]["beforeReset"], "fiveHour");

    let listed = ws.run_json(&["job", "list", "--json"]);
    assert_eq!(listed.as_array().map(Vec::len), Some(2));
    let (list_text, _) = ws.run(&["job", "list"]);
    assert!(list_text.contains("daily-ping"));
    assert!(list_text.contains("reset-prep"));

    let shown = ws.run_json(&["job", "show", "daily-ping", "--json"]);
    assert_eq!(shown["name"], "daily-ping");
    let (show_text, _) = ws.run(&["job", "show", "reset-prep"]);
    assert!(show_text.contains("reset-prep"));

    // Usage & validation refusals.
    assert_eq!(
        ws.run_err(&[
            "job",
            "add",
            "bad1",
            "--at",
            "daily@09:00",
            "--prompt",
            "hi"
        ])
        .exit_code(),
        EXIT_USAGE
    );
    assert_eq!(
        ws.run_err(&["job", "add", "bad2", "--identity", "work", "--prompt", "hi"])
            .exit_code(),
        EXIT_USAGE
    );
    assert_eq!(
        ws.run_err(&[
            "job",
            "add",
            "bad3",
            "--identity",
            "work",
            "--at",
            "daily@09:00"
        ])
        .exit_code(),
        EXIT_USAGE
    );
    assert_eq!(
        ws.run_err(&[
            "job",
            "add",
            "bad4",
            "--identity",
            "work",
            "--at",
            "daily@09:00",
            "--lead",
            "5m",
            "--prompt",
            "hi"
        ])
        .exit_code(),
        EXIT_USAGE
    );

    // Headless `__run-job` & `__open-window` missing targets fail cleanly without launching Claude.
    assert!(matches!(
        ws.run_err(&["__run-job", "no-such-job", "work"]),
        CliError::Failure(_)
    ));
    assert!(matches!(
        ws.run_err(&["__open-window", "no-such-identity"]),
        CliError::Failure(_)
    ));

    // Remove jobs.
    let rem1 = ws.run_json(&["job", "remove", "daily-ping", "--yes", "--json"]);
    assert_eq!(rem1["action"], "removed");
    let rem2 = ws.run_json(&["job", "remove", "reset-prep", "--yes", "--json"]);
    assert_eq!(rem2["action"], "removed");
    assert_eq!(ws.run_json(&["job", "list", "--json"]), json!([]));
}

fn run_cred_with(
    ws: &TempWorkspace,
    argv: &[&str],
    interactive: bool,
    input: &str,
    ssh_handler: &dyn Fn(&str, &str, &str) -> SshResult,
) -> Result<CliIo, CliError> {
    let parsed = ws.parse_argv(argv);
    let env = ws.env_map();
    let home_str = ws.user_home.to_string_lossy().into_owned();
    let cred_port = RealCredentialPort::without_cache(home_str);
    let cache_port = RealCredentialCachePort::new(ws.paths());
    let mut input_opt = Some(input.to_owned());
    let mut read_input = || Ok(input_opt.take().unwrap_or_default());
    let mut ports = CredentialCommandPorts {
        credentials: &cred_port,
        cache: &cache_port,
        is_macos: false,
        now_ms: &|| 1_700_000_000_000,
        ssh: ssh_handler,
        read_input: &mut read_input,
    };
    let mut prompts = ScriptedPrompts::with_answers(Vec::new());
    let io = CliIo::buffered();
    let mut ctx = CliContext {
        paths: ws.paths(),
        env,
        cwd: ws.cwd.clone(),
        home: ws.user_home.clone(),
        version: "18.0.0-test".to_owned(),
        is_interactive: interactive,
        prompts: &mut prompts,
        io,
    };
    let is_lock = parsed.path.get(1).copied() == Some("__identity-lock-v1");
    if is_lock {
        handle_identity_lock_v1_with_ports(&parsed, &mut ctx, &mut ports)?;
    } else {
        handle_credential_with_ports(&parsed, &mut ctx, &mut ports)?;
    }
    Ok(ctx.io)
}

#[test]
fn credential_e2e_store_warm_forget_push_and_lock_receiver() {
    let mut ws = TempWorkspace::new("cred");
    let secret_oat = concat!("sk-", "ant-oat01-SecretToken_0123456789");
    let secret_provider = "z-secret-tok-9876";
    ws.extra_env
        .insert("WORK_CRED_TOK".to_owned(), "work-cred-secret".to_owned());
    ws.extra_env
        .insert("Z_CRED_TOK".to_owned(), secret_provider.to_owned());

    ws.run(&["identity", "add", "work", "--json"]);
    ws.run(&[
        "identity",
        "set",
        "work",
        "--credential",
        "env:WORK_CRED_TOK",
        "--credential-cache-ttl",
        "12h",
        "--credential-cache-store",
        "file",
        "--json",
    ]);
    ws.run(&["identity", "add", "bare", "--json"]);
    ws.run(&[
        "provider",
        "add",
        "z",
        "--display-name",
        "Z",
        "--base-url",
        "https://api.example.invalid/v1",
        "--credential",
        "env:Z_CRED_TOK",
        "--json",
    ]);
    ws.run(&[
        "provider",
        "set",
        "z",
        "--credential-cache-ttl",
        "12h",
        "--credential-cache-store",
        "file",
        "--json",
    ]);
    add_provider(
        &RealConfigFs,
        &ws.paths(),
        "rt",
        &json!({ "kind": "router", "displayName": "Router", "sources": [] }),
        &parse_url,
        std::process::id(),
        "test-rt-cred",
    )
    .expect("seed router provider");

    let noop_ssh = |_: &str, _: &str, _: &str| SshResult {
        status: Some(0),
        stdout: String::new(),
    };

    // 1. `credential warm` (identity & provider) + unavailability exit 64 + router usage error.
    let warm_id_io = run_cred_with(&ws, &["credential", "warm", "work"], false, "", &noop_ssh)
        .expect("warm work");
    let warm_id_out = warm_id_io.stdout_string();
    assert!(warm_id_out.contains("Cached the credential for identity work in the file store"));
    assert!(!warm_id_out.contains("work-cred-secret"));

    let work_id = identity_id_of(&RealConfigFs, &ws.paths(), "work")
        .unwrap()
        .unwrap();
    let cache_port = RealCredentialCachePort::new(ws.paths());
    assert!(
        cache_port
            .read(CredentialCacheStore::File, &identity_cache_key(&work_id))
            .unwrap()
            .is_some()
    );

    let warm_prov_io = run_cred_with(
        &ws,
        &["credential", "warm", "--provider", "z"],
        false,
        "",
        &noop_ssh,
    )
    .expect("warm z");
    assert!(
        warm_prov_io
            .stdout_string()
            .contains("Cached the credential for provider z in the file store")
    );
    assert!(!warm_prov_io.stdout_string().contains(secret_provider));

    // Unset env var -> exit 64 (`EXIT_CREDENTIAL_UNAVAILABLE`).
    ws.extra_env.remove("Z_CRED_TOK");
    let unavail_err = run_cred_with(
        &ws,
        &["credential", "warm", "--provider", "z"],
        false,
        "",
        &noop_ssh,
    )
    .err()
    .expect("missing env fails warm");
    assert_eq!(unavail_err.exit_code(), EXIT_CREDENTIAL_UNAVAILABLE);
    assert!(!unavail_err.to_string().contains(secret_provider));
    ws.extra_env
        .insert("Z_CRED_TOK".to_owned(), secret_provider.to_owned());

    let router_err = run_cred_with(
        &ws,
        &["credential", "warm", "--provider", "rt"],
        false,
        "",
        &noop_ssh,
    )
    .err()
    .expect("router refused");
    assert_eq!(router_err.exit_code(), EXIT_USAGE);
    assert!(matches!(
        run_cred_with(&ws, &["credential", "warm", "bare"], false, "", &noop_ssh),
        Err(CliError::Failure(_))
    ));

    // 2. `credential forget` (identity & provider & router refusal).
    let forget_id_io = run_cred_with(&ws, &["credential", "forget", "work"], false, "", &noop_ssh)
        .expect("forget work");
    assert!(
        forget_id_io
            .stdout_string()
            .contains("Removed the cached credential for identity work.")
    );
    assert!(
        cache_port
            .read(CredentialCacheStore::File, &identity_cache_key(&work_id))
            .unwrap()
            .is_none()
    );

    let forget_prov_io = run_cred_with(
        &ws,
        &["credential", "forget", "--provider", "z"],
        false,
        "",
        &noop_ssh,
    )
    .expect("forget z");
    assert!(
        forget_prov_io
            .stdout_string()
            .contains("Removed the cached credential for provider z.")
    );
    assert_eq!(
        run_cred_with(
            &ws,
            &["credential", "forget", "--provider", "rt"],
            false,
            "",
            &noop_ssh,
        )
        .err()
        .expect("forget router refused")
        .exit_code(),
        EXIT_USAGE
    );

    // 3. `credential push` (host validation, identity + provider happy paths, all refusal codes).
    let bad_host = run_cred_with(
        &ws,
        &["credential", "push", "--", "work", "-bad-opt"],
        false,
        "",
        &noop_ssh,
    )
    .err()
    .expect("leading hyphen host refused");
    assert_eq!(bad_host.exit_code(), EXIT_USAGE);

    let seen_calls: RefCell<Vec<(String, String, String)>> = RefCell::new(Vec::new());
    let capture_ssh = |host: &str, cmd: &str, input: &str| {
        seen_calls
            .borrow_mut()
            .push((host.to_owned(), cmd.to_owned(), input.to_owned()));
        SshResult {
            status: Some(0),
            stdout: REMOTE_LOCK_FRAME.to_owned(),
        }
    };
    let push_id_io = run_cred_with(
        &ws,
        &["credential", "push", "work", "build-host"],
        false,
        "",
        &capture_ssh,
    )
    .expect("push work");
    assert!(
        push_id_io
            .stdout_string()
            .contains("Wrote the credential for identity work to build-host.")
    );
    let calls = seen_calls.borrow();
    assert_eq!(calls[0].0, "build-host");
    assert!(
        calls[0]
            .1
            .contains("exec agent-shim __identity-lock-v1 work")
    );
    assert!(calls[0].2.contains("\"token\":\"work-cred-secret\""));
    assert!(!calls[0].2.starts_with("{\"owner\""));
    drop(calls);

    let push_prov_io = run_cred_with(
        &ws,
        &[
            "credential",
            "push",
            "ignored",
            "build-host",
            "--provider",
            "z",
        ],
        false,
        "",
        &capture_ssh,
    )
    .expect("push z");
    assert!(
        push_prov_io
            .stdout_string()
            .contains("Wrote the credential for provider z to build-host.")
    );

    // Refusals: missing lock frame, 255, 7, 3, 5, 4, 6 (identity & provider).
    let no_frame_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(1),
            stdout: "plain failure".to_owned(),
        },
    )
    .err()
    .unwrap();
    assert!(
        no_frame_err
            .to_string()
            .contains("did not confirm the transfer")
    );

    let ssh_255_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(255),
            stdout: String::new(),
        },
    )
    .err()
    .unwrap();
    assert!(ssh_255_err.to_string().contains("ssh exited 255"));

    let busy_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(7),
            stdout: REMOTE_LOCK_FRAME.to_owned(),
        },
    )
    .err()
    .unwrap();
    assert!(
        busy_err
            .to_string()
            .contains("identity operation is in progress")
    );

    let missing_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(3),
            stdout: REMOTE_LOCK_FRAME.to_owned(),
        },
    )
    .err()
    .unwrap();
    assert!(
        missing_err
            .to_string()
            .contains("No identity on h1 is named \"work\"")
    );

    let unsafe_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(5),
            stdout: format!("{REMOTE_LOCK_FRAME}{REMOTE_REPLY_FRAME}-bad\x00"),
        },
    )
    .err()
    .unwrap();
    assert!(
        unsafe_err
            .to_string()
            .contains("stored under the id \"-bad\"")
    );

    let dup_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(4),
            stdout: REMOTE_LOCK_FRAME.to_owned(),
        },
    )
    .err()
    .unwrap();
    assert!(
        dup_err
            .to_string()
            .contains("More than one identity on h1 is named \"work\"")
    );

    let foreign_id_err = run_cred_with(
        &ws,
        &["credential", "push", "work", "h1"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(6),
            stdout: format!(
                "{REMOTE_LOCK_FRAME}{REMOTE_REPLY_FRAME}/r\x00identity_work.json\x00identity other\x00\x00"
            ),
        },
    )
    .err()
    .unwrap();
    assert!(
        foreign_id_err
            .to_string()
            .contains("recorded for identity other")
    );
    assert!(
        foreign_id_err
            .to_string()
            .contains("agent-shim identity rename work work-old")
    );

    let foreign_prov_err = run_cred_with(
        &ws,
        &["credential", "push", "ignored", "h1", "--provider", "z"],
        false,
        "",
        &|_, _, _| SshResult {
            status: Some(6),
            stdout: format!("{REMOTE_REPLY_FRAME}/r\x00provider_z.json\x00provider Z\x001\x00"),
        },
    )
    .err()
    .unwrap();
    assert!(
        foreign_prov_err
            .to_string()
            .contains("give provider \"Z\" another name")
    );

    // 4. `credential store` (interactive refusal, bad token refusal, happy store at 0600, no leak).
    let store_interactive = run_cred_with(
        &ws,
        &["credential", "store", "work"],
        true,
        secret_oat,
        &noop_ssh,
    )
    .err()
    .unwrap();
    assert_eq!(store_interactive.exit_code(), EXIT_USAGE);

    let store_bad = run_cred_with(
        &ws,
        &["credential", "store", "work"],
        false,
        "not-an-oat-token",
        &noop_ssh,
    )
    .err()
    .unwrap();
    assert_eq!(store_bad.exit_code(), EXIT_USAGE);

    let store_io = run_cred_with(
        &ws,
        &["credential", "store", "work"],
        false,
        &format!("  {secret_oat}  \n"),
        &noop_ssh,
    )
    .expect("store work");
    let store_out = store_io.stdout_string();
    assert!(store_out.contains("Identity \"work\" now authenticates with credential oauthToken"));
    assert!(!store_out.contains(secret_oat));
    let tok_path = identity_token_path(&ws.paths(), &work_id);
    assert_eq!(
        fs::read_to_string(&tok_path).unwrap(),
        format!("{secret_oat}\n")
    );
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&tok_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 5. Live `__identity-lock-v1` receiver (happy path, invalid input, missing id, foreign entry, dup, busy).
    run_cred_with(&ws, &["credential", "forget", "work"], false, "", &noop_ssh).unwrap();
    let payload_entry = CachedCredential {
        owner: None,
        token: "remote-receiver-secret".to_owned(),
        fetched_at: 1_700_000_000_000,
        source: CredentialSource::Env {
            env: "WORK_CRED_TOK".to_owned(),
        },
    };
    let wire = identity_entry_after_owner(&payload_entry);

    let recv_io = run_cred_with(
        &ws,
        &["__identity-lock-v1", "work"],
        false,
        &wire,
        &noop_ssh,
    )
    .expect("__identity-lock-v1 happy");
    assert!(recv_io.stdout_string().contains(REMOTE_LOCK_FRAME));
    let stored_entry = cache_port
        .read(CredentialCacheStore::File, &identity_cache_key(&work_id))
        .unwrap()
        .expect("receiver wrote cache entry");
    assert_eq!(stored_entry.token, "remote-receiver-secret");
    assert_eq!(stored_entry.owner.as_deref(), Some("identity work"));

    // Invalid JSON input refused.
    assert!(matches!(
        run_cred_with(
            &ws,
            &["__identity-lock-v1", "work"],
            false,
            "not-json",
            &noop_ssh
        ),
        Err(CliError::Failure(_))
    ));

    // Missing identity -> exit 3.
    let err_missing = run_cred_with(
        &ws,
        &["__identity-lock-v1", "absent-id"],
        false,
        &wire,
        &noop_ssh,
    )
    .err()
    .unwrap();
    assert_eq!(err_missing, CliError::SilentExit(3));

    // Foreign cache entry -> exit 6 and preserves existing cache file.
    let work_cache_file = Path::new(&ws.paths().root).join("credential-cache/identity_work.json");
    let foreign_body = "{\"owner\":\"identity Work\",\"token\":\"foreign-tok\",\"fetchedAt\":1,\"source\":{\"env\":\"X\"}}";
    fs::write(&work_cache_file, foreign_body).unwrap();
    let err_foreign = run_cred_with(
        &ws,
        &["__identity-lock-v1", "work"],
        false,
        &wire,
        &noop_ssh,
    )
    .err()
    .unwrap();
    assert_eq!(err_foreign, CliError::SilentExit(6));
    assert_eq!(fs::read_to_string(&work_cache_file).unwrap(), foreign_body);

    // Duplicate identity -> exit 4.
    let dup1 = Path::new(&ws.paths().identities_dir).join("dup1/identity.json");
    let dup2 = Path::new(&ws.paths().identities_dir).join("dup2/identity.json");
    fs::create_dir_all(dup1.parent().unwrap()).unwrap();
    fs::create_dir_all(dup2.parent().unwrap()).unwrap();
    fs::write(&dup1, r#"{"name":"dup"}"#).unwrap();
    fs::write(&dup2, r#"{"name":"dup"}"#).unwrap();
    let err_dup = run_cred_with(&ws, &["__identity-lock-v1", "dup"], false, &wire, &noop_ssh)
        .err()
        .unwrap();
    assert_eq!(err_dup, CliError::SilentExit(4));

    // Busy lock (`identity-names.lock` held by live PID) -> exit 7.
    let names_lock = Path::new(&ws.paths().root).join(".identity-names.lock");
    fs::write(
        &names_lock,
        json!({
            "identity": "identity-names",
            "pid": std::process::id(),
            "token": "held-in-test",
            "acquiredAtMs": 1_700_000_000_000.0
        })
        .to_string(),
    )
    .unwrap();
    let err_busy = run_cred_with(
        &ws,
        &["__identity-lock-v1", "work"],
        false,
        &wire,
        &noop_ssh,
    )
    .err()
    .unwrap();
    assert_eq!(err_busy, CliError::SilentExit(7));
    let _ = fs::remove_file(&names_lock);

    // Confirm raw `parse_cached_credential` sanity on written file.
    assert!(parse_cached_credential(&fs::read_to_string(&work_cache_file).unwrap()).is_some());
}

#[test]
fn model_explain_states_why_the_overrides_cannot_be_used_in_the_front_doors_words() {
    let ws = TempWorkspace::new("explain-fault");
    fs::write(ws.paths().route_overrides_file, "").expect("blank overrides");
    let fault = "the route overrides file is not JSON";
    assert_eq!(
        ws.run_json(&["model", "explain", "opus", "--json"])["fault"],
        fault
    );
    let (text, _) = ws.run(&["model", "explain", "opus"]);
    assert_eq!(
        text,
        format!(
            "{fault}: the front door refuses the main loop's requests for Claude names until it is fixed (agent-shim doctor).\n"
        )
    );
}
