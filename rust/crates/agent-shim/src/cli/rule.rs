//! CLI handlers for `agent-shim rule <add|set|list|show|remove>` matching `src/directoryRules.ts`.

use agent_shim_core::stores::directory_rules::{
    AddDirectoryRuleOptions, UpdateDirectoryRuleOptions, add_directory_rule, list_directory_rules,
    remove_directory_rule, require_rule_selector, update_directory_rule,
};
use agent_shim_core::stores::profiles::require_profile_exists;
use serde_json::Value;

use crate::launcher::real_ports::{RealConfigFs, next_token};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::is_time_zone;

/// Executes `agent-shim rule <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on usage, validation, missing target, or storage errors.
pub fn handle_rule(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "add" => cmd_add(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        "show" => cmd_show(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown rule subcommand \"{verb}\"."
        ))),
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn format_rule_line(rule: &Value) -> String {
    let path = rule.get("path").and_then(Value::as_str).unwrap_or("");
    let mut parts = Vec::new();
    if let Some(profile) = rule.get("configProfile").and_then(Value::as_str) {
        parts.push(format!("profile: {profile}"));
    }
    if let Some(identity) = rule.get("identity").and_then(Value::as_str) {
        parts.push(format!("identity: {identity}"));
    }
    if parts.is_empty() {
        path.to_owned()
    } else {
        format!("{path} ({})", parts.join(", "))
    }
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = parsed.flag("json");
    let rule_path = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <path>.".to_owned()))?;
    let config_profile = parsed.str_opt("configProfile").map(str::to_owned);
    let identity = parsed.str_opt("identity").map(str::to_owned);

    if config_profile.is_none() && identity.is_none() {
        return Err(CliError::Usage(
            "A directory rule must set at least one of --config-profile or --identity.".to_owned(),
        ));
    }

    if let Some(ref prof) = config_profile {
        require_profile_exists(&RealConfigFs, &ctx.paths, prof)?;
    }
    if let Some(ref sel) = identity {
        require_rule_selector(&RealConfigFs, &ctx.paths, sel, &is_time_zone)?;
    }

    let created = add_directory_rule(
        &RealConfigFs,
        &ctx.paths,
        rule_path,
        &AddDirectoryRuleOptions {
            config_profile,
            identity,
        },
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Created,
            kind: "rule",
            name: rule_path.to_owned(),
            value: Some(created.clone()),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Added directory rule for \"{}\".",
                format_rule_line(&created)
            ))
        },
    );
    Ok(())
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = parsed.flag("json");
    let rule_path = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <path>.".to_owned()))?;

    let config_profile = parsed
        .opt_str_or_negated("configProfile")
        .map(|o| o.map(str::to_owned));
    let identity = parsed
        .opt_str_or_negated("identity")
        .map(|o| o.map(str::to_owned));
    if config_profile.is_none() && identity.is_none() {
        return Err(CliError::Usage(
            "No changes specified. Pass --config-profile / --no-config-profile or --identity / --no-identity."
                .to_owned(),
        ));
    }

    if let Some(Some(ref prof)) = config_profile {
        require_profile_exists(&RealConfigFs, &ctx.paths, prof)?;
    }
    if let Some(Some(ref sel)) = identity {
        require_rule_selector(&RealConfigFs, &ctx.paths, sel, &is_time_zone)?;
    }

    let updated = update_directory_rule(
        &RealConfigFs,
        &ctx.paths,
        rule_path,
        &UpdateDirectoryRuleOptions {
            config_profile,
            identity,
        },
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "rule",
            name: rule_path.to_owned(),
            value: Some(updated),
            removed: None,
        },
        |io| io.out_line(&format!("Updated directory rule for \"{rule_path}\".")),
    );
    Ok(())
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = parsed.flag("json");
    let rules = list_directory_rules(&RealConfigFs, &ctx.paths)?;

    if json {
        print_json(&mut ctx.io, &Value::Array(rules));
        return Ok(());
    }

    if rules.is_empty() {
        ctx.io.out_line(
            "No directory rules yet. Run `agent-shim rule add <path> --config-profile <name>` to add one.",
        );
        return Ok(());
    }

    for rule in &rules {
        ctx.io.out_line(&format!("  {}", format_rule_line(rule)));
    }
    Ok(())
}

fn cmd_show(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = parsed.flag("json");
    let rule_path = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <path>.".to_owned()))?;
    let rules = list_directory_rules(&RealConfigFs, &ctx.paths)?;
    let rule = rules
        .into_iter()
        .find(|r| r.get("path").and_then(Value::as_str) == Some(rule_path))
        .ok_or_else(|| {
            CliError::Failure(format!("No directory rule found for path \"{rule_path}\"."))
        })?;

    if json {
        print_json(&mut ctx.io, &rule);
        return Ok(());
    }

    ctx.io.out_line(&format!("Rule: {rule_path}"));
    if let Some(prof) = rule.get("configProfile").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Profile: {prof}"));
    }
    if let Some(id) = rule.get("identity").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Identity: {id}"));
    }
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = parsed.flag("json");
    let yes = parsed.flag("yes");
    let rule_path = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <path>.".to_owned()))?;

    let rules = list_directory_rules(&RealConfigFs, &ctx.paths)?;
    if !rules
        .iter()
        .any(|r| r.get("path").and_then(Value::as_str) == Some(rule_path))
    {
        return Err(CliError::Failure(format!(
            "No directory rule found for path \"{rule_path}\"."
        )));
    }

    confirm_removal(ctx, yes, &format!("directory rule for \"{rule_path}\""))?;
    remove_directory_rule(&RealConfigFs, &ctx.paths, rule_path, pid(), &next_token())?;

    report_mutation(
        &mut ctx.io,
        json,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "rule",
            name: rule_path.to_owned(),
            value: None,
            removed: None,
        },
        |io| io.out_line(&format!("Removed directory rule for \"{rule_path}\".")),
    );
    Ok(())
}
