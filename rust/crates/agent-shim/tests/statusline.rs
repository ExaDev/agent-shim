//! The `statusline` command, run as the binary.

use std::io::Write;
use std::process::{Command, Stdio};

const PAYLOAD: &str = r#"{"model":{"id":"claude-opus-4-8","display_name":"Opus 4.8"},"cwd":"/work/project","workspace":{"current_dir":"/work/project"},"session_id":"s","context_window":{"used_percentage":52,"context_window_size":200000,"total_input_tokens":104000,"current_usage":{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":2000,"cache_read_input_tokens":90000}}}"#;

/// Runs `statusline` over the payload with a state root of its own holding `files` (paths under the root), and returns the status, both streams and the root, which the caller removes.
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
        .envs([("TZ", "UTC"), ("LANG", "en_US.UTF-8"), ("NO_COLOR", "1")])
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
fn reports_the_version_the_release_is_published_under() {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
        .arg("--version")
        .env_clear()
        .output()
        .expect("the binary runs");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        env!("CARGO_PKG_VERSION")
    );
}
