//! CLI handlers for `agent-shim profile <add|set|list|show|remove|use>` matching `src/configProfiles.ts`.

use agent_shim_core::launcher_core::flags::checked_proxy_bypass;
use agent_shim_core::stores::profiles::{
    ProfileChange, StatuslineChange, add_profile, apply_profile_change, list_profiles,
    parse_statusline_assignment, profile_exists, remove_profile, require_profile_exists,
};
use agent_shim_core::stores::{patch_global_config, read_global_config};
use agent_shim_host::tty_prompts::{PromptOption, PromptOutcome, SelectParams};
use serde_json::{Map, Value};

use crate::launcher::real_ports::{RealConfigFs, next_token};
use crate::launcher::wizards::{ProfileWizardMode, run_profile_wizard};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{collect_bool_pairs, is_time_zone, parse_duration_literal, parse_value};

/// Makes sure configuration profile `name` exists before something is pointed at it. A missing one is offered for creation on a terminal, and is an error without one.
///
/// # Errors
///
/// The profile is missing and was not created.
pub fn ensure_profile_exists(ctx: &mut CliContext<'_>, name: &str) -> Result<(), CliError> {
    if profile_exists(&RealConfigFs, &ctx.paths, name)? {
        return Ok(());
    }
    if !ctx.is_interactive {
        require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
        return Ok(());
    }
    let choice = ctx
        .prompts
        .select(&SelectParams {
            message: format!(
                "No configuration profile named \"{name}\" exists yet. Create it now?"
            ),
            options: vec![
                PromptOption::new("create", "Create it and choose categories"),
                PromptOption::new("cancel", "Cancel"),
            ],
            initial_value: None,
        })
        .map_err(|err| CliError::Failure(err.to_string()))?;
    if !matches!(choice, PromptOutcome::Value(value) if value == "create") {
        return Err(CliError::PromptCancelled);
    }
    run_profile_wizard(
        ctx.prompts,
        &RealConfigFs,
        &ctx.paths,
        ProfileWizardMode::Create(name.to_owned()),
    )?
    .map(|_| ())
    .ok_or(CliError::PromptCancelled)
}

/// One profile as `profile show --json` and `profile list --json` print it: its name, whether it is the global default, and the file's own content less its editor's `$schema` pointer.
fn profile_view(name: &str, profile: &Value, global_default: Option<&str>) -> Value {
    let mut view = Map::new();
    view.insert("name".to_owned(), Value::from(name));
    view.insert(
        "globalDefault".to_owned(),
        Value::from(global_default == Some(name)),
    );
    view.extend(profile.as_object().cloned().unwrap_or_default());
    view.shift_remove("$schema");
    Value::Object(view)
}

fn extends_of(profile: &Value) -> Vec<&str> {
    profile
        .get("extends")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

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
    let name = parsed.args.first().cloned();
    let extends = parsed.str_list("extends").unwrap_or(&[]);
    let description = parsed.str_opt("description");
    let (name, value) = if extends.is_empty() && description.is_none() && ctx.is_interactive {
        let mode = name.map_or(
            ProfileWizardMode::PromptNew {
                default_new_name: None,
            },
            ProfileWizardMode::Create,
        );
        let created = run_profile_wizard(ctx.prompts, &RealConfigFs, &ctx.paths, mode)?
            .ok_or(CliError::PromptCancelled)?;
        let value = require_profile_exists(&RealConfigFs, &ctx.paths, &created.name)?;
        (created.name, value)
    } else {
        let name = name.ok_or_else(|| {
            CliError::Usage("missing required argument 'name' (standard input is not a terminal, so there is nothing to prompt on).".to_owned())
        })?;
        let value = add_profile(
            &RealConfigFs,
            &ctx.paths,
            &name,
            extends,
            description,
            pid(),
            &next_token(),
        )?;
        (name, value)
    };
    report_mutation(
        &mut ctx.io,
        json_flag(parsed),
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

    // Option values are refused while the command line is read, so before anything about the profile is.
    let toggles = |option: &str, flags: &str| {
        collect_bool_pairs(flags, parsed.str_list(option).unwrap_or(&[])).map(|pairs| {
            pairs
                .into_iter()
                .map(|(key, value)| (key, Value::Bool(value)))
                .collect::<Map<_, _>>()
        })
    };
    let categories = toggles("category", "--category <category=bool>")?;
    let entries = toggles("entry", "--entry <path=bool>")?;
    let launch_delay = parsed
        .opt_str_or_negated("launchDelay")
        .map(|delay| {
            delay
                .map(|raw| parse_value("--launch-delay <duration>", raw, parse_duration_literal))
                .transpose()
        })
        .transpose()?;

    require_profile_exists(&RealConfigFs, &ctx.paths, name)?;
    let has_explicit = parsed.has_any_explicit_except(&["json"]);
    if !has_explicit {
        if !ctx.is_interactive {
            return Err(CliError::Usage(
                "Nothing to change: pass --category, --entry, --extends, --description or a --launch-* option (standard input is not a terminal, so there is nothing to prompt on)."
                    .to_owned(),
            ));
        }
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

    let mut change = ProfileChange {
        category: (!categories.is_empty()).then_some(categories),
        entry: (!entries.is_empty()).then_some(entries),
        launch_delay,
        ..ProfileChange::default()
    };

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
    let mut skipped = Vec::new();
    let entries = list_profiles(&RealConfigFs, &ctx.paths, &mut |name, problem| {
        skipped.push(format!(
            "agent-shim: config-profiles/{name}.json is skipped: {problem}"
        ));
    })?;
    for line in skipped {
        ctx.io.err_line(&line);
    }
    let default_name = read_default_profile(ctx);

    if json {
        let views = entries
            .iter()
            .map(|entry| profile_view(&entry.name, &entry.profile, default_name.as_deref()))
            .collect();
        print_json(&mut ctx.io, &Value::Array(views));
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
        let extends = extends_of(&entry.profile);
        let suffix = if extends.is_empty() {
            String::new()
        } else {
            format!(" (extends {})", extends.join(", "))
        };
        ctx.io.out_line(&format!("{marker}{}{suffix}", entry.name));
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

    if json {
        print_json(
            &mut ctx.io,
            &profile_view(name, &profile, default_name.as_deref()),
        );
        return Ok(());
    }

    let suffix = if default_name.as_deref() == Some(name) {
        " (global default)"
    } else {
        ""
    };
    ctx.io
        .out_line(&format!("Configuration profile: {name}{suffix}"));
    if let Some(description) = profile.get("description").and_then(Value::as_str) {
        ctx.io.out_line(&format!("Description: {description}"));
    }
    let extends = extends_of(&profile);
    ctx.io.out_line(&format!(
        "Extends: {}",
        if extends.is_empty() {
            "(nothing)".to_owned()
        } else {
            extends.join(", ")
        }
    ));
    for (label, field) in [
        ("Categories", "categories"),
        ("Entries", "entries"),
        ("Launch", "launch"),
    ] {
        let pairs: Vec<String> = profile
            .get(field)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(key, setting)| format!("{key}={setting}"))
            .collect();
        ctx.io.out_line(&format!(
            "{label}: {}",
            if pairs.is_empty() {
                "(none)".to_owned()
            } else {
                pairs.join(", ")
            }
        ));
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

    ensure_profile_exists(ctx, name)?;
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
            value: None,
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Global default configuration profile is now \"{name}\"."
            ));
        },
    );
    Ok(())
}
