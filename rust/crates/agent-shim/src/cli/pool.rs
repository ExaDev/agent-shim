//! CLI handlers for `agent-shim pool <add|set|list|show|remove|use|pick>` matching
//! `src/pools.ts`, `src/poolSharedLogins.ts`, and `src/poolPickReport.ts`.

use std::path::Path;

use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::argv::ProviderArg;
use agent_shim_core::launcher_core::identity::{
    LoadCascadeSourcesParams, load_cascade_sources, read_directory_selections,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{
    identity_id_of, read_active_identity, require_identity_names, use_identity,
};
use agent_shim_core::stores::pools::{
    POOL_SELECTOR_PREFIX, PoolChange, PoolPolicy, add_pool, change_pool, pool_identities,
    read_pools, remove_pool, require_pool,
};
use agent_shim_core::usage::pick::{Candidate, PoolReturnTarget, candidate_heading};
use agent_shim_core::usage::pool_pick::{
    PoolGraphError, RankPoolGraphInput, rank_pool_graph, read_sticky_pick,
};
use agent_shim_core::usage::store::read_account_metadata_strict;
use agent_shim_core::usage::windows::{
    PlanClass, format_usage_age_ms, group_shared_logins, join_names, login_key_of,
};
use serde_json::{Map, Value, json};

use crate::launcher::pool::{member_provider_resolver, parse_pool_definitions};
use crate::launcher::real_ports::{RealConfigFs, next_token, now_epoch_ms, resolve_home_dir};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, CliIo, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{is_time_zone, parse_utilisation_percent};

/// Executes `agent-shim pool <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on validation, cycle detection, missing member, or storage faults.
pub fn handle_pool(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "add" => cmd_add(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        "show" => cmd_show(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        "use" => cmd_use(parsed, ctx),
        "pick" => cmd_pick(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown pool subcommand \"{verb}\"."
        ))),
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn validate_member_selectors(ctx: &CliContext<'_>, members: &[String]) -> Result<(), CliError> {
    for member in members {
        if let Some(nested) = member.strip_prefix(POOL_SELECTOR_PREFIX) {
            require_pool(&RealConfigFs, &ctx.paths, nested, &is_time_zone)?;
        }
    }
    require_identity_names(&RealConfigFs, &ctx.paths, members, &is_time_zone)?;
    Ok(())
}

fn warn_shared_logins(paths: &LayoutPaths, pool_name: &str, io: &mut CliIo) {
    let Ok(pools) = read_pools(&RealConfigFs, paths, &is_time_zone) else {
        return;
    };
    let Ok(members) = pool_identities(&pools, pool_name) else {
        return;
    };
    let keys: Vec<Option<String>> = members
        .iter()
        .map(|name| {
            let id = identity_id_of(&RealConfigFs, paths, name).ok().flatten()?;
            let acct =
                read_account_metadata_strict(&RealConfigFs, Path::new(&paths.identities_dir), &id)
                    .ok()
                    .flatten()?;
            login_key_of(&acct)
        })
        .collect();
    for group in group_shared_logins(&keys, |k| k.clone()) {
        let names: Vec<String> = group.into_iter().map(|i| members[i].clone()).collect();
        if names.len() > 1 {
            io.err_line(&format!(
                "Note: {} share the same Claude account login.",
                join_names(&names)
            ));
        }
    }
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let members: Vec<String> = parsed
        .str_list("identity")
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    if members.is_empty() {
        return Err(CliError::Usage(
            "Pass at least one --identity <name>.".to_owned(),
        ));
    }

    let preference = parsed.str_opt("preference").map(str::to_owned);
    let resume_on_limit = parsed.tri_bool("resumeOnLimit");
    let compact_before_limit = parsed.tri_bool("compactBeforeLimit");
    let compact_at_utilisation = parsed
        .str_opt("compactAtUtilisation")
        .map(parse_utilisation_percent)
        .transpose()?;

    validate_member_selectors(ctx, &members)?;
    let identities_val: Vec<Value> = members.iter().cloned().map(Value::String).collect();
    let policy = PoolPolicy {
        preference,
        resume_on_limit,
        compact_before_limit,
        compact_at_utilisation,
    };

    let created = add_pool(
        &RealConfigFs,
        &ctx.paths,
        name,
        &identities_val,
        &policy,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    if !json_out {
        warn_shared_logins(&ctx.paths, name, &mut ctx.io);
    }

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Created,
            kind: "pool",
            name: name.to_owned(),
            value: Some(created),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Created pool \"{name}\" ({}).",
                members.join(", ")
            ))
        },
    );
    Ok(())
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    if !parsed.has_any_explicit_except(&["json"]) {
        return Err(CliError::Usage(
            "No changes specified. Pass --identity, --preference, --resume-on-limit, --compact-before-limit, or --compact-at-utilisation."
                .to_owned(),
        ));
    }

    let identity_names = parsed.str_list("identity").map(<[String]>::to_vec);
    if let Some(ref members) = identity_names {
        validate_member_selectors(ctx, members)?;
    }

    let compact_at_utilisation = match parsed.opt_str_or_negated("compactAtUtilisation") {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => Some(Some(parse_utilisation_percent(raw)?)),
    };

    let change = PoolChange {
        identities: identity_names.map(|list| list.into_iter().map(Value::String).collect()),
        preference: parsed
            .opt_str_or_negated("preference")
            .map(|o| o.map(str::to_owned)),
        resume_on_limit: parsed.tri_bool("resumeOnLimit"),
        compact_before_limit: parsed.tri_bool("compactBeforeLimit"),
        compact_at_utilisation,
    };

    let updated = change_pool(
        &RealConfigFs,
        &ctx.paths,
        name,
        &change,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    if !json_out {
        warn_shared_logins(&ctx.paths, name, &mut ctx.io);
    }

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "pool",
            name: name.to_owned(),
            value: Some(updated),
            removed: None,
        },
        |io| io.out_line(&format!("Updated pool \"{name}\".")),
    );
    Ok(())
}

fn member_labels(pool: &Value) -> Vec<String> {
    pool.get("identities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("identity").and_then(Value::as_str))
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let pools = read_pools(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let active = read_active_identity(&RealConfigFs, &ctx.paths)?;
    let active_pool = active
        .as_deref()
        .and_then(|s| s.strip_prefix(POOL_SELECTOR_PREFIX));

    if json_out {
        let items: Vec<Value> = pools
            .iter()
            .map(|(name, def)| {
                json!({
                    "name": name,
                    "isActive": active_pool == Some(name.as_str()),
                    "pool": def,
                })
            })
            .collect();
        print_json(&mut ctx.io, &Value::Array(items));
        return Ok(());
    }

    if pools.is_empty() {
        ctx.io.out_line(
            "No pools yet. Run `agent-shim pool add <name> --identity <name>` to create one.",
        );
        return Ok(());
    }

    for (name, def) in &pools {
        let marker = if active_pool == Some(name.as_str()) {
            "* "
        } else {
            "  "
        };
        let members = member_labels(def);
        let pref = def
            .get("preference")
            .and_then(Value::as_str)
            .map_or_else(String::new, |p| format!(" (preference {p})"));
        ctx.io
            .out_line(&format!("{marker}{name}: {}{pref}", members.join(", ")));
    }
    Ok(())
}

fn cmd_show(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let pool = require_pool(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    let active = read_active_identity(&RealConfigFs, &ctx.paths)?;
    let is_active = active
        .as_deref()
        .and_then(|s| s.strip_prefix(POOL_SELECTOR_PREFIX))
        == Some(name);

    if json_out {
        print_json(
            &mut ctx.io,
            &json!({
                "name": name,
                "isActive": is_active,
                "pool": pool,
            }),
        );
        return Ok(());
    }

    let suffix = if is_active { " (active)" } else { "" };
    ctx.io.out_line(&format!("Pool: {name}{suffix}"));
    let members = member_labels(&pool);
    ctx.io
        .out_line(&format!("  Identities: {}", members.join(", ")));
    if let Some(pref) = pool.get("preference").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Preference: {pref}"));
    }
    if let Some(resume) = pool.get("resumeOnLimit").and_then(Value::as_bool) {
        ctx.io.out_line(&format!("  Resume on limit: {resume}"));
    }
    if let Some(compact) = pool.get("compactBeforeLimit").and_then(Value::as_bool) {
        ctx.io
            .out_line(&format!("  Compact before limit: {compact}"));
    }
    if let Some(util) = pool.get("compactAtUtilisation").and_then(Value::as_u64) {
        ctx.io
            .out_line(&format!("  Compact at utilisation: {util}%"));
    }
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let yes = parsed.flag("yes");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    require_pool(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    confirm_removal(ctx, yes, &format!("pool \"{name}\""))?;
    remove_pool(
        &RealConfigFs,
        &ctx.paths,
        name,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "pool",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| io.out_line(&format!("Removed pool \"{name}\".")),
    );
    Ok(())
}

fn cmd_use(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    require_pool(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    use_identity(
        &RealConfigFs,
        &ctx.paths,
        &format!("{POOL_SELECTOR_PREFIX}{name}"),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Selected,
            kind: "pool",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| io.out_line(&format!("Active selector is now \"pool:{name}\".")),
    );
    Ok(())
}

fn plan_to_json(plan: &PlanClass) -> Value {
    match plan {
        PlanClass::Subscription {
            capacity,
            recognised,
            tier,
        } => {
            let mut obj = Map::new();
            obj.insert("kind".to_owned(), Value::String("subscription".to_owned()));
            obj.insert("capacity".to_owned(), json!(capacity));
            obj.insert("recognised".to_owned(), Value::Bool(*recognised));
            if let Some(t) = tier {
                obj.insert("tier".to_owned(), Value::String(t.clone()));
            }
            Value::Object(obj)
        }
        PlanClass::PayPerUse { tier } => {
            let mut obj = Map::new();
            obj.insert("kind".to_owned(), Value::String("pay-per-use".to_owned()));
            if let Some(t) = tier {
                obj.insert("tier".to_owned(), Value::String(t.clone()));
            }
            Value::Object(obj)
        }
    }
}

fn candidate_to_json(candidate: &Candidate) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "identity".to_owned(),
        Value::String(candidate.identity.clone()),
    );
    obj.insert(
        "class".to_owned(),
        Value::String(candidate.class.as_str().to_owned()),
    );
    if let Some(score) = candidate.score
        && score.is_finite()
    {
        obj.insert("score".to_owned(), json!(score));
    }
    if let Some(win) = candidate.score_window {
        obj.insert(
            "scoreWindow".to_owned(),
            Value::String(win.as_str().to_owned()),
        );
    }
    obj.insert("feasible".to_owned(), Value::Bool(candidate.feasible));
    if let Some(until_ms) = candidate.blocked_until_ms
        && let Some(iso) = iso_of(until_ms)
    {
        obj.insert("blockedUntil".to_owned(), Value::String(iso));
    }
    obj.insert("plan".to_owned(), plan_to_json(&candidate.plan));
    if let Some(ref prov) = candidate.provider {
        obj.insert("provider".to_owned(), Value::String(prov.clone()));
    }
    obj.insert(
        "reasons".to_owned(),
        Value::Array(
            candidate
                .reasons
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        ),
    );
    Value::Object(obj)
}

fn cmd_pick(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let cli_provider = if parsed.is_negated("provider") {
        Some(ProviderArg::Disabled)
    } else {
        parsed
            .str_opt("provider")
            .map(|p| ProviderArg::Named(p.to_owned()))
    };

    require_pool(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    let pools_raw = read_pools(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let pools = parse_pool_definitions(Some(&Value::Object(pools_raw)));

    let home = resolve_home_dir(&ctx.env);
    let cwd_str = ctx.cwd.to_string_lossy().into_owned();
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &RealConfigFs,
        paths: &ctx.paths,
        home: &home,
        cwd: &cwd_str,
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
        &ctx.paths,
        &ctx.env,
        &home,
        &cwd_str,
        cli_provider,
        None,
        dir_profile.as_deref(),
        global_profile.as_deref(),
    );

    let (sticky, sticky_problem) = read_sticky_pick(
        &RealConfigFs,
        Path::new(&ctx.paths.usage_picks_file),
        &cwd_str,
    );
    let id_of = |member: &str| {
        identity_id_of(&RealConfigFs, &ctx.paths, member)
            .ok()
            .flatten()
    };
    let now_ms = now_epoch_ms();

    let graph = rank_pool_graph(&RankPoolGraphInput {
        fs: &RealConfigFs,
        paths: &ctx.paths,
        pools: &pools,
        pool_name: name,
        now_ms,
        sticky: sticky.as_ref(),
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &id_of,
        provider_of: Some(resolver.as_ref()),
    })
    .map_err(|err| match err {
        PoolGraphError::UndefinedPool { message, .. }
        | PoolGraphError::Cycle { message, .. }
        | PoolGraphError::Io(message) => CliError::Failure(message),
    })?;

    let missing_names: Vec<String> = graph.missing.iter().map(|m| m.identity.clone()).collect();

    if json_out {
        let mut obj = Map::new();
        obj.insert("pool".to_owned(), Value::String(name.to_owned()));
        obj.insert("directory".to_owned(), Value::String(cwd_str.clone()));
        if let Some(ref pick) = graph.ranking.pick {
            obj.insert("pick".to_owned(), Value::String(pick.identity.clone()));
        }
        obj.insert(
            "candidates".to_owned(),
            Value::Array(
                graph
                    .ranking
                    .candidates
                    .iter()
                    .map(candidate_to_json)
                    .collect(),
            ),
        );
        obj.insert(
            "missing".to_owned(),
            Value::Array(missing_names.into_iter().map(Value::String).collect()),
        );
        if let Some(ref er) = graph.ranking.earliest_return {
            obj.insert("earliestReturn".to_owned(), PoolReturnTarget::to_json(er));
        }
        if let Some(ref mo) = graph.ranking.moved_off {
            obj.insert(
                "movedOff".to_owned(),
                json!({
                    "identity": mo.identity,
                    "reason": mo.reason,
                }),
            );
        }
        if let Some(ref sp) = sticky_problem {
            obj.insert("stickyProblem".to_owned(), Value::String(sp.clone()));
        }
        print_json(&mut ctx.io, &Value::Object(obj));
        return Ok(());
    }

    ctx.io.out_line(&format!("Pool: {name} ({cwd_str})"));
    if let Some(ref sp) = sticky_problem {
        ctx.io
            .out_line(&format!("  Note: sticky pick ignored ({sp})"));
    }
    match &graph.ranking.pick {
        Some(pick) => ctx.io.out_line(&format!("Pick: {}", pick.identity)),
        None => {
            let back = graph
                .ranking
                .earliest_return
                .as_ref()
                .map_or_else(String::new, |er| {
                    let wait = format_usage_age_ms((er.at_ms - now_ms).max(0.0));
                    let at = iso_of(er.at_ms).unwrap_or_default();
                    format!("; earliest back is {} in {wait} ({at})", er.identity)
                });
            ctx.io
                .out_line(&format!("Pick: none (every member refused{back})"));
        }
    }
    if let Some(ref mo) = graph.ranking.moved_off {
        ctx.io
            .out_line(&format!("Moved off {}: {}", mo.identity, mo.reason));
    }
    for cand in &graph.ranking.candidates {
        ctx.io
            .out_line(&format!("  {} {}", cand.identity, candidate_heading(cand)));
        for reason in &cand.reasons {
            ctx.io.out_line(&format!("    {reason}"));
        }
    }
    for gone in &missing_names {
        ctx.io
            .out_line(&format!("  {gone} [missing] (identity does not exist)"));
    }
    Ok(())
}
