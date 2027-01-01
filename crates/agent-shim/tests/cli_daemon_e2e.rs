//! The read-only and settings commands of the daemons (`statusline keys`, `headroom`, `codex`, `frontdoor`, `mcp permissions`) against isolated roots: no real home, state root, process or network.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim::cli::dispatch_config_command;
use agent_shim::cli::error::{CliError, EXIT_USAGE};
use agent_shim::cli::format::{CliContext, CliIo};
use agent_shim::parse::{Outcome, parse};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_host::tty_prompts::ScriptedPrompts;
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

/// A process id no running process holds, so every record naming it reads as dead.
const DEAD_PID: u64 = 2_000_000_000;

const SIGN_IN_FILE: &str = "codex/chatgpt-sign-in.json";

struct Root {
    root: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agent-shim-daemon-e2e-{}-{id}", std::process::id()));
        fs::create_dir_all(root.join("state")).expect("mkdir state");
        fs::create_dir_all(root.join("home")).expect("mkdir home");
        Self { root }
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.root.join("state").to_string_lossy())
    }

    fn write(&self, relative: &str, contents: &Value) {
        let path = self.root.join("state").join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, contents.to_string()).expect("write");
    }

    fn run(&self, args: &[&str]) -> Result<String, CliError> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let Outcome::Command(parsed) = parse(&owned, "0.0.0", &|_| None) else {
            panic!("{args:?} is not a command");
        };
        let mut prompts = ScriptedPrompts::default();
        let mut env = BTreeMap::new();
        env.insert(
            "HOME".to_owned(),
            self.root.join("home").to_string_lossy().into_owned(),
        );
        let mut ctx = CliContext {
            paths: self.paths(),
            env,
            cwd: self.root.clone(),
            home: self.root.join("home"),
            version: "0.0.0".to_owned(),
            is_interactive: false,
            prompts: &mut prompts,
            io: CliIo::buffered(),
        };
        let handled = dispatch_config_command(&parsed, &mut ctx)?;
        assert!(handled, "{args:?} should be answered here");
        Ok(ctx.io.stdout_string())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn statusline_keys_lists_every_setting_with_its_default_only_when_it_has_one() {
    let root = Root::new();
    let text = root.run(&["statusline", "keys"]).expect("keys");
    assert!(
        text.contains("\n    "),
        "each setting's description follows it"
    );
    let listed: Value =
        serde_json::from_str(&root.run(&["statusline", "keys", "--json"]).expect("json"))
            .expect("json parses");
    let keys = listed.as_array().expect("a list");
    assert!(!keys.is_empty());
    for key in keys {
        let optional = key["optional"].as_bool().expect("optional");
        assert_eq!(
            key.get("defaultValue").is_none(),
            optional,
            "{}: only an optional setting has no default",
            key["path"]
        );
    }
}

#[test]
fn mcp_permissions_round_trip_and_refuse_an_unknown_name() {
    let root = Root::new();
    assert_eq!(
        root.run(&["mcp", "permissions", "show"]).expect("show"),
        "writes: not allowed\nremote-control: not allowed\nhistory: not allowed\nremote-control-directives: not allowed\n"
    );
    assert_eq!(
        root.run(&["mcp", "permissions", "allow", "history"])
            .expect("allow"),
        "history: allowed\n"
    );
    let shown: Value = serde_json::from_str(
        &root
            .run(&["mcp", "permissions", "show", "--json"])
            .expect("json"),
    )
    .expect("json parses");
    assert_eq!(
        shown,
        json!({ "writes": false, "remoteControl": false, "history": true, "directives": false })
    );
    assert_eq!(
        root.run(&["mcp", "permissions", "deny", "history"])
            .expect("deny"),
        "history: not allowed\n"
    );
    let refused = root
        .run(&["mcp", "permissions", "allow", "bogus"])
        .expect_err("unknown name");
    assert_eq!(refused.exit_code(), EXIT_USAGE);
    assert_eq!(
        refused.to_string(),
        "unknown permission \"bogus\": expected writes, remote-control, remote-control-directives or history"
    );
}

#[test]
fn front_door_status_lists_sessions_by_pid_and_names_the_socket_the_state_records() {
    let root = Root::new();
    root.write(
        "frontdoor/state.json",
        &json!({ "supervisorPid": DEAD_PID, "lastPort": 47000 }),
    );
    for (pid, started) in [(DEAD_PID + 2, 1), (DEAD_PID + 1, 9)] {
        root.write(
            &format!("frontdoor/sessions/{pid}.json"),
            &json!({ "pid": pid, "startedAt": started, "token": "t" }),
        );
    }
    root.write("headroom/state.json", &json!({ "supervisorPid": DEAD_PID }));
    let text = root.run(&["frontdoor", "status"]).expect("status");
    assert!(
        text.contains(&format!(
            "sessions: 2 registered ({} (dead), {} (dead))\n",
            DEAD_PID + 1,
            DEAD_PID + 2
        )),
        "{text}"
    );
    assert!(
        text.contains("headroom hop: the daemon is not serving"),
        "a record that names no socket names no hop: {text}"
    );
    assert!(text.contains("front door: not listening (next start on 127.0.0.1:47000)"));
    let json_text = root
        .run(&["frontdoor", "status", "--json"])
        .expect("status json");
    let status: Value = serde_json::from_str(&json_text).expect("json parses");
    assert_eq!(status["listeners"], json!([]));
    assert!(status.get("headroomSocket").is_none());
}

#[test]
fn headroom_and_codex_status_report_a_root_with_nothing_running() {
    let root = Root::new();
    let headroom = root.run(&["headroom", "status"]).expect("headroom");
    assert!(headroom.starts_with("supervisor: not running (no state recorded)\n"));
    let codex = root.run(&["codex", "status"]).expect("codex");
    assert!(codex.starts_with("front door: not running\nlistener: not running\n"));
    assert!(codex.contains("codex providers: none defined\n"));
    assert!(codex.contains("chatgpt sign-in: not signed in (run `agent-shim codex login`)\n"));
    let refused = root
        .run(&["headroom", "enable"])
        .expect_err("no door is serving");
    assert_eq!(refused.exit_code(), EXIT_USAGE);
}

#[test]
fn codex_status_lists_the_door_its_providers_and_its_sessions() {
    let root = Root::new();
    let live = u64::from(std::process::id());
    root.write(
        "frontdoor/state.json",
        &json!({ "supervisorPid": live, "port": 4100, "lastPort": 4100 }),
    );
    for pid in [live, DEAD_PID] {
        root.write(
            &format!("frontdoor/sessions/{pid}.json"),
            &json!({ "pid": pid, "startedAt": 0, "token": "t" }),
        );
    }
    root.write(
        "providers/codex.json",
        &json!({ "kind": "codex", "displayName": "Codex", "credential": { "sources": [{ "literal": "placeholder" }] } }),
    );
    root.write(
        "providers/z.json",
        &json!({ "displayName": "Z", "baseUrl": "https://z.example", "credential": { "sources": [{ "env": "Z" }] } }),
    );
    let text = root.run(&["codex", "status"]).expect("status");
    for line in [
        format!("front door: supervisor pid {live} (alive)"),
        "listener: front door on 127.0.0.1:4100, serving codex providers under /providers/<name>"
            .to_owned(),
        "codex providers: codex".to_owned(),
    ] {
        assert!(text.lines().any(|found| found == line), "{line}: {text}");
    }
    assert!(text.contains("sessions: 2 registered ("), "{text}");
    assert!(text.contains(&format!("{DEAD_PID} (dead)")), "{text}");
    assert!(!text.contains(&format!("{live} (dead)")), "{text}");

    root.write(
        "frontdoor/state.json",
        &json!({ "lastPort": 4100, "lastError": "gave up" }),
    );
    let text = root.run(&["codex", "status"]).expect("status");
    assert!(
        text.starts_with(
            "front door: not running\nlistener: not running (next start on 127.0.0.1:4100)\n"
        ),
        "{text}"
    );
    assert!(text.contains("\nlast error: gave up\n"), "{text}");
}

#[test]
fn codex_status_tells_who_is_signed_in_and_never_by_what_token() {
    let root = Root::new();
    let signed_in = |scopes: &[&str]| {
        json!({
            "registeredClientId": "c",
            "grant": {
                "clientId": "c",
                "sub": "s",
                "email": "person@example.com",
                "idToken": "made-up-id",
                "accessToken": "made-up-access",
                "refreshToken": "made-up-refresh",
                "scopes": scopes,
                "expiresAt": 5,
            },
        })
    };
    let plan = ["openid", "chatgpt.tokens.use.direct"];
    for (file, line, state) in [
        (
            signed_in(&plan),
            "chatgpt sign-in: signed in as person@example.com",
            json!({ "state": "signed-in", "email": "person@example.com", "planScope": true, "accessTokenExpiresAt": 5 }),
        ),
        (
            signed_in(&["openid"]),
            "chatgpt sign-in: signed in as person@example.com, WITHOUT permission to use your ChatGPT plan (run `agent-shim codex login` again and allow it)",
            json!({ "state": "signed-in", "email": "person@example.com", "planScope": false, "accessTokenExpiresAt": 5 }),
        ),
        (
            json!({ "registeredClientId": "c" }),
            "chatgpt sign-in: not signed in (run `agent-shim codex login`)",
            json!({ "state": "none" }),
        ),
    ] {
        root.write(SIGN_IN_FILE, &file);
        let text = root.run(&["codex", "status"]).expect("status");
        assert!(text.lines().any(|found| found == line), "{text}");
        let printed = root.run(&["codex", "status", "--json"]).expect("status");
        assert!(!printed.contains("made-up"), "{printed}");
        let status: Value = serde_json::from_str(&printed).expect("json");
        assert_eq!(status["signIn"], state);
    }

    fs::write(root.paths().chatgpt_sign_in_file, "{not json").expect("a damaged sign-in");
    let text = root.run(&["codex", "status"]).expect("status");
    assert!(
        text.lines().any(|found| found.starts_with("chatgpt sign-in: ")
            && found.contains("not valid JSON")),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn a_door_started_over_nodes_channel_ends_without_serving() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const PATIENCE: Duration = Duration::from_secs(60);
    let root = Root::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
        .arg("__frontdoor-supervisor")
        .env_clear()
        .env("HOME", root.root.join("home"))
        .env("AGENT_SHIM_HOME", root.root.join("state"))
        .env("NODE_CHANNEL_FD", "3")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the supervisor");
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll the supervisor") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the supervisor kept running");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    assert!(!PathBuf::from(&root.paths().frontdoor_state_file).exists());
}

#[cfg(unix)]
#[test]
fn a_successor_door_serves_under_the_token_of_the_door_it_replaces() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const PATIENCE: Duration = Duration::from_secs(60);
    let root = Root::new();
    // Longer than a socket address holds, as a user's own state root may be.
    let state = root.root.join("d".repeat(120)).join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let paths = LayoutPaths::build(&state.to_string_lossy());
    let serving_pid = || {
        std::fs::read_to_string(&paths.frontdoor_state_file)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .filter(|state| !state["port"].is_null())
            .and_then(|state| state["supervisorPid"].as_u64())
    };
    let signal = |name: &str, pid: u64| {
        Command::new("kill")
            .args([name, &pid.to_string()])
            .status()
            .expect("run kill")
    };
    let wait_for = |what: &str, ready: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + PATIENCE;
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; state {}; door log:\n{}",
                std::fs::read_to_string(&paths.frontdoor_state_file).unwrap_or_default(),
                std::fs::read_to_string(&paths.frontdoor_log_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let mut old = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
        .arg("__frontdoor-supervisor")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.root.join("home"))
        .env("AGENT_SHIM_HOME", &state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the supervisor");
    let old_pid = u64::from(old.id());
    wait_for("the first door", &mut || serving_pid() == Some(old_pid));
    let token = std::fs::read_to_string(&paths.frontdoor_control_token_file).expect("a token");

    signal("-USR2", old_pid);
    wait_for("the successor", &mut || {
        serving_pid().is_some_and(|pid| pid != old_pid)
    });
    let successor = serving_pid().expect("a successor");
    let inherited = std::fs::read_to_string(&paths.frontdoor_control_token_file);
    wait_for("the old door to leave", &mut || {
        old.try_wait().expect("poll the old door").is_some()
    });
    signal("-TERM", successor);
    // Waited for so the root is not written into after it is removed.
    wait_for("the successor to leave", &mut || serving_pid().is_none());

    assert_eq!(inherited.expect("a token"), token);
}

#[test]
fn a_command_line_that_is_itself_wrong_exits_with_the_usage_status() {
    for (args, expected) in [
        (&["--help"][..], 0),
        (&["--version"], 0),
        (&["--no-such-option"], 2),
        (&["identity"], 2),
        (&["identity", "no-such-word"], 2),
        (&["configure", "--no-such-option"], 2),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-shim"))
            .args(args)
            .env_clear()
            .output()
            .expect("the binary runs");
        assert_eq!(output.status.code(), Some(expected), "{args:?}");
    }
}

#[test]
fn a_value_an_option_refuses_is_reported_before_a_required_option_that_is_missing() {
    for (args, refused) in [
        (
            &["identity", "grant", "x", "--feature", "!!"][..],
            "--feature <feature>",
        ),
        (
            &["identity", "revoke", "x", "--session", "!!"],
            "--session <id>",
        ),
        (
            &["provider", "add", "x", "--connect-timeout", "!!"],
            "--connect-timeout <duration>",
        ),
        (
            &["provider", "add", "x", "--credential", "!!"],
            "--credential <source>",
        ),
        (
            &["provider", "add", "x", "--env", "!!"],
            "--env <KEY=VALUE>",
        ),
        (
            &["provider", "add", "x", "--picker-model", "!!"],
            "--picker-model <model=tier>",
        ),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-shim"))
            .args(args)
            .env_clear()
            .output()
            .expect("the binary runs");
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {said}");
        assert!(
            said.starts_with(&format!(
                "error: option '{refused}' argument '!!' is invalid. "
            )),
            "{args:?}: {said}"
        );
    }
}
