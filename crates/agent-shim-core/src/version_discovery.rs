//! Claude Code binary version discovery and verified-version gating.
//!
//! Pure over injected directory listings and `PATH` lookup functions so native CLI,
//! `check`, `doctor`, and tests share exact numeric-dotted version comparison rules.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// Claude Code versions verified end-to-end against Remote Control goal/compaction/turn routes.
pub const RC_SESSION_COMMAND_VERIFIED_VERSIONS: [&str; 12] = [
    "2.1.319", "2.1.325", "2.1.326", "2.1.327", "2.1.328", "2.1.329", "2.1.330", "2.1.331",
    "2.1.332", "2.1.333", "2.1.334", "2.1.335",
];

/// Entry inside Claude Code's `versions/` directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionsDirEntry {
    pub name: String,
    pub is_file: bool,
    pub is_executable: bool,
    pub size_bytes: u64,
}

/// Discovery source that supplied a `claude` executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionSource {
    VersionsDir,
    Path,
}

impl VersionSource {
    /// Wire label matching `check` and `doctor` diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VersionsDir => "versions-dir",
            Self::Path => "path-fallback",
        }
    }
}

/// Discovered `claude` executable path and metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredClaudeBinary {
    pub path: String,
    pub source: VersionSource,
    pub version: Option<String>,
}

/// Errors raised when locating a `claude` binary fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionDiscoveryError {
    NotInstalled {
        requested: String,
        versions_dir: String,
        installed: Vec<String>,
    },
    NotFound {
        versions_dir: String,
    },
}

impl fmt::Display for VersionDiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled {
                requested,
                versions_dir,
                installed,
            } => {
                let tail = if installed.is_empty() {
                    " (no versions are installed there).".to_owned()
                } else {
                    format!(". Installed: {}.", installed.join(", "))
                };
                write!(
                    f,
                    "Claude Code {requested} is pinned for this launch but is not installed under \"{versions_dir}\"{tail} Install it, or change or remove the pin (--claude-version, AGENT_SHIM_CLAUDE_VERSION, or launch.claudeVersion)."
                )
            }
            Self::NotFound { versions_dir } => write!(
                f,
                "Could not find a claude binary. Looked for genuinely-executable versioned binaries under \"{versions_dir}\" (missing, empty, or containing nothing executable) and for a \"claude\" executable on PATH (never this tool's own binary). Install Claude Code, or set the versions directory / PATH correctly, then try again."
            ),
        }
    }
}

impl std::error::Error for VersionDiscoveryError {}

/// Source precedence for a pinned Claude Code version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeVersionSource {
    Flag,
    Environment,
    Cascade,
}

impl ClaudeVersionSource {
    /// Wire label matching `CLAUDE_VERSION_SOURCES`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Environment => "environment",
            Self::Cascade => "cascade",
        }
    }
}

/// Resolved Claude Code version pin and its origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedClaudeVersion {
    pub version: String,
    pub source: ClaudeVersionSource,
}

/// Error raised when a `--claude-version` flag or `AGENT_SHIM_CLAUDE_VERSION` env var is invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidClaudeVersionError {
    pub value: String,
    pub origin: String,
}

impl fmt::Display for InvalidClaudeVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} names Claude Code version \"{}\", which is not an exact dotted-numeric version such as 2.1.220.",
            self.origin, self.value
        )
    }
}

impl std::error::Error for InvalidClaudeVersionError {}

/// Returns `true` when `name` matches `^\d+(?:\.\d+)*$`.
#[must_use]
pub fn is_numeric_dotted_version(name: &str) -> bool {
    !name.is_empty()
        && name
            .split('.')
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Compares two plain dotted-numeric version strings numerically per segment,
/// treating missing trailing segments as `0`.
///
/// # Errors
///
/// Returns an error if either string is not a valid plain dotted-numeric version.
pub fn compare_versions(a: &str, b: &str) -> Result<Ordering, String> {
    if !is_numeric_dotted_version(a) {
        return Err(format!(
            "compareVersions: \"{a}\" is not a valid plain dotted-numeric version"
        ));
    }
    if !is_numeric_dotted_version(b) {
        return Err(format!(
            "compareVersions: \"{b}\" is not a valid plain dotted-numeric version"
        ));
    }
    let segs_a: Vec<u128> = a
        .split('.')
        .map(|s| s.parse::<u128>().unwrap_or(u128::MAX))
        .collect();
    let segs_b: Vec<u128> = b
        .split('.')
        .map(|s| s.parse::<u128>().unwrap_or(u128::MAX))
        .collect();
    let len = segs_a.len().max(segs_b.len());
    for i in 0..len {
        let va = segs_a.get(i).copied().unwrap_or(0);
        let vb = segs_b.get(i).copied().unwrap_or(0);
        match va.cmp(&vb) {
            Ordering::Equal => {}
            non_eq => return Ok(non_eq),
        }
    }
    Ok(Ordering::Equal)
}

fn is_runnable_version(entry: &VersionsDirEntry) -> bool {
    entry.is_file
        && entry.is_executable
        && entry.size_bytes > 0
        && is_numeric_dotted_version(&entry.name)
}

/// Returns runnable versioned binaries sorted oldest-first by numeric segment comparison.
#[must_use]
pub fn installed_versions(entries: &[VersionsDirEntry]) -> Vec<String> {
    let mut versions: Vec<String> = entries
        .iter()
        .filter(|entry| is_runnable_version(entry))
        .map(|entry| entry.name.clone())
        .collect();
    versions.sort_by(|a, b| compare_versions(a, b).unwrap_or(Ordering::Equal));
    versions
}

/// Returns the highest runnable version in `entries`, or `None` when none qualifies.
#[must_use]
pub fn pick_highest_version(entries: &[VersionsDirEntry]) -> Option<String> {
    installed_versions(entries).pop()
}

/// Resolves the Claude Code binary from `versions_dir` (honouring `pinned_version` if set) or
/// falls back to `path_dirs` while skipping binaries owned by `agent-shim`.
///
/// # Errors
///
/// Returns [`VersionDiscoveryError`] when a pinned version is missing or no `claude` binary exists.
pub fn discover_claude_binary(
    versions_dir: &Path,
    entries: &[VersionsDirEntry],
    path_dirs: &[PathBuf],
    find_executable_in_dir: &dyn Fn(&Path, &str) -> Option<PathBuf>,
    pinned_version: Option<&str>,
    is_own_binary: &dyn Fn(&Path) -> bool,
) -> Result<DiscoveredClaudeBinary, VersionDiscoveryError> {
    let installed = installed_versions(entries);
    if let Some(pin) = pinned_version {
        if !installed.iter().any(|v| v == pin) {
            return Err(VersionDiscoveryError::NotInstalled {
                requested: pin.to_owned(),
                versions_dir: versions_dir.to_string_lossy().into_owned(),
                installed,
            });
        }
        return Ok(DiscoveredClaudeBinary {
            path: versions_dir.join(pin).to_string_lossy().into_owned(),
            source: VersionSource::VersionsDir,
            version: Some(pin.to_owned()),
        });
    }

    if let Some(highest) = installed.last() {
        return Ok(DiscoveredClaudeBinary {
            path: versions_dir.join(highest).to_string_lossy().into_owned(),
            source: VersionSource::VersionsDir,
            version: Some(highest.clone()),
        });
    }

    for dir in path_dirs {
        if let Some(found) = find_executable_in_dir(dir, "claude")
            && !is_own_binary(&found)
        {
            return Ok(DiscoveredClaudeBinary {
                path: found.to_string_lossy().into_owned(),
                source: VersionSource::Path,
                version: None,
            });
        }
    }

    Err(VersionDiscoveryError::NotFound {
        versions_dir: versions_dir.to_string_lossy().into_owned(),
    })
}

/// Resolves `--claude-version` > `AGENT_SHIM_CLAUDE_VERSION` > `launch.claudeVersion`.
///
/// # Errors
///
/// Returns [`InvalidClaudeVersionError`] if `flag` or `AGENT_SHIM_CLAUDE_VERSION` is not a plain
/// dotted-numeric version.
pub fn resolve_claude_version(
    flag: Option<&str>,
    env: &BTreeMap<String, String>,
    cascade: Option<&str>,
) -> Result<Option<PinnedClaudeVersion>, InvalidClaudeVersionError> {
    if let Some(v) = flag {
        if !is_numeric_dotted_version(v) {
            return Err(InvalidClaudeVersionError {
                value: v.to_owned(),
                origin: "--claude-version".to_owned(),
            });
        }
        return Ok(Some(PinnedClaudeVersion {
            version: v.to_owned(),
            source: ClaudeVersionSource::Flag,
        }));
    }
    if let Some(v) = env
        .get("AGENT_SHIM_CLAUDE_VERSION")
        .filter(|s| !s.is_empty())
    {
        if !is_numeric_dotted_version(v) {
            return Err(InvalidClaudeVersionError {
                value: v.clone(),
                origin: "AGENT_SHIM_CLAUDE_VERSION".to_owned(),
            });
        }
        return Ok(Some(PinnedClaudeVersion {
            version: v.clone(),
            source: ClaudeVersionSource::Environment,
        }));
    }
    Ok(cascade.map(|v| PinnedClaudeVersion {
        version: v.to_owned(),
        source: ClaudeVersionSource::Cascade,
    }))
}

/// Parsed plain `major.minor.patch` release version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

fn is_plain_uint_segment(seg: &str) -> Option<u64> {
    if seg == "0" {
        return Some(0);
    }
    if seg.is_empty() || seg.starts_with('0') || !seg.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    seg.parse::<u64>().ok()
}

/// Parses a strict `major.minor.patch` release version with no leading zeroes, prereleases, or build tags.
#[must_use]
pub fn parse_release_version(version: &str) -> Option<ReleaseVersion> {
    let mut parts = version.split('.');
    let major = is_plain_uint_segment(parts.next()?)?;
    let minor = is_plain_uint_segment(parts.next()?)?;
    let patch = is_plain_uint_segment(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(ReleaseVersion {
        major,
        minor,
        patch,
    })
}

fn verified_minors() -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for listed in RC_SESSION_COMMAND_VERIFIED_VERSIONS {
        if let Some(parsed) = parse_release_version(listed) {
            let minor = format!("{}.{}", parsed.major, parsed.minor);
            if seen.insert(minor.clone()) {
                ordered.push(minor);
            }
        }
    }
    ordered
}

/// Gate decision for Remote Control slash-command / control-plugin compatibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeCodeVersionGate {
    Verified,
    UnverifiedPatch { warning: String },
    Refused,
}

/// Evaluates whether a running Claude Code release is verified for Remote Control session control.
#[must_use]
pub fn claude_code_version_gate(version: Option<&str>) -> ClaudeCodeVersionGate {
    let Some(version) = version else {
        return ClaudeCodeVersionGate::Refused;
    };
    if RC_SESSION_COMMAND_VERIFIED_VERSIONS.contains(&version) {
        return ClaudeCodeVersionGate::Verified;
    }
    let Some(parsed) = parse_release_version(version) else {
        return ClaudeCodeVersionGate::Refused;
    };
    let minor = format!("{}.{}", parsed.major, parsed.minor);
    if !verified_minors().contains(&minor) {
        return ClaudeCodeVersionGate::Refused;
    }
    ClaudeCodeVersionGate::UnverifiedPatch {
        warning: format!(
            "Claude Code {version} has not been verified for goal, compaction and turn control (verified: {}); it is a patch release of verified minor {minor}, so the control plugin and the verbs run on it unchecked",
            RC_SESSION_COMMAND_VERIFIED_VERSIONS.join(", ")
        ),
    }
}

/// Human-readable description of accepted Claude Code versions.
#[must_use]
pub fn claude_code_versions_gated() -> String {
    format!(
        "Claude Code {}, or another patch release of {} with a warning that it is unverified",
        RC_SESSION_COMMAND_VERIFIED_VERSIONS.join(", "),
        verified_minors().join(" or ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> VersionsDirEntry {
        VersionsDirEntry {
            name: name.to_owned(),
            is_file: true,
            is_executable: true,
            size_bytes: 1024,
        }
    }

    #[test]
    fn numeric_dotted_version_comparison_and_discovery() {
        assert!(is_numeric_dotted_version("2.1.220"));
        assert!(!is_numeric_dotted_version("2.1.220-beta"));
        assert!(!is_numeric_dotted_version("2..1"));
        assert_eq!(compare_versions("2.9.0", "2.10.0"), Ok(Ordering::Less));
        assert_eq!(compare_versions("2.1", "2.1.0"), Ok(Ordering::Equal));
        assert!(compare_versions("bad", "2.1").is_err());

        let entries = vec![
            entry("2.1.220"),
            entry("2.9.0"),
            entry("2.10.0"),
            VersionsDirEntry {
                name: "9.9.9".to_owned(),
                is_file: true,
                is_executable: false,
                size_bytes: 1024,
            },
            VersionsDirEntry {
                name: ".DS_Store".to_owned(),
                is_file: true,
                is_executable: true,
                size_bytes: 100,
            },
        ];
        assert_eq!(
            installed_versions(&entries),
            vec!["2.1.220", "2.9.0", "2.10.0"]
        );
        assert_eq!(pick_highest_version(&entries).as_deref(), Some("2.10.0"));

        let best = discover_claude_binary(
            Path::new("/versions"),
            &entries,
            &[],
            &|_, _| None,
            None,
            &|_| false,
        )
        .expect("discovered highest");
        assert_eq!(best.version.as_deref(), Some("2.10.0"));
        assert_eq!(best.source, VersionSource::VersionsDir);

        let missing_pin = discover_claude_binary(
            Path::new("/versions"),
            &entries,
            &[],
            &|_, _| None,
            Some("2.0.0"),
            &|_| false,
        )
        .unwrap_err();
        assert!(matches!(
            missing_pin,
            VersionDiscoveryError::NotInstalled { .. }
        ));

        let fallback = discover_claude_binary(
            Path::new("/versions"),
            &[],
            &[PathBuf::from("/own/bin"), PathBuf::from("/real/bin")],
            &|dir, name| Some(dir.join(name)),
            None,
            &|cand| cand == Path::new("/own/bin/claude"),
        )
        .expect("path fallback");
        assert_eq!(fallback.path, "/real/bin/claude");
        assert_eq!(fallback.source, VersionSource::Path);
    }

    #[test]
    fn resolve_pin_precedence_and_version_gate() {
        let mut env = BTreeMap::new();
        env.insert("AGENT_SHIM_CLAUDE_VERSION".to_owned(), "2.1.320".to_owned());
        assert_eq!(
            resolve_claude_version(Some("2.1.319"), &env, Some("2.1.100")),
            Ok(Some(PinnedClaudeVersion {
                version: "2.1.319".to_owned(),
                source: ClaudeVersionSource::Flag
            }))
        );
        assert_eq!(
            resolve_claude_version(None, &env, Some("2.1.100")),
            Ok(Some(PinnedClaudeVersion {
                version: "2.1.320".to_owned(),
                source: ClaudeVersionSource::Environment
            }))
        );
        assert!(resolve_claude_version(Some("bad-ver"), &env, None).is_err());

        assert_eq!(
            claude_code_version_gate(Some("2.1.335")),
            ClaudeCodeVersionGate::Verified
        );
        assert!(matches!(
            claude_code_version_gate(Some("2.1.999")),
            ClaudeCodeVersionGate::UnverifiedPatch { .. }
        ));
        assert_eq!(
            claude_code_version_gate(Some("3.0.0")),
            ClaudeCodeVersionGate::Refused
        );
        assert_eq!(
            claude_code_version_gate(None),
            ClaudeCodeVersionGate::Refused
        );
    }
}
