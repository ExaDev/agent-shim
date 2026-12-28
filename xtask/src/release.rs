//! `release`: decides the next version from the Conventional Commits since the last tag, writes the changelog and the version, then commits, tags and pushes. It is the port of the semantic-release configuration in `release.config.ts`: the analyser's release rules and the `conventionalcommits` release notes.
//!
//! It only reports unless `--execute` is given. `release replay <from> <to>` prints the notes for the commits between two tags, to compare with `CHANGELOG.md`.

mod notes;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::conventional::{self, Dialect, Message};
use crate::error::TaskError;
use crate::git;

/// The branch a release is cut from.
const RELEASE_BRANCH: &str = "main";

/// Who the release commit is by when the environment names nobody.
const BOT_NAME: &str = "semantic-release-bot";
const BOT_EMAIL: &str = "semantic-release-bot@martynus.net";

/// A commit since the last release.
pub struct Commit {
    pub hash: String,
    pub message: Message,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bump {
    Patch,
    Minor,
    Major,
}

impl Bump {
    fn name(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Minor => "minor",
            Self::Major => "major",
        }
    }
}

type Version = (u64, u64, u64);

/// The version of a `vX.Y.Z` tag, or None for any other tag.
fn version_of(tag: &str) -> Option<Version> {
    let mut parts = tag.strip_prefix('v')?.split('.');
    let mut number = || {
        let part = parts.next()?;
        part.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let version = (number()?, number()?, number()?);
    parts.next().is_none().then_some(version)
}

fn next_version(last: Option<Version>, bump: Bump) -> Version {
    let Some((major, minor, patch)) = last else {
        return (1, 0, 0);
    };
    match bump {
        Bump::Major => (major + 1, 0, 0),
        Bump::Minor => (major, minor + 1, 0),
        Bump::Patch => (major, minor, patch + 1),
    }
}

fn written((major, minor, patch): Version) -> String {
    format!("{major}.{minor}.{patch}")
}

/// What one commit asks for. A breaking change is a major release whatever its type, so no later rule can lower it.
fn release_of(message: &Message) -> Option<Bump> {
    if !message.notes.is_empty() {
        return Some(Bump::Major);
    }
    match message.kind.as_deref() {
        Some("refactor" | "docs" | "build") => Some(Bump::Patch),
        _ if message.revert.is_some() => Some(Bump::Patch),
        Some("feat" | "FEAT") => Some(Bump::Minor),
        Some("fix" | "perf" | "FIX") => Some(Bump::Patch),
        _ => None,
    }
}

/// The commits without those a revert in the same range undoes, and without that revert. `commits` runs newest first, so a revert is met before what it reverts.
fn without_reverted(commits: Vec<Commit>) -> Vec<Commit> {
    let mut held: Vec<Commit> = Vec::new();
    let mut reverts = 0_usize;
    let mut kept = Vec::new();
    for commit in commits {
        let undone = held.iter().position(|other| {
            other.message.revert.as_ref().is_some_and(|revert| {
                commit
                    .message
                    .header
                    .as_deref()
                    .is_some_and(|header| header.trim() == revert.header.trim())
                    && commit.hash == revert.hash.trim()
            })
        });
        if let Some(index) = undone {
            held.remove(index);
            reverts -= 1;
        } else if commit.message.revert.is_some() {
            held.push(commit);
            reverts += 1;
        } else if reverts > 0 {
            held.push(commit);
        } else {
            kept.append(&mut held);
            kept.push(commit);
        }
    }
    kept.append(&mut held);
    kept
}

/// The commits of `range`, newest first.
fn commits(root: &Path, range: &str) -> Result<Vec<Commit>, TaskError> {
    let log = git::output(root, &["log", "--format=%H%x00%B%x00", range])?;
    let mut fields = log.split('\0');
    let mut found = Vec::new();
    while let (Some(hash), Some(message)) = (fields.next(), fields.next()) {
        found.push(Commit {
            hash: hash.trim().to_owned(),
            message: conventional::parse(message.trim(), None, Dialect::Release),
        });
    }
    Ok(found)
}

/// The highest release tag reachable from `HEAD`.
fn last_release(root: &Path) -> Result<Option<(Version, String)>, TaskError> {
    Ok(git::lines(root, &["tag", "--merged", "HEAD"])?
        .into_iter()
        .filter_map(|tag| version_of(&tag).map(|version| (version, tag)))
        .max())
}

/// The calendar date of a Unix time in UTC, as `YYYY-MM-DD`.
pub fn date_of(seconds: u64) -> String {
    // Howard Hinnant's days-from-civil, inverted: http://howardhinnant.github.io/date_algorithms.html
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn today() -> String {
    date_of(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs()),
    )
}

fn read(path: &Path) -> Result<String, TaskError> {
    std::fs::read_to_string(path).map_err(|source| TaskError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn write(path: &Path, text: &str) -> Result<(), TaskError> {
    std::fs::write(path, text).map_err(|source| TaskError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The directory of the Cargo workspace, which holds `xtask`.
fn workspace() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}

/// The value of `key = "value"` in the `[workspace.package]` table.
fn workspace_value<'a>(manifest: &'a str, key: &str) -> Result<&'a str, TaskError> {
    manifest
        .split("\n[")
        .find(|table| {
            table
                .trim_start_matches('[')
                .starts_with("workspace.package]")
        })
        .and_then(|table| {
            table.lines().find_map(|line| {
                line.strip_prefix(key)?
                    .trim_start()
                    .strip_prefix('=')?
                    .trim()
                    .strip_prefix('"')?
                    .strip_suffix('"')
            })
        })
        .ok_or_else(|| TaskError::Build(format!("Cargo.toml sets no workspace.package.{key}")))
}

/// The changelog with `notes` above what it held.
fn changelog_with(current: &str, notes: &str) -> String {
    let current = current.trim();
    if current.is_empty() {
        format!("{}\n", notes.trim())
    } else {
        format!("{}\n\n{current}\n", notes.trim())
    }
}

/// `Cargo.toml` and `Cargo.lock` at `version`: the workspace version, and the lock entry of every package built from this repository, which has no `source` line. Without the lock file every `--locked` command would fail.
fn cargo_at(manifest: &str, lock: &str, version: &str) -> Result<(String, String), TaskError> {
    let old = workspace_value(manifest, "version")?;
    let manifest = manifest.replacen(
        &format!("\nversion = \"{old}\""),
        &format!("\nversion = \"{version}\""),
        1,
    );
    let entry = format!("version = \"{old}\"");
    let lock = lock
        .split("\n\n")
        .map(|package| {
            if package.contains("[[package]]") && !package.contains("\nsource = ") {
                package.replace(&entry, &format!("version = \"{version}\""))
            } else {
                package.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok((manifest, lock))
}

/// `package.json` at `version`, written as `npm version` writes it.
fn package_at(text: &str, version: &str) -> Result<String, TaskError> {
    let json = |detail: serde_json::Error| TaskError::Json {
        what: "package.json".to_owned(),
        detail: detail.to_string(),
    };
    let mut package: Value = serde_json::from_str(text).map_err(json)?;
    if let Some(field) = package.get_mut("version") {
        *field = Value::String(version.to_owned());
    }
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(&package).map_err(json)?
    ))
}

/// Writes the changelog and the version, and returns the paths written, relative to `root`.
fn write_release(
    root: &Path,
    workspace: &Path,
    version: &str,
    notes: &str,
) -> Result<Vec<String>, TaskError> {
    let changelog = root.join("CHANGELOG.md");
    let current = if changelog.exists() {
        read(&changelog)?
    } else {
        String::new()
    };
    write(&changelog, &changelog_with(&current, notes))?;
    let mut written = vec![changelog];
    let (manifest_path, lock_path) = (workspace.join("Cargo.toml"), workspace.join("Cargo.lock"));
    let (manifest, lock) = cargo_at(&read(&manifest_path)?, &read(&lock_path)?, version)?;
    write(&manifest_path, &manifest)?;
    write(&lock_path, &lock)?;
    written.extend([manifest_path, lock_path]);
    // Present until the TypeScript package is removed.
    let package = root.join("package.json");
    if package.exists() {
        write(&package, &package_at(&read(&package)?, version)?)?;
        written.push(package);
    }
    Ok(written
        .iter()
        .map(|path| {
            path.strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect())
}

/// The git commands that record and publish the release, after its files are written. The commit is pushed before the tag is made, so a refused push leaves no tag behind.
fn record_commands(version: &str, notes: &str, files: &[String]) -> Vec<Vec<String>> {
    let owned = |words: &[&str]| {
        words
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>()
    };
    let tag = format!("v{version}");
    let mut add = owned(&["add", "--"]);
    add.extend_from_slice(files);
    let message = format!("chore(release): {version} [skip ci]\n\n{notes}");
    vec![
        add,
        owned(&["commit", "-m", &message]),
        owned(&["push", "origin", &format!("HEAD:{RELEASE_BRANCH}")]),
        owned(&["tag", &tag]),
        owned(&["push", "origin", &tag]),
    ]
}

fn record(root: &Path, arguments: &[String]) -> Result<(), TaskError> {
    let mut command = Command::new("git");
    command.args(arguments).current_dir(root).env("HUSKY", "0");
    for (name, value) in [
        ("GIT_AUTHOR_NAME", BOT_NAME),
        ("GIT_AUTHOR_EMAIL", BOT_EMAIL),
        ("GIT_COMMITTER_NAME", BOT_NAME),
        ("GIT_COMMITTER_EMAIL", BOT_EMAIL),
    ] {
        if std::env::var_os(name).is_none() {
            command.env(name, value);
        }
    }
    let status = command.status().map_err(|source| TaskError::Io {
        path: PathBuf::from("git"),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(TaskError::Build(format!(
            "git {} failed",
            arguments.first().map_or("", String::as_str)
        )))
    }
}

pub fn run(execute: bool) -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let workspace = workspace();
    let manifest = read(&workspace.join("Cargo.toml"))?;
    let repository = workspace_value(&manifest, "repository")?;
    let last = last_release(&root)?;
    let range = last
        .as_ref()
        .map_or_else(|| "HEAD".to_owned(), |(_, tag)| format!("{tag}..HEAD"));
    let found = without_reverted(commits(&root, &range)?);
    let previous = last.as_ref().map(|(_, tag)| tag.as_str());
    let Some(bump) = found
        .iter()
        .filter_map(|commit| release_of(&commit.message))
        .max()
    else {
        println!(
            "release: no commit since {} warrants a release",
            previous.unwrap_or("the first commit")
        );
        return Ok(Vec::new());
    };
    let version = written(next_version(
        last.as_ref().map(|(version, _)| *version),
        bump,
    ));
    let tag = format!("v{version}");
    let notes = notes::render(&found, repository, previous, &tag, &version, &today());
    println!(
        "release: {version} ({}) after {}\n\n{notes}",
        bump.name(),
        previous.unwrap_or("no release")
    );
    if !execute {
        println!("release: dry run, nothing written; `release --execute` performs it");
        return Ok(Vec::new());
    }
    let branch = git::output(&root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch.trim() != RELEASE_BRANCH {
        return Ok(vec![format!(
            "release: only {RELEASE_BRANCH} is released, and this is {}",
            branch.trim()
        )]);
    }
    if !git::output(&root, &["status", "--porcelain"])?.is_empty() {
        return Ok(vec!["release: the working tree is not clean".to_owned()]);
    }
    let files = write_release(&root, &workspace, &version, &notes)?;
    for arguments in record_commands(&version, &notes, &files) {
        record(&root, &arguments)?;
    }
    Ok(Vec::new())
}

/// Prints the notes a release of `to` after `from` carries, dated as the commit `to` tags.
pub fn replay(from: &str, to: &str) -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let repository_manifest = read(&workspace().join("Cargo.toml"))?;
    let repository = workspace_value(&repository_manifest, "repository")?;
    let version = to.strip_prefix('v').unwrap_or(to);
    let seconds = git::output(&root, &["log", "-1", "--format=%ct", to])?
        .trim()
        .parse()
        .map_err(|_| TaskError::Build(format!("{to} has no commit time")))?;
    let found = without_reverted(commits(&root, &format!("{from}..{to}"))?);
    // What these commits ask for, on the standard error so the standard output is the notes alone.
    if let Some(bump) = found
        .iter()
        .filter_map(|commit| release_of(&commit.message))
        .max()
    {
        eprintln!(
            "release: {} after {from} ({})",
            written(next_version(version_of(from), bump)),
            bump.name()
        );
    }
    let notes = notes::render(
        &found,
        repository,
        Some(from),
        to,
        version,
        &date_of(seconds),
    );
    print!("{notes}");
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(hash: &str, message: &str) -> Commit {
        Commit {
            hash: hash.to_owned(),
            message: conventional::parse(message, None, Dialect::Release),
        }
    }

    fn highest(messages: &[&str]) -> Option<Bump> {
        messages
            .iter()
            .filter_map(|message| release_of(&conventional::parse(message, None, Dialect::Release)))
            .max()
    }

    #[test]
    fn the_release_is_the_highest_any_commit_asks_for() {
        assert_eq!(highest(&["chore: a", "ci: b", "test: c", "style: d"]), None);
        assert_eq!(highest(&["docs: a"]), Some(Bump::Patch));
        assert_eq!(highest(&["refactor: a", "build: b"]), Some(Bump::Patch));
        assert_eq!(highest(&["fix: a", "feat: b"]), Some(Bump::Minor));
        assert_eq!(highest(&["feat: a", "docs!: b"]), Some(Bump::Major));
        assert_eq!(
            highest(&["chore: a\n\nBREAKING CHANGE: b"]),
            Some(Bump::Major)
        );
    }

    #[test]
    fn the_next_version_starts_the_lower_parts_again() {
        assert_eq!(next_version(Some((1, 2, 3)), Bump::Major), (2, 0, 0));
        assert_eq!(next_version(Some((1, 2, 3)), Bump::Minor), (1, 3, 0));
        assert_eq!(next_version(Some((1, 2, 3)), Bump::Patch), (1, 2, 4));
        assert_eq!(next_version(None, Bump::Patch), (1, 0, 0));
        assert_eq!(version_of("v10.0.2"), Some((10, 0, 2)));
        assert_eq!(version_of("v1.0.0-rc.1"), None);
        assert_eq!(version_of("list"), None);
    }

    #[test]
    fn a_revert_and_what_it_reverts_both_leave() {
        let found = without_reverted(vec![
            commit("c", "fix: kept"),
            commit("b", "Revert \"feat: x\"\n\nThis reverts commit a."),
            commit("a", "feat: x"),
        ]);
        let hashes: Vec<&str> = found.iter().map(|commit| commit.hash.as_str()).collect();
        assert_eq!(hashes, ["c"]);
    }

    #[test]
    fn a_date_is_the_utc_day() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(1_709_251_199), "2024-02-29");
        assert_eq!(date_of(1_709_251_200), "2024-03-01");
        assert_eq!(date_of(1_767_225_599), "2025-12-31");
    }

    #[test]
    fn the_changelog_gains_the_notes_above_the_older_ones() {
        assert_eq!(changelog_with("", "## b\n"), "## b\n");
        assert_eq!(changelog_with("## a\n", "## b\n\n"), "## b\n\n## a\n");
    }

    #[test]
    fn the_version_moves_in_the_manifest_the_lock_and_the_package() {
        let manifest = "[workspace.package]\nversion = \"0.0.0\"\nrepository = \"r\"\n";
        let lock = "[[package]]\nname = \"ours\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"theirs\"\nversion = \"0.0.0\"\nsource = \"x\"\n";
        let (manifest, lock) = cargo_at(manifest, lock, "1.2.3").unwrap();
        assert!(manifest.contains("version = \"1.2.3\""));
        assert!(lock.contains("name = \"ours\"\nversion = \"1.2.3\""));
        assert!(lock.contains("name = \"theirs\"\nversion = \"0.0.0\""));
        assert_eq!(
            package_at("{\"name\":\"a\",\"version\":\"0.1.0\",\"x\":1}", "1.2.3").unwrap(),
            "{\n  \"name\": \"a\",\n  \"version\": \"1.2.3\",\n  \"x\": 1\n}\n"
        );
    }

    #[test]
    fn the_commit_is_pushed_before_the_tag_is_made() {
        let commands = record_commands("1.2.3", "notes", &["CHANGELOG.md".to_owned()]);
        let verbs: Vec<&str> = commands.iter().map(|command| command[0].as_str()).collect();
        assert_eq!(verbs, ["add", "commit", "push", "tag", "push"]);
        assert_eq!(commands[1][2], "chore(release): 1.2.3 [skip ci]\n\nnotes");
        assert_eq!(commands[4], ["push", "origin", "v1.2.3"]);
    }
}
