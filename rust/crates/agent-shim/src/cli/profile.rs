//! CLI handlers for `agent-shim profile <add|set|list|show|remove|use>` matching `src/configProfiles.ts`.

use agent_shim_core::config_parse::parse_config_profile;
use agent_shim_core::launcher_core::flags::checked_proxy_bypass;
use agent_shim_core::stores::profiles::{
    ProfileChange, StatuslineChange, add_profile, apply_profile_change, list_profiles,
    parse_statusline_assignment, remove_profile, require_new_profile_name, require_profile_exists,
    set_profile_metadata,
};
use agent_shim_core::stores::{patch_global_config, read_global_config};
use serde_json::{Map, Value, json};

use crate::launcher::real_ports::{RealConfigFs, next_token};
use crate::launcher::wizards::{ProfileWizardMode, run_profile_wizard};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{collect_bool_pairs, is_time_zone, parse_duration_literal};

/// Executes `agent-shim profile <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on usage, validation, prompting, or storage errors.
pub fn handle_profile(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "add" => cmd_add(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        "show" => cmd_show(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        "use" => cmd_use(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown profile subcommand \"{verb}\"."
        ))),
    }
}

fn json_flag(parsed: &Parsed) -> bool {
    parsed.flag("json")
}

fn pid() -> u32 {
    std::process::id()
}

fn read_default_profile(ctx: &CliContext<'_>) -> Option<String> {
    read_global_config(&RealConfigFs, &ctx.paths, &is_time_zone)
        .ok()
        .flatten()
        .and_then(|o| {
            o.value
                .get("defaultConfigProfile")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = json_flag(parsed);
    let name_arg = parsed.args.first().map(String::as_str);
    let extends: Vec<String> = parsed
        .str_list("extends")
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    let description = parsed.str_opt("description").map(str::to_owned);

    let name = match name_arg {
        None => {
            if !extends.is_empty() || description.is_some() {
                return Err(CliError::MissingInput {
                    option: "<name>".to_owned(),
                    what: "Configuration profile name".to_owned(),
                });
            }
            if !ctx.is_interactive {
                return Err(CliError::MissingInput {
                    option: "<name>".to_owned(),
                    what: "Configuration profile name".to_owned(),
                });
            }
            let res = run_profile_wizard(
                ctx.prompts,
                &RealConfigFs,
                &ctx.paths,
                ProfileWizardMode::PromptNew {
                    default_new_name: None,
                },
            )?
            .ok_or(CliError::PromptCancelled)?;
            let created = require_profile_exists(&RealConfigFs, &ctx.paths, &res.name)?;
            report_mutation(
                &mut ctx.io,
                json,
                &MutationReport {
                    action: MutationAction::Created,
                    kind: "profile",
                    name: res.name.clone(),
                    value: Some(created),
                    removed: None,
                },
                |io| io.out_line(&format!("Created configuration profile \"{}\".", res.name)),
            );
            return Ok(());
        }
        Some(n) => n.to_owned(),
    };

    require_new_profile_name(&name)?;
    if !extends.is_empty() || description.is_some() {
        let mut draft = Map::new();
        if !extends.is_empty() {
            draft.insert(
                "extends".to_owned(),
                Value::Array(extends.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(ref desc) = description {
            draft.insert("description".to_owned(), Value::String(desc.clone()));
        }
        parse_config_profile(&Value::Object(draft)).map_err(|issues| {
            let msg = issues
                .into_iter()
                .map(|i| i.message)
                .collect::<Vec<_>>()
                .join("; ");
            CliError::Usage(format!("Invalid profile options: {msg}"))
        })?;
    }

    let token = next_token();
    add_profile(&RealConfigFs, &ctx.paths, &name, pid(), &token)?;
    let value = if !extends.is_empty() || description.is_some() {
        let ext = (!extends.is_empty()).then_some(extends.as_slice());
        let desc = description.as_deref().map(Some);
        set_profile_metadata(
            &RealConfigFs,
            &ctx.paths,
            &name,
            ext,
            desc,
            pid(),
            &next_token(),
        )?
    } else if ctx.is_interactive && !json {
        let _ = run_profile_wizard(
            ctx.prompts,
            &RealConfigFs,
            &ctx.paths,
            ProfileWizardMode::Existing(name.clone()),
        )?;
        require_profile_exists(&RealConfigFs, &ctx.paths, &name)?
    } else {
        require_profile_exists(&RealConfigFs, &ctx.paths, &name)?
    };

    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Created,
            kind: "profile",
            name: name.clone(),
            value: Some(value),
            removed: None,
        },
        |io| io.out_line(&format!("Created configuration profile \"{name}\".")),
    );
    Ok(())
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = json_flag(parsed);
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let has_explicit = parsed.has_any_explicit_except(&["json"]);
    if !has_explicit {
        if !ctx.is_interactive {
            return Err(CliError::Usage(
                "No changes specified. Pass --category, --entry, --extends, --description, --launch-*, or --statusline (or run on a terminal for interactive setup)."
                    .to_owned(),
            ));
        }
        require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
        let res = run_profile_wizard(
            ctx.prompts,
            &RealConfigFs,
            &ctx.paths,
            ProfileWizardMode::Existing(name.to_owned()),
        )?
        .ok_or(CliError::PromptCancelled)?;
        let updated = require_profile_exists(&RealConfigFs, &ctx.paths, &res.name)?;
        report_mutation(
            &mut ctx.io,
            json,
            &MutationReport {
                action: MutationAction::Updated,
                kind: "profile",
                name: res.name.clone(),
                value: Some(updated),
                removed: None,
            },
            |io| io.out_line(&format!("Updated configuration profile \"{}\".", res.name)),
        );
        return Ok(());
    }

    let mut change = ProfileChange::default();

    let cat_items = parsed.str_list("category").unwrap_or(&[]);
    if !cat_items.is_empty() {
        let map = collect_bool_pairs(cat_items)?;
        change.category = Some(map.into_iter().map(|(k, v)| (k, Value::Bool(v))).collect());
    }

    let entry_items = parsed.str_list("entry").unwrap_or(&[]);
    if !entry_items.is_empty() {
        let map = collect_bool_pairs(entry_items)?;
        change.entry = Some(map.into_iter().map(|(k, v)| (k, Value::Bool(v))).collect());
    }

    change.extends = parsed
        .opt_list_or_negated("extends")
        .map(|o| o.map(<[String]>::to_vec));
    change.description = parsed
        .opt_str_or_negated("description")
        .map(|o| o.map(str::to_owned));
    change.launch_skip_permissions = parsed.tri_bool("launchSkipPermissions");
    change.launch_remote_control = parsed.tri_bool("launchRemoteControl");
    change.launch_headroom = parsed.tri_bool("launchHeadroom");
    change.launch_track_usage = parsed.tri_bool("launchTrackUsage");
    change.launch_provider = parsed
        .opt_str_or_negated("launchProvider")
        .map(|o| o.map(str::to_owned));

    if let Some(opt_bypass) = parsed.opt_list_or_negated("launchProxyBypass") {
        change.launch_proxy_bypass = match opt_bypass {
            None => Some(None),
            Some(list) => {
                let checked =
                    checked_proxy_bypass(list, "--launch-proxy-bypass").map_err(CliError::Usage)?;
                Some(Some(checked))
            }
        };
    }

    change.launch_claude_version = parsed
        .opt_str_or_negated("launchClaudeVersion")
        .map(|o| o.map(str::to_owned));

    if let Some(opt_delay) = parsed.opt_str_or_negated("launchDelay") {
        change.launch_delay = match opt_delay {
            None => Some(None),
            Some(raw) => Some(Some(parse_duration_literal(raw)?)),
        };
    }

    change.launch_pause = parsed.tri_bool("launchPause");
    change.launch_explain = parsed.tri_bool("launchExplain");

    let sl_set = parsed.str_list("statusline").unwrap_or(&[]);
    let sl_unset = parsed.str_list("unsetStatusline").unwrap_or(&[]);
    if !sl_set.is_empty() || !sl_unset.is_empty() {
        let mut sl = StatuslineChange::default();
        for raw in sl_set {
            let (path, val) = parse_statusline_assignment(raw)?;
            sl.set.insert(path, val);
        }
        sl.unset = sl_unset.to_vec();
        change.launch_statusline = Some(sl);
    }

    let _ = apply_profile_change(
        &RealConfigFs,
        &ctx.paths,
        name,
        &change,
        pid(),
        &next_token(),
    )?;
    let updated = require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "profile",
            name: name.to_owned(),
            value: Some(updated),
            removed: None,
        },
        |io| io.out_line(&format!("Updated configuration profile \"{name}\".")),
    );
    Ok(())
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = json_flag(parsed);
    let mut warnings = Vec::new();
    let entries = list_profiles(&RealConfigFs, &ctx.paths, &mut |name, problem| {
        warnings.push(format!("Skipping invalid profile \"{name}\": {problem}"));
    })?;
    for warn in warnings {
        ctx.io.err_line(&warn);
    }
    let default_name = read_default_profile(ctx);

    if json {
        let items: Vec<Value> = entries
            .iter()
            .map(|entry| {
                let is_default = default_name.as_deref() == Some(entry.name.as_str());
                json!({
                    "name": entry.name,
                    "isDefault": is_default,
                    "profile": entry.profile,
                })
            })
            .collect();
        print_json(&mut ctx.io, &Value::Array(items));
        return Ok(());
    }

    if entries.is_empty() {
        ctx.io.out_line(
            "No configuration profiles yet. Run `agent-shim profile add <name>` to create one.",
        );
        return Ok(());
    }

    for entry in &entries {
        let marker = if default_name.as_deref() == Some(entry.name.as_str()) {
            "* "
        } else {
            "  "
        };
        let mut line = format!("{marker}{}", entry.name);
        if let Some(extends) = entry.profile.get("extends").and_then(Value::as_array) {
            let names: Vec<&str> = extends.iter().filter_map(Value::as_str).collect();
            if !names.is_empty() {
                line.push_str(&format!(" (extends {})", names.join(", ")));
            }
        }
        if let Some(desc) = entry.profile.get("description").and_then(Value::as_str) {
            line.push_str(&format!(" — {desc}"));
        }
        ctx.io.out_line(&line);
    }
    Ok(())
}

fn cmd_show(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = json_flag(parsed);
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let profile = require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
    let default_name = read_default_profile(ctx);
    let is_default = default_name.as_deref() == Some(name);

    if json {
        print_json(
            &mut ctx.io,
            &json!({
                "name": name,
                "isDefault": is_default,
                "profile": profile,
            }),
        );
        return Ok(());
    }

    let suffix = if is_default { " (default)" } else { "" };
    ctx.io.out_line(&format!("Profile: {name}{suffix}"));
    if let Some(desc) = profile.get("description").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Description: {desc}"));
    }
    if let Some(extends) = profile.get("extends").and_then(Value::as_array) {
        let names: Vec<&str> = extends.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            ctx.io.out_line(&format!("  Extends: {}", names.join(", ")));
        }
    }
    if let Some(cats) = profile.get("categories").and_then(Value::as_object)
        && !cats.is_empty()
    {
        let rendered = cats
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        ctx.io.out_line(&format!("  Categories: {rendered}"));
    }
    if let Some(entries) = profile.get("entries").and_then(Value::as_object)
        && !entries.is_empty()
    {
        let rendered = entries
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        ctx.io.out_line(&format!("  Entries: {rendered}"));
    }
    if let Some(launch) = profile.get("launch").and_then(Value::as_object)
        && !launch.is_empty()
    {
        let rendered = launch
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        ctx.io.out_line(&format!("  Launch: {rendered}"));
    }
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = json_flag(parsed);
    let yes = parsed.flag("yes");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
    confirm_removal(ctx, yes, &format!("configuration profile \"{name}\""))?;
    remove_profile(&RealConfigFs, &ctx.paths, name)?;

    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "profile",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| io.out_line(&format!("Removed configuration profile \"{name}\".")),
    );
    Ok(())
}

fn cmd_use(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = json_flag(parsed);
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let profile = require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
    patch_global_config(
        &RealConfigFs,
        &ctx.paths,
        &[(
            "defaultConfigProfile",
            Some(&Value::String(name.to_owned())),
        )],
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Selected,
            kind: "profile",
            name: name.to_owned(),
            value: Some(profile),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Configuration profile \"{name}\" is now the global default."
            ));
        },
    );
    Ok(())
}
