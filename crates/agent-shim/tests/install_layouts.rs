//! The `claude` shim, `doctor` and the launcher of the real binary in the directory layouts installers leave, with the search path under the name the platform gives it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

/// The search path variable as the system spells it: Windows names it `Path`, and only looks it up without regard to case.
const SEARCH_PATH: &str = if cfg!(windows) { "Path" } else { "PATH" };

/// The start of what the launcher prints when the only `claude` on the search path is this tool's own.
const NO_CLAUDE: &str = "Could not find a claude binary";

/// What a Windows process needs from the system to start at all.
const SYSTEM_VARIABLES: [&str; 3] = ["SystemRoot", "TEMP", "TMP"];

fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn place(path: &Path, contents: &[u8]) {
    fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    fs::write(path, contents).expect("write");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
}

/// An installation: the real executable in a directory that is not on the search path, and what the installer put on it.
struct Install {
    root: PathBuf,
    real: PathBuf,
    on_path: PathBuf,
}

impl Install {
    fn new(label: &str, real_dir: &str, on_path: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = agent_shim_host::real_path(&std::env::temp_dir()).expect("temp dir");
        let root = temp.join(format!("agent-shim-{label}-{}-{id}", std::process::id()));
        let real = real_dir
            .split('/')
            .fold(root.clone(), |dir, name| dir.join(name))
            .join(executable("agent-shim"));
        fs::create_dir_all(real.parent().expect("a parent")).expect("mkdir");
        fs::copy(env!("CARGO_BIN_EXE_agent-shim"), &real).expect("copy the binary");
        let on_path = root.join(on_path);
        fs::create_dir_all(&on_path).expect("mkdir");
        fs::create_dir_all(root.join("home")).expect("mkdir");
        Self {
            root,
            real,
            on_path,
        }
    }

    /// Scoop's layout: `shims` holds a program of Scoop's own that starts the real executable by its absolute path.
    fn scoop(label: &str) -> Self {
        let install = Self::new(label, "scoop/apps/agent-shim/current", "shims");
        place(
            &install.on_path.join(executable("agent-shim")),
            b"a forwarding program",
        );
        install
    }

    fn shim(&self) -> PathBuf {
        self.on_path.join(executable("claude"))
    }

    fn run_on(&self, program: &Path, args: &[&str], dirs: &[&Path]) -> Output {
        let home = self.root.join("home");
        let mut command = Command::new(program);
        command.args(args).current_dir(&home).env_clear();
        for name in SYSTEM_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env(
                SEARCH_PATH,
                std::env::join_paths(dirs).expect("a search path"),
            )
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("AGENT_SHIM_HOME", self.root.join("state"))
            .output()
            .expect("the program starts")
    }

    /// Runs `program` as the installer's forwarder does, by absolute path.
    fn run(&self, program: &Path, args: &[&str]) -> Output {
        self.run_on(program, args, &[&self.on_path])
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn said(output: &Output) -> String {
    format!("{}{}", text(&output.stdout), text(&output.stderr))
}

#[test]
fn install_layout_scoop_puts_claude_beside_the_forwarder_and_takes_it_away() {
    let install = Install::scoop("scoop");

    let enabled = install.run(&install.real, &["shim", "enable"]);
    assert!(enabled.status.success(), "{}", said(&enabled));
    assert_eq!(text(&enabled.stderr), "");
    assert_eq!(
        text(&enabled.stdout).trim_end(),
        format!(
            "Installed `claude` at {} (hardlink).",
            install.shim().display()
        )
    );
    assert!(!install.real.with_file_name(executable("claude")).exists());
    assert_eq!(
        fs::read(install.shim()).expect("the shim"),
        fs::read(&install.real).expect("the real executable"),
        "the shim is the real executable, not the forwarder"
    );

    let again = install.run(&install.real, &["shim", "enable"]);
    assert!(
        text(&again.stdout).starts_with("Reinstalled `claude` at "),
        "{}",
        said(&again)
    );

    let launched = install.run(&install.shim(), &["--version"]);
    assert!(!launched.status.success(), "{}", said(&launched));
    assert!(said(&launched).contains(NO_CLAUDE), "{}", said(&launched));

    let disabled = install.run(&install.real, &["shim", "disable"]);
    assert!(disabled.status.success(), "{}", said(&disabled));
    assert!(!install.shim().exists());
}

#[test]
fn install_layout_scoop_passes_doctors_path_check() {
    let install = Install::scoop("scoop-doctor");
    install.run(&install.real, &["shim", "enable"]);
    let report = text(&install.run(&install.real, &["doctor"]).stdout);
    assert!(
        report.contains(&format!(
            "`agent-shim` on PATH resolves to this running executable, {}.",
            install.on_path.join(executable("agent-shim")).display()
        )),
        "{report}"
    );
    assert!(!report.contains("is not on PATH"), "{report}");
}

#[test]
fn install_layout_another_claude_on_the_search_path_is_found_past_the_shim() {
    let install = Install::scoop("scoop-foreign");
    install.run(&install.real, &["shim", "enable"]);
    let elsewhere = install.root.join("elsewhere");
    let foreign = elsewhere.join(executable("claude"));
    place(&foreign, b"another program");
    let report = text(
        &install
            .run_on(&install.real, &["doctor"], &[&install.on_path, &elsewhere])
            .stdout,
    );
    // Windows finds the program by an extension of PATHEXT, which is written in capitals.
    assert!(
        report
            .to_lowercase()
            .contains(&foreign.to_string_lossy().to_lowercase()),
        "{report}"
    );
}

/// An update leaves the shim with the earlier version's contents, so only the record says whose it is.
#[test]
fn install_layout_a_shim_an_update_left_behind_is_never_launched() {
    let install = Install::scoop("scoop-stale");
    install.run(&install.real, &["shim", "enable"]);
    fs::remove_file(install.shim()).expect("remove the link");
    place(&install.shim(), b"the earlier version");
    let launched = install.run(&install.real, &["run", "--version"]);
    assert!(said(&launched).contains(NO_CLAUDE), "{}", said(&launched));
}

/// npm puts a script on the search path and the executable inside `node_modules`, where a `claude.exe` would not be found.
#[cfg(windows)]
#[test]
fn install_layout_npm_on_windows_is_refused() {
    let install = Install::new("npm", "npm/node_modules/agent-shim/bin", "npm");
    place(&install.on_path.join("agent-shim.cmd"), b"@echo off\r\n");
    let refused = install.run(&install.real, &["shim", "enable", "--force"]);
    assert!(!refused.status.success(), "{}", said(&refused));
    assert!(
        said(&refused).contains("Cannot create a working `claude` command"),
        "{}",
        said(&refused)
    );
}
