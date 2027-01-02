//! `hook <name>`: what the repository's git hooks run, so a hook file is one line.
//!
//! - `commit-msg <file>` refuses a `Claude-Session:` line and a message commitlint's `config-conventional` rules refuse.
//! - `pre-commit` refuses a merge commit on `main`, a squash merge and a mass deletion, then checks what is staged.
//! - `pre-push` refuses a push that deletes many files, then runs the checks the pushed changes can break, chosen in [`select`].
//! - `filter-clean <path>` is the git clean filter that redacts secrets from what enters the object store.

mod commit_msg;
mod filter;
mod select;

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::TaskError;
use crate::git;
use select::{Rust, Selection};

/// The most files one commit or push may delete: more usually means a sparse checkout or a partial worktree rather than a deliberate change.
const DELETION_LIMIT: usize = 100;

/// The object name git passes to `pre-push` for a ref that does not exist.
fn is_absent(object: &str) -> bool {
    !object.is_empty() && object.bytes().all(|byte| byte == b'0')
}

/// A command a hook runs from the repository root.
#[derive(Debug)]
struct Check {
    program: &'static str,
    arguments: Vec<String>,
    /// Whether to remove the variables that bind git to this repository. A test that runs git needs them gone; a tool that works on what is being committed needs them.
    detached: bool,
}

impl Check {
    fn new(program: &'static str, arguments: &[&str]) -> Self {
        Self {
            program,
            arguments: arguments.iter().map(|word| (*word).to_owned()).collect(),
            detached: true,
        }
    }

    fn rust(arguments: &[&str]) -> Self {
        let mut check = Self::new("sh", &["scripts/rust.sh"]);
        check
            .arguments
            .extend(arguments.iter().map(|word| (*word).to_owned()));
        check
    }

    fn line(&self) -> String {
        format!("{} {}", self.program, self.arguments.join(" "))
    }
}

/// The checks of `pre-commit` for the staged paths: formatting and lints when any of them is Rust.
fn pre_commit_checks(staged: &[String]) -> Vec<Check> {
    let mut checks = Vec::new();
    if staged.iter().any(|path| is_rust(path)) {
        checks.push(Check::rust(&["fmt"]));
        checks.push(Check::rust(&["clippy"]));
    }
    checks
}

/// Whether a change to this path can change what the compiler sees.
fn is_rust(path: &str) -> bool {
    path.ends_with(".rs")
        || path.ends_with("Cargo.toml")
        || path.ends_with("Cargo.lock")
        || path.ends_with("rust-toolchain.toml")
}

/// The checks of `pre-push` for a selection. The repository checks and the schema drift check read files no import graph reaches, so they run on every push.
fn pre_push_checks(selection: &Selection) -> Vec<Check> {
    let mut checks = vec![
        Check::rust(&["xtask", "check-repo"]),
        Check::rust(&["xtask", "schema", "--check"]),
        Check::rust(&["xtask", "lint-config"]),
    ];
    let packages: Option<Vec<&str>> = match &selection.rust {
        Rust::Workspace => Some(Vec::new()),
        Rust::Packages(names) if !names.is_empty() => Some(
            names
                .iter()
                .flat_map(|name| ["--package", name.as_str()])
                .collect(),
        ),
        Rust::Packages(_) => None,
    };
    let narrowed = |check: &str| {
        packages
            .as_ref()
            .map(|arguments| Check::rust(&[&[check][..], arguments.as_slice()].concat()))
    };
    checks.extend(narrowed("clippy"));
    if selection.deny {
        checks.push(Check::rust(&["deny"]));
        checks.push(Check::rust(&["deny-boundaries"]));
    }
    if selection.corpus {
        checks.push(Check::rust(&["xtask", "corpus", "scrub-check"]));
    }
    checks.extend(narrowed("test"));
    checks
}

/// What to run for the commits since the branch left `main`, which is everything when the changed paths or the workspace's members cannot be read.
fn selection(root: &Path) -> Result<Selection, TaskError> {
    let changed = git::output(root, &["merge-base", "origin/main", "HEAD"]).and_then(|base| {
        git::lines(
            root,
            &["diff", "--no-renames", "--name-only", base.trim(), "HEAD"],
        )
    });
    let changed = match changed {
        Ok(changed) => changed,
        Err(fault) => {
            eprintln!("hook: running every check, since the change set is unknown: {fault}");
            return Ok(Selection::EVERYTHING);
        }
    };
    let mut command = Command::new("sh");
    command
        .args(["scripts/rust.sh", "metadata"])
        .current_dir(root);
    let metadata = git::detach(&mut command)?.output().map_err(spawned("sh"))?;
    let members = metadata
        .status
        .success()
        .then(|| select::members(&String::from_utf8_lossy(&metadata.stdout)))
        .flatten();
    Ok(members.map_or_else(
        || {
            eprintln!("hook: running every check, since the workspace's members are unknown");
            Selection::EVERYTHING
        },
        |members| select::select(&changed, &members),
    ))
}

fn spawned(program: &str) -> impl FnOnce(std::io::Error) -> TaskError {
    let path = PathBuf::from(program);
    move |source| TaskError::Io { path, source }
}

/// Runs each check, stopping at the first that fails. They get a throwaway agent-shim home, so no test reads or writes the person's own.
fn run_checks(root: &Path, checks: &[Check]) -> Result<Vec<String>, TaskError> {
    let home = std::env::temp_dir().join(format!("agent-shim-hook-{}", std::process::id()));
    let outcome = run_checks_in(root, checks, &home);
    if home.exists() {
        std::fs::remove_dir_all(&home).map_err(|source| TaskError::Io { path: home, source })?;
    }
    outcome
}

fn run_checks_in(root: &Path, checks: &[Check], home: &Path) -> Result<Vec<String>, TaskError> {
    for check in checks {
        let mut command = Command::new(check.program);
        command
            .args(&check.arguments)
            .current_dir(root)
            .env("AGENT_SHIM_HOME", home);
        if check.detached {
            git::detach(&mut command)?;
        }
        let status = command.status().map_err(spawned(check.program))?;
        if !status.success() {
            return Ok(vec![format!("hook: `{}` failed", check.line())]);
        }
    }
    Ok(Vec::new())
}

fn too_many_deletions(action: &str, deleted: usize) -> Option<String> {
    (deleted > DELETION_LIMIT).then(|| {
        format!(
            "{action} would delete {deleted} files (threshold: {DELETION_LIMIT}). This usually means a destructive change. If it is intended, bypass with --no-verify."
        )
    })
}

/// Why the commit being made is refused for the shape of the history or the size of its deletions.
fn commit_guards(root: &Path) -> Result<Vec<String>, TaskError> {
    let git_dir = root.join(git::output(root, &["rev-parse", "--git-dir"])?.trim());
    // Fails only on a detached head, which is not `main`.
    let on_main = git::output(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .is_ok_and(|branch| branch.trim() == "main");
    if on_main && git_dir.join("MERGE_HEAD").exists() {
        return Ok(vec![
            "merge commits are not allowed on main. Rebase instead.".to_owned(),
        ]);
    }
    if git_dir.join("SQUASH_MSG").is_file() {
        return Ok(vec![
            "squash merges are not allowed: they discard commit history. Rebase instead."
                .to_owned(),
        ]);
    }
    let deleted = git::lines(
        root,
        &["diff", "--cached", "--diff-filter=D", "--name-only"],
    )?
    .len();
    Ok(too_many_deletions("the commit", deleted)
        .into_iter()
        .collect())
}

pub fn pre_commit() -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let refused = commit_guards(&root)?;
    if !refused.is_empty() {
        return Ok(refused);
    }
    let staged = git::lines(&root, &["diff", "--cached", "--name-only"])?;
    run_checks(&root, &pre_commit_checks(&staged))
}

/// The refusals for the refs git describes on the standard input of `pre-push`, one `<local ref> <local object> <remote ref> <remote object>` a line.
fn push_guards(root: &Path, refs: &[String]) -> Result<Vec<String>, TaskError> {
    let mut refused = Vec::new();
    for line in refs {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, local, remote_ref, remote] = fields.as_slice() else {
            continue;
        };
        if remote_ref.starts_with("refs/tags/") || is_absent(local) || is_absent(remote) {
            continue;
        }
        // A remote tip this clone does not have cannot be compared: git refuses such a push itself unless it is forced.
        let Ok(deleted) = git::lines(
            root,
            &["diff", "--diff-filter=D", "--name-only", remote, local],
        ) else {
            continue;
        };
        refused.extend(too_many_deletions(
            &format!("the push to {remote_ref}"),
            deleted.len(),
        ));
    }
    Ok(refused)
}

pub fn pre_push() -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let refs = std::io::stdin()
        .lock()
        .lines()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| TaskError::Io {
            path: PathBuf::from("standard input"),
            source,
        })?;
    let refused = push_guards(&root, &refs)?;
    if !refused.is_empty() {
        return Ok(refused);
    }
    run_checks(&root, &pre_push_checks(&selection(&root)?))
}

/// `commit-msg <file>`: git names the file relative to the worktree root, or absolutely.
pub fn commit_msg(file: &str) -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let path = root.join(file);
    let text = std::fs::read(&path).map_err(|source| TaskError::Io { path, source })?;
    let comment = git::output(&root, &["config", "core.commentChar"])
        .map_or_else(|_| "#".to_owned(), |value| value.trim().to_owned());
    let report = commit_msg::check(&String::from_utf8_lossy(&text), &comment);
    for warning in &report.warnings {
        eprintln!("commit-msg: warning: {warning}");
    }
    Ok(report
        .errors
        .iter()
        .map(|error| format!("commit-msg: {error}"))
        .collect())
}

/// `filter-clean <path>`: reads the file from the standard input and writes what may be stored to the standard output.
pub fn filter_clean(path: &str) -> Result<Vec<String>, TaskError> {
    filter::exit_when_orphaned();
    // A `.jsonl` file is redacted by key as well as by pattern where this filter is shared. No attribute here routes one, so it is refused rather than passed through with its keys unread.
    if path.ends_with(".jsonl") {
        return Err(TaskError::Build(format!(
            "filter-clean: {path}: JSON Lines files are not redacted by this filter"
        )));
    }
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    filter::clean(&mut input, &mut output)
        .and_then(|()| output.flush())
        .map_err(|source| TaskError::Io {
            path: PathBuf::from(path),
            source,
        })?;
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{Scratch, run};

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn committed(files: usize) -> Scratch {
        let scratch = Scratch::repository("hook");
        for number in 0..files {
            scratch.write(&format!("files/{number}"), "x");
        }
        run(&scratch.0, &["add", "."]);
        run(&scratch.0, &["commit", "-q", "-m", "chore: add files"]);
        scratch
    }

    #[test]
    fn a_commit_deleting_more_than_the_limit_is_refused() {
        let scratch = committed(DELETION_LIMIT + 1);
        run(&scratch.0, &["rm", "-q", "-r", "files"]);
        let refused = commit_guards(&scratch.0).unwrap();
        assert!(refused[0].contains("would delete 101 files"), "{refused:?}");
    }

    #[test]
    fn a_commit_deleting_the_limit_passes() {
        let scratch = committed(DELETION_LIMIT);
        run(&scratch.0, &["rm", "-q", "-r", "files"]);
        assert_eq!(commit_guards(&scratch.0).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_merge_on_main_and_a_squash_merge_are_refused() {
        let scratch = committed(1);
        scratch.write(".git/MERGE_HEAD", "x");
        assert!(commit_guards(&scratch.0).unwrap()[0].contains("merge commits"));
        run(&scratch.0, &["checkout", "-q", "-b", "topic"]);
        assert_eq!(commit_guards(&scratch.0).unwrap(), Vec::<String>::new());
        scratch.write(".git/SQUASH_MSG", "x");
        assert!(commit_guards(&scratch.0).unwrap()[0].contains("squash merges"));
    }

    #[test]
    fn a_push_deleting_more_than_the_limit_is_refused_except_for_new_refs_and_tags() {
        let scratch = committed(DELETION_LIMIT + 1);
        let before = git::output(&scratch.0, &["rev-parse", "HEAD"]).unwrap();
        run(&scratch.0, &["rm", "-q", "-r", "files"]);
        run(&scratch.0, &["commit", "-q", "-m", "chore: remove files"]);
        let after = git::output(&scratch.0, &["rev-parse", "HEAD"]).unwrap();
        let (before, after) = (before.trim(), after.trim());
        let absent = "0".repeat(40);
        let push = |remote_ref: &str, local: &str, remote: &str| {
            push_guards(
                &scratch.0,
                &[format!("refs/heads/main {local} {remote_ref} {remote}")],
            )
            .unwrap()
            .len()
        };
        assert_eq!(push("refs/heads/main", after, before), 1);
        assert_eq!(push("refs/tags/v1.0.0", after, before), 0);
        assert_eq!(push("refs/heads/new", after, &absent), 0);
        assert_eq!(push("refs/heads/main", &absent, before), 0);
    }

    fn lines(checks: &[Check]) -> Vec<String> {
        checks.iter().map(Check::line).collect()
    }

    #[test]
    fn pre_commit_checks_rust_only_when_rust_is_staged() {
        assert!(pre_commit_checks(&paths(&["docs/a.md"])).is_empty());
        assert_eq!(
            lines(&pre_commit_checks(&paths(&["crates/a/src/lib.rs"]))),
            ["sh scripts/rust.sh fmt", "sh scripts/rust.sh clippy"]
        );
    }

    #[test]
    fn pre_push_narrows_the_compiler_and_the_tests_to_the_selection() {
        let run = |rust: Rust, deny, corpus| {
            lines(&pre_push_checks(&Selection { rust, deny, corpus }))
                .iter()
                .map(|line| line.trim_start_matches("sh scripts/rust.sh ").to_owned())
                .collect::<Vec<_>>()
        };
        let always = [
            "xtask check-repo",
            "xtask schema --check",
            "xtask lint-config",
        ];
        assert_eq!(run(Rust::Packages([].into()), false, false), always);
        assert_eq!(
            run(
                Rust::Packages(["a".to_owned(), "b".to_owned()].into()),
                true,
                false
            )[3..],
            [
                "clippy --package a --package b",
                "deny",
                "deny-boundaries",
                "test --package a --package b"
            ]
        );
        assert_eq!(
            lines(&pre_push_checks(&Selection::EVERYTHING))[3..],
            [
                "sh scripts/rust.sh clippy",
                "sh scripts/rust.sh deny",
                "sh scripts/rust.sh deny-boundaries",
                "sh scripts/rust.sh xtask corpus scrub-check",
                "sh scripts/rust.sh test"
            ]
        );
    }
}
