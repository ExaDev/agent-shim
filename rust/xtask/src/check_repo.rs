//! `check-repo`: the rules about the repository's own files that no compiler sees.
//!
//! - Only `scripts/rust.sh` runs cargo.
//! - `rust/deny.toml` allows no crate the dependency graph lacks.
//! - agent-shim sends a model request only from the sites that are configured to.
//! - The CI workflow keeps the properties the merge and the release depend on.
//!
//! `--zero-js` also fails on any tracked JavaScript, TypeScript or package manifest, and `--tool-pins` checks the one tool version Dependabot cannot bump, which needs the network.

mod ci;
mod sources;
mod tools;

use std::path::Path;

use crate::error::TaskError;
use crate::git;

/// Whether the zero-JavaScript guard runs without being asked for. The change that removes the TypeScript sets it.
const ZERO_JS_REQUIRED: bool = false;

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

pub fn run(zero_js: bool) -> Result<Vec<String>, TaskError> {
    let root = git::root()?;
    let files = tracked(&root)?;
    let mut problems = sources::cargo_entry(&root, &files)?;
    problems.extend(tools::unused_allowances(&root)?);
    problems.extend(sources::inference_sites(&root, &files)?);
    problems.extend(ci::problems(&root)?);
    if zero_js || ZERO_JS_REQUIRED {
        problems.extend(javascript(&files));
    }
    Ok(problems)
}

pub fn tool_pins() -> Result<Vec<String>, TaskError> {
    tools::stale_pins(&git::root()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_and_manifests_are_found_wherever_they_are() {
        let files = [
            "src/a.ts",
            "docs/a.md",
            "x/package.json",
            "pnpm-lock.yaml",
            "rust/a.rs",
            "a.json",
        ]
        .map(str::to_owned);
        assert_eq!(javascript(&files).len(), 3);
    }
}
