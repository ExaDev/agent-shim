//! `parity`: the commands the binary implements itself do what the TypeScript does.
//!
//! Each scenario of the files under `parity/` is a list of command lines run in order in a home directory of its own, once with the native commands on and once with every command handed to the TypeScript executable. After each step the exit status, both output streams and everything the commands left on disk (names, kinds, permissions, link targets and contents) are compared. The two runs use the same directory path one after the other, so a path in an answer needs no allowance; only values that differ between any two runs, the time and random identifiers, are reduced to a placeholder first.
//!
//! The binary must be able to answer natively: a command it hands over even with the native commands on would compare the TypeScript with itself, so the native side is given an executable that reports the hand-over and fails, and such a step is reported as not implemented and not as equal.
//!
//! A scenario that launches a client names the programs it may find in `tools`: `PATH` is then a directory of this task's own, holding a stand-in `claude` and `codex` that report how they were started, so no real client can be reached.
//!
//! Linux only. On macOS the identity commands ask the login Keychain, which belongs to the person running the task and not to the scenario's home directory.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::error::TaskError;

/// What the stand-in for the TypeScript executable prints when the native side hands a command over.
const HANDED_OVER: &str = "parity: handed over";

/// The exit status of that stand-in.
const HANDED_OVER_STATUS: i32 = 97;

/// Digits in a time in milliseconds since the epoch, for every date from 2001 to 2286.
const EPOCH_MILLISECOND_DIGITS: usize = 13;

/// The lengths of the groups of a UUID.
const UUID_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

/// The directory a binary extracts the TypeScript executable to, which only one of the two runs does.
const DELEGATE_DIRECTORY: &str = "delegate";

/// The first word of a step run under the client's own name instead of this tool's, in a scenario that names its `tools`.
const CLIENT_NAME: &str = "claude";

/// The other client a scenario's `PATH` may hold, which is only ever launched through `run`.
const CODEX_NAME: &str = "codex";

/// What a value of `env` or the content of a file writes for the scenario's root, whose path is only known when the task runs.
const ROOT_PLACEHOLDER: &str = "$ROOT";
/// Stands in a scenario's environment for the process id of this task, which is the parent of every command it runs.
const PARENT_PLACEHOLDER: &str = "$PARENT_PID";

/// The programs a launching step needs from the `PATH` of whoever runs the task: what the stand-in client and the TypeScript side run on, and what a launch asks questions of.
const TOOLS: [&str; 4] = ["node", "git", "sh", "ps"];

/// The stand-in for either client, run by `node`, whose path is written ahead of it as its interpreter.
const FAKE_CLIENT: &str = include_str!("parity_client.js");

/// Which programs a scenario's `PATH` holds.
#[derive(Clone, Copy)]
enum Tools {
    /// The stand-in clients and the programs of [`TOOLS`].
    Client,
    /// The programs of [`TOOLS`] alone, so no client is found.
    NoClient,
    /// This binary under the client's name, ahead of the stand-in: what an enabled shim leaves on `PATH`.
    Shim,
}

/// Files put in place before the first step, by path relative to the scenario's root, the command lines, and for a launching scenario the programs and variables they run with.
struct Scenario {
    name: String,
    files: BTreeMap<String, String>,
    steps: Vec<Vec<String>>,
    env: BTreeMap<String, String>,
    tools: Option<Tools>,
    /// Paths relative to the root where the stand-in client is also installed.
    clients: Vec<String>,
}

/// What one step answered and left behind.
#[derive(PartialEq, Eq)]
struct Observed {
    status: Option<i32>,
    stdout: String,
    stderr: String,
    tree: BTreeMap<String, String>,
}

/// Runs every scenario whose name contains `only`, or all of them, and returns one line per difference.
///
/// # Errors
///
/// Returns [`TaskError`] when the scenarios cannot be read, a run cannot be started, or no scenario was selected.
pub fn run(binary: &Path, typescript: &Path, only: Option<&str>) -> Result<Vec<String>, TaskError> {
    if !cfg!(target_os = "linux") {
        return Err(TaskError::Build(
            "parity runs on Linux only: elsewhere the identity commands reach the login Keychain of whoever runs it"
                .to_owned(),
        ));
    }
    let scenarios: Vec<Scenario> = read_scenarios()?
        .into_iter()
        .filter(|scenario| only.is_none_or(|part| scenario.name.contains(part)))
        .collect();
    if scenarios.is_empty() {
        return Err(TaskError::Build("no scenario was selected".to_owned()));
    }
    let base = std::env::temp_dir().join(format!("agent-shim-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    create(&base)?;
    let stand_in = base.join("handed-over.sh");
    write_executable(
        &stand_in,
        &format!("#!/bin/sh\necho '{HANDED_OVER}' >&2\nexit {HANDED_OVER_STATUS}\n"),
    )?;
    install_tools(&base, binary)?;
    let mut problems = Vec::new();
    let mut steps = 0;
    let mut equal = 0;
    for scenario in &scenarios {
        let native = observe(scenario, &base, binary, &stand_in, true)?;
        let reference = observe(scenario, &base, binary, typescript, false)?;
        for ((step, left), right) in scenario.steps.iter().zip(&native).zip(&reference) {
            steps += 1;
            match differences(left, right) {
                found if found.is_empty() => equal += 1,
                found => problems.push(format!("{}: `{}`\n{found}", scenario.name, step.join(" "))),
            }
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    eprintln!(
        "parity: {} scenarios, {steps} steps, {equal} equal, {} different",
        scenarios.len(),
        problems.len()
    );
    Ok(problems)
}

/// The directories a launching scenario's `PATH` is made of, beside the scenario's root so that no answer depends on where they are.
fn install_tools(base: &Path, binary: &Path) -> Result<(), TaskError> {
    let client = base.join("client");
    let bare = base.join("bare");
    let shim = base.join("shim");
    for directory in [&client, &bare, &shim] {
        create(directory)?;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for tool in TOOLS {
        let found = std::env::split_paths(&path)
            .map(|directory| directory.join(tool))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| TaskError::Build(format!("{tool} is not on PATH")))?;
        link(&found, &client.join(tool))?;
        link(&found, &bare.join(tool))?;
    }
    for name in [CLIENT_NAME, CODEX_NAME] {
        write_executable(&client.join(name), &fake_client(&bare))?;
    }
    link(binary, &shim.join(CLIENT_NAME))
}

/// The stand-in client's text, naming the `node` beside it as its interpreter.
fn fake_client(tools: &Path) -> String {
    format!("#!{}\n{FAKE_CLIENT}", tools.join("node").display())
}

fn link(target: &Path, at: &Path) -> Result<(), TaskError> {
    let fault = |source| TaskError::Io {
        path: at.to_path_buf(),
        source,
    };
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, at).map_err(fault)
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(target, at).map(drop).map_err(fault)
    }
}

/// The scenarios of every file under `parity/`, one file per command group.
fn read_scenarios() -> Result<Vec<Scenario>, TaskError> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("parity");
    let fault = |path: &Path, source| TaskError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut files = std::fs::read_dir(&directory)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.path()))
                .collect::<Result<Vec<PathBuf>, _>>()
        })
        .map_err(|source| fault(&directory, source))?;
    files.sort();
    let mut scenarios = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).map_err(|source| fault(&file, source))?;
        scenarios.extend(parse_scenarios(&text)?);
    }
    Ok(scenarios)
}

fn parse_scenarios(text: &str) -> Result<Vec<Scenario>, TaskError> {
    let malformed = |detail: &str| TaskError::Json {
        what: "parity scenarios".to_owned(),
        detail: detail.to_owned(),
    };
    let document: Value =
        serde_json::from_str(text).map_err(|error| malformed(&error.to_string()))?;
    let Value::Array(entries) = document else {
        return Err(malformed("not a list"));
    };
    entries
        .iter()
        .map(|entry| {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| malformed("a scenario has no name"))?
                .to_owned();
            let files = match entry.get("files") {
                None => BTreeMap::new(),
                Some(Value::Object(files)) => files
                    .iter()
                    .map(|(path, content)| {
                        let text = match content {
                            Value::String(text) => text.clone(),
                            document => format!("{document}\n"),
                        };
                        (path.clone(), text)
                    })
                    .collect(),
                Some(_) => return Err(malformed(&format!("{name}: files is not an object"))),
            };
            let steps = entry
                .get("steps")
                .and_then(Value::as_array)
                .filter(|steps| !steps.is_empty())
                .ok_or_else(|| malformed(&format!("{name}: no steps")))?
                .iter()
                .map(|step| {
                    step.as_array()?
                        .iter()
                        .map(|word| word.as_str().map(str::to_owned))
                        .collect::<Option<Vec<String>>>()
                })
                .collect::<Option<Vec<Vec<String>>>>()
                .ok_or_else(|| malformed(&format!("{name}: a step is not a list of words")))?;
            let env = match entry.get("env") {
                None => BTreeMap::new(),
                Some(env) => env
                    .as_object()
                    .and_then(|env| {
                        env.iter()
                            .map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                            .collect()
                    })
                    .ok_or_else(|| malformed(&format!("{name}: env is not text by name")))?,
            };
            let tools = match entry.get("tools").map(Value::as_str) {
                None => None,
                Some(Some("client")) => Some(Tools::Client),
                Some(Some("no client")) => Some(Tools::NoClient),
                Some(Some("shim")) => Some(Tools::Shim),
                Some(_) => return Err(malformed(&format!("{name}: unknown tools"))),
            };
            let clients = match entry.get("clients") {
                None => Vec::new(),
                Some(clients) => clients
                    .as_array()
                    .and_then(|paths| {
                        paths
                            .iter()
                            .map(|path| path.as_str().map(str::to_owned))
                            .collect()
                    })
                    .ok_or_else(|| malformed(&format!("{name}: clients is not a list of paths")))?,
            };
            Ok(Scenario {
                name,
                files,
                steps,
                env,
                tools,
                clients,
            })
        })
        .collect()
}

/// Runs a scenario's steps in a fresh home at the same path as the other side's, and records each.
fn observe(
    scenario: &Scenario,
    base: &Path,
    binary: &Path,
    delegate: &Path,
    native: bool,
) -> Result<Vec<Observed>, TaskError> {
    let root = base.join("root");
    let _ = std::fs::remove_dir_all(&root);
    let project = root.join("project");
    create(&root.join("home/.claude"))?;
    create(&project)?;
    let root_text = root.to_string_lossy().into_owned();
    for (path, content) in &scenario.files {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            create(parent)?;
        }
        std::fs::write(&target, content.replace(ROOT_PLACEHOLDER, &root_text)).map_err(
            |source| TaskError::Io {
                path: target.clone(),
                source,
            },
        )?;
    }
    for path in &scenario.clients {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            create(parent)?;
        }
        write_executable(&target, &fake_client(&base.join("bare")))?;
    }
    let path = match scenario.tools {
        None => std::env::var_os("PATH").unwrap_or_default(),
        Some(Tools::Client) => base.join("client").into_os_string(),
        Some(Tools::NoClient) => base.join("bare").into_os_string(),
        Some(Tools::Shim) => std::env::join_paths([base.join("shim"), base.join("client")])
            .map_err(|error| TaskError::Build(error.to_string()))?,
    };
    scenario
        .steps
        .iter()
        .map(|step| {
            let parent = std::process::id().to_string();
            let mut command = Command::new(binary);
            let mut words = step.as_slice();
            #[cfg(unix)]
            if scenario.tools.is_some()
                && let Some((first, rest)) = step.split_first()
                && first == CLIENT_NAME
            {
                std::os::unix::process::CommandExt::arg0(&mut command, CLIENT_NAME);
                words = rest;
            }
            let output = command
                .args(words)
                .current_dir(&project)
                .env_clear()
                .env("HOME", root.join("home"))
                .env("PATH", &path)
                .env("TZ", "UTC")
                .env("LANG", "en_US.UTF-8")
                .env("NO_COLOR", "1")
                .env("AGENT_SHIM_TS_EXECUTABLE", delegate)
                .envs(native.then_some(("AGENT_SHIM_NATIVE", "1")))
                .envs(scenario.env.iter().map(|(name, value)| {
                    let value = value.replace(ROOT_PLACEHOLDER, &root_text);
                    (name, value.replace(PARENT_PLACEHOLDER, &parent))
                }))
                .stdin(Stdio::null())
                .output()
                .map_err(|source| TaskError::Io {
                    path: binary.to_path_buf(),
                    source,
                })?;
            let mut tree = BTreeMap::new();
            snapshot(&root, &root, &mut tree)?;
            Ok(Observed {
                status: output.status.code(),
                stdout: settle(&String::from_utf8_lossy(&output.stdout)),
                stderr: settle(&String::from_utf8_lossy(&output.stderr)),
                tree,
            })
        })
        .collect()
}

/// Records everything under `directory` by its path relative to `root`.
fn snapshot(
    root: &Path,
    directory: &Path,
    tree: &mut BTreeMap<String, String>,
) -> Result<(), TaskError> {
    let fault = |path: &Path, source| TaskError::Io {
        path: path.to_path_buf(),
        source,
    };
    for entry in std::fs::read_dir(directory).map_err(|source| fault(directory, source))? {
        let path = entry.map_err(|source| fault(directory, source))?.path();
        if path
            .file_name()
            .is_some_and(|name| name == DELEGATE_DIRECTORY)
        {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|source| fault(&path, source))?;
        let described = if metadata.is_symlink() {
            let target = std::fs::read_link(&path).map_err(|source| fault(&path, source))?;
            format!("link to {}", target.display())
        } else if metadata.is_dir() {
            format!("directory {}", mode_of(&metadata))
        } else {
            let bytes = std::fs::read(&path).map_err(|source| fault(&path, source))?;
            format!(
                "file {}\n{}",
                mode_of(&metadata),
                settle(&String::from_utf8_lossy(&bytes))
            )
        };
        let name = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        tree.insert(settle(&name), described);
        if metadata.is_dir() {
            snapshot(root, &path, tree)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    format!("{:o}", metadata.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_: &std::fs::Metadata) -> String {
    String::new()
}

/// `text` with every time and random identifier reduced to a placeholder: a time written as RFC 3339 in UTC, a run of exactly [`EPOCH_MILLISECOND_DIGITS`] digits, and a UUID.
fn settle(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut settled = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(&character) = characters.get(at) {
        let bounded = at
            .checked_sub(1)
            .and_then(|before| characters.get(before))
            .is_none_or(|before| !before.is_ascii_alphanumeric());
        let rest = &characters[at..];
        let found = if bounded {
            uuid_length(rest)
                .map(|length| (length, "<uuid>"))
                .or_else(|| time_length(rest).map(|length| (length, "<time>")))
                .or_else(|| milliseconds_length(rest).map(|length| (length, "<milliseconds>")))
        } else {
            None
        };
        if let Some((length, placeholder)) = found {
            settled.push_str(placeholder);
            at += length;
        } else {
            settled.push(character);
            at += 1;
        }
    }
    settled
}

fn ends_at(characters: &[char], length: usize) -> bool {
    characters
        .get(length)
        .is_none_or(|after| !after.is_ascii_alphanumeric())
}

fn uuid_length(characters: &[char]) -> Option<usize> {
    let mut at = 0;
    for (index, group) in UUID_GROUPS.iter().enumerate() {
        if index > 0 {
            if characters.get(at) != Some(&'-') {
                return None;
            }
            at += 1;
        }
        let digits = characters.get(at..at + group)?;
        if !digits.iter().all(char::is_ascii_hexdigit) {
            return None;
        }
        at += group;
    }
    ends_at(characters, at).then_some(at)
}

fn milliseconds_length(characters: &[char]) -> Option<usize> {
    let length = characters
        .iter()
        .take_while(|character| character.is_ascii_digit())
        .count();
    (length == EPOCH_MILLISECOND_DIGITS && ends_at(characters, length)).then_some(length)
}

fn time_length(characters: &[char]) -> Option<usize> {
    const SHAPE: &str = "dddd-dd-ddTdd:dd:dd";
    let mut at = 0;
    for expected in SHAPE.chars() {
        let actual = characters.get(at)?;
        let matches = if expected == 'd' {
            actual.is_ascii_digit()
        } else {
            *actual == expected
        };
        if !matches {
            return None;
        }
        at += 1;
    }
    if characters.get(at) == Some(&'.') {
        at += 1;
        at += characters[at..]
            .iter()
            .take_while(|character| character.is_ascii_digit())
            .count();
    }
    (characters.get(at) == Some(&'Z')).then_some(at + 1)
}

/// Every way the native answer differs from the TypeScript's, one indented block each; empty when it does not.
fn differences(native: &Observed, reference: &Observed) -> String {
    if native.status == Some(HANDED_OVER_STATUS) && native.stderr.contains(HANDED_OVER) {
        return "  not implemented natively\n".to_owned();
    }
    let mut found = String::new();
    if native.status != reference.status {
        let _ = writeln!(
            found,
            "  exit status: {:?}, TypeScript {:?}",
            native.status, reference.status
        );
    }
    for (stream, left, right) in [
        ("stdout", &native.stdout, &reference.stdout),
        ("stderr", &native.stderr, &reference.stderr),
    ] {
        describe(&mut found, stream, Some(left), Some(right));
    }
    let paths: std::collections::BTreeSet<&String> =
        native.tree.keys().chain(reference.tree.keys()).collect();
    for path in paths {
        describe(
            &mut found,
            path,
            native.tree.get(path),
            reference.tree.get(path),
        );
    }
    found
}

/// Notes the first line on which two texts differ.
fn describe(found: &mut String, what: &str, native: Option<&String>, reference: Option<&String>) {
    let (left, right) = match (native, reference) {
        (Some(left), Some(right)) => (left, right),
        (Some(_), None) => {
            let _ = writeln!(found, "  {what}: only the native run left it");
            return;
        }
        (None, _) => {
            let _ = writeln!(found, "  {what}: only the TypeScript run left it");
            return;
        }
    };
    if left == right {
        return;
    }
    let mut lefts = left.lines();
    let mut rights = right.lines();
    let mut number = 0;
    loop {
        number += 1;
        match (lefts.next(), rights.next()) {
            (None, None) => {
                let _ = writeln!(found, "  {what}: the final line break differs");
                return;
            }
            (ours, theirs) if ours != theirs => {
                let shown = |line: Option<&str>| {
                    line.map_or_else(|| "nothing".to_owned(), |line| format!("{line:?}"))
                };
                let _ = writeln!(
                    found,
                    "  {what}, line {number}:\n    native     {}\n    TypeScript {}",
                    shown(ours),
                    shown(theirs)
                );
                return;
            }
            _ => {}
        }
    }
}

fn create(path: &Path) -> Result<(), TaskError> {
    std::fs::create_dir_all(path).map_err(|source| TaskError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn write_executable(path: &PathBuf, content: &str) -> Result<(), TaskError> {
    let fault = |source| TaskError::Io {
        path: path.clone(),
        source,
    };
    std::fs::write(path, content).map_err(fault)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(fault)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(status: i32, stdout: &str, stderr: &str, tree: &[(&str, &str)]) -> Observed {
        Observed {
            status: Some(status),
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            tree: tree
                .iter()
                .map(|(path, content)| ((*path).to_owned(), (*content).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn settles_only_what_two_runs_cannot_share() {
        assert_eq!(
            settle(
                r#"{"at":"2026-01-02T03:04:05.678Z","ms":1767323045678,"id":"0f0e0d0c-0b0a-4908-8706-050403020100"}"#
            ),
            r#"{"at":"<time>","ms":<milliseconds>,"id":"<uuid>"}"#
        );
        for kept in [
            "2026-01-02",
            "123456789012",
            "12345678901234",
            "x1767323045678",
            "09:00/Europe/London",
        ] {
            assert_eq!(settle(kept), kept);
        }
    }

    #[test]
    fn reports_each_kind_of_difference_and_nothing_for_equal_answers() {
        let same = || observed(0, "a\nb\n", "", &[("f", "file 600\nx\n")]);
        assert_eq!(differences(&same(), &same()), "");
        for (other, expected) in [
            (
                observed(1, "a\nb\n", "", &[("f", "file 600\nx\n")]),
                "exit status",
            ),
            (
                observed(0, "a\nc\n", "", &[("f", "file 600\nx\n")]),
                "stdout, line 2",
            ),
            (
                observed(0, "a\nb", "", &[("f", "file 600\nx\n")]),
                "final line break",
            ),
            (
                observed(0, "a\nb\n", "w", &[("f", "file 600\nx\n")]),
                "stderr, line 1",
            ),
            (
                observed(0, "a\nb\n", "", &[("f", "file 644\nx\n")]),
                "f, line 1",
            ),
            (observed(0, "a\nb\n", "", &[]), "only the native run"),
        ] {
            let found = differences(&same(), &other);
            assert!(found.contains(expected), "{expected}: {found}");
        }
    }

    #[test]
    fn a_command_handed_over_is_never_equal() {
        let handed = || observed(HANDED_OVER_STATUS, "", HANDED_OVER, &[]);
        assert!(differences(&handed(), &handed()).contains("not implemented natively"));
    }

    #[test]
    fn every_scenario_reads_and_its_name_is_its_own() {
        let scenarios = read_scenarios().expect("the scenarios read");
        let names: std::collections::BTreeSet<&str> = scenarios
            .iter()
            .map(|scenario| scenario.name.as_str())
            .collect();
        assert_eq!(names.len(), scenarios.len());
        assert!(parse_scenarios(r#"[{"name":"x","steps":[]}]"#).is_err());
    }
}
