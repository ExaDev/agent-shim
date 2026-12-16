//! Parsing the launcher's own argv (`@name`, `--identity`, one-off launch flags),
//! splitting `$CLAUDE_EXTRA_FLAGS`, and checking `--native` flag conflicts.

use std::fmt;

use crate::sanitise::is_js_space;

const NATIVE_FLAG: &str = "--native";
const TERMINATOR: &str = "--";

const VALUED_FLAGS: [&str; 8] = [
    "--identity",
    "--config-profile",
    "--provider",
    "--claude-version",
    "--delay",
    "--category",
    "--share",
    "--hide",
];

#[derive(Clone, Copy)]
enum BooleanFlagKey {
    Headroom,
    TrackUsage,
    SkipPermissions,
    RemoteControl,
    Wait,
    Pause,
    Explain,
    Pick,
}

const BOOLEAN_FLAGS: [(&str, BooleanFlagKey); 8] = [
    ("--headroom", BooleanFlagKey::Headroom),
    ("--track-usage", BooleanFlagKey::TrackUsage),
    ("--skip-permissions", BooleanFlagKey::SkipPermissions),
    ("--remote-control", BooleanFlagKey::RemoteControl),
    ("--wait", BooleanFlagKey::Wait),
    ("--pause", BooleanFlagKey::Pause),
    ("--explain", BooleanFlagKey::Explain),
    ("--pick", BooleanFlagKey::Pick),
];

/// Every flag `parse_launcher_argv` consumes (both forms of each boolean included).
pub const LAUNCHER_FLAG_NAMES: [&str; 26] = [
    "--identity",
    "--config-profile",
    "--provider",
    "--claude-version",
    "--delay",
    "--category",
    "--share",
    "--hide",
    "--native",
    "--no-provider",
    "--headroom",
    "--no-headroom",
    "--track-usage",
    "--no-track-usage",
    "--skip-permissions",
    "--no-skip-permissions",
    "--remote-control",
    "--no-remote-control",
    "--wait",
    "--no-wait",
    "--pause",
    "--no-pause",
    "--explain",
    "--no-explain",
    "--pick",
    "--no-pick",
];

/// The `--provider <name>` or `--no-provider` flag parsed from launcher argv.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderArg {
    Named(String),
    Disabled,
}

/// Result of parsing launcher argv for identity selection, one-off launch flags, and passthrough args.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedLauncherArgv {
    pub identity: Option<String>,
    pub config_profile: Option<String>,
    pub provider: Option<ProviderArg>,
    pub headroom: Option<bool>,
    pub track_usage: Option<bool>,
    pub claude_version: Option<String>,
    pub delay: Option<String>,
    pub pause: Option<bool>,
    pub explain: Option<bool>,
    pub wait: Option<bool>,
    pub pick: Option<bool>,
    pub native: bool,
    pub skip_permissions: Option<bool>,
    pub remote_control: Option<bool>,
    pub category_flags: Vec<String>,
    pub share_flags: Vec<String>,
    pub hide_flags: Vec<String>,
    pub rest: Vec<String>,
}

/// Raised when a launch names two different identities via leading `@name` and `--identity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictingIdentityError {
    pub positional: String,
    pub flag: String,
}

impl fmt::Display for ConflictingIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The launch names two identities: \"@{}\" and \"--identity {}\". Pass only one.",
            self.positional, self.flag
        )
    }
}

impl std::error::Error for ConflictingIdentityError {}

/// Raised when `--native` is combined with another agent-shim launch flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeLaunchConflictError {
    pub conflicts: Vec<&'static str>,
}

impl fmt::Display for NativeLaunchConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "--native runs the real claude with nothing from agent-shim applied, so it cannot be combined with {}. Drop --native, or drop those.",
            self.conflicts.join(", ")
        )
    }
}

impl std::error::Error for NativeLaunchConflictError {}

fn match_valued_flag(token: &str) -> Option<(&'static str, Option<&str>)> {
    for flag in VALUED_FLAGS {
        if token == flag {
            return Some((flag, None));
        }
        if let Some(rest) = token.strip_prefix(flag)
            && let Some(inline) = rest.strip_prefix('=')
        {
            return Some((flag, Some(inline)));
        }
    }
    None
}

fn match_boolean_flag(token: &str) -> Option<(BooleanFlagKey, bool)> {
    for (flag, key) in BOOLEAN_FLAGS {
        if token == flag {
            return Some((key, true));
        }
        if let Some(rest) = token.strip_prefix("--no-")
            && rest == &flag[2..]
        {
            return Some((key, false));
        }
    }
    None
}

/// Parses launcher argv for leading `@name`, launch flags, and forwarded arguments.
///
/// # Errors
///
/// Returns [`ConflictingIdentityError`] when both `@name` and `--identity <other>` are given with distinct names.
pub fn parse_launcher_argv(
    argv: &[String],
) -> Result<ParsedLauncherArgv, ConflictingIdentityError> {
    let positional_identity = argv
        .first()
        .filter(|first| first.starts_with('@') && first.len() > 1)
        .map(|first| first[1..].to_owned());
    let remaining = if positional_identity.is_some() {
        &argv[1..]
    } else {
        argv
    };

    let mut parsed = ParsedLauncherArgv::default();
    let mut flag_identity: Option<String> = None;

    let mut index = 0usize;
    while index < remaining.len() {
        let token = &remaining[index];
        if token == TERMINATOR {
            parsed.rest.extend(remaining[index..].iter().cloned());
            break;
        }
        if token == "--no-provider" {
            parsed.provider = Some(ProviderArg::Disabled);
            index += 1;
            continue;
        }
        if token == NATIVE_FLAG {
            parsed.native = true;
            index += 1;
            continue;
        }
        if let Some((key, val)) = match_boolean_flag(token) {
            match key {
                BooleanFlagKey::Headroom => parsed.headroom = Some(val),
                BooleanFlagKey::TrackUsage => parsed.track_usage = Some(val),
                BooleanFlagKey::SkipPermissions => parsed.skip_permissions = Some(val),
                BooleanFlagKey::RemoteControl => parsed.remote_control = Some(val),
                BooleanFlagKey::Wait => parsed.wait = Some(val),
                BooleanFlagKey::Pause => parsed.pause = Some(val),
                BooleanFlagKey::Explain => parsed.explain = Some(val),
                BooleanFlagKey::Pick => parsed.pick = Some(val),
            }
            index += 1;
            continue;
        }

        let Some((flag, inline_value)) = match_valued_flag(token) else {
            parsed.rest.push(token.clone());
            index += 1;
            continue;
        };

        let value = if let Some(inline) = inline_value {
            index += 1;
            inline.to_owned()
        } else {
            let next = remaining.get(index + 1);
            if next.is_none_or(|n| n == TERMINATOR) {
                parsed.rest.push(token.clone());
                index += 1;
                continue;
            }
            index += 2;
            next.cloned().unwrap_or_default()
        };

        match flag {
            "--identity" => flag_identity = Some(value),
            "--config-profile" => parsed.config_profile = Some(value),
            "--provider" => parsed.provider = Some(ProviderArg::Named(value)),
            "--claude-version" => parsed.claude_version = Some(value),
            "--delay" => parsed.delay = Some(value),
            "--category" => parsed.category_flags.push(value),
            "--share" => parsed.share_flags.push(value),
            "--hide" => parsed.hide_flags.push(value),
            _ => {}
        }
    }

    if let (Some(pos), Some(flag)) = (&positional_identity, &flag_identity)
        && pos != flag
    {
        return Err(ConflictingIdentityError {
            positional: pos.clone(),
            flag: flag.clone(),
        });
    }
    parsed.identity = flag_identity.or(positional_identity);
    Ok(parsed)
}

/// Splits `$CLAUDE_EXTRA_FLAGS` on runs of JS whitespace; returns empty for `None` or blank strings.
#[must_use]
pub fn split_extra_flags(value: Option<&str>) -> Vec<String> {
    let Some(trimmed) = value.map(|v| v.trim_matches(is_js_space)) else {
        return Vec::new();
    };
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(is_js_space)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Other launch flags present on `parsed` (excluding `--native`), in stable display order.
#[must_use]
pub fn other_launch_flags(parsed: &ParsedLauncherArgv) -> Vec<&'static str> {
    let mut conflicts = Vec::new();
    if parsed.identity.is_some() {
        conflicts.push("@<identity> / --identity");
    }
    if parsed.config_profile.is_some() {
        conflicts.push("--config-profile");
    }
    if let Some(ref provider) = parsed.provider {
        conflicts.push(match provider {
            ProviderArg::Disabled => "--no-provider",
            ProviderArg::Named(_) => "--provider",
        });
    }
    if parsed.claude_version.is_some() {
        conflicts.push("--claude-version");
    }
    if parsed.delay.is_some() {
        conflicts.push("--delay");
    }
    if parsed.pause.is_some() {
        conflicts.push("--[no-]pause");
    }
    if parsed.explain.is_some() {
        conflicts.push("--[no-]explain");
    }
    if parsed.headroom.is_some() {
        conflicts.push("--[no-]headroom");
    }
    if parsed.track_usage.is_some() {
        conflicts.push("--[no-]track-usage");
    }
    if parsed.skip_permissions.is_some() {
        conflicts.push("--[no-]skip-permissions");
    }
    if parsed.remote_control.is_some() {
        conflicts.push("--[no-]remote-control");
    }
    if parsed.wait.is_some() {
        conflicts.push("--[no-]wait");
    }
    if parsed.pick.is_some() {
        conflicts.push("--[no-]pick");
    }
    if !parsed.category_flags.is_empty() {
        conflicts.push("--category");
    }
    if !parsed.share_flags.is_empty() {
        conflicts.push("--share");
    }
    if !parsed.hide_flags.is_empty() {
        conflicts.push("--hide");
    }
    conflicts
}

/// Ensures `--native` is not combined with any other launch flag.
///
/// # Errors
///
/// Returns [`NativeLaunchConflictError`] when `parsed.native` is true and another launch flag was set.
pub fn check_native_launch_conflicts(
    parsed: &ParsedLauncherArgv,
) -> Result<(), NativeLaunchConflictError> {
    if !parsed.native {
        return Ok(());
    }
    let conflicts = other_launch_flags(parsed);
    if !conflicts.is_empty() {
        return Err(NativeLaunchConflictError { conflicts });
    }
    Ok(())
}
