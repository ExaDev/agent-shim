//! CLI handlers for `agent-shim pool <add|set|list|show|remove|use|pick>` matching
//! `src/pools.ts`, `src/poolSharedLogins.ts`, and `src/poolPickReport.ts`.

use std::collections::BTreeMap;
use std::path::Path;

use agent_shim_core::doctor::checks::{describe_shared_login_members, shared_login_members};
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
    POOL_SELECTOR_PREFIX, PoolChange, PoolPolicy, add_pool, change_pool, read_pools, remove_pool,
    require_pool,
};
use agent_shim_core::usage::pick::{Candidate, PoolReturnTarget, candidate_heading};
use agent_shim_core::usage::pool_pick::{
    PoolGraphError, RankPoolGraphInput, rank_pool_graph, read_sticky_pick,
};
use agent_shim_core::usage::store::read_account_metadata_strict;
use agent_shim_core::usage::windows::{AccountMetadata, PlanClass, format_usage_age_ms};
use serde_json::{Map, Value, json};

use crate::launcher::pool::{member_provider_resolver, parse_pool_definitions};
use crate::launcher::real_ports::{RealConfigFs, next_token, now_epoch_ms, resolve_home_dir};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, CliIo, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{is_time_zone, parse_utilisation_percent, parse_value};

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

fn utilisation(raw: &str) -> Result<u64, CliError> {
    parse_value(
        "--compact-at-utilisation <percent>",
        raw,
        parse_utilisation_percent,
    )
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

/// Warns, on standard error so `--json` output stays readable, for each set of the pool's direct members that hold one login. The change is not refused: the pool is valid, only redundant.
fn warn_shared_logins(paths: &LayoutPaths, pool_name: &str, pool: &Value, io: &mut CliIo) {
    let members = member_labels(pool);
    let accounts: BTreeMap<&str, AccountMetadata> = members
        .iter()
        .filter_map(|name| {
            let id = identity_id_of(&RealConfigFs, paths, name).ok().flatten()?;
            let account =
                read_account_metadata_strict(&RealConfigFs, Path::new(&paths.identities_dir), &id)
                    .ok()
                    .flatten()?;
            Some((name.as_str(), account))
        })
        .collect();
    for shared in shared_login_members(&members, |name| accounts.get(name)) {
        io.err_line(&format!(
            "agent-shim: warning: {}",
            describe_shared_login_members(pool_name, &shared)
        ));
    }
}

/// The settings a pool carries, as the note after its members in `pool list`.
fn policy_notes(pool: &Value) -> String {
    let on = |field: &str| pool.get(field) == Some(&Value::Bool(true));
    let mut notes = Vec::new();
    if let Some(preference) = pool.get("preference").and_then(Value::as_str) {
        notes.push(format!("preference: {preference}"));
    }
    if on("resumeOnLimit") {
        notes.push("resumes on limit".to_owned());
    }
    if on("compactBeforeLimit") {
        notes.push(pool.get("compactAtUtilisation").map_or_else(
            || "compacts before the limit".to_owned(),
            |share| format!("compacts at {share}%"),
        ));
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    }
}

/// A pool as `--json` prints it: its name, its members, then the settings it changes.
fn pool_view(name: &str, pool: &Value) -> Map<String, Value> {
    let mut view = Map::new();
    view.insert("name".to_owned(), Value::from(name));
    for field in [
        "identities",
        "preference",
        "resumeOnLimit",
        "compactBeforeLimit",
        "compactAtUtilisation",
    ] {
        if let Some(value) = pool
            .get(field)
            .filter(|value| **value != Value::Bool(false))
        {
            view.insert(field.to_owned(), value.clone());
        }
    }
    view
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    // Option values are refused while the command line is read, so before anything else is.
    let compact_at_utilisation = parsed
        .str_opt("compactAtUtilisation")
        .map(utilisation)
        .transpose()?;
    let members: Vec<String> = parsed
        .str_list("identity")
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    if members.is_empty() {
        return Err(CliError::Usage(
            "A pool needs at least one member: pass --identity <name> (repeatable).".to_owned(),
        ));
    }

    let preference = parsed.str_opt("preference").map(str::to_owned);
    let resume_on_limit = parsed.tri_bool("resumeOnLimit");
    let compact_before_limit = parsed.tri_bool("compactBeforeLimit");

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

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Created,
            kind: "pool",
            name: name.to_owned(),
            value: Some(created.clone()),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Created pool \"{name}\" with {}.",
                members.join(", ")
            ))
        },
    );
    warn_shared_logins(&ctx.paths, name, &created, &mut ctx.io);
    Ok(())
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let compact_at_utilisation = parsed
        .opt_str_or_negated("compactAtUtilisation")
        .map(|share| share.map(utilisation).transpose())
        .transpose()?;

    require_pool(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    if !parsed.has_any_explicit_except(&["json"]) {
        return Err(CliError::Usage(
            "Nothing to change: pass a member with --identity, or a setting such as --preference, --resume-on-limit, --compact-before-limit or --compact-at-utilisation (each with a --no- form)."
                .to_owned(),
        ));
    }

    let identity_names = parsed.str_list("identity").map(<[String]>::to_vec);
    if let Some(ref members) = identity_names {
        validate_member_selectors(ctx, members)?;
    }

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

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "pool",
            name: name.to_owned(),
            value: Some(updated.clone()),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Pool \"{name}\" now has {}.",
                member_labels(&updated).join(", ")
            ));
        },
    );
    warn_shared_logins(&ctx.paths, name, &updated, &mut ctx.io);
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
                let mut view = pool_view(name, def);
                view.insert(
                    "active".to_owned(),
                    Value::from(active_pool == Some(name.as_str())),
                );
                Value::Object(view)
            })
            .collect();
        print_json(&mut ctx.io, &Value::Array(items));
        return Ok(());
    }

    if pools.is_empty() {
        ctx.io.out_line(
            "No pools yet. Run `agent-shim pool add <name> --identity <name>...` to create one.",
        );
        return Ok(());
    }

    let mut listed: Vec<(&String, &Value)> = pools.iter().collect();
    listed.sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));
    for (name, def) in listed {
        let marker = if active_pool == Some(name.as_str()) {
            "* "
        } else {
            "  "
        };
        let members = member_labels(def);
        ctx.io.out_line(&format!(
            "{marker}{name}: {}{}",
            members.join(", "),
            policy_notes(def)
        ));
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
    if json_out {
        print_json(&mut ctx.io, &Value::Object(pool_view(name, &pool)));
        return Ok(());
    }

    ctx.io.out_line(&format!("Pool: {name}"));
    ctx.io
        .out_line(&format!("Members: {}", member_labels(&pool).join(", ")));
    if let Some(preference) = pool.get("preference").and_then(Value::as_str) {
        ctx.io.out_line(&format!("Preference: {preference}"));
    }
    if pool.get("resumeOnLimit") == Some(&Value::Bool(true)) {
        ctx.io.out_line("Resume on limit: yes");
    }
    if pool.get("compactBeforeLimit") == Some(&Value::Bool(true)) {
        let when = pool.get("compactAtUtilisation").map_or_else(
            || {
                "when compacting would cost more than the member's tightest quota window has left"
                    .to_owned()
            },
            |share| format!("at {share}% of a window"),
        );
        ctx.io.out_line(&format!("Compact before limit: {when}"));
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
        |io| io.out_line(&format!("Active selection is now pool \"{name}\".")),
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

    ctx.io.out_line(
        &match (&graph.ranking.pick, &graph.ranking.earliest_return) {
            (Some(pick), _) => format!(
                "Pool {name}: a launch from {cwd_str} would run as {}",
                pick.identity
            ),
            (None, None) => format!("Pool {name}: every member is refused right now"),
            (None, Some(back)) => format!(
                "Pool {name}: every member is refused right now; {} returns at {} (in {})",
                back.identity,
                iso_of(back.at_ms).unwrap_or_default(),
                format_usage_age_ms(back.at_ms - now_ms)
            ),
        },
    );
    for (index, candidate) in graph.ranking.candidates.iter().enumerate() {
        ctx.io.out_line(&format!(
            "  {}. {} {}",
            index + 1,
            candidate.identity,
            candidate_heading(candidate)
        ));
        ctx.io
            .out_line(&format!("     {}", candidate.reasons.join("; ")));
    }
    for gone in &missing_names {
        ctx.io
            .out_line(&format!("  (skipped: {gone} is not an identity)"));
    }
    if let Some(problem) = &sticky_problem {
        ctx.io.out_line(&format!(
            "Note: {problem}; the last-pick record was ignored."
        ));
    }
    Ok(())
}
