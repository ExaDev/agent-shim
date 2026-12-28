//! What the CI workflow must keep true: the aggregate check the merge waits on needs every job, Homebrew is installed one way, the Windows smoke jobs dial, there is one release step, a commit a bot merged is released, and every download retries without feeding a shell.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::TaskError;
use crate::yaml;

/// The job merge-when-green waits on.
const AGGREGATE: &str = "required-checks";

/// Jobs the gate and the branch's reviewers look for by name, cargo-deny in particular.
const NAMED_JOBS: [(&str, &str); 3] = [
    ("rust", "Rust"),
    ("cargo-deny", "cargo-deny"),
    ("conformance-scrub", "conformance-scrub"),
];

const BREW_ACTION: &str = "./.github/actions/brew-install";
const BREW_JOBS: [&str; 3] = [
    "verify-tap-macos",
    "verify-tap-macos-x64",
    "verify-tap-linux",
];
const DIAL_ACTION: &str = "./.github/actions/dial-smoke";
const DIAL_JOBS: [&str; 2] = ["smoke-test-windows-x64", "smoke-test-windows-arm64"];

/// The command that releases.
const RELEASE_COMMAND: &str = "xtask release --execute";

/// The workflow that merges dependency updates with the workflow token, and the command it releases them with: such a merge starts no push run, so it is released only if the merge dispatches the workflow that releases.
const AUTO_MERGE_WORKFLOW: &str = ".github/workflows/dependabot-auto-merge.yml";
const DISPATCH_COMMAND: &str = "gh workflow run ci.yml --ref main";

fn steps(job: &Value) -> &[Value] {
    job["steps"].as_array().map_or(&[], Vec::as_slice)
}

fn uses(step: &Value, action: &str) -> bool {
    step["uses"].as_str() == Some(action)
}

fn gate_problems(jobs: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut problems = Vec::new();
    let aggregate = jobs.get(AGGREGATE).unwrap_or(&Value::Null);
    if aggregate["name"].as_str() != Some("Required checks") {
        problems.push(format!(
            "{AGGREGATE} is not named `Required checks`, which the merge waits for"
        ));
    }
    let needs: Vec<&str> = aggregate["needs"]
        .as_array()
        .map(|needs| needs.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for id in jobs.keys().filter(|id| *id != AGGREGATE) {
        if !needs.contains(&id.as_str()) {
            problems.push(format!(
                "{AGGREGATE} does not need {id}, so its failure would not block a merge"
            ));
        }
    }
    for need in needs.iter().filter(|need| !jobs.contains_key(**need)) {
        problems.push(format!("{AGGREGATE} needs {need}, which is no job"));
    }
    for (id, name) in NAMED_JOBS {
        if jobs.get(id).and_then(|job| job["name"].as_str()) != Some(name) {
            problems.push(format!("the job {id} is missing or not named `{name}`"));
        }
    }
    problems
}

/// A `brew install`, `tap`, `reinstall` or `upgrade` run as a command.
fn runs_brew(script: &str) -> bool {
    const WRAPPERS: [&str; 6] = ["sudo", "time", "xargs", "command", "exec", "env"];
    script.lines().any(|line| {
        line.match_indices("brew").any(|(index, _)| {
            let after = &line[index + "brew".len()..];
            let verb = after.trim_start();
            let is_verb = after.len() > verb.len()
                && ["install", "tap", "reinstall", "upgrade"]
                    .iter()
                    .any(|word| {
                        verb.strip_prefix(word).is_some_and(|rest| {
                            !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_')
                        })
                    });
            if !is_verb {
                return false;
            }
            let before = &line[..index];
            let mut head = before.trim_end();
            if head.is_empty() || head.ends_with([';', '&', '|', '(']) {
                return true;
            }
            if head.len() == before.len() {
                return false;
            }
            loop {
                let start = head.rfind(char::is_whitespace).map_or(0, |space| space + 1);
                let word = &head[start..];
                let assignment = word.split_once('=').is_some_and(|(name, value)| {
                    !value.is_empty()
                        && !name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                });
                if !assignment {
                    return WRAPPERS.contains(&word.trim_start_matches([';', '&', '|', '(']));
                }
                head = head[..start].trim_end();
            }
        })
    })
}

fn job_problems(jobs: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut problems = Vec::new();
    for id in BREW_JOBS {
        if !jobs
            .get(id)
            .is_some_and(|job| steps(job).iter().any(|step| uses(step, BREW_ACTION)))
        {
            problems.push(format!("the job {id} does not install with {BREW_ACTION}"));
        }
    }
    for id in DIAL_JOBS {
        let steps = jobs.get(id).map_or(&[] as &[Value], steps);
        let checkout = steps.iter().position(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        });
        let dial = steps.iter().position(|step| uses(step, DIAL_ACTION));
        if !matches!((checkout, dial), (Some(checkout), Some(dial)) if dial > checkout) {
            problems.push(format!(
                "the job {id} does not check the repository out and then use {DIAL_ACTION}"
            ));
        }
    }
    for (id, job) in jobs {
        if !DIAL_JOBS.contains(&id.as_str())
            && steps(job).iter().any(|step| uses(step, DIAL_ACTION))
        {
            problems.push(format!(
                "the job {id} uses {DIAL_ACTION}, which belongs in the Windows smoke jobs"
            ));
        }
    }
    let releases: Vec<&Value> = jobs
        .values()
        .flat_map(steps)
        .filter(|step| {
            step["run"]
                .as_str()
                .is_some_and(|run| run.contains(RELEASE_COMMAND))
        })
        .collect();
    if releases.len() != 1 {
        problems.push(format!(
            "expected one release step, found {}",
            releases.len()
        ));
    }
    problems
}

/// What keeps a commit merged by a bot from being released, given the two workflows' text.
fn dispatch_problems(auto_merge: &str, ci: &str) -> Vec<String> {
    let line = |text: &str, wanted: &str| {
        text.lines()
            .any(|line| line.trim_start().starts_with(wanted))
    };
    [
        (
            auto_merge.contains(DISPATCH_COMMAND),
            format!("{AUTO_MERGE_WORKFLOW} does not run `{DISPATCH_COMMAND}` after a merge"),
        ),
        (
            line(auto_merge, "actions: write"),
            format!("{AUTO_MERGE_WORKFLOW} lacks `actions: write`, which the dispatch needs"),
        ),
        (
            line(ci, "workflow_dispatch:"),
            "ci.yml does not accept a dispatch".to_owned(),
        ),
    ]
    .into_iter()
    .filter_map(|(kept, problem)| (!kept).then_some(problem))
    .collect()
}

/// The commands of a workflow that run `curl`, continuation lines joined, each with the line it starts on.
fn downloads(workflow: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let mut pending: Option<(usize, String)> = None;
    for (index, physical) in workflow.lines().enumerate() {
        let (line, text) = match pending.take() {
            Some((line, text)) => (line, format!("{text} {}", physical.trim())),
            None => (index + 1, physical.trim().to_owned()),
        };
        if let Some(open) = text.strip_suffix('\\') {
            pending = Some((line, open.trim_end().to_owned()));
            continue;
        }
        if !text.starts_with('#') && !word_starts(&text, "curl").is_empty() {
            found.push((line, text));
        }
    }
    found
}

/// Where `word` stands as a word of its own.
fn word_starts(text: &str, word: &str) -> Vec<usize> {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word)
        .filter(|(index, _)| {
            !text[..*index].chars().next_back().is_some_and(part)
                && !text[index + word.len()..].chars().next().is_some_and(part)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Whether a shell is named at the start of `word`, not as part of a file name.
fn is_shell(word: &str) -> bool {
    let name = word.rsplit('/').next().unwrap_or(word);
    ["sh", "bash", "zsh", "dash"].iter().any(|shell| {
        name.strip_prefix(shell).is_some_and(|rest| {
            !rest.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
    })
}

/// Whether what `curl` downloads reaches a shell as it arrives: a retry after a dropped stream would append the whole body to the part already received.
fn feeds_shell(command: &str) -> bool {
    let substituted = command.match_indices("curl").any(|(index, _)| {
        let before = command[..index].trim_end();
        before.ends_with("<(")
            || (before.ends_with("$(") && before.split_whitespace().any(is_shell))
    });
    let piped = word_starts(command, "curl").first().is_some_and(|&start| {
        command[start..].split('|').skip(1).any(|segment| {
            segment
                .split_whitespace()
                .find(|word| {
                    !word.starts_with('-')
                        && !["sudo", "env", "exec", "command", "nice", "time"].contains(word)
                })
                .is_some_and(is_shell)
        })
    });
    substituted || piped
}

fn download_problems(workflow: &str) -> Vec<String> {
    let commands = downloads(workflow);
    let mut problems = Vec::new();
    if commands.is_empty() {
        problems.push("found no download to check".to_owned());
    }
    for (line, text) in commands {
        if !text
            .split_whitespace()
            .skip(1)
            .any(|word| word == "--retry")
        {
            problems.push(format!(
                "line {line}: curl without --retry fails the job on one dropped stream"
            ));
        }
        if feeds_shell(&text) {
            problems.push(format!(
                "line {line}: a retried download is fed straight into a shell"
            ));
        }
    }
    problems
}

/// Every run step of the workflows and composite actions, with where it is.
fn run_steps(root: &Path) -> Result<Vec<(String, String)>, TaskError> {
    let list = |directory: PathBuf| -> Result<Vec<PathBuf>, TaskError> {
        let failed = |source| TaskError::Io {
            path: directory.clone(),
            source,
        };
        std::fs::read_dir(&directory)
            .map_err(failed)?
            .map(|entry| entry.map(|entry| entry.path()).map_err(failed))
            .collect()
    };
    let mut files: Vec<PathBuf> = list(root.join(".github/workflows"))?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "yml"))
        .collect();
    files.extend(
        list(root.join(".github/actions"))?
            .into_iter()
            .map(|path| path.join("action.yml")),
    );
    let mut found = Vec::new();
    for path in files {
        let document = document(&path)?;
        let jobs = document["jobs"].as_object();
        let owners = jobs
            .map(|jobs| jobs.values().collect::<Vec<_>>())
            .unwrap_or_else(|| vec![&document["runs"]]);
        let name = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        for step in owners.into_iter().flat_map(steps) {
            if let Some(run) = step["run"].as_str() {
                found.push((name.clone(), run.to_owned()));
            }
        }
    }
    Ok(found)
}

fn document(path: &Path) -> Result<Value, TaskError> {
    yaml::read(&super::read(path)?).map_err(|detail| TaskError::Json {
        what: path.display().to_string(),
        detail,
    })
}

pub fn problems(root: &Path) -> Result<Vec<String>, TaskError> {
    let path = root.join(".github/workflows/ci.yml");
    let workflow = super::read(&path)?;
    let document = document(&path)?;
    let jobs = document["jobs"]
        .as_object()
        .ok_or_else(|| TaskError::Build(format!("{} has no jobs", path.display())))?;
    let mut problems = gate_problems(jobs);
    problems.extend(job_problems(jobs));
    problems.extend(download_problems(&workflow));
    problems.extend(dispatch_problems(
        &super::read(&root.join(AUTO_MERGE_WORKFLOW))?,
        &workflow,
    ));
    for (file, run) in run_steps(root)? {
        if runs_brew(&run) {
            problems.push(format!(
                "{file} runs brew itself instead of through {BREW_ACTION}"
            ));
        }
    }
    Ok(problems
        .into_iter()
        .map(|problem| format!("check-repo: ci: {problem}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn brew_run_as_a_command_is_found_in_each_shape() {
        for shape in [
            "brew install x",
            "  brew tap x",
            "cd y && brew install x",
            "true; brew tap x",
            "sudo brew install x",
            "echo x | brew install",
            "(brew install x)",
            "env CI=1 brew install x",
            "set -e\nbrew install x",
        ] {
            assert!(runs_brew(shape), "{shape}");
        }
        for shape in [
            "echo brewing",
            "brew list --versions x",
            "$(brew --prefix)/bin/x",
            "# brew install x",
        ] {
            assert!(!runs_brew(shape), "{shape}");
        }
    }

    #[test]
    fn a_job_outside_the_aggregate_is_reported() {
        let jobs = json!({
            "rust": { "name": "Rust" },
            "cargo-deny": { "name": "cargo-deny" },
            "conformance-scrub": { "name": "conformance-scrub" },
            "stray": {},
            "required-checks": { "name": "Required checks", "needs": ["rust", "cargo-deny", "conformance-scrub"] },
        });
        let problems = gate_problems(jobs.as_object().unwrap());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("stray"));
    }

    #[test]
    fn a_bot_merge_must_dispatch_the_release() {
        let auto_merge =
            "permissions:\n    actions: write # why\nrun: gh workflow run ci.yml --ref main\n";
        let ci = "on:\n  workflow_dispatch:\n";
        assert!(dispatch_problems(auto_merge, ci).is_empty());
        assert_eq!(dispatch_problems("run: gh pr merge", ci).len(), 2);
        assert_eq!(dispatch_problems(auto_merge, "on:\n  push:\n").len(), 1);
    }

    #[test]
    fn a_download_must_retry_and_not_feed_a_shell() {
        let ok = "  curl -fsSL --retry 3 -o install.sh https://x\n";
        assert!(download_problems(ok).is_empty());
        assert_eq!(download_problems("curl -o f https://x\n").len(), 1);
        for piped in [
            "curl --retry 3 https://x | sh",
            "curl --retry 3 https://x | sudo -E /bin/bash",
            "sh -c \"$(curl --retry 3 https://x)\"",
            "bash <(curl --retry 3 https://x)",
        ] {
            assert_eq!(download_problems(piped).len(), 1, "{piped}");
        }
        assert_eq!(downloads("curl \\\n  --retry 3 x")[0].1, "curl --retry 3 x");
    }
}
