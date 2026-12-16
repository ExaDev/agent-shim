//! Pure picker trigger decision logic and entry label formatter.

use super::claude_subcommand::is_claude_subcommand;

const PART_SEPARATOR: &str = " | ";
const UNATTENDED_FLAGS: [&str; 3] = ["-p", "--print", "--bg"];

/// What a pool pick means for the account a directory's launches run as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolPickOutcome {
    KeepsAccount,
    ChangesAccount,
    NoneEligible,
}

/// What the launch resolved to before any interactive prompt is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerSelection {
    None,
    Identity { limited: bool },
    Pool { outcome: PoolPickOutcome },
}

/// Pure facts consulted when deciding whether to show the identity picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PickerFacts {
    pub interactive: bool,
    pub unattended: bool,
    pub pick: Option<bool>,
    pub config_dir_escape_hatch: bool,
    pub waiting: bool,
    pub selection: PickerSelection,
}

/// Why the picker is shown on a launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerReason {
    Requested,
    NoIdentity,
    AccountChange,
    NoEligibleIdentity,
}

impl PickerReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::NoIdentity => "no-identity",
            Self::AccountChange => "account-change",
            Self::NoEligibleIdentity => "no-eligible-identity",
        }
    }
}

/// Decides whether the launcher asks the user to choose an identity, and why.
#[must_use]
pub fn decide_picker(facts: &PickerFacts) -> Option<PickerReason> {
    if !facts.interactive || facts.config_dir_escape_hatch || facts.pick == Some(false) {
        return None;
    }
    if facts.pick == Some(true) {
        return Some(PickerReason::Requested);
    }
    if facts.unattended {
        return None;
    }
    match facts.selection {
        PickerSelection::None => Some(PickerReason::NoIdentity),
        PickerSelection::Identity { limited } => {
            limited.then_some(PickerReason::NoEligibleIdentity)
        }
        PickerSelection::Pool { outcome } => match outcome {
            PoolPickOutcome::NoneEligible => {
                (!facts.waiting).then_some(PickerReason::NoEligibleIdentity)
            }
            PoolPickOutcome::ChangesAccount => Some(PickerReason::AccountChange),
            PoolPickOutcome::KeepsAccount => None,
        },
    }
}

/// Returns `true` for `-p`, `--print`, `--bg` before `--`, or any Claude Code subcommand.
#[must_use]
pub fn is_unattended_launch(passthrough: &[String]) -> bool {
    let head = passthrough
        .iter()
        .position(|t| t == "--")
        .map_or(passthrough, |end| &passthrough[..end]);
    head.iter().any(|t| UNATTENDED_FLAGS.contains(&t.as_str())) || is_claude_subcommand(passthrough)
}

/// Facts rendered into one interactive picker row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickerRowFacts {
    pub identity: String,
    pub rank: Option<usize>,
    pub heading: Option<String>,
    pub picked: bool,
    pub detail: Option<String>,
    pub account: Option<String>,
    pub quota: Option<String>,
}

/// Formats one picker option line from [`PickerRowFacts`].
#[must_use]
pub fn picker_label(facts: &PickerRowFacts) -> String {
    let mut name_parts: Vec<String> = Vec::new();
    if let Some(rank) = facts.rank {
        name_parts.push(format!("{rank}."));
    }
    name_parts.push(facts.identity.clone());
    if let Some(ref heading) = facts.heading {
        name_parts.push(heading.clone());
    }
    if facts.picked {
        name_parts.push("(picked)".to_owned());
    }
    let name = name_parts.join(" ");
    let mut parts = vec![name];
    if let Some(ref detail) = facts.detail {
        parts.push(detail.clone());
    }
    if let Some(ref account) = facts.account {
        parts.push(account.clone());
    }
    if let Some(ref quota) = facts.quota {
        parts.push(quota.clone());
    }
    parts.join(PART_SEPARATOR)
}
