//! The rules that ask another tool: cargo-deny for the dependency graph, crates.io for the releases of a pinned tool.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::error::TaskError;

/// The days a release waits before the pin must take it, the same cooldown `.github/dependabot.yml` applies to crates.
const COOLDOWN_DAYS: u64 = 7;

const CRATES_IO: &str = "https://crates.io/api/v1/crates/cargo-deny";

fn output(command: &mut Command, program: &str) -> Result<std::process::Output, TaskError> {
    command.output().map_err(|source| TaskError::Io {
        path: PathBuf::from(program),
        source,
    })
}

/// The names under `[bans] allow`, one entry a line, each `{ crate = "name", ... }` or a bare string.
fn allowed_names(config: &str) -> BTreeSet<String> {
    let bans = config
        .split("\n[")
        .find(|table| table.starts_with("bans]"))
        .unwrap_or_default();
    bans.lines()
        .skip_while(|line| !line.starts_with("allow = ["))
        .skip(1)
        .take_while(|line| !line.starts_with(']'))
        .filter_map(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix('{').map_or(line, |rest| {
                rest.trim_start().strip_prefix("crate = ").unwrap_or(rest)
            });
            line.strip_prefix('"')?
                .split_once('"')
                .map(|(name, _)| name.to_owned())
        })
        .collect()
}

/// The crates cargo-deny's diagnostics name, by their code.
fn diagnosed(report: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in report.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record["type"] != "diagnostic" {
            continue;
        }
        let code = record["fields"]["code"].as_str().unwrap_or_default();
        let name = record["fields"]["message"]
            .as_str()
            .and_then(|message| message.strip_prefix("crate '"))
            .and_then(|rest| rest.split_once(" = "))
            .map(|(name, _)| name.to_owned());
        let entry = found.entry(code.to_owned()).or_default();
        entry.extend(name);
    }
    found
}

fn compare(allowed: &BTreeSet<String>, found: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let none = BTreeSet::new();
    let refused = found.get("not-allowed").unwrap_or(&none);
    let in_graph: BTreeSet<&String> = found
        .get("allowed")
        .unwrap_or(&none)
        .iter()
        .chain(refused)
        .collect();
    allowed
        .iter()
        .filter(|name| !in_graph.contains(name))
        .map(|name| {
            format!("check-repo: deny.toml allows {name}, which cargo-deny does not find in the dependency graph")
        })
        .chain(refused.iter().map(|name| {
            format!("check-repo: {name} is in the dependency graph and is not allowed by deny.toml")
        }))
        .collect()
}

/// cargo-deny fails a crate the allowlist lacks, but only notes one nothing uses, so the list could grow unreviewed. The graph is taken from cargo-deny itself, which is what enforces it.
pub fn unused_allowances(root: &Path) -> Result<Vec<String>, TaskError> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = workspace.parent().unwrap_or(workspace);
    let config = workspace.join("deny.toml");
    let report = output(
        Command::new("sh")
            .arg("scripts/rust.sh")
            .arg("deny-bans-json")
            .arg(workspace.join("Cargo.toml"))
            .arg(&config)
            .current_dir(root),
        "sh",
    )?;
    let report = String::from_utf8_lossy(&report.stderr);
    let found = diagnosed(&report);
    if found.is_empty() {
        return Err(TaskError::Build(format!(
            "cargo-deny reported no diagnostics: {}",
            report.chars().take(500).collect::<String>()
        )));
    }
    Ok(compare(&allowed_names(&super::read(&config)?), &found))
}

type Version = (u64, u64, u64);

fn version(text: &str) -> Option<Version> {
    let mut parts = text.split('.').map(|part| part.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn shown((major, minor, patch): Version) -> String {
    format!("{major}.{minor}.{patch}")
}

/// Each cargo-deny version the workflows pin, with the files that pin it.
fn pins(workflows: &[(String, String)]) -> BTreeMap<String, BTreeSet<String>> {
    const PIN: &str = "cargo-deny@";
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (name, text) in workflows {
        for (index, _) in text.match_indices(PIN) {
            let value = &text[index + PIN.len()..];
            let end = value
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
                .unwrap_or(value.len());
            if value.starts_with(|c: char| c.is_ascii_digit()) {
                found
                    .entry(value[..end].to_owned())
                    .or_default()
                    .insert(name.clone());
            }
        }
    }
    found
}

/// What is wrong with the pins given the releases crates.io lists and the newest instant a release may have been published to be eligible, as `YYYY-MM-DDTHH:MM:SS` in UTC.
fn pin_problems(
    pinned: &BTreeMap<String, BTreeSet<String>>,
    releases: &[Value],
    cutoff: &str,
) -> Vec<String> {
    let mut versions = pinned.keys();
    let (Some(one), None) = (versions.next(), versions.next()) else {
        return vec![if pinned.is_empty() {
            "check-repo: no cargo-deny pin found in the workflows".to_owned()
        } else {
            format!("check-repo: the workflows pin different cargo-deny versions: {pinned:?}")
        }];
    };
    let Some(current) = version(one) else {
        return vec![format!(
            "check-repo: cargo-deny is pinned to {one}, which is not an exact release"
        )];
    };
    releases
        .iter()
        .filter(|release| release["yanked"] != Value::Bool(true))
        .filter(|release| {
            release["created_at"]
                .as_str()
                .and_then(|published| published.get(..cutoff.len()))
                .is_some_and(|published| published <= cutoff)
        })
        .filter_map(|release| release["num"].as_str().and_then(version))
        .filter(|release| *release > current)
        .max()
        .map(|newer| {
            format!(
                "check-repo: cargo-deny is pinned to {one}, and {} has been out for more than {COOLDOWN_DAYS} days",
                shown(newer)
            )
        })
        .into_iter()
        .collect()
}

pub fn stale_pins(root: &Path) -> Result<Vec<String>, TaskError> {
    let directory = root.join(".github/workflows");
    let mut workflows = Vec::new();
    for entry in std::fs::read_dir(&directory).map_err(|source| TaskError::Io {
        path: directory.clone(),
        source,
    })? {
        let path = entry
            .map_err(|source| TaskError::Io {
                path: directory.clone(),
                source,
            })?
            .path();
        if path.extension().is_some_and(|extension| extension == "yml") {
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            workflows.push((name, super::read(&path)?));
        }
    }
    let response = output(
        Command::new("curl").args([
            "-fsSL",
            "--retry",
            "5",
            "--retry-all-errors",
            "--max-time",
            "30",
            "-A",
            "tool-pin-check",
            CRATES_IO,
        ]),
        "curl",
    )?;
    if !response.status.success() {
        return Err(TaskError::Build(format!(
            "curl {CRATES_IO}: {}",
            String::from_utf8_lossy(&response.stderr).trim()
        )));
    }
    let body: Value =
        serde_json::from_slice(&response.stdout).map_err(|source| TaskError::Json {
            what: CRATES_IO.to_owned(),
            detail: source.to_string(),
        })?;
    let releases = body["versions"]
        .as_array()
        .ok_or_else(|| TaskError::Build(format!("{CRATES_IO} lists no versions")))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let then = now - COOLDOWN_DAYS * 86_400;
    let cutoff = format!(
        "{}T{:02}:{:02}:{:02}",
        crate::release::date_of(then),
        then / 3600 % 24,
        then / 60 % 60,
        then % 60
    );
    Ok(pin_problems(&pins(&workflows), releases, &cutoff))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_allow_array_is_read_in_both_forms_and_only_from_bans() {
        let config = "[licenses]\nallow = [\"MIT\"]\n\n[bans]\nallow = [\n    { crate = \"a\", reason = \"r\" },\n    \"b\",\n]\ndeny = [\n    { crate = \"c\" },\n]\n";
        assert_eq!(allowed_names(config), set(&["a", "b"]));
    }

    #[test]
    fn both_directions_of_a_difference_are_reported() {
        let report = "note\n{\"type\":\"diagnostic\",\"fields\":{\"code\":\"allowed\",\"message\":\"crate 'a = 1.0.0' is explicitly allowed\"}}\n{\"type\":\"diagnostic\",\"fields\":{\"code\":\"not-allowed\",\"message\":\"crate 'c = 1.0.0' is not allowed\"}}\n";
        let problems = compare(&set(&["a", "b"]), &diagnosed(report));
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("allows b"));
        assert!(problems[1].contains("c is in the dependency graph"));
    }

    #[test]
    fn a_newer_release_past_the_cooldown_fails_the_pin() {
        let pinned = pins(&[("ci.yml".to_owned(), "tool: cargo-deny@0.1.0\n".to_owned())]);
        let release = |num: &str, at: &str, yanked: bool| json!({ "num": num, "created_at": at, "yanked": yanked });
        let cutoff = "2026-01-10T00:00:00";
        let releases = [
            release("0.2.0", "2026-01-09T00:00:00.5+00:00", false),
            release("0.3.0", "2026-01-11T00:00:00+00:00", false),
            release("0.4.0", "2026-01-01T00:00:00+00:00", true),
            release("0.5.0-rc.1", "2026-01-01T00:00:00+00:00", false),
        ];
        assert!(pin_problems(&pinned, &releases, cutoff)[0].contains("0.2.0 has been out"));
        assert!(pin_problems(&pinned, &releases[1..], cutoff).is_empty());
        assert_eq!(pin_problems(&BTreeMap::new(), &releases, cutoff).len(), 1);
    }
}
