//! CLI handlers for `agent-shim model <explain|match|add|set|remove|tier|price|same|distinct|unassert|family|list>`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::doctor::checks::expand_members;
use agent_shim_core::families::{
    FAMILY_PREFIX, Family, build_families, expand_family_members, family_capabilities, family_mode,
    family_named, family_of_ref,
};
use agent_shim_core::models::{IdentityAssertions, is_bare_claude_name, relate_models};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::sanitise::is_js_space;
use agent_shim_core::selection::{
    Candidate, CandidateFacts, Capabilities, Evaluated, Mode, Observation, ObservedRecord,
    WindowFacts, candidate_of, observation_of, select_member,
};
use agent_shim_core::selectors::{
    Expansion, Parsed as SelectorParsed, expand_selector_name, parse_selector_name,
};
use agent_shim_core::stores::identities::identity_id_of;
use agent_shim_core::stores::models::{
    add_distinct_pair, add_same_group, read_models, remove_assertions_naming, set_family,
    set_model_prices, set_tier_model, set_virtual_model,
};
use agent_shim_core::stores::route_overrides::{
    OverrideScopeIds, override_matches, read_canonical_route_overrides, route_overrides_fault,
};
use agent_shim_core::usage::store::{read_recent_usage_records, read_usage_snapshot};
use agent_shim_core::usage::windows::{RequestOutcome, UsageSnapshot, quota_facts_of};
use agent_shim_door::state::RealDoorFs;
use serde_json::{Map, Value, json};

use crate::launcher::provider::{offer_unread, offered_models};
use crate::launcher::real_ports::{RealConfigFs, next_token, now_epoch_ms, resolve_home_dir};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::is_time_zone;
use super::route::{live_target_ports, load_models, offered_here};

const CLAUDE_TIERS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];
const SELECTION_MODES: [&str; 8] = [
    "ordered",
    "most-allowance",
    "soonest-reset",
    "spread",
    "adaptive",
    "lowest-latency",
    "highest-success",
    "cheapest",
];
const OWN_LOGIN_TEXT: &str = " on the Anthropic route of the session's own login";
const TARGET_OBSERVATION_LOOKBACK: usize = 500;
const OBSERVATION_WINDOW: usize = 20;

/// Executes `agent-shim model <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on usage, validation, missing virtual model, or store errors.
pub fn handle_model(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "explain" => cmd_explain(parsed, ctx),
        "match" => cmd_match(parsed, ctx),
        "add" => cmd_add(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        "tier" => cmd_tier(parsed, ctx),
        "price" => cmd_price(parsed, ctx),
        "same" => cmd_same(parsed, ctx),
        "distinct" => cmd_distinct(parsed, ctx),
        "unassert" => cmd_unassert(parsed, ctx),
        "family" => cmd_family(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown model subcommand \"{verb}\"."
        ))),
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn as_mode(value: &str) -> Result<(&'static str, Mode), CliError> {
    for &known in &SELECTION_MODES {
        if known == value
            && let Some(mode) = Mode::named(known)
        {
            return Ok((known, mode));
        }
    }
    Err(CliError::Usage(format!(
        "Unknown mode \"{value}\". Known modes: {}.",
        SELECTION_MODES.join(", ")
    )))
}

fn as_tier(value: &str) -> Result<&'static str, CliError> {
    for &known in &CLAUDE_TIERS {
        if known == value {
            return Ok(known);
        }
    }
    Err(CliError::Usage(format!(
        "Unknown tier \"{value}\". Known tiers: {}.",
        CLAUDE_TIERS.join(", ")
    )))
}

/// `Number(value)` as JavaScript reads a number from text: surrounding white space is ignored, an empty string is zero, and the prefixes `0x`, `0o` and `0b` read whole numbers. `None` where JavaScript gives `NaN`.
fn js_number(value: &str) -> Option<f64> {
    let trimmed = value.trim_matches(is_js_space);
    if trimmed.is_empty() {
        return Some(0.0);
    }
    let lower = trimmed.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            #[allow(clippy::cast_precision_loss)]
            return u64::from_str_radix(digits, radix).ok().map(|n| n as f64);
        }
    }
    let unsigned = lower.trim_start_matches(['+', '-']);
    let word = unsigned.chars().next().is_some_and(char::is_alphabetic);
    if word && unsigned != "infinity" {
        return None;
    }
    if unsigned == "infinity" {
        return Some(if lower.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    lower.parse::<f64>().ok()
}

fn as_price(value: &str) -> Result<f64, CliError> {
    match js_number(value) {
        Some(parsed) if parsed.is_finite() && parsed > 0.0 => Ok(parsed),
        _ => Err(CliError::Usage(format!(
            "\"{value}\" is not a price: pass a positive number of US dollars."
        ))),
    }
}

fn as_positive_integer(value: &str) -> Result<u64, CliError> {
    match js_number(value) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(parsed) if parsed.is_finite() && parsed.fract() == 0.0 && parsed > 0.0 => {
            Ok(parsed as u64)
        }
        _ => Err(CliError::Usage(format!(
            "\"{value}\" is not a token count: pass a positive whole number."
        ))),
    }
}

fn assertions_from_models(models: Option<&Value>) -> IdentityAssertions {
    IdentityAssertions {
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
    }
}

fn families_from_models(refs: &[String], models: Option<&Value>) -> Vec<Family> {
    let assertions = assertions_from_models(models);
    let fam_settings: Vec<(String, Value)> = models
        .and_then(|m| m.get("families"))
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    build_families(refs, &assertions, &fam_settings)
}

fn session_identity_id_of(
    ctx: &CliContext<'_>,
    identity: Option<&str>,
) -> Result<Option<String>, CliError> {
    let Some(name) = identity else {
        return Ok(None);
    };
    let id = identity_id_of(&RealConfigFs, &ctx.paths, name)?
        .ok_or_else(|| CliError::Usage(format!("No identity named \"{name}\".")))?;
    Ok(Some(id))
}

fn explain_override(
    ctx: &CliContext<'_>,
    name: &str,
    identity: Option<&str>,
    session: Option<&str>,
    provider: Option<&str>,
) -> Result<Value, CliError> {
    let overrides = match read_canonical_route_overrides(&RealConfigFs, &ctx.paths) {
        Ok(tbl) => tbl,
        Err(err) => {
            return Ok(json!({
                "name": name,
                "fault": route_overrides_fault(&err),
            }));
        }
    };
    let ids = OverrideScopeIds {
        session_id: session,
        identity,
        provider,
    };
    let matches = override_matches(&overrides, &ids, name);
    let Some(winner) = matches.first() else {
        return Ok(json!({ "name": name }));
    };

    let models = load_models(ctx);
    let ports = live_target_ports(
        offered_here(ctx)?,
        ctx,
        provider.map(str::to_owned),
        models.as_ref(),
    );
    let sess_id = session_identity_id_of(ctx, identity)?;
    let expanded = expand_selector_name(&winner.target, &ports, sess_id.as_deref());

    let match_kind = if winner.exact { "exact" } else { "class" };

    let mut ov_obj = Map::new();
    ov_obj.insert(
        "scope".to_owned(),
        Value::String(winner.scope.scope_label()),
    );
    ov_obj.insert("target".to_owned(), Value::String(winner.target.clone()));
    ov_obj.insert("match".to_owned(), Value::String(match_kind.to_owned()));
    match expanded {
        Expansion::NotSelector => {}
        Expansion::Refusal(r) => {
            ov_obj.insert("refusal".to_owned(), Value::String(r));
        }
        Expansion::Expanded {
            name: routed_as,
            on_anthropic,
            ..
        } => {
            ov_obj.insert("routedAs".to_owned(), Value::String(routed_as));
            if on_anthropic {
                ov_obj.insert("ownLogin".to_owned(), Value::Bool(true));
            }
        }
    }

    let outranks: Vec<Value> = matches[1..]
        .iter()
        .map(|other| {
            json!({
                "scope": other.scope.scope_label(),
                "target": other.target,
            })
        })
        .collect();

    Ok(json!({
        "name": name,
        "override": Value::Object(ov_obj),
        "outranks": Value::Array(outranks),
    }))
}

fn describe_override_lines(explained: &Value) -> Vec<String> {
    let name = explained.get("name").and_then(Value::as_str).unwrap_or("");
    let Some(ov) = explained.get("override").and_then(Value::as_object) else {
        return match explained.get("fault").and_then(Value::as_str) {
            Some(fault) => vec![format!(
                "{fault}: the front door refuses the main loop's requests for Claude names until it is fixed (agent-shim doctor)."
            )],
            None => vec![format!(
                "No route override applies to {name} in these scopes."
            )],
        };
    };
    let target = ov.get("target").and_then(Value::as_str).unwrap_or("");
    let scope = ov.get("scope").and_then(Value::as_str).unwrap_or("");
    let match_word = if ov.get("match").and_then(Value::as_str) == Some("exact") {
        "name"
    } else {
        "class"
    };
    let routed = if let Some(ra) = ov.get("routedAs").and_then(Value::as_str) {
        let own = if ov.get("ownLogin").and_then(Value::as_bool) == Some(true) {
            OWN_LOGIN_TEXT
        } else {
            ""
        };
        format!(", routed as {ra}{own}")
    } else if let Some(refusal) = ov.get("refusal").and_then(Value::as_str) {
        format!(", which is refused: {refusal}")
    } else {
        String::new()
    };

    let mut lines = vec![format!(
        "{name} is routed to {target} by the {scope} override of its {match_word}{routed}"
    )];
    if let Some(arr) = explained.get("outranks").and_then(Value::as_array) {
        for other in arr {
            let os = other.get("scope").and_then(Value::as_str).unwrap_or("");
            let ot = other.get("target").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  outranks {os} -> {ot}"));
        }
    }
    lines
}

fn describe_unrouted_members(members: &[String], families: &[Family]) -> Vec<String> {
    let mut out = Vec::new();
    for member in members {
        if let Some(rest) = member.strip_prefix("acct:") {
            let identity = rest.split('/').next().unwrap_or("");
            out.push(format!(
                "{member} is served by relaunching the session under identity \"{identity}\", so no quota signal ranks it"
            ));
        } else if member.starts_with(FAMILY_PREFIX) && family_named(families, member).is_none() {
            out.push(format!(
                "no target the providers offer belongs to {member}, so it has nothing to choose among"
            ));
        }
    }
    out
}

fn provider_quota_facts(
    paths: &LayoutPaths,
    now_ms: f64,
) -> BTreeMap<String, Vec<(String, WindowFacts)>> {
    let mut newest: BTreeMap<String, UsageSnapshot> = BTreeMap::new();
    let snap_dir = Path::new(&paths.usage_snapshots_dir);
    let Ok(entries) = std::fs::read_dir(snap_dir) else {
        return BTreeMap::new();
    };
    // Directory order, as Node lists it: by name, so of two snapshots as new as each other the first by name is the one used.
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for fname in names {
        let Some(identity) = fname.strip_suffix(".json") else {
            continue;
        };
        let Ok(Some(snap)) = read_usage_snapshot(&RealConfigFs, snap_dir, identity) else {
            continue;
        };
        for provider in snap.providers.keys() {
            let replace = newest
                .get(provider)
                .is_none_or(|known| snap.updated_at > known.updated_at);
            if replace {
                newest.insert(provider.clone(), snap.clone());
            }
        }
    }

    let mut out = BTreeMap::new();
    for (provider, snap) in newest {
        let unified = snap
            .providers
            .get(&provider)
            .and_then(|s| s.rate_limit.as_ref())
            .and_then(|rl| rl.unified.as_ref());
        let facts = quota_facts_of(unified, now_ms);
        let mut windows = Vec::new();
        if let Some(w) = facts.five_hour {
            windows.push((
                "fiveHour".to_owned(),
                WindowFacts {
                    remaining: w.remaining,
                    hours_until_reset: w.hours_until_reset,
                },
            ));
        }
        if let Some(w) = facts.seven_day {
            windows.push((
                "sevenDay".to_owned(),
                WindowFacts {
                    remaining: w.remaining,
                    hours_until_reset: w.hours_until_reset,
                },
            ));
        }
        if let Some(w) = facts.extra_usage {
            windows.push((
                "extraUsage".to_owned(),
                WindowFacts {
                    remaining: w.remaining,
                    hours_until_reset: w.hours_until_reset,
                },
            ));
        }
        out.insert(provider, windows);
    }
    out
}

fn target_observations(paths: &LayoutPaths) -> BTreeMap<String, Observation> {
    let records = read_recent_usage_records(
        &RealConfigFs,
        Path::new(&paths.usage_log_dir),
        TARGET_OBSERVATION_LOOKBACK,
    );
    let mut grouped: BTreeMap<String, Vec<ObservedRecord>> = BTreeMap::new();
    for rec in records {
        let Some(model) = rec.model.as_deref() else {
            continue;
        };
        let target = format!("{}/{model}", rec.provider);
        #[allow(clippy::cast_precision_loss)]
        let latency_ms = rec.latency_ms as f64;
        let tokens = rec.usage.as_ref().map(|u| {
            #[allow(clippy::cast_precision_loss)]
            (
                u.input_tokens.unwrap_or(0) as f64,
                u.output_tokens.unwrap_or(0) as f64,
                u.cache_read_input_tokens.unwrap_or(0) as f64,
            )
        });
        let row = ObservedRecord {
            completed: rec.outcome == RequestOutcome::Completed,
            latency_ms,
            tokens,
        };
        let list = grouped.entry(target).or_default();
        if list.len() >= OBSERVATION_WINDOW {
            list.remove(0);
        }
        list.push(row);
    }
    grouped
        .into_iter()
        .map(|(target, rows)| (target, observation_of(&rows)))
        .collect()
}

fn price_of(models: Option<&Value>, target: &str) -> Option<(f64, f64)> {
    let obj = models?.get("prices")?.get(target)?.as_object()?;
    let input = obj.get("input")?.as_f64()?;
    let output = obj.get("output")?.as_f64()?;
    Some((input, output))
}

fn explain_virtual_model(ctx: &CliContext<'_>, name: &str) -> Result<Value, CliError> {
    let models = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let virt_entry = models
        .as_ref()
        .and_then(|m| m.get("virtual"))
        .and_then(|v| v.get(name));
    let families = families_from_models(&offered_here(ctx)?, models.as_ref());
    let is_family = name.starts_with(FAMILY_PREFIX);
    if virt_entry.is_none() && !is_family {
        return Err(CliError::Usage(format!(
            "No virtual model named \"{name}\". explain takes a virtual model, a family (family:<key>) or a selector (auto/<selector>[/<class>])."
        )));
    }

    let mode_name = virt_entry
        .and_then(|v| v.get("mode"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let empty_obj = json!({});
            let settings = family_named(&families, name).map_or(&empty_obj, |f| &f.settings);
            family_mode(settings)
        });
    let (_, mode_enum) = as_mode(&mode_name)?;

    let members = if is_family {
        vec![name.to_owned()]
    } else {
        expand_members(name, models.as_ref()).map_err(CliError::Usage)?
    };
    let quota_map = provider_quota_facts(&ctx.paths, now_epoch_ms());
    let obs_map = target_observations(&ctx.paths);

    let expanded_targets: Vec<String> = expand_family_members(&members, &families)
        .into_iter()
        .filter(|m| !m.starts_with("acct:"))
        .collect();

    let empty_obj = json!({});
    let mut evaluated: Vec<Evaluated> = Vec::with_capacity(expanded_targets.len());
    let mut candidates: Vec<String> = Vec::with_capacity(expanded_targets.len());
    for (order, target_ref) in expanded_targets.iter().enumerate() {
        candidates.push(target_ref.clone());
        let provider = target_ref.split('/').next().unwrap_or("");
        let facts = CandidateFacts {
            quota: quota_map.get(provider).cloned().unwrap_or_default(),
            observation: obs_map.get(target_ref).copied(),
            price: price_of(models.as_ref(), target_ref),
        };
        #[allow(clippy::cast_precision_loss)]
        let cand: Candidate = candidate_of(target_ref, order as f64, &facts, false);
        let fam_settings = family_of_ref(&families, target_ref).map_or(&empty_obj, |f| &f.settings);
        let (vision, tools, thinking) = family_capabilities(fam_settings);
        evaluated.push(Evaluated {
            candidate: cand,
            capabilities: Capabilities {
                vision,
                tools,
                thinking,
            },
        });
    }

    let selection = select_member(mode_enum, &evaluated, None, None);
    let unrouted = describe_unrouted_members(&members, &families);
    let reasons: Vec<String> = if evaluated.is_empty() {
        unrouted
    } else {
        selection.reasons.into_iter().chain(unrouted).collect()
    };

    let mut obj = Map::new();
    obj.insert("name".to_owned(), Value::String(name.to_owned()));
    obj.insert("mode".to_owned(), Value::String(mode_name));
    if let Some(chosen) = selection.reference {
        obj.insert("chooses".to_owned(), Value::String(chosen));
    }
    obj.insert(
        "candidates".to_owned(),
        Value::Array(candidates.into_iter().map(Value::String).collect()),
    );
    obj.insert(
        "reasons".to_owned(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    Ok(Value::Object(obj))
}

fn cmd_explain(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let identity = parsed.str_opt("identity");
    let session = parsed.str_opt("session");
    let provider = parsed.str_opt("provider");

    if is_bare_claude_name(name) {
        let explained = explain_override(ctx, name, identity, session, provider)?;
        if json_out {
            print_json(&mut ctx.io, &explained);
            return Ok(());
        }
        for line in describe_override_lines(&explained) {
            ctx.io.out_line(&line);
        }
        return Ok(());
    }

    if !matches!(parse_selector_name(name), SelectorParsed::NotSelector) {
        let models = load_models(ctx);
        let ports = live_target_ports(
            offered_here(ctx)?,
            ctx,
            provider.map(str::to_owned),
            models.as_ref(),
        );
        let sess_id = session_identity_id_of(ctx, identity)?;
        let expansion = expand_selector_name(name, &ports, sess_id.as_deref());
        let explained = match expansion {
            Expansion::NotSelector => {
                return Err(CliError::Usage(format!("\"{name}\" is not a selector.")));
            }
            Expansion::Refusal(r) => json!({ "name": name, "refusal": r }),
            Expansion::Expanded {
                name: routed_as,
                kind,
                on_anthropic,
                ..
            } => {
                let mut obj = Map::new();
                obj.insert("name".to_owned(), Value::String(name.to_owned()));
                obj.insert("kind".to_owned(), Value::String(kind.to_owned()));
                obj.insert("routedAs".to_owned(), Value::String(routed_as));
                if on_anthropic {
                    obj.insert("ownLogin".to_owned(), Value::Bool(true));
                }
                Value::Object(obj)
            }
        };
        if json_out {
            print_json(&mut ctx.io, &explained);
            return Ok(());
        }
        if let Some(refusal) = explained.get("refusal").and_then(Value::as_str) {
            ctx.io.out_line(&format!("{name} is refused: {refusal}"));
        } else {
            let kind = explained.get("kind").and_then(Value::as_str).unwrap_or("");
            let routed_as = explained
                .get("routedAs")
                .and_then(Value::as_str)
                .unwrap_or("");
            let own = if explained.get("ownLogin").and_then(Value::as_bool) == Some(true) {
                OWN_LOGIN_TEXT
            } else {
                ""
            };
            ctx.io.out_line(&format!(
                "{name} selects the {kind} and is routed as {routed_as}{own}"
            ));
        }
        return Ok(());
    }

    let explained = explain_virtual_model(ctx, name)?;
    if json_out {
        print_json(&mut ctx.io, &explained);
        return Ok(());
    }
    let mode = explained.get("mode").and_then(Value::as_str).unwrap_or("");
    let cands_empty = explained
        .get("candidates")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let chooses = explained
        .get("chooses")
        .and_then(Value::as_str)
        .unwrap_or(if cands_empty {
            "nothing by quota"
        } else {
            "nothing"
        });
    ctx.io
        .out_line(&format!("{name} ({mode}) chooses {chooses}:"));
    if let Some(reasons) = explained.get("reasons").and_then(Value::as_array) {
        for r in reasons {
            if let Some(line) = r.as_str() {
                ctx.io.out_line(&format!("  {line}"));
            }
        }
    }
    Ok(())
}

fn cmd_match(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let home = resolve_home_dir(&ctx.env);
    let models_list = offered_models(Arc::new(RealDoorFs), &ctx.paths, &ctx.env, &home)
        .map_err(|fault| CliError::Failure(offer_unread(&fault)))?;
    let config = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?;

    let refs: Vec<String> = models_list
        .iter()
        .map(|(p, m)| format!("{p}/{m}"))
        .collect();
    let mut by_ref: BTreeMap<String, (String, String)> = BTreeMap::new();
    for pair in &models_list {
        by_ref.insert(format!("{}/{}", pair.0, pair.1), pair.clone());
    }
    let assertions = assertions_from_models(config.as_ref());
    let fam_settings: Vec<(String, Value)> = config
        .as_ref()
        .and_then(|m| m.get("families"))
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let families = build_families(&refs, &assertions, &fam_settings);

    let mut family_of: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, fam) in families.iter().enumerate() {
        for r in &fam.refs {
            family_of.insert(r.as_str(), idx);
        }
    }

    let mut same: Vec<Vec<(String, String)>> = Vec::new();
    for fam in &families {
        let group: Vec<(String, String)> = fam
            .refs
            .iter()
            .filter_map(|r| by_ref.get(r).cloned())
            .collect();
        let providers: BTreeSet<&str> = group.iter().map(|(p, _)| p.as_str()).collect();
        if providers.len() > 1 {
            same.push(group);
        }
    }

    let mut similar: Vec<((String, String), (String, String))> = Vec::new();
    for outer in 0..models_list.len() {
        for inner in (outer + 1)..models_list.len() {
            let left = &models_list[outer];
            let right = &models_list[inner];
            if left.0 == right.0 {
                continue;
            }
            let lref = format!("{}/{}", left.0, left.1);
            let rref = format!("{}/{}", right.0, right.1);
            let asserted = assertions
                .distinct
                .iter()
                .any(|(a, b)| (a == &lref && b == &rref) || (a == &rref && b == &lref));
            if !asserted
                && family_of.get(lref.as_str()) != family_of.get(rref.as_str())
                && relate_models(&left.1, &right.1).word() == "similar"
            {
                similar.push((left.clone(), right.clone()));
            }
        }
    }

    if json_out {
        let to_obj = |(p, m): &(String, String)| json!({ "provider": p, "model": m });
        let models_json: Vec<Value> = models_list.iter().map(to_obj).collect();
        let same_json: Vec<Value> = same
            .iter()
            .map(|g| Value::Array(g.iter().map(to_obj).collect()))
            .collect();
        let sim_json: Vec<Value> = similar
            .iter()
            .map(|(l, r)| Value::Array(vec![to_obj(l), to_obj(r)]))
            .collect();
        print_json(
            &mut ctx.io,
            &json!({
                "models": models_json,
                "same": same_json,
                "similar": sim_json,
            }),
        );
        return Ok(());
    }

    ctx.io.out_line(&format!(
        "Models of {} across the defined providers:",
        models_list.len()
    ));
    if same.is_empty() && similar.is_empty() {
        ctx.io
            .out_line("  no two names are the same model, and none look alike");
        return Ok(());
    }
    for group in &same {
        let line: Vec<String> = group.iter().map(|(p, m)| format!("{p}/{m}")).collect();
        ctx.io.out_line(&format!("  same: {}", line.join(" = ")));
    }
    for (left, right) in &similar {
        ctx.io.out_line(&format!(
            "  similar: {}/{} ~ {}/{}",
            left.0, left.1, right.0, right.1
        ));
    }
    Ok(())
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let raw_mode = parsed
        .str_opt("mode")
        .ok_or_else(|| CliError::Usage("Missing required option --mode.".to_owned()))?;
    let (mode, _) = as_mode(raw_mode)?;
    let members = parsed.str_list("member").unwrap_or(&[]);
    if members.is_empty() {
        return Err(CliError::Usage(
            "A virtual model needs at least one member: pass --member <ref> (repeatable)."
                .to_owned(),
        ));
    }
    let def = json!({
        "mode": mode,
        "members": members,
    });
    set_virtual_model(
        &RealConfigFs,
        &ctx.paths,
        name,
        Some(&def),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io.out_line(&format!(
        "Defined virtual model \"{name}\" ({mode}): {}",
        members.join(", ")
    ));
    Ok(())
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let raw_mode = parsed.str_opt("mode");
    let parsed_mode = raw_mode.map(as_mode).transpose()?;
    let models = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let existing = models
        .as_ref()
        .and_then(|m| m.get("virtual"))
        .and_then(|v| v.get(name))
        .ok_or_else(|| CliError::Failure(format!("No virtual model named \"{name}\".")))?;

    let added_members = parsed.str_list("member");
    if raw_mode.is_none() && added_members.is_none() {
        return Err(CliError::Usage(
            "Nothing to change: pass --mode or --member.".to_owned(),
        ));
    }

    let next_mode = match parsed_mode {
        Some((mode, _)) => mode.to_owned(),
        None => existing
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("ordered")
            .to_owned(),
    };
    let existing_members: Vec<String> = existing
        .get("members")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let next_members = match added_members {
        None => existing_members,
        Some(added) => {
            let mut merged = Vec::with_capacity(existing_members.len() + added.len());
            let mut seen = BTreeSet::new();
            for item in existing_members.into_iter().chain(added.iter().cloned()) {
                if seen.insert(item.clone()) {
                    merged.push(item);
                }
            }
            merged
        }
    };

    let def = json!({
        "mode": next_mode,
        "members": next_members,
    });
    set_virtual_model(
        &RealConfigFs,
        &ctx.paths,
        name,
        Some(&def),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io.out_line(&format!(
        "Updated virtual model \"{name}\" ({next_mode}): {}",
        next_members.join(", ")
    ));
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let yes = parsed.flag("yes");
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    confirm_removal(ctx, yes, &format!("virtual model \"{name}\""))?;
    let models = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let exists = models
        .as_ref()
        .and_then(|m| m.get("virtual"))
        .and_then(|v| v.get(name))
        .is_some();
    if !exists {
        return Err(CliError::Failure(format!(
            "No virtual model named \"{name}\"."
        )));
    }
    set_virtual_model(
        &RealConfigFs,
        &ctx.paths,
        name,
        None,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "model",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| {
            io.out_line(&format!("Removed virtual model \"{name}\"."));
        },
    );
    Ok(())
}

fn cmd_tier(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let raw_tier = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <tier>.".to_owned()))?;
    let which = as_tier(raw_tier)?;
    if parsed.flag("clear") {
        set_tier_model(
            &RealConfigFs,
            &ctx.paths,
            which,
            None,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        ctx.io.out_line(&format!(
            "Tier {which} reset to its per-provider behaviour."
        ));
        return Ok(());
    }
    let target = parsed.str_opt("ref").ok_or_else(|| {
        CliError::Usage("Pass --ref <ref>, or --clear to reset the tier.".to_owned())
    })?;
    set_tier_model(
        &RealConfigFs,
        &ctx.paths,
        which,
        Some(target),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io
        .out_line(&format!("Tier {which} points at {target}."));
    Ok(())
}

fn cmd_price(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let target = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <ref>.".to_owned()))?;
    let input = parsed.str_opt("input").map(as_price).transpose()?;
    let output = parsed.str_opt("output").map(as_price).transpose()?;
    if parsed.flag("clear") {
        set_model_prices(
            &RealConfigFs,
            &ctx.paths,
            target,
            None,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        ctx.io.out_line(&format!("Removed prices for {target}."));
        return Ok(());
    }
    let (Some(input), Some(output)) = (input, output) else {
        return Err(CliError::Usage(
            "Pass both --input and --output, or --clear to remove the ref's prices.".to_owned(),
        ));
    };
    let prices = json!({ "input": input, "output": output });
    set_model_prices(
        &RealConfigFs,
        &ctx.paths,
        target,
        Some(&prices),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io.out_line(&format!(
        "Prices for {target}: {input} in, {output} out per million tokens."
    ));
    Ok(())
}

fn cmd_same(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    if parsed.args.len() < 2 {
        return Err(CliError::Usage(
            "Missing required arguments <ref> <ref...>.".to_owned(),
        ));
    }
    add_same_group(
        &RealConfigFs,
        &ctx.paths,
        &parsed.args,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io
        .out_line(&format!("Asserted one model: {}", parsed.args.join(" = ")));
    Ok(())
}

fn cmd_distinct(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let left = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <left>.".to_owned()))?;
    let right = parsed
        .args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <right>.".to_owned()))?;
    add_distinct_pair(
        &RealConfigFs,
        &ctx.paths,
        left,
        right,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io
        .out_line(&format!("Asserted two models: {left} / {right}"));
    Ok(())
}

fn cmd_unassert(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let target = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <ref>.".to_owned()))?;
    let removed = remove_assertions_naming(
        &RealConfigFs,
        &ctx.paths,
        target,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    let line = if removed == 0 {
        format!("No assertion names {target}.")
    } else {
        let suffix = if removed == 1 { "" } else { "s" };
        format!("Removed {removed} assertion{suffix} naming {target}.")
    };
    ctx.io.out_line(&line);
    Ok(())
}

fn cmd_family(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let key = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <key>.".to_owned()))?;
    let parsed_mode = parsed.str_opt("mode").map(as_mode).transpose()?;
    let parsed_context = parsed
        .str_opt("context")
        .map(as_positive_integer)
        .transpose()?;
    if parsed.flag("clear") {
        set_family(
            &RealConfigFs,
            &ctx.paths,
            key,
            None,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        ctx.io
            .out_line(&format!("Removed the settings of family {key}."));
        return Ok(());
    }

    let existing = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?
        .and_then(|m| m.get("families").and_then(|f| f.get(key)).cloned())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut settings = existing;

    if let Some((mode_str, _)) = parsed_mode {
        settings.insert("mode".to_owned(), Value::String(mode_str.to_owned()));
    }
    if let Some(added_names) = parsed.str_list("name") {
        let mut combined: Vec<String> = settings
            .get("names")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut seen: BTreeSet<String> = combined.iter().cloned().collect();
        for name in added_names {
            if seen.insert(name.clone()) {
                combined.push(name.clone());
            }
        }
        settings.insert(
            "names".to_owned(),
            Value::Array(combined.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(count) = parsed_context {
        settings.insert("context".to_owned(), json!(count));
    }
    if let Some(v) = parsed.tri_bool("vision") {
        settings.insert("vision".to_owned(), Value::Bool(v));
    }
    if let Some(t) = parsed.tri_bool("tools") {
        settings.insert("tools".to_owned(), Value::Bool(t));
    }
    if let Some(th) = parsed.tri_bool("thinking") {
        settings.insert("thinking".to_owned(), Value::Bool(th));
    }

    if settings.is_empty() {
        return Err(CliError::Usage(
            "Nothing to set: pass --mode, --name, --context, a capability flag, or --clear."
                .to_owned(),
        ));
    }
    let val = Value::Object(settings);
    set_family(
        &RealConfigFs,
        &ctx.paths,
        key,
        Some(&val),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    ctx.io.out_line(&format!("Family {key}: {val}"));
    Ok(())
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let found = read_models(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    if json_out {
        print_json(&mut ctx.io, found.as_ref().unwrap_or(&Value::Null));
        return Ok(());
    }
    let Some(ref models) = found else {
        ctx.io.out_line("No models block is configured.");
        return Ok(());
    };
    if let Some(virt) = models.get("virtual").and_then(Value::as_object) {
        for (name, def) in virt {
            let mode = def.get("mode").and_then(Value::as_str).unwrap_or("");
            let members: Vec<&str> = def
                .get("members")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            ctx.io
                .out_line(&format!("{name} ({mode}): {}", members.join(", ")));
        }
    }
    if let Some(tiers) = models.get("tiers").and_then(Value::as_object) {
        for (tier, r) in tiers {
            let ref_str = r.as_str().unwrap_or("");
            ctx.io.out_line(&format!("tier {tier} -> {ref_str}"));
        }
    }
    if let Some(hide) = models.get("hide").and_then(Value::as_array) {
        let items: Vec<&str> = hide.iter().filter_map(Value::as_str).collect();
        ctx.io.out_line(&format!("hidden: {}", items.join(", ")));
    }
    if let Some(show) = models.get("show").and_then(Value::as_array) {
        let items: Vec<&str> = show.iter().filter_map(Value::as_str).collect();
        ctx.io
            .out_line(&format!("visible only: {}", items.join(", ")));
    }
    if let Some(same) = models.get("same").and_then(Value::as_array) {
        for group in same {
            let items: Vec<&str> = group
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            ctx.io.out_line(&format!("same: {}", items.join(" = ")));
        }
    }
    if let Some(distinct) = models.get("distinct").and_then(Value::as_array) {
        for pair in distinct {
            let items: Vec<&str> = pair
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            ctx.io.out_line(&format!("distinct: {}", items.join(" / ")));
        }
    }
    if let Some(families) = models.get("families").and_then(Value::as_object) {
        for (key, settings) in families {
            ctx.io.out_line(&format!("family {key}: {settings}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_read_as_javascript_reads_it() {
        assert_eq!(js_number(" 5 "), Some(5.0));
        assert_eq!(js_number(""), Some(0.0));
        assert_eq!(js_number("1e3"), Some(1000.0));
        assert_eq!(js_number("0x10"), Some(16.0));
        assert_eq!(js_number("-Infinity"), Some(f64::NEG_INFINITY));
        assert_eq!(js_number("inf"), None);
        assert_eq!(js_number("nan"), None);
        assert_eq!(js_number("1_0"), None);
        assert_eq!(js_number("abc"), None);
    }

    #[test]
    fn a_price_and_a_token_count_are_refused_as_the_typescript_refuses_them() {
        assert_eq!(as_price("1e1").ok(), Some(10.0));
        assert_eq!(as_positive_integer("0x10").ok(), Some(16));
        for refused in ["0", "-1", "x", "Infinity"] {
            assert!(as_price(refused).is_err(), "{refused}");
        }
        for refused in ["0", "1.5", "x", "Infinity"] {
            assert!(as_positive_integer(refused).is_err(), "{refused}");
        }
        assert_eq!(
            as_positive_integer("1.5").unwrap_err().to_string(),
            "\"1.5\" is not a token count: pass a positive whole number."
        );
    }
}
