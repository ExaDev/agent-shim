//! The effects of the verification: the registry, the candidate build, the labs and the door's verbs.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_shim_core::version_discovery::RC_SESSION_COMMAND_VERIFIED_VERSIONS;
use agent_shim_net::http_client::fetch_bytes_following_redirects;
use serde_json::Value;

use super::pure::{
    self, CheckResult, Expect, LAB_CHECKS, binary_package_name, judge, matches_integrity,
    newer_than_verified, newest, package_url, pending_request_ids, published_versions, report,
    tarball, version_url, with_versions,
};
use crate::js;
use crate::lab::pure::{Env, Route, STATE_FILE, State, base_env, layout};
use crate::lab::resolve;

const USAGE: &str = "usage: agent-shim-dev verify-claude-code verify <version> --dir <work-dir> [--keep] | candidates | newest | record <version>...";

/// The public npm registry, which publishes Claude Code.
const REGISTRY: &str = "https://registry.npmjs.org";
/// How long one registry download may take: a release's binary is large.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// The largest registry answer held: several times a release's compressed binary.
const MAX_DOWNLOAD_BYTES: usize = 1 << 30;
/// How long each verb waits for the session's answer: a goal set's first turn and a compaction each run a model call on the mock, which answers at once, so this bounds a session that stopped answering rather than any work.
const VERB_WAIT_MS: &str = "120000";
/// How often the run looks for a permission request to deny while a verb waits: the mock's first answer in a conversation is a tool call that asks for one.
const DENY_POLL: Duration = Duration::from_secs(1);

const RUST_VERSIONS: &str = "rust/crates/agent-shim-core/src/version_discovery.rs";
const TYPESCRIPT_VERSIONS: &str = "src/supervise/verifiedVersions.ts";
const DOCUMENT: &str = "docs/rc-slash-commands.md";

/// The checkout the run is made from.
fn repository() -> Result<PathBuf, String> {
    let output = run_command(Command::new("git").args(["rev-parse", "--show-toplevel"]))?;
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim_end(),
    ))
}

fn output_of(command: &mut Command) -> Result<Output, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    command
        .output()
        .map_err(|error| format!("cannot run {program}: {error}"))
}

/// Runs a command that must succeed.
fn run_command(command: &mut Command) -> Result<Output, String> {
    let output = output_of(command)?;
    if output.status.success() {
        return Ok(output);
    }
    Err(format!(
        "{} failed: {}",
        command.get_program().to_string_lossy(),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

async fn fetch(url: &str) -> Result<Vec<u8>, String> {
    fetch_bytes_following_redirects(url, "agent-shim-dev", DOWNLOAD_TIMEOUT, MAX_DOWNLOAD_BYTES)
        .await
        .map(|(_, body)| body)
        .map_err(|error| format!("{url}: {error}"))
}

fn download(url: &str) -> Result<Vec<u8>, String> {
    crate::runtime()?.block_on(fetch(url))
}

fn download_json(url: &str) -> Result<Value, String> {
    serde_json::from_slice(&download(url)?)
        .map_err(|error| format!("{url} answered no JSON: {error}"))
}

/// Fetches the release's binary for this platform into `directory` and answers its path.
fn fetch_binary(registry: &str, version: &str, directory: &Path) -> Result<PathBuf, String> {
    let package = binary_package_name(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    );
    let document = download_json(&version_url(registry, &package, version))?;
    let (url, integrity) = tarball(&document)?;
    let bytes = download(url)?;
    if !matches_integrity(integrity, &bytes) {
        return Err(format!(
            "{url} does not match the integrity the registry publishes for {package}@{version}"
        ));
    }
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let archive = directory.join("package.tgz");
    std::fs::write(&archive, bytes).map_err(|error| error.to_string())?;
    // The package's one executable is `package/claude` (`claude.exe` on Windows); nothing else in the archive is extracted.
    let member = if cfg!(windows) {
        "package/claude.exe"
    } else {
        "package/claude"
    };
    let extracted = output_of(
        Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(directory)
            .arg(member),
    )?;
    if !extracted.status.success() {
        return Err(format!(
            "tar could not extract {member} from {}: {}",
            archive.display(),
            String::from_utf8_lossy(&extracted.stderr).trim()
        ));
    }
    std::fs::remove_file(&archive).map_err(|error| error.to_string())?;
    Ok(directory.join(member))
}

fn read(file: &Path) -> Result<String, String> {
    std::fs::read_to_string(file)
        .map_err(|error| format!("cannot read {}: {error}", file.display()))
}

fn write(file: &Path, content: &str) -> Result<(), String> {
    std::fs::write(file, content)
        .map_err(|error| format!("cannot write {}: {error}", file.display()))
}

fn verified() -> Vec<String> {
    RC_SESSION_COMMAND_VERIFIED_VERSIONS
        .map(str::to_owned)
        .to_vec()
}

/// Copies the checkout's files into `copy`: tracked ones and new ones git does not ignore, as they are on disk now.
fn copy_checkout(repository: &Path, copy: &Path) -> Result<(), String> {
    let listed = run_command(Command::new("git").arg("-C").arg(repository).args([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ]))?;
    for name in String::from_utf8_lossy(&listed.stdout)
        .split('\0')
        .filter(|name| !name.is_empty())
    {
        let source = repository.join(name);
        let Ok(metadata) = std::fs::symlink_metadata(&source) else {
            // A file deleted and not yet staged is not part of the checkout.
            continue;
        };
        let target = copy.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let copied = if metadata.is_symlink() {
            #[cfg(unix)]
            {
                std::fs::read_link(&source).and_then(|to| std::os::unix::fs::symlink(to, &target))
            }
            #[cfg(not(unix))]
            {
                Ok(())
            }
        } else {
            std::fs::copy(&source, &target).map(|_| ())
        };
        copied.map_err(|error| format!("cannot copy {name}: {error}"))?;
    }
    Ok(())
}

/// Builds agent-shim from a copy of this checkout with `version` among the verified versions, and answers the binary. The checkout itself is never touched.
fn build_candidate(repository: &Path, version: &str, copy: &Path) -> Result<PathBuf, String> {
    copy_checkout(repository, copy)?;
    let source = copy.join(RUST_VERSIONS);
    let versions = with_versions(&verified(), &[version.to_owned()]);
    write(&source, &pure::rust_source(&read(&source)?, &versions)?)?;
    let status = Command::new("sh")
        .args(["scripts/rust.sh", "build", "-p", "agent-shim"])
        .current_dir(copy)
        .status()
        .map_err(|error| format!("cannot run scripts/rust.sh: {error}"))?;
    if !status.success() {
        return Err(format!(
            "the candidate build with Claude Code {version} verified failed"
        ));
    }
    Ok(copy
        .join("rust/target/release")
        .join(format!("agent-shim{}", std::env::consts::EXE_SUFFIX)))
}

/// What the lab's own command left: whether it exited 0, and what it reported on standard error, which names any failure and any leak.
struct LabRun {
    clean: bool,
    errors: String,
}

/// The lab's own command, run to completion, its output passed through so the lab's facts and leak checks are in the run's log.
fn lab(args: &[&str]) -> Result<LabRun, String> {
    let tool = std::env::current_exe().map_err(|error| error.to_string())?;
    let output = output_of(Command::new(tool).arg("rc-self-host-lab").args(args))?;
    let errors = String::from_utf8_lossy(&output.stderr);
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{errors}");
    Ok(LabRun {
        clean: output.status.success(),
        errors: errors.trim().replace('\n', " "),
    })
}

/// The lab door's `frontdoor rc` verbs, run as the lab's own agent-shim under the lab's environment.
pub struct DoorClient {
    pub agent_shim: String,
    pub env: Env,
}

impl DoorClient {
    fn rc(&self, args: &[&str]) -> Result<Output, String> {
        output_of(
            Command::new(&self.agent_shim)
                .args(["frontdoor", "rc"])
                .args(args)
                .env_clear()
                .envs(&self.env),
        )
    }

    /// Denies every permission request pending on the session: the mock's first answer in a conversation is a Bash call that raises one, and a denial lets the turn finish without running it.
    fn deny_pending(&self, session: &str) -> Result<(), String> {
        let listed = self.rc(&["pending", session, "--json"])?;
        if !listed.status.success() {
            return Err(format!(
                "frontdoor rc pending failed: {}",
                String::from_utf8_lossy(&listed.stderr).trim()
            ));
        }
        let answer: Value = serde_json::from_slice(&listed.stdout)
            .map_err(|error| format!("frontdoor rc pending answered no JSON: {error}"))?;
        for request in pending_request_ids(&answer)? {
            let answered = self.rc(&[
                "answer",
                "--session",
                session,
                "--request",
                &request,
                "--deny",
                "--text",
                "denied by the version check",
            ])?;
            if !answered.status.success() {
                return Err(format!(
                    "frontdoor rc answer failed on {request}: {}",
                    String::from_utf8_lossy(&answered.stderr).trim()
                ));
            }
        }
        Ok(())
    }

    fn one_check(
        &self,
        route: Route,
        session: &str,
        args: &[&str],
        expect: Expect,
    ) -> Result<Option<String>, String> {
        let judged = !matches!(expect, Expect::Unjudged);
        let wait: &[&str] = if judged {
            &["--wait-ms", VERB_WAIT_MS]
        } else {
            &[]
        };
        let ran = self.rc(&[args, &["--session", session], wait, &["--json"]].concat())?;
        if !ran.status.success() {
            let stderr = String::from_utf8_lossy(&ran.stderr);
            let stdout = String::from_utf8_lossy(&ran.stdout);
            let said = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            return Ok(Some(format!("the verb failed: {said}")));
        }
        if !judged {
            return Ok(None);
        }
        let answer: Value = serde_json::from_slice(&ran.stdout).map_err(|error| {
            format!("frontdoor rc {} answered no JSON: {error}", args.join(" "))
        })?;
        Ok(judge(expect, &answer, route))
    }

    /// Runs every check on one lab's session, denying permission requests while each runs.
    pub fn checks(&self, route: Route, session: &str) -> Result<Vec<CheckResult>, String> {
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let denial = scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    self.deny_pending(session)?;
                    std::thread::sleep(DENY_POLL);
                }
                Ok::<(), String>(())
            });
            let results = LAB_CHECKS
                .iter()
                .map(|check| {
                    Ok(CheckResult {
                        route,
                        name: check.name.to_owned(),
                        difference: self.one_check(route, session, check.args, check.expect)?,
                    })
                })
                .collect::<Result<Vec<_>, String>>();
            stop.store(true, Ordering::Relaxed);
            denial
                .join()
                .map_err(|_| "the denial of permission requests panicked")??;
            results
        })
    }
}

fn verify_route(
    route: Route,
    version: &str,
    work: &str,
    binary: &str,
    agent_shim: &str,
    keep: bool,
    results: &mut Vec<CheckResult>,
) -> Result<(), String> {
    let lab_dir = format!("{work}/lab-{}", route.as_str());
    let outcome = |name: &str, clean: bool, errors: String| CheckResult {
        route,
        name: name.to_owned(),
        difference: (!clean).then_some(errors),
    };
    let started = lab(&[
        "up",
        "--dir",
        &lab_dir,
        "--claude-version",
        version,
        "--route",
        route.as_str(),
        "--claude-binary",
        binary,
        "--agent-shim",
        agent_shim,
    ])?;
    let state = std::fs::read_to_string(format!("{lab_dir}/{STATE_FILE}"))
        .ok()
        .and_then(|text| State::parse(&text));
    let Some(state) = state else {
        results.push(outcome(
            "the lab comes up with its Remote Control session",
            false,
            format!("the lab did not come up: {}", started.errors),
        ));
        return Ok(());
    };
    results.push(outcome(
        "the lab's leak checks at start",
        started.clean,
        started.errors,
    ));
    let operator: Env = std::env::vars().collect();
    let door = DoorClient {
        agent_shim: state.agent_shim.clone(),
        env: base_env(&operator, &layout(&lab_dir)),
    };
    let checked = door.checks(route, &state.session_id);
    // The lab is taken down whatever became of the checks, so a failed run leaves no processes.
    let mut down = vec!["down", "--dir", &lab_dir];
    if keep {
        down.push("--keep");
    }
    let stopped = lab(&down)?;
    results.extend(checked?);
    results.push(outcome(
        "the lab's leak checks at teardown",
        stopped.clean,
        stopped.errors,
    ));
    Ok(())
}

fn verify(version: &str, work: &str, keep: bool) -> Result<bool, String> {
    if Path::new(work).exists() {
        return Err(format!(
            "{work} already exists; a run starts from an empty directory so nothing of an earlier one is reused"
        ));
    }
    let repository = repository()?;
    std::fs::create_dir_all(work).map_err(|error| error.to_string())?;
    let mut results = Vec::new();
    let ran = (|| {
        let binary = fetch_binary(REGISTRY, version, &Path::new(work).join("claude-code"))?;
        let agent_shim = build_candidate(&repository, version, &Path::new(work).join("candidate"))?;
        for route in Route::ALL {
            verify_route(
                route,
                version,
                work,
                &binary.to_string_lossy(),
                &agent_shim.to_string_lossy(),
                keep,
                &mut results,
            )?;
        }
        Ok::<(), String>(())
    })();
    if !keep {
        std::fs::remove_dir_all(work).map_err(|error| format!("cannot remove {work}: {error}"))?;
    }
    ran?;
    for line in report(version, &results) {
        println!("{line}");
    }
    Ok(results.iter().all(|result| result.difference.is_none()))
}

fn candidates(registry: &str) -> Result<(), String> {
    let published = published_versions(&download_json(&package_url(
        registry,
        pure::CLAUDE_CODE_PACKAGE,
    ))?)?;
    let newer = newer_than_verified(&published, &RC_SESSION_COMMAND_VERIFIED_VERSIONS)?;
    println!("{}", js::stringify(&Value::from(newer)));
    Ok(())
}

/// Writes `versions` into the verified list of the checkout at `repository`, the Rust and TypeScript gates and the document.
fn record(repository: &Path, versions: &[String]) -> Result<(), String> {
    let all = with_versions(&verified(), versions);
    type Rewrite = fn(&str, &[String]) -> Result<String, String>;
    let files: [(&str, Rewrite); 3] = [
        (RUST_VERSIONS, pure::rust_source),
        (TYPESCRIPT_VERSIONS, pure::typescript_source),
        (DOCUMENT, pure::document_with_versions),
    ];
    // Every file is rewritten before any is written, so one that no longer has its shape leaves them all alone.
    let written = files
        .iter()
        .map(|&(name, rewrite)| {
            let file = repository.join(name);
            Ok((rewrite(&read(&file)?, &all)?, file))
        })
        .collect::<Result<Vec<_>, String>>()?;
    for (content, file) in written {
        write(&file, &content)?;
    }
    Ok(())
}

/// `Ok(None)` is a command line no verb accepts.
fn execute(args: &[String]) -> Result<Option<bool>, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match words.as_slice() {
        ["candidates"] => candidates(REGISTRY).map(|()| true)?,
        ["newest"] => {
            println!(
                "{}",
                js::stringify(&Value::from(vec![newest(
                    &RC_SESSION_COMMAND_VERIFIED_VERSIONS
                )?]))
            );
            true
        }
        ["record", versions @ ..]
            if !versions.is_empty() && versions.iter().all(|v| pure::is_release_version(v)) =>
        {
            let versions: Vec<String> = versions.iter().map(|&v| v.to_owned()).collect();
            record(&repository()?, &versions)?;
            true
        }
        ["verify", version, "--dir", dir] | ["verify", version, "--dir", dir, "--keep"]
            if pure::is_release_version(version) =>
        {
            verify(version, &resolve(dir)?, words.len() == 5)?
        }
        _ => return Ok(None),
    };
    Ok(Some(done))
}

pub fn run(args: &[String]) -> ExitCode {
    match execute(args) {
        Ok(Some(true)) => ExitCode::SUCCESS,
        Ok(Some(false)) => ExitCode::from(1),
        Ok(None) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(fault) => {
            eprintln!("verify-claude-code: {fault}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    use agent_shim_net::x509::sha512;

    use super::*;
    use crate::http1::Response;
    use crate::http1::tests::spawn;

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "agent-shim-dev-verify-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// A registry on the loopback holding one release of the platform package, its tarball served with `integrity`.
    fn registry(tarball: Vec<u8>, integrity: String) -> String {
        let port = Arc::new(std::sync::OnceLock::new());
        let serving = Arc::clone(&port);
        let started = spawn(
            Arc::new(move |request: &crate::http1::Request| {
                if request.target.ends_with(".tgz") {
                    return Response {
                        status: 200,
                        headers: Vec::new(),
                        body: tarball.clone(),
                    };
                }
                let url = format!(
                    "http://127.0.0.1:{}/release.tgz",
                    serving.get().copied().unwrap_or_default()
                );
                Response::json(
                    200,
                    &serde_json::json!({"dist": {"tarball": url, "integrity": integrity}}),
                )
            }),
            None,
        );
        port.set(started).unwrap();
        format!("http://127.0.0.1:{started}")
    }

    #[test]
    fn a_releases_executable_is_extracted_only_from_the_tarball_the_registry_describes() {
        let directory = scratch("fetch");
        std::fs::create_dir_all(directory.join("package")).unwrap();
        std::fs::write(
            directory.join("package/claude"),
            "#!/bin/sh\necho stand-in\n",
        )
        .unwrap();
        std::fs::write(directory.join("package/other"), "not extracted").unwrap();
        run_command(
            Command::new("tar")
                .arg("-czf")
                .arg(directory.join("release.tgz"))
                .arg("-C")
                .arg(&directory)
                .arg("package"),
        )
        .unwrap();
        let bytes = std::fs::read(directory.join("release.tgz")).unwrap();
        let integrity = format!("sha512-{}", js::base64(&sha512(&bytes)));

        let good = registry(bytes.clone(), integrity);
        let binary = fetch_binary(&good, "1.2.3", &directory.join("out")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&binary).unwrap(),
            "#!/bin/sh\necho stand-in\n"
        );
        assert!(!directory.join("out/package/other").exists());
        assert!(!directory.join("out/package.tgz").exists());

        let bad = registry(bytes, format!("sha512-{}", js::base64(&sha512(b"other"))));
        let refused = fetch_binary(&bad, "1.2.3", &directory.join("bad")).unwrap_err();
        assert!(
            refused.contains("does not match the integrity"),
            "{refused}"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_door_that_answers_differently_is_named_check_by_check() {
        let directory = scratch("door");
        let stand_in = directory.join("agent-shim");
        // Answers every verb as the launched route does with no goal ever set, so the goal checks differ and the rest hold where they can.
        std::fs::write(
            &stand_in,
            "#!/bin/sh\ncase \"$3\" in\npending) echo '{\"pending\":[]}' ;;\ncompact) echo 'no session' >&2; exit 1 ;;\n*) echo '{\"route\":\"launched\",\"uuid\":\"u\",\"goal\":null}' ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o700)).unwrap();
        let door = DoorClient {
            agent_shim: stand_in.to_string_lossy().into_owned(),
            env: Env::new(),
        };
        let results = door.checks(Route::Launched, "cse_1").unwrap();
        let differing: Vec<(&str, &str)> = results
            .iter()
            .filter_map(|r| Some((r.name.as_str(), r.difference.as_deref()?)))
            .collect();
        assert_eq!(results.len(), LAB_CHECKS.len());
        assert_eq!(
            differing[0],
            (
                "goal set",
                "condition is undefined, expected \"the lab's first check holds\""
            )
        );
        assert!(differing.contains(&("compact", "the verb failed: no session")));
        assert!(
            !differing
                .iter()
                .any(|(name, _)| *name == "turn" || *name == "a peer's /goal through send")
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recording_writes_both_gates_and_the_document_or_none() {
        let checkout = scratch("record");
        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for name in [RUST_VERSIONS, TYPESCRIPT_VERSIONS, DOCUMENT] {
            let target = checkout.join(name);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(real.join(name), target).unwrap();
        }
        record(&checkout, &["9.9.9".to_owned()]).unwrap();
        for name in [RUST_VERSIONS, TYPESCRIPT_VERSIONS, DOCUMENT] {
            assert!(
                read(&checkout.join(name)).unwrap().contains("9.9.9"),
                "{name}"
            );
        }
        let before = read(&checkout.join(RUST_VERSIONS)).unwrap();
        write(&checkout.join(DOCUMENT), "# Title\n").unwrap();
        assert!(record(&checkout, &["9.9.10".to_owned()]).is_err());
        assert_eq!(read(&checkout.join(RUST_VERSIONS)).unwrap(), before);
        std::fs::remove_dir_all(checkout).unwrap();
    }
}
