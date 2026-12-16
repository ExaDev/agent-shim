//! CLI handlers for `agent-shim route <list|set|remove>` matching `src/routeOverrides.ts`
//! and `src/models/selectorPorts.ts`.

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
use agent_shim_core::stores::profiles::{list_profile_names, read_profile};
use agent_shim_core::stores::providers::list_provider_names;
use agent_shim_core::stores::route_overrides::{
    OverrideNames, RouteOverrideScope, override_key_of, override_scope_problem,
    override_target_problem, read_route_overrides, read_route_overrides_for_repair,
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
use serde_json::{Value, json};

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

fn parse_scope(parsed: &Parsed) -> Result<RouteOverrideScope, CliError> {
    let session = parsed.str_opt("session").map(str::to_owned);
    let identity = parsed.str_opt("identity").map(str::to_owned);
    let provider = parsed.str_opt("provider").map(str::to_owned);
    let count = usize::from(session.is_some())
        + usize::from(identity.is_some())
        + usize::from(provider.is_some());
    if count > 1 {
        return Err(CliError::Usage(
            "Pass at most one of --session, --identity, or --provider.".to_owned(),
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
    paths: LayoutPaths,
    home: String,
    reads: ProviderReads,
    families: Vec<Family>,
    route_provider: Option<String>,
}

impl CliSelectorPorts {
    pub(crate) fn new(
        ctx: &CliContext<'_>,
        route_provider: Option<String>,
        models: Option<&Value>,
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
            paths: ctx.paths.clone(),
            home,
            reads,
            families,
            route_provider,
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
        Some(format!("claude-{tier}"))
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

    let models = load_models(ctx);
    let route_provider = match &scope {
        RouteOverrideScope::Provider(p) => Some(p.clone()),
        _ => None,
    };
    let ports = CliSelectorPorts::new(ctx, route_provider, models.as_ref());

    let providers: BTreeSet<String> = list_provider_names(
        &RealConfigFs,
        PathBuf::from(&ctx.paths.providers_dir).as_path(),
    )
    .unwrap_or_default()
    .into_iter()
    .collect();
    let identities: BTreeSet<String> = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.name)
        .collect();
    let profiles: BTreeSet<String> = list_profile_names(&RealConfigFs, &ctx.paths)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let pools: BTreeSet<String> = read_pools(&RealConfigFs, &ctx.paths, &is_time_zone)
        .unwrap_or_default()
        .keys()
        .cloned()
        .collect();
    let virtual_models: BTreeSet<String> = models
        .as_ref()
        .and_then(|m| m.get("virtual"))
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let family_fn = |key: &str| ports.family(key);

    let names = OverrideNames {
        providers,
        identities,
        profiles,
        pools,
        virtual_models,
        family: &family_fn,
    };

    if let Some(problem) = override_scope_problem(&scope, &names) {
        return Err(CliError::Usage(format!(
            "Invalid scope {}: {problem}.",
            scope.scope_label()
        )));
    }
    if let Some(problem) = override_target_problem(target, &names, Some(&ports)) {
        return Err(CliError::Usage(format!(
            "Cannot route \"{model}\" to \"{target}\": {problem}."
        )));
    }

    let current = read_route_overrides(&RealConfigFs, &ctx.paths)?;
    let updated = with_route_override(&current, &scope, model, Some(target))?;
    write_route_overrides(&RealConfigFs, &ctx.paths, &updated, pid(), &next_token())?;

    let scope_label = scope.scope_label();
    let key = override_key_of(model);

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "route",
            name: format!("{scope_label}:{key}"),
            value: Some(json!({
                "scope": scope_label,
                "model": key,
                "target": target,
            })),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Routed \"{key}\" to \"{target}\" ({scope_label})."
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

    let current = read_route_overrides_for_repair(&RealConfigFs, &ctx.paths)?;
    let preview = with_route_override(&current, &scope, model, None)?;
    confirm_removal(
        ctx,
        yes,
        &format!("route override \"{model}\" ({})", scope.scope_label()),
    )?;
    write_route_overrides(&RealConfigFs, &ctx.paths, &preview, pid(), &next_token())?;

    let scope_label = scope.scope_label();
    let key = override_key_of(model);
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "route",
            name: format!("{scope_label}:{key}"),
            value: None,
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Removed route override for \"{key}\" ({scope_label})."
            ));
        },
    );
    Ok(())
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let overrides = read_route_overrides(&RealConfigFs, &ctx.paths)?;

    if json_out {
        print_json(&mut ctx.io, &overrides);
        return Ok(());
    }

    let mut sections: Vec<(String, &serde_json::Map<String, Value>)> = Vec::new();
    for (field, prefix) in [
        ("sessions", "session:"),
        ("identities", "identity:"),
        ("providers", "provider:"),
    ] {
        if let Some(map) = overrides.get(field).and_then(Value::as_object) {
            for (name, tbl) in map {
                if let Some(obj) = tbl.as_object()
                    && !obj.is_empty()
                {
                    sections.push((format!("{prefix}{name}"), obj));
                }
            }
        }
    }
    if let Some(global) = overrides.get("global").and_then(Value::as_object)
        && !global.is_empty()
    {
        sections.push(("global".to_owned(), global));
    }

    if sections.is_empty() {
        ctx.io.out_line(
            "No route overrides set. Run `agent-shim route set <model> <target>` to add one.",
        );
        return Ok(());
    }

    for (label, table) in sections {
        ctx.io.out_line(&format!("{label}:"));
        for (model, target) in table {
            let t = target.as_str().unwrap_or("");
            ctx.io.out_line(&format!("  {model} -> {t}"));
        }
    }
    Ok(())
}
