//! The `statusline` command, run as the binary: answered natively when it can be, and handed to the TypeScript executable otherwise.

use std::io::Write;
use std::process::{Command, Stdio};

const PAYLOAD: &str = r#"{"model":{"id":"claude-opus-4-8","display_name":"Opus 4.8"},"cwd":"/work/project","workspace":{"current_dir":"/work/project"},"session_id":"s","context_window":{"used_percentage":52,"context_window_size":200000,"total_input_tokens":104000,"current_usage":{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":2000,"cache_read_input_tokens":90000}}}"#;

/// Runs the binary with a unique state root of its own and an environment that holds only what the case gives, optionally seeding `.gemini/antigravity-cli/settings.json` under `HOME`.
fn run_with_home(
    name: &str,
    arguments: &[&str],
    stdin: &str,
    environment: &[(&str, &str)],
    antigravity_settings: Option<&str>,
) -> (i32, String, String) {
    let root = std::env::temp_dir().join(format!(
        "agent-shim-statusline-test-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a directory to hold the state root");
    if let Some(settings) = antigravity_settings {
        let dir = root.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&dir).expect("an antigravity settings directory");
        std::fs::write(dir.join("settings.json"), settings).expect("antigravity settings written");
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-shim"));
    command
        .args(arguments)
        .env_clear()
        .env("HOME", &root)
        .env("AGENT_SHIM_HOME", root.join("state"))
        .env("TZ", "UTC")
        .env("LANG", "en_US.UTF-8")
        .env("NO_COLOR", "1")
        .envs(environment.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("the binary starts");
    child
        .stdin
        .take()
        .expect("a pipe")
        .write_all(stdin.as_bytes())
        .expect("the payload is written");
    let output = child.wait_with_output().expect("the binary finishes");
    let _ = std::fs::remove_dir_all(&root);
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs the binary with a state root of its own and an environment that holds only what the case gives, so what the machine running the tests has configured cannot change the answer.
fn run(arguments: &[&str], stdin: &str, environment: &[(&str, &str)]) -> (i32, String, String) {
    run_with_home("default", arguments, stdin, environment, None)
}

#[test]
fn draws_the_line_itself_when_nothing_needs_the_typescript() {
    let (code, stdout, stderr) = run(&["statusline"], PAYLOAD, &[]);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert!(stdout.starts_with("Opus 4.8"), "{stdout}");
    assert!(stdout.contains("52%"), "{stdout}");
    assert!(stdout.ends_with('\n'));
}

#[test]
fn hands_a_selected_provider_to_the_typescript_and_says_so_when_it_has_none() {
    let (code, stdout, stderr) = run(&["statusline"], PAYLOAD, &[("AGENT_SHIM_PROVIDER", "z.ai")]);
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("needs the TypeScript implementation"),
        "{stderr}"
    );
}

#[test]
fn hands_a_provider_to_the_executable_named_for_it_with_the_same_arguments_and_input() {
    let script = std::env::temp_dir().join(format!(
        "agent-shim-delegate-test-{}.sh",
        std::process::id()
    ));
    std::fs::write(&script, "#!/bin/sh\necho \"delegate $*\"\ncat\n")
        .expect("a script to delegate to");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("an executable script");
    }
    let (code, stdout, _) = run(
        &["statusline"],
        PAYLOAD,
        &[
            ("AGENT_SHIM_PROVIDER", "z.ai"),
            ("AGENT_SHIM_TS_EXECUTABLE", script.to_str().expect("a path")),
        ],
    );
    let _ = std::fs::remove_file(&script);
    assert_eq!(code, 0);
    assert!(stdout.starts_with("delegate statusline\n"), "{stdout}");
    assert!(
        stdout.ends_with(PAYLOAD),
        "the payload reaches the delegate unchanged: {stdout}"
    );
}

#[test]
fn hands_every_command_it_does_not_implement_to_the_typescript() {
    let (code, _, stderr) = run(&["identity", "list"], "", &[]);
    assert_eq!(code, 1);
    assert!(stderr.contains("not implemented in this build"), "{stderr}");
}

/// A script that prints what it is handed, to stand in for the TypeScript executable.
fn delegate_script(name: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = std::env::temp_dir().join(format!("agent-shim-{name}-{}.sh", std::process::id()));
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"args: $*\"\necho \"identity: $AGENT_SHIM_IDENTITY\"\n",
    )
    .expect("a script to delegate to");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("an executable script");
    script
}

#[test]
fn hands_a_command_over_with_the_old_variable_names_aliased() {
    let script = delegate_script("aliased");
    let (code, stdout, _) = run(
        &["identity", "list"],
        "",
        &[
            ("CLAUDE_USE_IDENTITY", "work"),
            ("AGENT_SHIM_TS_EXECUTABLE", script.to_str().expect("a path")),
        ],
    );
    let _ = std::fs::remove_file(&script);
    assert_eq!(code, 0);
    assert_eq!(stdout, "args: identity list\nidentity: work\n");
}

#[test]
fn a_current_variable_wins_over_its_old_name() {
    let script = delegate_script("current");
    let (_, stdout, _) = run(
        &["identity", "list"],
        "",
        &[
            ("CLAUDE_USE_IDENTITY", "old"),
            ("AGENT_SHIM_IDENTITY", "new"),
            ("AGENT_SHIM_TS_EXECUTABLE", script.to_str().expect("a path")),
        ],
    );
    let _ = std::fs::remove_file(&script);
    assert!(stdout.ends_with("identity: new\n"), "{stdout}");
}

#[test]
fn the_clients_own_command_is_handed_over_whole_without_being_parsed() {
    use std::os::unix::fs::symlink;
    let directory =
        std::env::temp_dir().join(format!("agent-shim-claude-name-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a directory for the link");
    let named_claude = directory.join("claude");
    let _ = std::fs::remove_file(&named_claude);
    symlink(env!("CARGO_BIN_EXE_agent-shim"), &named_claude).expect("a link named for the client");
    let script = delegate_script("claude");
    let output = Command::new(&named_claude)
        .args(["--print", "hello"])
        .env_clear()
        .env("AGENT_SHIM_TS_EXECUTABLE", &script)
        .output()
        .expect("the link runs");
    let _ = std::fs::remove_file(&script);
    let _ = std::fs::remove_dir_all(&directory);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stdout).starts_with("args: --print hello\n"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn tells_the_typescript_which_executable_to_re_enter_by() {
    use std::os::unix::fs::PermissionsExt;
    let script = std::env::temp_dir().join(format!("agent-shim-entry-{}.sh", std::process::id()));
    std::fs::write(&script, "#!/bin/sh\necho \"entry: $AGENT_SHIM_ENTRY\"\n")
        .expect("a script to delegate to");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("an executable script");
    let (code, stdout, _) = run(
        &["identity", "list"],
        "",
        &[
            ("AGENT_SHIM_ENTRY", "/somewhere/else"),
            ("AGENT_SHIM_TS_EXECUTABLE", script.to_str().expect("a path")),
        ],
    );
    let _ = std::fs::remove_file(&script);
    assert_eq!(code, 0);
    let entry = stdout
        .trim()
        .strip_prefix("entry: ")
        .expect("an entry line");
    assert!(
        entry.ends_with("/agent-shim"),
        "the binary names itself, not what the caller set: {entry}"
    );
}

/// The version `package.json` gives, which is the version a release is published under.
fn package_version() -> String {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../package.json");
    let text = std::fs::read_to_string(manifest).expect("the package manifest");
    let after = text
        .split("\"version\"")
        .nth(1)
        .expect("a version field")
        .split('"')
        .nth(1)
        .expect("a version value");
    after.to_owned()
}

#[test]
fn reports_the_version_the_release_is_published_under() {
    let (code, stdout, _) = run(&["--version"], "", &[]);
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), package_version());
}

const ANTIGRAVITY_PAYLOAD: &str = r#"{"product":"antigravity","email":"ada@example.com","plan_tier":"Ultra","model":{"id":"gemini-4-neon-high","display_name":"Gemini 4 Neon (High)"},"cwd":"/work/project","terminal_width":120,"context_window":{"used_percentage":25,"context_window_size":1000000,"total_input_tokens":250000},"quota":{"gemini-5h":{"remaining_fraction":0.8,"reset_in_seconds":3600},"gemini-weekly":{"remaining_fraction":0.9,"reset_in_seconds":86400}}}"#;

#[test]
fn draws_the_antigravity_line_natively_including_the_model_when_not_stacked() {
    let (code, stdout, stderr) = run_with_home(
        "agy-absent",
        &["statusline"],
        ANTIGRAVITY_PAYLOAD,
        &[],
        None,
    );
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert!(stdout.contains("Gemini 4 Neon (High)"), "{stdout}");
    assert!(stdout.contains("ada@example.com"), "{stdout}");
    assert!(stdout.contains("Ultra"), "{stdout}");
    assert!(stdout.contains("Gem 5h"), "{stdout}");

    let (code_false, stdout_false, stderr_false) = run_with_home(
        "agy-false",
        &["statusline"],
        ANTIGRAVITY_PAYLOAD,
        &[],
        Some(r#"{"statusLine":{"type":"command","stack_with_default":false}}"#),
    );
    assert_eq!((code_false, stderr_false.as_str()), (0, ""));
    assert!(
        stdout_false.contains("Gemini 4 Neon (High)"),
        "{stdout_false}"
    );
}

#[test]
fn omits_the_model_name_when_antigravity_stacks_with_default() {
    let (code, stdout, stderr) = run_with_home(
        "agy-stacked",
        &["statusline"],
        ANTIGRAVITY_PAYLOAD,
        &[],
        Some(r#"{"statusLine":{"type":"command","stack_with_default":true}}"#),
    );
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert!(!stdout.contains("Gemini 4 Neon (High)"), "{stdout}");
    assert!(stdout.contains("ada@example.com"), "{stdout}");
    assert!(stdout.contains("Ultra"), "{stdout}");
    assert!(stdout.contains("Gem 5h"), "{stdout}");
}

#[test]
fn falls_back_to_drawing_the_model_when_antigravity_settings_are_invalid_json() {
    let (code, stdout, stderr) = run_with_home(
        "agy-invalid-json",
        &["statusline"],
        ANTIGRAVITY_PAYLOAD,
        &[],
        Some("{not json"),
    );
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert!(stdout.contains("Gemini 4 Neon (High)"), "{stdout}");
    assert!(stdout.contains("ada@example.com"), "{stdout}");
}

#[test]
fn tells_the_typescript_which_name_it_was_invoked_under() {
    use std::os::unix::fs::PermissionsExt;
    let script = std::env::temp_dir().join(format!("agent-shim-invoked-{}.sh", std::process::id()));
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"invoked: $AGENT_SHIM_INVOKED_AS\"\n",
    )
    .expect("a script to delegate to");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("an executable script");
    let (code, stdout, _) = run(
        &["identity", "list"],
        "",
        &[
            ("AGENT_SHIM_INVOKED_AS", "something-else"),
            ("AGENT_SHIM_TS_EXECUTABLE", script.to_str().expect("a path")),
        ],
    );
    let _ = std::fs::remove_file(&script);
    assert_eq!(code, 0);
    assert!(
        stdout.trim().starts_with("invoked: agent-shim"),
        "the name the binary was run under, not what the caller set: {stdout}"
    );
}
