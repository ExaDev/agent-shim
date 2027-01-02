//! Which of the `pre-push` checks the changed paths can break.
//!
//! A path belongs to the workspace member whose directory holds it, and a change to a member can break it and every member that depends on it. A path outside every member is either read by a member's tests ([`READ_BY`]), one no local check reads ([`reads_nothing`]), or unknown, and an unknown path runs everything.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

/// A workspace member: its package name, its directory relative to the repository root with `/` separators, and the members it depends on in any dependency kind.
#[derive(Debug)]
pub struct Member {
    name: String,
    directory: String,
    depends_on: Vec<String>,
}

/// The paths outside a member that its tests read. A name ending in `/` is a directory.
const READ_BY: [(&str, &[&str]); 4] = [
    ("conformance/", &["agent-shim-conformance", "xtask"]),
    ("schema/", &["xtask"]),
    (".github/actions/", &["xtask"]),
    ("docs/rc-slash-commands.md", &["agent-shim-dev"]),
];

/// The files that configure the build of every member.
const WORKSPACE_FILES: [&str; 3] = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"];

/// The dependency rules, which only the dependency checks read.
const DENY_FILES: [&str; 2] = ["deny.toml", "deny-boundaries.toml"];

/// Whether neither the compiler, a test nor a dependency check reads this path: documentation, workflows and the configuration of git and the editor. The repository checks, which run on every push, read some of them.
fn reads_nothing(path: &str) -> bool {
    const FILES: [&str; 6] = [
        ".editorconfig",
        ".gitattributes",
        ".gitignore",
        "LICENSE",
        "justfile",
        "install.sh",
    ];
    const DIRECTORIES: [&str; 3] = ["docs/", ".github/", ".githooks/"];
    path.ends_with(".md")
        || FILES.contains(&path)
        || DIRECTORIES
            .iter()
            .any(|directory| path.starts_with(directory))
}

/// What the compiler and the tests must run over.
#[derive(Debug, PartialEq)]
pub enum Rust {
    /// The whole workspace.
    Workspace,
    /// These packages alone, which may be none.
    Packages(BTreeSet<String>),
}

/// What the changed paths call for beyond the checks every push runs.
#[derive(Debug, PartialEq)]
pub struct Selection {
    pub rust: Rust,
    pub deny: bool,
    pub corpus: bool,
}

impl Selection {
    /// The selection for a change set that cannot be classified.
    pub const EVERYTHING: Self = Self {
        rust: Rust::Workspace,
        deny: true,
        corpus: true,
    };
}

/// Classifies the changed paths against the workspace's members.
pub fn select(changed: &[String], members: &[Member]) -> Selection {
    let mut affected = BTreeSet::new();
    let (mut deny, mut corpus) = (false, false);
    for path in changed {
        corpus |= path.starts_with("conformance/");
        let holding = members.iter().find(|member| {
            path.strip_prefix(member.directory.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        });
        let readers = READ_BY
            .iter()
            .find(|(read, _)| path == read || (read.ends_with('/') && path.starts_with(read)));
        if WORKSPACE_FILES.contains(&path.as_str()) {
            return Selection::EVERYTHING;
        } else if DENY_FILES.contains(&path.as_str()) {
            deny = true;
        } else if let Some(member) = holding {
            affected.insert(member.name.clone());
        } else if let Some((_, names)) = readers {
            affected.extend(names.iter().map(|name| (*name).to_owned()));
        } else if !reads_nothing(path) {
            return Selection::EVERYTHING;
        }
    }
    loop {
        let dependants: Vec<String> = members
            .iter()
            .filter(|member| !affected.contains(&member.name))
            .filter(|member| member.depends_on.iter().any(|name| affected.contains(name)))
            .map(|member| member.name.clone())
            .collect();
        if dependants.is_empty() {
            break;
        }
        affected.extend(dependants);
    }
    Selection {
        deny: deny || !affected.is_empty(),
        rust: Rust::Packages(affected),
        corpus,
    }
}

/// The members that the metadata Cargo prints with `--no-deps` describes, or `None` when the text is not that description.
pub fn members(metadata: &str) -> Option<Vec<Member>> {
    let metadata: Value = serde_json::from_str(metadata).ok()?;
    let root = Path::new(metadata.get("workspace_root")?.as_str()?);
    metadata
        .get("packages")?
        .as_array()?
        .iter()
        .map(|package| {
            let manifest = Path::new(package.get("manifest_path")?.as_str()?);
            let directory: Vec<_> = manifest
                .parent()?
                .strip_prefix(root)
                .ok()?
                .iter()
                .map(|part| part.to_str())
                .collect::<Option<_>>()?;
            let depends_on = package
                .get("dependencies")?
                .as_array()?
                .iter()
                .filter(|dependency| dependency.get("path").is_some_and(Value::is_string))
                .map(|dependency| Some(dependency.get("name")?.as_str()?.to_owned()))
                .collect::<Option<_>>()?;
            Some(Member {
                name: package.get("name")?.as_str()?.to_owned(),
                directory: directory.join("/"),
                depends_on,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `base` is used by `middle`, which `top` uses; `aside` stands alone.
    fn workspace() -> Vec<Member> {
        let member = |name: &str, depends_on: &[&str]| Member {
            name: name.to_owned(),
            directory: format!("crates/{name}"),
            depends_on: depends_on.iter().map(|name| (*name).to_owned()).collect(),
        };
        vec![
            member("base", &[]),
            member("middle", &["base"]),
            member("top", &["middle"]),
            member("aside", &[]),
        ]
    }

    fn selected(changed: &[&str]) -> Selection {
        let changed: Vec<String> = changed.iter().map(|path| (*path).to_owned()).collect();
        select(&changed, &workspace())
    }

    fn only(names: &[&str], deny: bool, corpus: bool) -> Selection {
        Selection {
            rust: Rust::Packages(names.iter().map(|name| (*name).to_owned()).collect()),
            deny,
            corpus,
        }
    }

    #[test]
    fn documentation_workflows_and_configuration_build_nothing() {
        for path in [
            "README.md",
            "docs/development.md",
            "docs/images/a.png",
            "LICENSE",
            ".github/workflows/ci.yml",
            ".github/dependabot.yml",
            ".githooks/pre-push",
            ".gitignore",
            "justfile",
            "install.sh",
        ] {
            assert_eq!(selected(&[path]), only(&[], false, false), "{path}");
        }
        assert_eq!(selected(&[]), only(&[], false, false));
    }

    #[test]
    fn a_member_change_runs_the_member_and_its_dependants() {
        assert_eq!(
            selected(&["crates/base/src/lib.rs"]),
            only(&["base", "middle", "top"], true, false)
        );
        assert_eq!(
            selected(&["crates/middle/Cargo.toml"]),
            only(&["middle", "top"], true, false)
        );
        assert_eq!(
            selected(&["crates/top/README.md", "crates/aside/data/a.json"]),
            only(&["aside", "top"], true, false)
        );
    }

    #[test]
    fn a_file_a_test_reads_outside_its_member_runs_that_test() {
        assert_eq!(
            selected(&["conformance/paths/a.json"]),
            only(&["agent-shim-conformance", "xtask"], true, true)
        );
        assert_eq!(
            selected(&["schema/A.schema.json"]),
            only(&["xtask"], true, false)
        );
        assert_eq!(
            selected(&[".github/actions/brew-install/install.sh"]),
            only(&["xtask"], true, false)
        );
        assert_eq!(
            selected(&["docs/rc-slash-commands.md"]),
            only(&["agent-shim-dev"], true, false)
        );
    }

    #[test]
    fn the_dependency_rules_run_the_dependency_checks_alone() {
        for path in DENY_FILES {
            assert_eq!(selected(&[path]), only(&[], true, false), "{path}");
        }
    }

    #[test]
    fn workspace_files_and_unknown_paths_run_everything() {
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "scripts/rust.sh",
            ".cargo/config.toml",
            "crates/removed/src/lib.rs",
            "something-new",
        ] {
            assert_eq!(
                selected(&["README.md", path]),
                Selection::EVERYTHING,
                "{path}"
            );
        }
    }

    #[test]
    fn metadata_gives_each_member_its_directory_and_the_members_it_uses() {
        let metadata = r#"{"workspace_root":"/w","packages":[{"name":"a","manifest_path":"/w/crates/a/Cargo.toml","dependencies":[{"name":"serde"},{"name":"b","path":"/w/b"}]}]}"#;
        let members = members(metadata).unwrap();
        assert_eq!(members[0].directory, "crates/a");
        assert_eq!(members[0].depends_on, ["b"]);
        assert!(super::members("{}").is_none());
    }

    #[test]
    fn the_members_named_as_readers_are_in_the_workspace() {
        let root = crate::git::root().unwrap();
        let output = std::process::Command::new("sh")
            .args(["scripts/rust.sh", "metadata"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let members = members(&String::from_utf8(output.stdout).unwrap()).unwrap();
        for name in READ_BY.iter().flat_map(|(_, names)| names.iter()) {
            assert!(members.iter().any(|member| member.name == *name), "{name}");
        }
    }
}
