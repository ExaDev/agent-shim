//! The `statusline` command, run as the binary: answered natively when it can be, and handed to the TypeScript executable otherwise.

use std::io::Write;
use std::process::{Command, Stdio};

const PAYLOAD: &str = r#"{"model":{"id":"claude-opus-4-8","display_name":"Opus 4.8"},"cwd":"/work/project","workspace":{"current_dir":"/work/project"},"session_id":"s","context_window":{"used_percentage":52,"context_window_size":200000,"total_input_tokens":104000,"current_usage":{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":2000,"cache_read_input_tokens":90000}}}"#;

/// Runs the binary with a state root of its own and an environment that holds only what the case gives, so what the machine running the tests has configured cannot change the answer.
fn run(arguments: &[&str], stdin: &str, environment: &[(&str, &str)]) -> (i32, String, String) {
    let root =
        std::env::temp_dir().join(format!("agent-shim-statusline-test-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("a directory to hold the state root");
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

/// Asks for the commands this build implements itself.
const NATIVE: (&str, &str) = ("AGENT_SHIM_NATIVE", "1");

/// Runs `statusline` natively over the payload with a state root of its own holding `files` (paths under the root), and returns the status, both streams and the root, which the caller removes.
fn draw(
    case: &str,
    payload: &str,
    files: &[(&str, &str)],
    environment: &[(&str, &str)],
) -> (i32, String, String, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "agent-shim-statusline-{case}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (path, content) in files {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().expect("a directory")).expect("the directory");
        std::fs::write(file, content).expect("the file");
    }
    std::fs::create_dir_all(&root).expect("the state root");
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
        .arg("statusline")
        .env_clear()
        .env("HOME", &root)
        .env("AGENT_SHIM_HOME", &root)
        .envs([
            NATIVE,
            ("TZ", "UTC"),
            ("LANG", "en_US.UTF-8"),
            ("NO_COLOR", "1"),
        ])
        .envs(environment.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    child
        .stdin
        .take()
        .expect("a pipe")
        .write_all(payload.as_bytes())
        .expect("the payload is written");
    let output = child.wait_with_output().expect("the binary finishes");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        root,
    )
}

#[test]
fn draws_the_line() {
    let (code, stdout, stderr, root) = draw("plain", PAYLOAD, &[], &[]);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert!(stdout.starts_with("Opus 4.8"), "{stdout}");
    assert!(stdout.contains("52%"), "{stdout}");
    assert!(stdout.ends_with('\n'));
}

#[test]
fn draws_for_a_selected_provider_and_names_the_provider_files_it_skipped() {
    let (code, stdout, stderr, root) = draw(
        "provider",
        PAYLOAD,
        &[("providers/zai.json", "{}")],
        &[("AGENT_SHIM_PROVIDER", "z.ai")],
    );
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(code, 0);
    assert!(stdout.contains("52%"), "{stdout}");
    assert!(
        stderr.starts_with("agent-shim: providers/zai.json is invalid and was skipped: "),
        "{stderr}"
    );
}

#[test]
fn refuses_unusable_settings_in_the_environment_as_a_usage_error() {
    for (raw, message) in [
        ("{", "AGENT_SHIM_STATUSLINE: not valid JSON."),
        (
            r#"{"layout":{"maxWidth":"wide"}}"#,
            "AGENT_SHIM_STATUSLINE: layout.maxWidth: expected an integer, found string.",
        ),
    ] {
        let (code, stdout, stderr, root) =
            draw("refused", PAYLOAD, &[], &[("AGENT_SHIM_STATUSLINE", raw)]);
        let _ = std::fs::remove_dir_all(root);
        assert_eq!((code, stdout.as_str()), (2, ""), "{raw}");
        assert_eq!(stderr, format!("agent-shim: {message}\n"));
    }
}

#[cfg(unix)]
#[test]
fn gives_the_enriched_payload_to_the_named_renderer_and_ends_as_it_does() {
    let (code, stdout, _, root) = draw(
        "renderer",
        PAYLOAD,
        &[],
        &[("AGENT_SHIM_STATUSLINE_CMD", "cat; exit 3")],
    );
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(code, 3);
    assert!(stdout.contains(r#""agent_shim":"#), "{stdout}");
}

#[test]
fn draws_the_days_spend_and_records_it_at_a_whole_millisecond() {
    let payload = PAYLOAD.replacen('{', r#"{"cost":{"total_cost_usd":1.25},"#, 1);
    let layout = r#"{"layout":{"header":["model","dailyCost"]}}"#;
    let (code, stdout, _, root) = draw("cost", &payload, &[], &[("AGENT_SHIM_STATUSLINE", layout)]);
    assert_eq!(code, 0);
    assert!(stdout.contains("Today $0.0000"), "{stdout}");
    let day = std::fs::read_dir(root.join("statusline/daily-cost"))
        .expect("the ledger")
        .next()
        .expect("today")
        .expect("an entry")
        .path();
    let entry = std::fs::read_to_string(day.join("s.json")).expect("the session's entry");
    let _ = std::fs::remove_dir_all(&root);
    let seen_at = entry
        .split("\"seenAtMs\":")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("a time");
    assert!(seen_at.parse::<u64>().is_ok(), "{entry}");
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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
