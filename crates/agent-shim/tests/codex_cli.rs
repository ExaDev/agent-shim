//! A Codex launch through the built command, with a stand-in for the Codex program.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

/// Prints its arguments and where it was told to keep its state, exits with `TEST_EXIT`, and waits for a signal when asked to.
const FAKE_CODEX: &str = r#"#!/bin/sh
for argument; do
  if [ "$argument" = wait-for-signal ]; then
    trap 'exit 143' TERM
    echo ready
    while :; do sleep 0.1; done
  fi
  echo "argument: $argument"
done
echo "home: $CODEX_HOME"
echo "sqlite: $CODEX_SQLITE_HOME"
exit "${TEST_EXIT:-0}"
"#;

struct Machine {
    root: PathBuf,
}

impl Machine {
    /// A machine with one Codex identity, `work`.
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("codex-cli-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let codex = root.join("codex");
        std::fs::write(&codex, FAKE_CODEX).unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let machine = Self { root };
        let added = machine.run(&["identity", "add", "work", "--agent", "codex"]);
        assert!(added.status.success(), "{added:?}");
        machine
    }

    /// The command with only the variables named here, so no login or selection of the person running the test reaches it.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-shim"));
        command
            .args(arguments)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("AGENT_SHIM_HOME", self.root.join("shim"))
            .env("AGENT_SHIM_CODEX_BIN", self.root.join("codex"))
            .env("AGENT_SHIM_CODEX_HOME", self.root.join("canonical"))
            .current_dir(&self.root)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().expect("the command runs")
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_codex_identity_is_launched_on_its_own_home_with_its_arguments_as_given() {
    let machine = Machine::new("arguments");
    let native = [
        "exec",
        "--profile",
        "native",
        "--",
        "@prompt",
        "--identity",
        "literal",
    ];
    let launched = machine.run(&[&["run", "--agent", "codex", "@work"], &native[..]].concat());
    assert!(launched.status.success(), "{launched:?}");
    let home = machine.root.join("shim/identities/work");
    let shown = home.to_string_lossy();
    let mut expected: Vec<String> = [
        "-c",
        "cli_auth_credentials_store=\"file\"",
        "-c",
        &format!("sqlite_home=\"{shown}\""),
    ]
    .iter()
    .chain(&native)
    .map(|argument| format!("argument: {argument}"))
    .collect();
    expected.push(format!("home: {shown}"));
    expected.push(format!("sqlite: {shown}"));
    let printed = String::from_utf8_lossy(&launched.stdout).into_owned();
    assert_eq!(printed.lines().collect::<Vec<_>>(), expected);
    assert_eq!(
        std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let shown = machine.run(&["identity", "show", "work", "--json"]);
    let shown: Value = serde_json::from_slice(&shown.stdout).expect("JSON");
    assert_eq!(shown["agent"], "codex");
}

#[test]
fn a_launch_ends_as_its_codex_does() {
    let machine = Machine::new("status");
    let failed = machine
        .command(&["run", "--agent=codex", "@work", "exec"])
        .env("TEST_EXIT", "17")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(17), "{failed:?}");
}

#[test]
fn a_terminated_launch_passes_the_signal_on_and_ends_after_its_codex() {
    let machine = Machine::new("signal");
    let mut launch = machine
        .command(&["run", "--agent", "codex", "@work", "wait-for-signal"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = String::new();
    let mut output = BufReader::new(launch.stdout.take().unwrap());
    while said.trim_end() != "ready" {
        said.clear();
        assert_ne!(output.read_line(&mut said).unwrap(), 0, "ended too early");
    }
    let sent = Command::new("kill")
        .args(["-TERM", &launch.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    assert_eq!(launch.wait().unwrap().code(), Some(143));
}

#[test]
fn a_launch_does_not_take_itself_for_codex() {
    let machine = Machine::new("itself");
    let refused = machine
        .command(&["run", "--agent", "codex", "@work", "--version"])
        .env("AGENT_SHIM_CODEX_BIN", env!("CARGO_BIN_EXE_agent-shim"))
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains("No real Codex CLI"), "{said}");
}
