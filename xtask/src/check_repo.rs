//! `check-repo`: the rules about the repository's own files that no compiler sees.
//!
//! - Only `scripts/rust.sh` runs cargo.
//! - `deny.toml` allows no crate the dependency graph lacks.
//! - agent-shim sends a model request only from the sites that are configured to.
//! - The CI workflow keeps the properties the merge and the release depend on.
//!
//! It also fails on any tracked JavaScript, TypeScript or package manifest, and warns, without failing, when the clone's secrets filter names a file that does not exist. `--tool-pins` checks the one tool version Dependabot cannot bump, which needs the network.

mod ci;
mod sources;
mod tools;

use std::path::Path;

use crate::error::TaskError;
use crate::git;

fn read(path: &Path) -> Result<String, TaskError> {
    std::fs::read_to_string(path).map_err(|source| TaskError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// The tracked files, relative to `root`.
fn tracked(root: &Path) -> Result<Vec<String>, TaskError> {
    Ok(git::output(root, &["ls-files", "-z"])?
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Tracked files that would put JavaScript back into a repository that holds none.
fn javascript(files: &[String]) -> Vec<String> {
    const EXTENSIONS: [&str; 6] = [".ts", ".tsx", ".js", ".mjs", ".mts", ".cjs"];
    const MANIFESTS: [&str; 2] = ["package.json", "pnpm-lock.yaml"];
    files
        .iter()
        .filter(|path| {
            let name = path.rsplit('/').next().unwrap_or(path);
            EXTENSIONS.iter().any(|extension| name.ends_with(extension))
                || MANIFESTS.contains(&name)
        })
        .map(|path| {
            format!("check-repo: {path} is tracked, and the repository holds no JavaScript")
        })
        .collect()
}

/// What is wrong with the clone's `filter.secrets.clean`: a word of the command that is a path, relative to `root` unless absolute, and names nothing. `None` when every such word exists or the clone sets no filter. This is about the clone and not the repository's files, so it warns and never fails the check.
fn stale_filter(root: &Path) -> Option<String> {
    // git exits with a failure when the setting is absent.
    let command = git::output(
        root,
        &["config", "--local", "--get", "filter.secrets.clean"],
    )
    .ok()?;
    let missing = command
        .split_whitespace()
        .map(|word| word.trim_matches(['"', '\'']))
        .find(|word| word.contains('/') && !word.starts_with('-') && !root.join(word).exists())?;
    Some(format!(
        "check-repo: warning: filter.secrets.clean names {missing}, which does not exist; run `just install-hooks` (see docs/development.md)"
    ))
}

pub fn run() -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let files = tracked(&root)?;
    let mut problems = sources::cargo_entry(&root, &files)?;
    problems.extend(tools::unused_allowances(&root)?);
    problems.extend(sources::inference_sites(&root, &files)?);
    problems.extend(ci::problems(&root)?);
    problems.extend(javascript(&files));
    if let Some(warning) = stale_filter(&root) {
        eprintln!("{warning}");
    }
    Ok(problems)
}

pub fn tool_pins() -> Result<Vec<String>, TaskError> {
    tools::stale_pins(&git::root()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{Scratch, run as git_run};

    #[test]
    fn a_secrets_filter_naming_a_missing_file_is_warned_about() {
        let scratch = Scratch::repository("filter");
        assert_eq!(stale_filter(&scratch.0), None);
        let set = |command: &str| git_run(&scratch.0, &["config", "filter.secrets.clean", command]);
        set("python3 .githooks/git-filter-clean %f");
        let warning = stale_filter(&scratch.0).unwrap();
        assert!(warning.contains(".githooks/git-filter-clean"), "{warning}");
        scratch.write("scripts/rust.sh", "");
        set("sh scripts/rust.sh xtask hook filter-clean %f");
        assert_eq!(stale_filter(&scratch.0), None);
        set("sh 'scripts/rust.sh' --root=/nowhere/at/all %f");
        assert_eq!(stale_filter(&scratch.0), None);
    }

    #[test]
    fn javascript_and_manifests_are_found_wherever_they_are() {
        let files = [
            "src/a.ts",
            "docs/a.md",
            "x/package.json",
            "pnpm-lock.yaml",
            "crates/a.rs",
            "a.json",
        ]
        .map(str::to_owned);
        assert_eq!(javascript(&files).len(), 3);
    }
}
