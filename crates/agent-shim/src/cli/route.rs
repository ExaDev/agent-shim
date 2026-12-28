//! CLI handlers for `agent-shim route <list|set|remove>` matching `src/routeOverrides.ts`
//! and `src/models/selectorPorts.ts`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::families::{FAMILY_PREFIX, Family, build_families, family_named};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::identity::{
    LoadCascadeSourcesParams, load_cascade_sources, read_directory_selections,
};
use agent_shim_core::models::IdentityAssertions;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::extends::{ProfileSource, linearise_profile};
use agent_shim_core::selectors::{Lookup, SelectorPorts, Target};
use agent_shim_core::stores::identities::{identity_id_of, list_identities, read_identity};
use agent_shim_core::stores::models::read_models;
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::stores::profiles::{list_profiles, read_profile};
use agent_shim_core::stores::providers::list_provider_names;
use agent_shim_core::stores::route_overrides::{
    OverrideNames, RouteOverrideScope, describe_scope, json_quoted, override_key_of,
    override_scope_problem, override_target_problem, read_route_overrides,
    read_route_overrides_for_repair, require_named_scope, stored_override_keys,
    with_route_override, write_route_overrides,
};
use agent_shim_core::usage::pick::PoolReturnTarget;
use agent_shim_core::usage::pool_pick::{
    PoolGraphError, RankPoolGraphInput, rank_pool_graph, read_sticky_pick,
};
use agent_shim_core::usage::store::read_account_metadata_strict;
use agent_shim_core::usage::windows::login_key_of;
use agent_shim_door::provider_route::{CachingCatalogueModels, ProviderLookup, ProviderReads};
use agent_shim_door::state::{DoorFs, RealDoorFs};
use serde_json::{Map, Value, json};

use crate::launcher::pool::{member_provider_resolver, parse_pool_definitions};
use crate::launcher::provider::target_refs_real;
use crate::launcher::real_ports::{RealConfigFs, next_token, now_epoch_ms, resolve_home_dir};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::is_time_zone;

/// Executes `agent-shim route <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on conflicting scope flags, invalid keys/targets, missing items, or IO errors.
pub fn handle_route(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "list" => cmd_list(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown route subcommand \"{verb}\"."
        ))),
    }
}

fn pid() -> u32 {
    std::process::id()
}

/// The scope the flags name: global with none, else the one given.
///
/// # Errors
///
/// Returns a usage error when more than one scope flag is given.
fn parse_scope(parsed: &Parsed) -> Result<RouteOverrideScope, CliError> {
    let session = parsed.str_opt("session").map(str::to_owned);
    let identity = parsed.str_opt("identity").map(str::to_owned);
    let provider = parsed.str_opt("provider").map(str::to_owned);
    let count = usize::from(session.is_some())
        + usize::from(identity.is_some())
        + usize::from(provider.is_some());
    if count > 1 {
        return Err(CliError::Usage(
            "Give at most one of --session, --identity and --provider: an override lives in one scope.".to_owned(),
        ));
    }
    if let Some(s) = session {
        return Ok(RouteOverrideScope::Session(s));
    }
    if let Some(i) = identity {
        return Ok(RouteOverrideScope::Identity(i));
    }
    if let Some(p) = provider {
        return Ok(RouteOverrideScope::Provider(p));
    }
    Ok(RouteOverrideScope::Global)
}

pub(crate) struct CliSelectorPorts {
    /// Whether the facts a running session supplies are taken as a running session supplies them (`staticSelectorPorts`): a class on the Anthropic route has an id, the selected identity is another login, and a pool whose members are all refused still names its first member. What a check made outside any session reads; `model explain` reads the live ones.
    static_view: bool,
    paths: LayoutPaths,
    home: String,
    reads: ProviderReads,
    families: Vec<Family>,
    route_provider: Option<String>,
}

impl CliSelectorPorts {
    /// The ports an override's target is checked with (`routeTargetPorts`): the CLI's, as a session on `route_provider` would see them.
    pub(crate) fn new(
        ctx: &CliContext<'_>,
        route_provider: Option<String>,
        models: Option<&Value>,
    ) -> Self {
        Self::build(ctx, route_provider, models, true)
    }

    /// The ports as the CLI reads them, with no session running (`cliSelectorPorts`).
    pub(crate) fn for_cli(
        ctx: &CliContext<'_>,
        route_provider: Option<String>,
        models: Option<&Value>,
    ) -> Self {
        Self::build(ctx, route_provider, models, false)
    }

    fn build(
        ctx: &CliContext<'_>,
        route_provider: Option<String>,
        models: Option<&Value>,
        static_view: bool,
    ) -> Self {
        let door_fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
        let cat = Arc::new(CachingCatalogueModels::new(
            Arc::clone(&door_fs),
            PathBuf::from(&ctx.paths.catalogue_dir),
        ));
        let models_clone = models.cloned();
        let reads = ProviderReads::new(
            door_fs,
            ctx.paths.clone(),
            Arc::new(move |_| models_clone.clone()),
            Some(cat),
        );

        let home = resolve_home_dir(&ctx.env);
        let refs = target_refs_real(&ctx.paths, &ctx.env, &home);
        let assertions = IdentityAssertions {
            same: models
                .and_then(|m| m.get("same"))
                .and_then(Value::as_array)
                .map(|groups| {
                    groups
                        .iter()
                        .filter_map(|g| {
                            g.as_array().map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            distinct: models
                .and_then(|m| m.get("distinct"))
                .and_then(Value::as_array)
                .map(|pairs| {
                    pairs
                        .iter()
                        .filter_map(|p| {
                            let arr = p.as_array()?;
                            Some((
                                arr.first()?.as_str()?.to_owned(),
                                arr.get(1)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        let fam_settings: Vec<(String, Value)> = models
            .and_then(|m| m.get("families"))
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let families = build_families(&refs, &assertions, &fam_settings);

        Self {
            static_view,
            paths: ctx.paths.clone(),
            home,
            reads,
            families,
            route_provider,
        }
    }
}

impl CliSelectorPorts {
    /// The identity a pool's ranking picks right now, or why it picks none.
    fn live_pool_pick(&self, name: &str) -> Result<String, String> {
        let pools_map = read_pools(&RealConfigFs, &self.paths, &is_time_zone).map_err(|e| {
            format!("the pool \"{name}\" cannot be read ({e}), or run agent-shim pool pick {name}")
        })?;
        let pools = parse_pool_definitions(Some(&Value::Object(pools_map)));
        if !pools.contains_key(name) {
            return Err(format!("no pool named \"{name}\""));
        }
        let empty_env = BTreeMap::new();
        let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
        let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
            fs: &RealConfigFs,
            paths: &self.paths,
            home: &self.home,
            cwd: &self.home,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile: None,
            cli_override: None,
        })
        .ok();
        let dir_profile = loaded
            .as_ref()
            .and_then(|l| read_directory_selections(&l.levels).config_profile);
        let global_profile = loaded
            .as_ref()
            .and_then(|l| l.global_config.as_ref())
            .and_then(|g| g.get("defaultConfigProfile"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let resolver = member_provider_resolver(
            &RealConfigFs,
            &self.paths,
            &empty_env,
            &self.home,
            &self.home,
            None,
            None,
            dir_profile.as_deref(),
            global_profile.as_deref(),
        );
        let (sticky, _) = read_sticky_pick(
            &RealConfigFs,
            Path::new(&self.paths.usage_picks_file),
            &self.home,
        );
        let id_of = |member: &str| {
            identity_id_of(&RealConfigFs, &self.paths, member)
                .ok()
                .flatten()
        };
        let graph = rank_pool_graph(&RankPoolGraphInput {
            fs: &RealConfigFs,
            paths: &self.paths,
            pools: &pools,
            pool_name: name,
            now_ms: now_epoch_ms(),
            sticky: sticky.as_ref(),
            resuming: false,
            resume_context_tokens: None,
            committed_context_tokens: None,
            identity_id_of: &id_of,
            provider_of: Some(resolver.as_ref()),
        })
        .map_err(|err| {
            let reason = match err {
                PoolGraphError::UndefinedPool { message, .. }
                | PoolGraphError::Cycle { message, .. }
                | PoolGraphError::Io(message) => message,
            };
            format!(
                "the pool \"{name}\" cannot be read ({reason}), or run agent-shim pool pick {name}"
            )
        })?;
        match graph.ranking.pick {
            Some(pick) => Ok(pick.identity),
            None => Err(pool_refusal(name, graph.ranking.earliest_return.as_ref())),
        }
    }
}

impl SelectorPorts for CliSelectorPorts {
    fn profile(&self, name: &str) -> Lookup<Option<String>> {
        match read_profile(&RealConfigFs, &self.paths, name) {
            Ok(None) => Lookup::Absent,
            Ok(Some(_)) => {
                let lin = linearise_profile(name, &|candidate| {
                    read_profile(&RealConfigFs, &self.paths, candidate)
                        .ok()
                        .flatten()
                        .map(|profile| ProfileSource {
                            profile,
                            entry_order: None,
                            filepath: None,
                        })
                });
                let prov = lin.order.into_iter().fold(None, |acc, cand| {
                    read_profile(&RealConfigFs, &self.paths, &cand)
                        .ok()
                        .flatten()
                        .and_then(|p| {
                            p.get("launch")
                                .and_then(|l| l.get("provider"))
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .or(acc)
                });
                Lookup::Found(prov)
            }
            Err(err) => Lookup::Invalid(err.to_string()),
        }
    }

    fn identity(&self, name: &str) -> Lookup<Option<String>> {
        match read_identity(&RealConfigFs, &self.paths, name, &is_time_zone) {
            Ok(None) => Lookup::Absent,
            Ok(Some(id)) => Lookup::Found(
                id.get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(err) => Lookup::Invalid(err.to_string()),
        }
    }

    fn pool(&self, name: &str) -> Lookup<()> {
        match read_pools(&RealConfigFs, &self.paths, &is_time_zone) {
            Ok(map) if map.contains_key(name) => Lookup::Found(()),
            Ok(_) => Lookup::Absent,
            Err(err) => Lookup::Invalid(err.to_string()),
        }
    }

    fn pool_pick(&self, name: &str) -> Result<String, String> {
        let live = self.live_pool_pick(name);
        if !self.static_view || live.is_ok() {
            return live;
        }
        // A refusal is the moment's ranking: a check outside any session takes the pool to pick its first member.
        let first_member = read_pools(&RealConfigFs, &self.paths, &is_time_zone)
            .ok()
            .and_then(|pools| pools.get(name).cloned())
            .and_then(|pool| pool.get("identities").and_then(Value::as_array).cloned())
            .and_then(|members| members.into_iter().next())
            .and_then(|member| match member {
                Value::String(identity) => Some(identity),
                other => other
                    .get("identity")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        first_member.map_or(live, Ok)
    }

    fn provider(&self, name: &str) -> Lookup<()> {
        match self.reads.lookup_provider(name) {
            Ok(ProviderLookup::Found(_)) => Lookup::Found(()),
            Ok(ProviderLookup::Invalid(r)) => Lookup::Invalid(r),
            Ok(ProviderLookup::Absent) | Err(_) => Lookup::Absent,
        }
    }

    fn provider_target(&self, provider: &str, target: &Target) -> Result<String, String> {
        self.reads
            .selector_target(provider, target, None)
            .map_err(|e| format!("{e:?}"))?
    }

    fn family(&self, key: &str) -> bool {
        family_named(&self.families, &format!("{FAMILY_PREFIX}{key}")).is_some()
    }

    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String> {
        if self.static_view {
            return Ok(false);
        }
        let id = match identity_id_of(&RealConfigFs, &self.paths, identity) {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(false),
            Err(err) => {
                return Err(format!(
                    "the identity \"{identity}\" cannot be read ({err}): agent-shim doctor says what is wrong"
                ));
            }
        };
        if id == session_identity_id {
            return Ok(true);
        }
        let login_of = |dir_id: &str| {
            read_account_metadata_strict(
                &RealConfigFs,
                Path::new(&self.paths.identities_dir),
                dir_id,
            )
            .ok()
            .flatten()
            .and_then(|meta| login_key_of(&meta))
        };
        Ok(matches!(
            (login_of(&id), login_of(session_identity_id)),
            (Some(a), Some(b)) if a == b
        ))
    }

    fn claude_name_of(&self, tier: &str) -> Option<String> {
        self.static_view.then(|| format!("claude-{tier}"))
    }

    fn route_provider(&self) -> Option<String> {
        self.route_provider.clone()
    }
}

fn pool_refusal(name: &str, earliest: Option<&PoolReturnTarget>) -> String {
    match earliest {
        Some(er) => {
            let at = iso_of(er.at_ms).unwrap_or_default();
            format!(
                "every member of pool \"{name}\" is refused right now; the earliest back is {} at {at}",
                er.identity
            )
        }
        None => format!("every member of pool \"{name}\" is refused right now"),
    }
}

pub(crate) fn load_models(ctx: &CliContext<'_>) -> Option<Value> {
    read_models(&RealConfigFs, &ctx.paths, &is_time_zone)
        .ok()
        .flatten()
}

/// The names the checks of `route set` read: what is defined in the configuration now.
fn override_names<'a>(
    ctx: &CliContext<'_>,
    models: Option<&Value>,
    family: &'a dyn Fn(&str) -> bool,
) -> Result<OverrideNames<'a>, CliError> {
    let providers: BTreeSet<String> = list_provider_names(
        &RealConfigFs,
        PathBuf::from(&ctx.paths.providers_dir).as_path(),
    )?
    .into_iter()
    .collect();
    let identities: BTreeSet<String> = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)?
        .into_iter()
        .map(|e| e.name)
        .collect();
    let profiles: BTreeSet<String> = list_profiles(&RealConfigFs, &ctx.paths, &mut |_, _| {})?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let pools: BTreeSet<String> = read_pools(&RealConfigFs, &ctx.paths, &is_time_zone)?
        .keys()
        .cloned()
        .collect();
    let virtual_models: BTreeSet<String> = models
        .and_then(|m| m.get("virtual"))
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    Ok(OverrideNames {
        providers,
        identities,
        profiles,
        pools,
        virtual_models,
        family,
    })
}

/// Sets one override after checking it against the configuration as the door would route it (`setRouteOverride`).
///
/// # Errors
///
/// Returns a usage error for a scope or target the configuration does not define, and the store's faults.
pub(crate) fn set_route_override(
    ctx: &CliContext<'_>,
    scope: &RouteOverrideScope,
    model: &str,
    target: &str,
) -> Result<Value, CliError> {
    require_named_scope(scope)?;
    let models = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let route_provider = match scope {
        RouteOverrideScope::Provider(p) => Some(p.clone()),
        _ => None,
    };
    let ports = CliSelectorPorts::new(ctx, route_provider, models.as_ref());
    let family_fn = |key: &str| ports.family(key);
    let names = override_names(ctx, models.as_ref(), &family_fn)?;
    if let Some(problem) = override_scope_problem(scope, &names) {
        return Err(CliError::Usage(format!(
            "Cannot set an override {}: {problem}.",
            describe_scope(scope)
        )));
    }
    if let Some(problem) = override_target_problem(target, &names, Some(&ports)) {
        return Err(CliError::Usage(format!(
            "Cannot route {} to {}: {problem}.",
            json_quoted(model),
            json_quoted(target)
        )));
    }
    let current = read_route_overrides(&RealConfigFs, &ctx.paths)?;
    let updated = with_route_override(&current, scope, model, Some(target))?;
    write_route_overrides(&RealConfigFs, &ctx.paths, &updated, pid(), &next_token())?;
    Ok(updated)
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let model = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <model>.".to_owned()))?;
    let target = parsed
        .args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <target>.".to_owned()))?;
    let scope = parse_scope(parsed)?;
    set_route_override(ctx, &scope, model, target)?;

    // The report names the key as stored, the lower-case spelling a request is matched by.
    let stored = override_key_of(model);
    let scope_label = scope.scope_label();
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "route",
            name: stored.clone(),
            value: Some(json!({
                "scope": scope_label,
                "model": stored,
                "target": target,
            })),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Routing {stored} to {target} {}, from each session's next request.",
                describe_scope(&scope)
            ));
        },
    );
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let yes = parsed.flag("yes");
    let model = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <model>.".to_owned()))?;
    let scope = parse_scope(parsed)?;
    confirm_removal(
        ctx,
        yes,
        &format!(
            "the route override of \"{model}\" {}",
            describe_scope(&scope)
        ),
    )?;

    // Read as written, so an entry that made the file unreadable can be removed to repair it.
    let before = read_route_overrides_for_repair(&RealConfigFs, &ctx.paths)?;
    let after = with_route_override(&before, &scope, model, None)?;
    write_route_overrides(&RealConfigFs, &ctx.paths, &after, pid(), &next_token())?;
    let removed = stored_override_keys(&before, &scope, model);

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "route",
            name: override_key_of(model),
            value: None,
            removed: Some(removed.clone()),
        },
        |io| {
            io.out_line(&format!(
                "Removed the override{} of {} {}.",
                if removed.len() == 1 { "" } else { "s" },
                removed.join(" and "),
                describe_scope(&scope)
            ));
        },
    );
    Ok(())
}

/// How ICU's root collation, which `localeCompare` uses, orders the characters of a name: punctuation, then digits, then letters without regard to case, and a lower-case letter before its capital only when nothing else differs. Characters outside ASCII follow the letters by code point.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    const PUNCTUATION: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn primary(character: char) -> u32 {
        let lower = character.to_lowercase().next().unwrap_or(character);
        if let Some(at) = PUNCTUATION.find(lower) {
            return u32::try_from(at).unwrap_or(0) + 1;
        }
        match lower {
            ' ' => 0,
            '0'..='9' => 100 + u32::from(lower) - u32::from('0'),
            'a'..='z' => 200 + u32::from(lower) - u32::from('a'),
            other => 1000 + u32::from(other),
        }
    }
    let primaries = |text: &str| text.chars().map(primary).collect::<Vec<u32>>();
    primaries(left).cmp(&primaries(right)).then_with(|| {
        left.chars()
            .zip(right.chars())
            .find(|(l, r)| l != r)
            .map_or(Ordering::Equal, |(l, r)| {
                l.is_uppercase().cmp(&r.is_uppercase())
            })
    })
}

/// Every entry of the overrides in scope precedence order (session, identity, provider, global), by scope label within a kind and by key within a scope.
fn listed_overrides(overrides: &Value) -> Vec<(String, String, String)> {
    let mut entries = Vec::new();
    let named = |field: &str, make: fn(String) -> RouteOverrideScope| {
        let mut tables: Vec<(String, &Map<String, Value>)> = overrides
            .get(field)
            .and_then(Value::as_object)
            .map(|tables| {
                tables
                    .iter()
                    .filter_map(|(name, table)| {
                        Some((make(name.clone()).scope_label(), table.as_object()?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        tables.sort_by(|(left, _), (right, _)| locale_compare(left, right));
        tables
    };
    let mut tables = named("sessions", RouteOverrideScope::Session);
    tables.extend(named("identities", RouteOverrideScope::Identity));
    tables.extend(named("providers", RouteOverrideScope::Provider));
    if let Some(global) = overrides.get("global").and_then(Value::as_object) {
        tables.push(("global".to_owned(), global));
    }
    for (label, table) in tables {
        let mut rows: Vec<(&String, &Value)> = table.iter().collect();
        rows.sort_by(|(left, _), (right, _)| locale_compare(left, right));
        for (model, target) in rows {
            entries.push((
                label.clone(),
                model.clone(),
                target.as_str().unwrap_or_default().to_owned(),
            ));
        }
    }
    entries
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let entries = listed_overrides(&read_route_overrides(&RealConfigFs, &ctx.paths)?);

    if json_out {
        let rows: Vec<Value> = entries
            .iter()
            .map(|(scope, model, target)| json!({ "scope": scope, "model": model, "target": target }))
            .collect();
        print_json(&mut ctx.io, &Value::Array(rows));
        return Ok(());
    }
    if entries.is_empty() {
        ctx.io.out_line("No route overrides are set.");
        return Ok(());
    }
    for (scope, model, target) in &entries {
        ctx.io.out_line(&format!("{scope}  {model} -> {target}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_as_locale_compare_sorts_them() {
        let mut names = vec![
            "opus",
            "OPUS",
            "Haiku",
            "B",
            "ab",
            "a1",
            "a-b",
            "a_b",
            "session:s1",
            "session:s",
        ];
        names.sort_by(|left, right| locale_compare(left, right));
        assert_eq!(
            names,
            [
                "a_b",
                "a-b",
                "a1",
                "ab",
                "B",
                "Haiku",
                "opus",
                "OPUS",
                "session:s",
                "session:s1"
            ]
        );
    }

    #[test]
    fn overrides_are_listed_by_scope_kind_then_label_then_key() {
        let overrides = json!({
            "schemaVersion": 1,
            "global": { "sonnet": "z/g", "haiku": "z/h" },
            "providers": { "z": { "opus": "z/p" } },
            "identities": { "b": { "opus": "z/b" }, "a": { "opus": "z/a" } },
            "sessions": { "s1": { "opus": "z/s" } },
        });
        assert_eq!(
            listed_overrides(&overrides),
            [
                ("session:s1", "opus", "z/s"),
                ("identity:a", "opus", "z/a"),
                ("identity:b", "opus", "z/b"),
                ("provider:z", "opus", "z/p"),
                ("global", "haiku", "z/h"),
                ("global", "sonnet", "z/g"),
            ]
            .map(|(scope, model, target)| (
                scope.to_owned(),
                model.to_owned(),
                target.to_owned()
            ))
        );
    }
}
