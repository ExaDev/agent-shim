//! Interactive identity picker orchestration.

use std::collections::BTreeSet;
use std::path::Path;

use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::launcher_core::argv::ParsedLauncherArgv;
use agent_shim_core::launcher_core::identity::{IdentityDecision, pool_name_of};
use agent_shim_core::launcher_core::picker::{
    PickerFacts, PickerReason, PickerRowFacts, PickerSelection, PoolPickOutcome, decide_picker,
    is_unattended_launch, picker_label,
};
use agent_shim_core::launcher_core::report::{BillingFacts, account_rows, quota_rows};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::pools::pool_member_identity;
use agent_shim_core::stores::identities::{identity_id_of, list_identities};
use agent_shim_core::usage::pick::{
    Candidate, CandidateClass, PoolMember, RankPoolInput, RankPreference, StickyPick,
    candidate_heading, rank_pool,
};
use agent_shim_core::usage::pool_pick::{
    PoolDefinition, ProviderResolution, RankPoolGraphInput, load_pool_members, rank_pool_graph,
    read_sticky_pick, record_sticky_pick,
};
use agent_shim_core::usage::windows::login_key_of;
use agent_shim_host::is_time_zone;
use agent_shim_host::tty_prompts::{PromptOption, PromptsPort, SelectParams};

use super::LaunchError;
use super::pool::is_resuming;

/// Outcome of the interactive identity picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerOutcome {
    Unchanged,
    Selected { selector: String },
    Cancelled,
}

/// Inputs to [`run_identity_picker`].
pub struct RunIdentityPickerParams<'a> {
    pub parsed: &'a ParsedLauncherArgv,
    pub decision: &'a IdentityDecision,
    pub interactive: bool,
    pub paths: &'a LayoutPaths,
    pub fs: &'a dyn ConfigFs,
    pub pools: &'a BTreeMap<String, PoolDefinition>,
    pub cwd: &'a str,
    pub now_ms: &'a dyn Fn() -> f64,
    pub identity_names: &'a [String],
    pub provider_of: Option<&'a dyn Fn(&str) -> ProviderResolution>,
    pub prompts: &'a dyn PromptsPort,
}

use std::collections::BTreeMap;

struct PickerContext {
    selection: PickerSelection,
    entries: Vec<PromptOption>,
    initial: Option<String>,
    pool_pick: Option<String>,
    message: String,
    sticky: Option<StickyPick>,
    pool_name: Option<String>,
}

fn member_texts(member: Option<&PoolMember>, now_ms: f64) -> (Option<String>, Option<String>) {
    let Some(m) = member else {
        return (None, None);
    };
    let billing = BillingFacts {
        login: m.account.as_ref(),
        snapshot: m.snapshot.as_ref(),
        provider: m.provider.as_deref(),
        now_ms,
    };
    let account = account_rows(Some(&billing))
        .into_iter()
        .next()
        .map(|r| r.value);
    let quota = quota_rows(Some(&billing)).into_iter().next().map(|r| {
        r.detail
            .map_or(r.value.clone(), |d| format!("{} ({d})", r.value))
    });
    (account, quota)
}

fn refusal_of(candidate: &Candidate) -> Option<String> {
    if candidate.class == CandidateClass::Ineligible {
        candidate.reasons.first().cloned()
    } else {
        None
    }
}

fn accounts_differ(members: &[PoolMember], left: &str, right: &str) -> bool {
    let key_of = |identity: &str| {
        members
            .iter()
            .find(|m| m.identity == identity)
            .and_then(|m| m.account.as_ref())
            .and_then(login_key_of)
    };
    match (key_of(left), key_of(right)) {
        (Some(l), Some(r)) => l != r,
        _ => false,
    }
}

fn pool_message(
    reason: PickerReason,
    pool_name: &str,
    pick: Option<&str>,
    sticky: Option<&StickyPick>,
) -> String {
    match reason {
        PickerReason::AccountChange => format!(
            "Pool \"{pool_name}\" would run this launch as {}, a different account from {}, which this directory last ran as. Which identity should it run as?",
            pick.unwrap_or("(none)"),
            sticky.map_or("(none)", |s| s.identity.as_str())
        ),
        PickerReason::NoEligibleIdentity => format!(
            "Every member of pool \"{pool_name}\" is refused right now. Which identity should this launch run as?"
        ),
        PickerReason::Requested | PickerReason::NoIdentity => format!(
            "Pool \"{pool_name}\" is selected for this launch. Which identity should it run as?"
        ),
    }
}

fn pool_context(
    params: &RunIdentityPickerParams<'_>,
    pool_name: &str,
    resuming: bool,
    now_ms: f64,
    reason_hint_fn: &dyn Fn(PickerSelection) -> Option<PickerReason>,
) -> Result<Option<PickerContext>, LaunchError> {
    let (sticky, _) = read_sticky_pick(
        params.fs,
        Path::new(&params.paths.usage_picks_file),
        params.cwd,
    );
    let id_of = |name: &str| identity_id_of(params.fs, params.paths, name);
    let ranking = rank_pool_graph(&RankPoolGraphInput {
        fs: params.fs,
        paths: params.paths,
        pools: params.pools,
        pool_name,
        now_ms,
        sticky: sticky.as_ref(),
        resuming,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &id_of,
        provider_of: params.provider_of,
    })
    .map_err(|error| LaunchError::Io(error.to_string()))?
    .ranking;

    let pick = ranking.pick.as_ref().map(|c| c.identity.clone());
    let mut named_set = BTreeSet::new();
    let mut named = Vec::new();
    for cand in &ranking.candidates {
        if id_of(&cand.identity)
            .map_err(|error| LaunchError::Io(error.to_string()))?
            .is_some()
            && named_set.insert(cand.identity.clone())
        {
            named.push(cand.identity.clone());
        }
    }
    if let Some(ref s) = sticky
        && id_of(&s.identity)
            .map_err(|error| LaunchError::Io(error.to_string()))?
            .is_some()
        && named_set.insert(s.identity.clone())
    {
        named.push(s.identity.clone());
    }
    let members = load_pool_members(
        params.fs,
        params.paths,
        &named,
        now_ms,
        &id_of,
        params.provider_of,
    )
    .map_err(|error| LaunchError::Io(error.to_string()))?;
    let changes = match (pick.as_deref(), sticky.as_ref()) {
        (Some(p), Some(s)) if s.identity != p => accounts_differ(&members, &s.identity, p),
        _ => false,
    };
    let outcome = if pick.is_none() {
        PoolPickOutcome::NoneEligible
    } else if changes {
        PoolPickOutcome::ChangesAccount
    } else {
        PoolPickOutcome::KeepsAccount
    };
    let selection = PickerSelection::Pool { outcome };
    let Some(reason) = reason_hint_fn(selection) else {
        return Ok(None);
    };

    let entries = ranking
        .candidates
        .iter()
        .enumerate()
        .map(|(index, cand)| {
            let member = members.iter().find(|m| m.identity == cand.identity);
            let (account, quota) = member_texts(member, now_ms);
            PromptOption::new(
                cand.identity.clone(),
                picker_label(&PickerRowFacts {
                    identity: cand.identity.clone(),
                    rank: Some(index + 1),
                    heading: Some(candidate_heading(cand)),
                    picked: pick.as_deref() == Some(cand.identity.as_str()),
                    detail: refusal_of(cand),
                    account,
                    quota,
                }),
            )
        })
        .collect();

    Ok(Some(PickerContext {
        selection,
        entries,
        initial: pick.clone(),
        pool_pick: pick.clone(),
        message: pool_message(reason, pool_name, pick.as_deref(), sticky.as_ref()),
        sticky,
        pool_name: Some(pool_name.to_owned()),
    }))
}

fn identity_context(
    params: &RunIdentityPickerParams<'_>,
    resuming: bool,
    now_ms: f64,
    reason_hint_fn: &dyn Fn(PickerSelection) -> Option<PickerReason>,
) -> Result<Option<PickerContext>, LaunchError> {
    let id_of = |name: &str| identity_id_of(params.fs, params.paths, name);
    let members = load_pool_members(
        params.fs,
        params.paths,
        params.identity_names,
        now_ms,
        &id_of,
        params.provider_of,
    )
    .map_err(|error| LaunchError::Io(error.to_string()))?;
    let ranking = rank_pool(&RankPoolInput {
        members: &members,
        now_ms,
        sticky: None,
        resuming,
        resume_context_tokens: None,
        committed_context_tokens: None,
        preference: RankPreference::Listed,
    });
    let named = params.decision.name.as_deref();
    let limited = named.is_some_and(|n| {
        ranking
            .candidates
            .iter()
            .any(|c| c.identity == n && c.class == CandidateClass::Ineligible)
    });
    let selection = match named {
        None => PickerSelection::None,
        Some(_) => PickerSelection::Identity { limited },
    };
    let Some(reason) = reason_hint_fn(selection) else {
        return Ok(None);
    };

    let mut entries: Vec<PromptOption> = ranking
        .candidates
        .iter()
        .map(|cand| {
            let member = members.iter().find(|m| m.identity == cand.identity);
            let (account, quota) = member_texts(member, now_ms);
            PromptOption::new(
                cand.identity.clone(),
                picker_label(&PickerRowFacts {
                    identity: cand.identity.clone(),
                    rank: None,
                    heading: None,
                    picked: false,
                    detail: refusal_of(cand),
                    account,
                    quota,
                }),
            )
        })
        .collect();

    for (pool_name, pool_def) in params.pools {
        let joined: Vec<String> = pool_def
            .identities
            .iter()
            .map(pool_member_identity)
            .collect();
        entries.push(PromptOption::new(
            format!("pool:{pool_name}"),
            picker_label(&PickerRowFacts {
                identity: format!("pool:{pool_name}"),
                rank: None,
                heading: None,
                picked: false,
                detail: Some(format!("members {}", joined.join(", "))),
                account: None,
                quota: None,
            }),
        ));
    }

    let message = match reason {
        PickerReason::NoIdentity => {
            "No identity is selected for this launch. Which identity should it run as?".to_owned()
        }
        PickerReason::NoEligibleIdentity => format!(
            "{} is refused right now. Which identity should this launch run as?",
            named.unwrap_or("The selected identity")
        ),
        PickerReason::Requested | PickerReason::AccountChange => {
            "Which identity should this launch run as?".to_owned()
        }
    };

    Ok(Some(PickerContext {
        selection,
        entries,
        initial: params.decision.name.clone(),
        pool_pick: None,
        message,
        sticky: None,
        pool_name: None,
    }))
}

/// Runs the interactive identity picker when `decide_picker` finds a reason to ask.
///
/// # Errors
///
/// Returns [`LaunchError::NoIdentityToPick`] when there are no identities/pools to choose from,
/// or [`LaunchError::Io`] if terminal prompting fails.
pub fn run_identity_picker(
    params: &RunIdentityPickerParams<'_>,
) -> Result<PickerOutcome, LaunchError> {
    if !params.interactive {
        return Ok(PickerOutcome::Unchanged);
    }
    let now_ms = (params.now_ms)();
    let resuming = is_resuming(&params.parsed.rest);
    let unattended = is_unattended_launch(&params.parsed.rest);
    let waiting = params.parsed.wait == Some(true);

    let decide = |selection: PickerSelection| {
        decide_picker(&PickerFacts {
            interactive: params.interactive,
            unattended,
            pick: params.parsed.pick,
            config_dir_escape_hatch: params.decision.config_dir_escape_hatch,
            waiting,
            selection,
        })
    };

    let ctx = match params.decision.pool.as_deref() {
        Some(pool_name) => pool_context(params, pool_name, resuming, now_ms, &decide)?,
        None => identity_context(params, resuming, now_ms, &decide)?,
    };
    let Some(ctx) = ctx else {
        return Ok(PickerOutcome::Unchanged);
    };

    // Re-evaluate unused helper fields smoothly via explicit selection check
    let _ = (&ctx.selection, &ctx.sticky, &ctx.pool_name);

    if ctx.entries.is_empty() {
        return Err(LaunchError::NoIdentityToPick(
            "no identity is selected for this launch and none exists to choose from. Create one with `agent-shim identity add <name>`, then launch with `claude @<name>`."
                .to_owned(),
        ));
    }

    let answer = params
        .prompts
        .select(&SelectParams {
            message: ctx.message,
            options: ctx.entries,
            initial_value: ctx.initial,
        })
        .map_err(|e| LaunchError::Io(e.to_string()))?;

    let Some(chosen) = answer.into_option() else {
        return Ok(PickerOutcome::Cancelled);
    };

    let unchanged_target = if params.decision.pool.is_some() {
        ctx.pool_pick.as_deref()
    } else {
        params.decision.name.as_deref()
    };
    if unchanged_target == Some(chosen.as_str()) {
        return Ok(PickerOutcome::Unchanged);
    }

    if params.decision.pool.is_some() && pool_name_of(&chosen).is_none() {
        let _ = record_sticky_pick(
            params.fs,
            Path::new(&params.paths.usage_picks_file),
            params.cwd,
            &chosen,
            now_ms,
        );
    }
    Ok(PickerOutcome::Selected { selector: chosen })
}

/// Lists valid identity names for [`run_identity_picker`].
#[must_use]
pub fn valid_identity_names(fs: &dyn ConfigFs, paths: &LayoutPaths) -> Vec<String> {
    list_identities(fs, paths, &is_time_zone)
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.problem.is_none())
        .map(|entry| entry.name)
        .collect()
}
