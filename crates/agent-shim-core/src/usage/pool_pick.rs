//! Store-backed pool graph loading, shared-login collapsing, nested pool
//! cycle/missing-pool detection, and sticky `picks.json` persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde_json::{Map, Value};

use crate::config_store::{ConfigFs, ConfigStoreError};
use crate::iso_time::{iso_of, parse_iso_ms};
use crate::paths::LayoutPaths;
use crate::pools::{pool_member_identity, pool_name_of};

use super::pick::{
    NestedContribution, PoolMember, PoolRanking, RankPoolInput, RankPreference, StickyPick,
    rank_pool,
};
use super::store::{
    AccountMetadataError, UsageSnapshotError, read_account_metadata_strict, read_usage_log,
    read_usage_snapshot,
};
use super::windows::{group_shared_logins, login_key_of};
use super::{ANTHROPIC_PROVIDER, FIVE_HOUR_WINDOW_MS, USAGE_RETENTION_MS, USAGE_SCHEMA_VERSION};

/// Error raised while ranking a nested pool graph (missing pool, cycle, or I/O).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolGraphError {
    UndefinedPool { pool_name: String, message: String },
    Cycle { chain: Vec<String>, message: String },
    Io(String),
}

impl fmt::Display for PoolGraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndefinedPool { message, .. }
            | Self::Cycle { message, .. }
            | Self::Io(message) => f.write_str(message),
        }
    }
}

impl From<ConfigStoreError> for PoolGraphError {
    fn from(error: ConfigStoreError) -> Self {
        Self::Io(error.to_string())
    }
}

/// The id the identity a name reaches is stored under, none when there is none, or why that cannot be told.
pub type IdentityIdOf<'a> = dyn Fn(&str) -> Result<Option<String>, ConfigStoreError> + 'a;

/// Resolution result for which provider an identity's launch uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderResolution {
    ClaudeAccount,
    Provider(String),
    Unreadable {
        named: Option<String>,
        reason: String,
    },
}

/// Single pool definition loaded from config (`identities` + optional `preference`).
#[derive(Clone, Debug)]
pub struct PoolDefinition {
    pub identities: Vec<Value>,
    pub preference: RankPreference,
}

impl PoolDefinition {
    /// Parses a [`PoolDefinition`] from a raw config JSON value.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let identities = obj.get("identities")?.as_array()?.clone();
        let preference = obj
            .get("preference")
            .and_then(Value::as_str)
            .and_then(RankPreference::from_str_wire)
            .unwrap_or(RankPreference::Score);
        Some(Self {
            identities,
            preference,
        })
    }
}

/// Loads snapshots, account metadata, and 5h-window usage log records for `identities`.
///
/// # Errors
///
/// Returns the store error of a usage log that cannot be read.
pub fn load_pool_members(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identities: &[String],
    now_ms: f64,
    id_of: &IdentityIdOf<'_>,
    provider_of: Option<&dyn Fn(&str) -> ProviderResolution>,
) -> Result<Vec<PoolMember>, ConfigStoreError> {
    #[allow(clippy::cast_precision_loss)]
    let window_start_ms = now_ms - (FIVE_HOUR_WINDOW_MS as f64);
    let log = read_usage_log(fs, Path::new(&paths.usage_log_dir), Some(window_start_ms))?;
    let snapshots_dir = Path::new(&paths.usage_snapshots_dir);
    let identities_dir = Path::new(&paths.identities_dir);

    identities
        .iter()
        .map(|identity| {
            let Some(id) = id_of(identity)? else {
                return Ok(PoolMember {
                    identity: identity.clone(),
                    ..PoolMember::default()
                });
            };
            let (provider, provider_error) = match provider_of.map(|f| f(identity)) {
                None | Some(ProviderResolution::ClaudeAccount) => (None, None),
                Some(ProviderResolution::Provider(name)) => (Some(name), None),
                Some(ProviderResolution::Unreadable { named, reason }) => (named, Some(reason)),
            };
            let target_prov = provider.as_deref().unwrap_or(ANTHROPIC_PROVIDER);
            let records = log
                .records
                .iter()
                .filter(|rec| {
                    rec.identity.as_deref() == Some(id.as_str())
                        && rec.provider == target_prov
                        && parse_iso_ms(&rec.at).is_some_and(|at| at >= window_start_ms)
                })
                .cloned()
                .collect();

            let snap_res: Result<Option<super::windows::UsageSnapshot>, UsageSnapshotError> =
                read_usage_snapshot(fs, snapshots_dir, &id);
            let acct_res: Result<Option<super::windows::AccountMetadata>, AccountMetadataError> =
                read_account_metadata_strict(fs, identities_dir, &id);

            Ok(match (snap_res, acct_res) {
                (Ok(snapshot), Ok(disk_account)) => {
                    let account =
                        disk_account.or_else(|| snapshot.as_ref().and_then(|s| s.account.clone()));
                    PoolMember {
                        identity: identity.clone(),
                        snapshot,
                        read_error: None,
                        account,
                        records,
                        nested: None,
                        same_login_as: None,
                        provider,
                        provider_error,
                        policy: None,
                    }
                }
                (Err(err), _) => PoolMember {
                    identity: identity.clone(),
                    records,
                    read_error: Some(err.to_string()),
                    provider,
                    provider_error,
                    ..PoolMember::default()
                },
                (_, Err(err)) => PoolMember {
                    identity: identity.clone(),
                    records,
                    read_error: Some(err.to_string()),
                    provider,
                    provider_error,
                    ..PoolMember::default()
                },
            })
        })
        .collect()
}

fn snapshot_age_key(member: &PoolMember) -> f64 {
    member
        .snapshot
        .as_ref()
        .and_then(|s| parse_iso_ms(&s.updated_at))
        .unwrap_or(f64::NEG_INFINITY)
}

/// Marks twin identities sharing one Claude login (`login_key_of`) with `same_login_as`,
/// keeping the member whose usage snapshot is freshest (earliest member wins ties).
#[must_use]
pub fn collapse_shared_logins(members: &[PoolMember]) -> Vec<PoolMember> {
    let groups = group_shared_logins(members, |m| {
        if m.nested.is_none() && m.provider.is_none() {
            m.account.as_ref().and_then(login_key_of)
        } else {
            None
        }
    });
    let mut rep_by_idx: BTreeMap<usize, String> = BTreeMap::new();
    for group in groups {
        let mut rep_idx = group[0];
        let mut best_age = snapshot_age_key(&members[rep_idx]);
        for &idx in group.iter().skip(1) {
            let age = snapshot_age_key(&members[idx]);
            if age > best_age {
                rep_idx = idx;
                best_age = age;
            }
        }
        let rep_name = members[rep_idx].identity.clone();
        for idx in group {
            if idx != rep_idx {
                rep_by_idx.insert(idx, rep_name.clone());
            }
        }
    }
    members
        .iter()
        .enumerate()
        .map(|(idx, member)| {
            let mut next = member.clone();
            if let Some(rep) = rep_by_idx.get(&idx) {
                next.same_login_as = Some(rep.clone());
            }
            next
        })
        .collect()
}

fn sticky_on_representative(
    sticky: Option<&StickyPick>,
    members: &[PoolMember],
) -> Option<StickyPick> {
    let s = sticky?;
    let rep = members
        .iter()
        .find(|m| m.identity == s.identity)
        .and_then(|m| m.same_login_as.as_deref());
    Some(match rep {
        None => s.clone(),
        Some(r) => StickyPick {
            identity: r.to_owned(),
            at: s.at.clone(),
        },
    })
}

/// Missing identity entry recorded when ranking a pool graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingPoolIdentity {
    pub pool: String,
    pub identity: String,
}

/// Ranking result for a whole pool graph alongside any missing configured identities.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolGraphRanking {
    pub ranking: PoolRanking,
    pub missing: Vec<MissingPoolIdentity>,
}

/// Inputs to [`rank_pool_graph`].
pub struct RankPoolGraphInput<'a> {
    pub fs: &'a dyn ConfigFs,
    pub paths: &'a LayoutPaths,
    pub pools: &'a BTreeMap<String, PoolDefinition>,
    pub pool_name: &'a str,
    pub now_ms: f64,
    pub sticky: Option<&'a StickyPick>,
    pub resuming: bool,
    pub resume_context_tokens: Option<f64>,
    pub committed_context_tokens: Option<&'a BTreeMap<String, f64>>,
    pub identity_id_of: &'a IdentityIdOf<'a>,
    pub provider_of: Option<&'a dyn Fn(&str) -> ProviderResolution>,
}

fn assert_nestable(
    pools: &BTreeMap<String, PoolDefinition>,
    pool_name: &str,
    member: &str,
    nested_name: &str,
    child_stack: &[String],
) -> Result<(), PoolGraphError> {
    if !pools.contains_key(nested_name) {
        return Err(PoolGraphError::UndefinedPool {
            pool_name: nested_name.to_owned(),
            message: format!(
                "Pool \"{pool_name}\" member \"{member}\" names a pool that is not defined."
            ),
        });
    }
    if let Some(pos) = child_stack.iter().position(|n| n == nested_name) {
        let mut chain = child_stack[pos..].to_vec();
        chain.push(nested_name.to_owned());
        let joined = chain.join(" -> ");
        return Err(PoolGraphError::Cycle {
            chain,
            message: format!(
                "Pool \"{pool_name}\" member \"{member}\" closes a cycle: {joined}. A pool cannot nest itself, directly or through another pool."
            ),
        });
    }
    Ok(())
}

fn member_policy(entry: &Value) -> Option<Value> {
    entry.as_object().and_then(|o| o.get("when")).cloned()
}

fn rank_named_pool(
    input: &RankPoolGraphInput<'_>,
    pool_name: &str,
    stack: &[String],
    sticky: Option<&StickyPick>,
) -> Result<PoolGraphRanking, PoolGraphError> {
    let Some(pool) = input.pools.get(pool_name) else {
        return Err(PoolGraphError::UndefinedPool {
            pool_name: pool_name.to_owned(),
            message: format!(
                "No pool named \"{pool_name}\". Run `agent-shim pool add {pool_name} --identity <name>...` first."
            ),
        });
    };
    let mut child_stack = stack.to_vec();
    child_stack.push(pool_name.to_owned());

    let mut direct_names = Vec::new();
    let mut missing = Vec::new();
    for entry in &pool.identities {
        let selector = pool_member_identity(entry);
        if pool_name_of(&selector).is_none() {
            if (input.identity_id_of)(&selector)?.is_some() {
                direct_names.push(selector);
            } else {
                missing.push(MissingPoolIdentity {
                    pool: pool_name.to_owned(),
                    identity: selector,
                });
            }
        }
    }

    let loaded_list = load_pool_members(
        input.fs,
        input.paths,
        &direct_names,
        input.now_ms,
        input.identity_id_of,
        input.provider_of,
    )?;
    let mut loaded: BTreeMap<String, PoolMember> = loaded_list
        .into_iter()
        .map(|m| (m.identity.clone(), m))
        .collect();

    let mut members = Vec::new();
    for entry in &pool.identities {
        let selector = pool_member_identity(entry);
        let policy = member_policy(entry);
        let Some(nested_name) = pool_name_of(&selector) else {
            if let Some(mut member) = loaded.remove(&selector) {
                member.policy = policy;
                members.push(member);
            }
            continue;
        };
        assert_nestable(input.pools, pool_name, &selector, nested_name, &child_stack)?;
        let nested_rank = rank_named_pool(input, nested_name, &child_stack, sticky)?;
        let contrib = if let Some(ref pick) = nested_rank.ranking.pick {
            let mut m = load_pool_members(
                input.fs,
                input.paths,
                std::slice::from_ref(&pick.identity),
                input.now_ms,
                input.identity_id_of,
                input.provider_of,
            )?
            .into_iter()
            .next()
            .unwrap_or_else(|| PoolMember {
                identity: pick.identity.clone(),
                ..PoolMember::default()
            });
            m.nested = Some(NestedContribution::Pick {
                pool: nested_name.to_owned(),
                reasons: pick.reasons.clone(),
            });
            m.policy = policy;
            m
        } else {
            let earliest = nested_rank.ranking.earliest_return;
            PoolMember {
                identity: earliest
                    .as_ref()
                    .map_or_else(|| format!("pool:{nested_name}"), |e| e.identity.clone()),
                nested: Some(NestedContribution::Refused {
                    pool: nested_name.to_owned(),
                    earliest_return: earliest,
                }),
                policy,
                ..PoolMember::default()
            }
        };
        members.push(contrib);
        missing.extend(nested_rank.missing);
    }

    let collapsed = collapse_shared_logins(&members);
    let sticky_pick = sticky_on_representative(sticky, &collapsed);
    let ranking = rank_pool(&RankPoolInput {
        members: &collapsed,
        now_ms: input.now_ms,
        sticky: sticky_pick.as_ref(),
        resuming: input.resuming,
        resume_context_tokens: input.resume_context_tokens,
        committed_context_tokens: input.committed_context_tokens,
        preference: pool.preference,
    });
    Ok(PoolGraphRanking { ranking, missing })
}

/// Ranks `input.pool_name` recursively across nested `pool:<name>` members.
///
/// # Errors
///
/// Returns [`PoolGraphError`] if any referenced pool is undefined or closes a cycle.
pub fn rank_pool_graph(input: &RankPoolGraphInput<'_>) -> Result<PoolGraphRanking, PoolGraphError> {
    rank_named_pool(input, input.pool_name, &[], input.sticky)
}

/// Lists concrete identity names referenced anywhere in `pool_name` (in first-seen member order).
///
/// # Errors
///
/// Returns [`PoolGraphError`] if any referenced pool is undefined or closes a cycle.
pub fn pool_graph_identities(
    pools: &BTreeMap<String, PoolDefinition>,
    pool_name: &str,
) -> Result<Vec<String>, PoolGraphError> {
    fn walk(
        pools: &BTreeMap<String, PoolDefinition>,
        pool_name: &str,
        stack: &[String],
        seen: &mut BTreeSet<String>,
        ordered: &mut Vec<String>,
    ) -> Result<(), PoolGraphError> {
        let Some(pool) = pools.get(pool_name) else {
            return Err(PoolGraphError::UndefinedPool {
                pool_name: pool_name.to_owned(),
                message: format!(
                    "No pool named \"{pool_name}\". Run `agent-shim pool add {pool_name} --identity <name>...` first."
                ),
            });
        };
        let mut child_stack = stack.to_vec();
        child_stack.push(pool_name.to_owned());
        for entry in &pool.identities {
            let selector = pool_member_identity(entry);
            match pool_name_of(&selector) {
                None => {
                    if seen.insert(selector.clone()) {
                        ordered.push(selector);
                    }
                }
                Some(nested_name) => {
                    assert_nestable(pools, pool_name, &selector, nested_name, &child_stack)?;
                    walk(pools, nested_name, &child_stack, seen, ordered)?;
                }
            }
        }
        Ok(())
    }

    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    walk(pools, pool_name, &[], &mut seen, &mut ordered)?;
    Ok(ordered)
}

fn parse_picks_doc(raw: &str) -> Option<BTreeMap<String, StickyPick>> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "schemaVersion" | "picks"))
    {
        return None;
    }
    if obj.get("schemaVersion")?.as_u64()? != USAGE_SCHEMA_VERSION {
        return None;
    }
    let picks_obj = obj.get("picks")?.as_object()?;
    let mut picks = BTreeMap::new();
    for (dir, entry_val) in picks_obj {
        if dir.is_empty() {
            return None;
        }
        let e = entry_val.as_object()?;
        if !e.keys().all(|k| matches!(k.as_str(), "identity" | "at")) {
            return None;
        }
        let identity = e.get("identity")?.as_str().filter(|s| !s.is_empty())?;
        let at = e.get("at")?.as_str()?;
        parse_iso_ms(at)?;
        picks.insert(
            dir.clone(),
            StickyPick {
                identity: identity.to_owned(),
                at: at.to_owned(),
            },
        );
    }
    Some(picks)
}

fn read_picks_file(
    fs: &dyn ConfigFs,
    file: &Path,
) -> (BTreeMap<String, StickyPick>, Option<String>) {
    let raw = match fs.read_utf8(file) {
        Ok(Some(text)) => text,
        Ok(None) => return (BTreeMap::new(), None),
        Err(err) => return (BTreeMap::new(), Some(err.to_string())),
    };
    if serde_json::from_str::<Value>(&raw).is_err() {
        return (
            BTreeMap::new(),
            Some(format!("{} is not valid JSON", file.display())),
        );
    }
    match parse_picks_doc(&raw) {
        Some(picks) => (picks, None),
        None => (
            BTreeMap::new(),
            Some(format!(
                "{} is not a picks file this agent-shim can read",
                file.display()
            )),
        ),
    }
}

/// Rewrites every sticky pick of identity `from` to `to`, returning the new text and count changed.
#[must_use]
pub fn picks_with_identity_renamed(raw: &str, from: &str, to: &str) -> Option<(String, usize)> {
    let mut picks = parse_picks_doc(raw)?;
    let mut renamed = 0usize;
    for pick in picks.values_mut() {
        if pick.identity == from {
            pick.identity = to.to_owned();
            renamed += 1;
        }
    }
    if renamed == 0 {
        return None;
    }
    let picks_map: Map<String, Value> = picks
        .into_iter()
        .map(|(dir, p)| (dir, p.to_json()))
        .collect();
    let doc = serde_json::json!({
        "schemaVersion": USAGE_SCHEMA_VERSION,
        "picks": Value::Object(picks_map),
    });
    let text = format!("{}\n", crate::config_store::json_pretty(&doc));
    Some((text, renamed))
}

/// Reads the sticky pool pick for `directory`, returning any non-fatal read problem alongside it.
#[must_use]
pub fn read_sticky_pick(
    fs: &dyn ConfigFs,
    picks_file: &Path,
    directory: &str,
) -> (Option<StickyPick>, Option<String>) {
    let (mut picks, problem) = read_picks_file(fs, picks_file);
    (picks.remove(directory), problem)
}

/// Records `identity` as the sticky pick for `directory` at `now_ms`, pruning entries older than
/// `USAGE_RETENTION_MS` and writing `picks_file` atomically with `0600` permissions.
///
/// # Errors
///
/// Returns an error if `now_ms` cannot format as an ISO timestamp or the filesystem write fails.
pub fn record_sticky_pick(
    fs: &dyn ConfigFs,
    picks_file: &Path,
    directory: &str,
    identity: &str,
    now_ms: f64,
) -> Result<(), String> {
    let (current, _) = read_picks_file(fs, picks_file);
    #[allow(clippy::cast_precision_loss)]
    let retention = USAGE_RETENTION_MS as f64;
    let mut picks_map = Map::new();
    for (dir, pick) in current {
        if dir == directory {
            continue;
        }
        if let Some(at_ms) = parse_iso_ms(&pick.at)
            && now_ms - at_ms <= retention
        {
            picks_map.insert(dir, pick.to_json());
        }
    }
    let now_iso = iso_of(now_ms).ok_or_else(|| format!("invalid clock timestamp {now_ms}"))?;
    picks_map.insert(
        directory.to_owned(),
        serde_json::json!({
            "identity": identity,
            "at": now_iso,
        }),
    );
    let doc = serde_json::json!({
        "schemaVersion": USAGE_SCHEMA_VERSION,
        "picks": Value::Object(picks_map),
    });
    if let Some(parent) = picks_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs.create_dir_private(parent).map_err(|e| e.to_string())?;
    }
    let text = format!("{}\n", crate::config_store::json_pretty(&doc));
    fs.write_private(picks_file, &text, false)
        .map_err(|e| e.to_string())
}
