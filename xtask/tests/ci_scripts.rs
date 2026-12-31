//! The shell scripts CI's verification and smoke jobs run, each executed over a stand-in for the program it judges.
//!
//! The Homebrew step (`.github/actions/brew-install/install.sh`) judges an install by what it produced and tolerates only brew's broken-pipe signature. The dial smoke step (`.github/actions/dial-smoke/dial-smoke.ps1`) judges the door's own dial by the `doctor --json` report.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// A directory of its own, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let id = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("agent-shim-ci-scripts-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // The dial smoke stub leaves a directory its script cannot remove, so permissions are restored first.
        drop(
            Command::new("chmod")
                .args(["-R", "u+rwx"])
                .arg(&self.0)
                .status(),
        );
        drop(fs::remove_dir_all(&self.0));
    }
}

fn repository_file(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the workspace root")
        .join(relative)
}

fn executable(path: &Path, text: &str) {
    fs::write(path, text).expect("write a stub");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make a stub executable");
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

const EXPECTED: &str = "12.2.0";
const SIGPIPE_STATUS: &str = "141";
/// brew's own message for the install's broken pipe, as the failing run printed it (run 42461478176).
const OFAIL: &str = "exadev/agent-shim/agent-shim: Broken pipe";
/// brew's own message for the tap's broken pipe, and the line that preceded it (run 42736184177).
const TAP_OFAIL: &str = "Broken pipe";
const TAP_PRECEDING_LINE: &str = "Tapped 1 formula (16 files, 365.8KB).";

/// A `brew` that behaves as the case says, recording its calls.
const FAKE_BREW: &str = r#"#!/bin/sh
echo "$@" >> "$FAKE_BREW_CALLS"
# brew's onoe line, rendered as brew renders it: an Actions annotation under Actions, "Error: " elsewhere.
onoe() {
  if [ "$GITHUB_ACTIONS" = true ]; then echo "::error::$1" >&2
  elif [ -n "$HOMEBREW_COLOR" ]; then printf '\033[31mError:\033[0m %s\n' "$1" >&2
  else echo "Error: $1" >&2; fi
}
case "$1" in
  tap)
    echo "$FAKE_TAP_OUT"
    if [ -n "$FAKE_TAP_OFAIL" ]; then onoe "$FAKE_TAP_OFAIL"; fi
    exit "${FAKE_TAP_STATUS:-0}" ;;
  install)
    echo "$FAKE_INSTALL_OUT"
    echo "$FAKE_INSTALL_ERR" >&2
    if [ -n "$FAKE_OFAIL" ]; then onoe "$FAKE_OFAIL"; fi
    exit "${FAKE_INSTALL_STATUS:-0}" ;;
  list) if [ -n "$FAKE_INSTALLED" ]; then echo "agent-shim $FAKE_INSTALLED"; fi; exit 0 ;;
  --repository) echo "$FAKE_TAP_DIR"; exit 0 ;;
  --prefix) echo "$FAKE_PREFIX"; exit 0 ;;
esac
"#;

/// The installed binary: it reports `FAKE_REPORTS`, or fails to run when that is `crash`.
const INSTALLED_BINARY: &str = r#"#!/bin/sh
if [ "$FAKE_REPORTS" = crash ]; then echo "segfault" >&2; exit 139; fi
if [ -n "$FAKE_WARNING" ]; then echo "$FAKE_WARNING" >&2; fi
echo "${FAKE_REPORTS-$FAKE_INSTALLED}"
"#;

/// What the tap command left behind.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tap {
    Complete,
    Absent,
    NoCommit,
    NoFormula,
}

struct Step {
    status: Option<i32>,
    output: String,
    calls: String,
}

const AGENT_SHIM: [&str; 2] = ["ExaDev/agent-shim", "ExaDev/agent-shim/agent-shim"];

fn brew_step(env: &[(&str, &str)], tap: Tap, arguments: [&str; 2]) -> Step {
    let world = Scratch::new();
    let bin = world.0.join("bin");
    fs::create_dir_all(&bin).expect("mkdir bin");
    executable(&bin.join("brew"), FAKE_BREW);
    let tap_dir = world.0.join("tap");
    if tap != Tap::Absent {
        fs::create_dir_all(tap_dir.join("Formula")).expect("mkdir formula");
        let git = |arguments: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&tap_dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(arguments)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
                .env("HOME", &world.0)
                .status()
                .expect("run git");
            assert!(status.success(), "git {arguments:?}");
        };
        git(&["init", "-q"]);
        if tap != Tap::NoFormula {
            fs::write(
                tap_dir.join("Formula/agent-shim.rb"),
                "class AgentShim < Formula\nend\n",
            )
            .expect("write the formula");
        }
        if tap != Tap::NoCommit {
            git(&["add", "-A"]);
            git(&["commit", "-q", "--allow-empty", "-m", "tap"]);
        }
    }
    let calls = world.0.join("calls");
    fs::write(&calls, "").expect("write calls");
    let prefix = world.0.join("prefix");
    fs::create_dir_all(prefix.join("bin")).expect("mkdir prefix");
    executable(&prefix.join("bin/agent-shim"), INSTALLED_BINARY);
    executable(&prefix.join("bin/tmux"), "#!/bin/sh\n");
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").expect("PATH is set"));
    let result = Command::new("bash")
        .arg(repository_file(".github/actions/brew-install/install.sh"))
        .args(arguments)
        .env_clear()
        .env("PATH", path)
        .env("FAKE_BREW_CALLS", &calls)
        .env("FAKE_TAP_DIR", &tap_dir)
        .env("FAKE_PREFIX", &prefix)
        .env("RELEASE_TAG", format!("v{EXPECTED}"))
        .envs(env.iter().copied())
        .output()
        .expect("run the step");
    Step {
        status: result.status.code(),
        output: text(&result),
        calls: fs::read_to_string(&calls).expect("read calls"),
    }
}

/// brew's three renderings of an error line: under Actions, outside it, and outside it in colour.
const RENDERINGS: [&[(&str, &str)]; 3] = [
    &[("GITHUB_ACTIONS", "true"), ("CI", "true")],
    &[],
    &[("HOMEBREW_COLOR", "1")],
];

fn with<'a>(base: &[(&'a str, &'a str)], more: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    base.iter().chain(more).copied().collect()
}

#[test]
fn a_broken_pipe_is_done_only_when_the_released_version_is_installed_and_runs() {
    let failed = [("FAKE_INSTALL_STATUS", "1"), ("FAKE_OFAIL", OFAIL)];
    for rendering in RENDERINGS {
        let base = with(rendering, &failed);
        let done = brew_step(
            &with(&base, &[("FAKE_INSTALLED", EXPECTED)]),
            Tap::Complete,
            AGENT_SHIM,
        );
        assert_eq!(done.status, Some(0), "{}", done.output);
        assert!(done.output.contains("broken pipe"), "{}", done.output);
        assert!(
            done.output.contains("reports its version"),
            "{}",
            done.output
        );
        let cases: [(&[(&str, &str)], &str); 4] = [
            (
                &[("FAKE_INSTALLED", "")],
                "expected agent-shim 12.2.0 to be installed, brew lists: nothing",
            ),
            (
                &[("FAKE_INSTALLED", "12.1.0")],
                "brew lists: agent-shim 12.1.0",
            ),
            (
                &[("FAKE_INSTALLED", EXPECTED), ("FAKE_REPORTS", "12.1.0")],
                "reports version 12.1.0, expected 12.2.0",
            ),
            (
                &[("FAKE_INSTALLED", EXPECTED), ("FAKE_REPORTS", "crash")],
                "does not run",
            ),
        ];
        for (env, says) in cases {
            let step = brew_step(&with(&base, env), Tap::Complete, AGENT_SHIM);
            assert_eq!(step.status, Some(1), "{env:?}: {}", step.output);
            assert!(step.output.contains(says), "{env:?}: {}", step.output);
        }
    }
}

#[test]
fn a_near_miss_is_not_the_install_signature() {
    let near_misses = [
        "::error::exadev/agent-shim/other: Broken pipe",
        "Warning: exadev/agent-shim/agent-shim: Broken pipe",
        "##[error]exadev/agent-shim/agent-shim: Broken pipe",
        "::error::exadev/agent-shim/agent-shim: Broken pipe while fetching",
        "Error: exadev/agent-shim/agent-shim: Broken pipe.",
        "Broken pipe",
        "agent-shim: Broken pipe",
        "saw exadev/agent-shim/agent-shim: Broken pipe in the output",
        "Error: No available formula",
        "\u{1B}[31mError:\u{1B}[0m exadev/agent-shim/other: Broken pipe",
        "\u{1B}[31mWarning:\u{1B}[0m exadev/agent-shim/agent-shim: Broken pipe",
        "\u{1B}[31mError:\u{1B}[0m exadev/agent-shim/agent-shim: Broken pipe now",
        "\u{1B}[Error: exadev/agent-shim/agent-shim: Broken pipe",
    ];
    for line in near_misses {
        let step = brew_step(
            &[
                ("FAKE_INSTALL_STATUS", "1"),
                ("FAKE_INSTALL_ERR", line),
                ("FAKE_INSTALLED", EXPECTED),
            ],
            Tap::Complete,
            AGENT_SHIM,
        );
        assert_eq!(step.status, Some(1), "{line}: {}", step.output);
        assert!(step.output.contains(line), "{line}: {}", step.output);
        assert!(
            step.output
                .contains("brew install ExaDev/agent-shim/agent-shim failed with status 1"),
            "{line}: {}",
            step.output
        );
    }
}

#[test]
fn the_install_signature_counts_among_other_lines_and_only_with_status_one() {
    let base = [
        ("GITHUB_ACTIONS", "true"),
        ("FAKE_OFAIL", OFAIL),
        ("FAKE_INSTALLED", EXPECTED),
    ];
    let among = brew_step(
        &with(
            &base,
            &[
                ("FAKE_INSTALL_STATUS", "1"),
                (
                    "FAKE_INSTALL_OUT",
                    "==> Installing agent-shim\nsome other line",
                ),
            ],
        ),
        Tap::Complete,
        AGENT_SHIM,
    );
    assert_eq!(among.status, Some(0), "{}", among.output);
    let another = brew_step(
        &with(&base, &[("FAKE_INSTALL_STATUS", "2")]),
        Tap::Complete,
        AGENT_SHIM,
    );
    assert_eq!(another.status, Some(2), "{}", another.output);
    // Exit 141 is the tap's signature, which prints nothing: the install does not take it.
    let signal = brew_step(
        &[
            ("FAKE_INSTALL_STATUS", SIGPIPE_STATUS),
            ("FAKE_INSTALLED", EXPECTED),
        ],
        Tap::Complete,
        AGENT_SHIM,
    );
    assert_eq!(signal.status, Some(141), "{}", signal.output);
}

#[test]
fn the_installed_version_is_judged_whatever_brew_said() {
    let installed = ("FAKE_INSTALLED", EXPECTED);
    let warned = brew_step(
        &[installed, ("FAKE_WARNING", "DeprecationWarning: punycode")],
        Tap::Complete,
        AGENT_SHIM,
    );
    assert_eq!(warned.status, Some(0), "{}", warned.output);
    let wrong = brew_step(
        &[
            installed,
            ("FAKE_REPORTS", "12.1.0"),
            ("FAKE_WARNING", "DeprecationWarning: something"),
        ],
        Tap::Complete,
        AGENT_SHIM,
    );
    assert_eq!(wrong.status, Some(1), "{}", wrong.output);
    assert!(
        wrong.output.contains("reports version 12.1.0"),
        "{}",
        wrong.output
    );
    assert!(
        wrong.output.contains("DeprecationWarning: something"),
        "{}",
        wrong.output
    );
    let untagged = brew_step(&[installed, ("RELEASE_TAG", "")], Tap::Complete, AGENT_SHIM);
    assert_ne!(untagged.status, Some(0), "{}", untagged.output);
    let bare = brew_step(
        &[installed, ("RELEASE_TAG", EXPECTED)],
        Tap::Complete,
        AGENT_SHIM,
    );
    assert_eq!(bare.status, Some(0), "{}", bare.output);
}

#[test]
fn a_formula_with_no_tap_passes_when_brew_lists_it_and_its_binary_is_in_place() {
    let env = [("FAKE_INSTALLED", EXPECTED), ("RELEASE_TAG", "")];
    let step = brew_step(&env, Tap::Complete, ["", "tmux"]);
    assert_eq!(step.status, Some(0), "{}", step.output);
    assert!(!step.calls.contains("tap"), "{}", step.calls);
    assert!(step.calls.contains("install tmux"), "{}", step.calls);
    assert!(
        step.output.contains("tmux is installed."),
        "{}",
        step.output
    );
    let unlisted = brew_step(&[("RELEASE_TAG", "")], Tap::Complete, ["", "tmux"]);
    assert_eq!(unlisted.status, Some(1), "{}", unlisted.output);
    let unlinked = brew_step(&env, Tap::Complete, ["", "other"]);
    assert_eq!(unlinked.status, Some(1), "{}", unlinked.output);
    assert!(
        unlinked.output.contains("expected other to be installed"),
        "{}",
        unlinked.output
    );
}

#[test]
fn a_tap_broken_pipe_is_done_only_when_the_tap_is_in_place() {
    let installed = ("FAKE_INSTALLED", EXPECTED);
    let signal = [("FAKE_TAP_STATUS", SIGPIPE_STATUS), installed];
    let done = brew_step(&signal, Tap::Complete, AGENT_SHIM);
    assert_eq!(done.status, Some(0), "{}", done.output);
    let absent = brew_step(&signal, Tap::Absent, AGENT_SHIM);
    assert_eq!(absent.status, Some(141), "{}", absent.output);
    assert!(
        absent.output.contains("brew tap ExaDev/agent-shim failed"),
        "{}",
        absent.output
    );
    let printed = [
        ("FAKE_TAP_STATUS", "1"),
        ("FAKE_TAP_OUT", TAP_PRECEDING_LINE),
        ("FAKE_TAP_OFAIL", TAP_OFAIL),
        installed,
    ];
    for rendering in RENDERINGS {
        let step = brew_step(&with(rendering, &printed), Tap::Complete, AGENT_SHIM);
        assert_eq!(step.status, Some(0), "{}", step.output);
        assert!(
            step.output.contains("brew tap ended with a broken pipe"),
            "{}",
            step.output
        );
        assert!(step.calls.contains("install"), "{}", step.calls);
    }
    for state in [Tap::Absent, Tap::NoCommit, Tap::NoFormula] {
        let step = brew_step(&with(RENDERINGS[0], &printed), state, AGENT_SHIM);
        assert_eq!(step.status, Some(1), "{state:?}: {}", step.output);
        assert!(
            step.output
                .contains("brew tap ExaDev/agent-shim failed with status 1"),
            "{state:?}: {}",
            step.output
        );
        assert!(!step.calls.contains("install"), "{state:?}: {}", step.calls);
    }
}

#[test]
fn a_near_miss_is_not_the_tap_signature() {
    let near_misses = [
        "::error::Broken pipe while cloning",
        "Error: Broken pipe.",
        "::error::broken pipe",
        "Warning: Broken pipe",
        "##[error]Broken pipe",
        "saw Broken pipe in the output",
        "Error: repository not found",
        "::error::exadev/agent-shim/agent-shim: Broken pipe",
        "\u{1B}[31mError:\u{1B}[0m Broken pipe now",
    ];
    for line in near_misses {
        let step = brew_step(
            &[
                ("FAKE_TAP_STATUS", "1"),
                ("FAKE_TAP_OUT", line),
                ("FAKE_INSTALLED", EXPECTED),
            ],
            Tap::Complete,
            AGENT_SHIM,
        );
        assert_eq!(step.status, Some(1), "{line}: {}", step.output);
        assert!(step.output.contains(line), "{line}: {}", step.output);
        assert!(!step.calls.contains("install"), "{line}: {}", step.calls);
    }
}

/// A stand-in for the built binary: `provider add` succeeds, `doctor --json` prints the report `STUB_MODE` names and exits 1 as the real doctor does for findings unrelated to a runner, and it leaves a directory the script's cleanup cannot remove.
const DOCTOR_STUB: &str = r#"#!/bin/sh
case "$1" in
  provider) mkdir -p "$AGENT_SHIM_HOME/locked" && : > "$AGENT_SHIM_HOME/locked/held" && chmod 500 "$AGENT_SHIM_HOME/locked"; exit 0 ;;
esac
case "$STUB_MODE" in
  valid) printf '{"findings":[{"section":"provider","severity":"pass","subject":"smoke-live","message":"ok"},{"section":"provider","severity":"fail","subject":"smoke-closed","message":"could not connect"}],"ok":false}\n' ;;
  live-unreachable) printf '{"findings":[{"section":"provider","severity":"fail","subject":"smoke-live","message":"could not connect"},{"section":"provider","severity":"fail","subject":"smoke-closed","message":"could not connect"}],"ok":false}\n' ;;
  closed-unreported) printf '{"findings":[{"section":"provider","severity":"pass","subject":"smoke-live","message":"ok"}],"ok":false}\n' ;;
  none) echo "agent-shim: died before reporting" >&2 ;;
esac
exit 1
"#;

#[test]
fn the_dial_smoke_script_judges_the_doctor_report() {
    let available = Command::new("pwsh")
        .args(["-NoProfile", "-Command", "exit 0"])
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        // Every hosted runner has PowerShell, so its absence there is a failure; a developer's machine need not have it.
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "pwsh is missing on a runner"
        );
        eprintln!("pwsh is not on PATH, so the dial smoke script was not run");
        return;
    }
    let script = repository_file(".github/actions/dial-smoke/dial-smoke.ps1");
    for (mode, passes) in [
        ("valid", true),
        ("live-unreachable", false),
        ("closed-unreported", false),
        ("none", false),
    ] {
        let world = Scratch::new();
        let stub = world.0.join("agent-shim-stub.sh");
        executable(&stub, DOCTOR_STUB);
        let temporary = world.0.join("tmp");
        fs::create_dir_all(&temporary).expect("mkdir tmp");
        let result = Command::new("pwsh")
            .args(["-NoProfile", "-Command"])
            .arg(format!(
                ". '{}' -Binary '{}'",
                script.display(),
                stub.display()
            ))
            .env("STUB_MODE", mode)
            .env("TMPDIR", &temporary)
            .output()
            .expect("run pwsh");
        assert_eq!(result.status.success(), passes, "{mode}: {}", text(&result));
    }
}
