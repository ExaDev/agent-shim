//! CLI handlers for `agent-shim job <add|list|show|remove|run>`, `__open-window`,
//! and `__run-job` matching `src/jobs.ts`, `src/headlessCommands.ts`,
//! `src/usage/realJobRunner.ts`, and `src/usage/realWindowOpener.ts`.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use agent_shim_claude_print::operations::{
    JOB_LAUNCH_FLAGS, OPENER_LAUNCH_FLAGS, RunJobOptions, WINDOW_OPEN_TIMEOUT, open_window, run_job,
};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::farm::FarmFs as _;
use agent_shim_core::launcher_core::identity::{
    LoadCascadeSourcesParams, load_cascade_sources, read_directory_selections,
};
use agent_shim_core::resolve::conditions::parse_duration;
use agent_shim_core::stores::identities::{identity_id_of, require_identity_names};
use agent_shim_core::stores::jobs::{add_job, list_jobs, remove_job, require_job};
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::stores::pools::require_pool;
use agent_shim_core::usage::pool_pick::{
    PoolGraphError, RankPoolGraphInput, rank_pool_graph, read_sticky_pick,
};
use agent_shim_door::real_port::run_async_sync;
use agent_shim_host::anchor::{Anchor, format_anchor};
use serde_json::{Map, Value, json};

use crate::launcher::claude::{WithIdentityClaudeParams, with_identity_claude};
use crate::launcher::pool::{member_provider_resolver, parse_pool_definitions};
use crate::launcher::real_ports::{
    RealConfigFs, RealFarmFs, next_token, now_epoch_ms, resolve_home_dir,
};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{anchor_to_json, collect_anchors, is_time_zone, parse_duration_literal};

/// Executes `agent-shim job <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on invalid options, missing targets/jobs, pool cycles, or execution failures.
pub fn handle_job(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "add" => cmd_add(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        "show" => cmd_show(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        "run" => cmd_run(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown job subcommand \"{verb}\"."
        ))),
    }
}

/// Executes hidden internal `__open-window <identity>`.
///
/// # Errors
///
/// Returns [`CliError`] when planning/launching fails or the model turn rejects.
pub fn handle_open_window(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let identity = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <identity>.".to_owned()))?;
    let cwd = ctx.cwd.to_string_lossy().into_owned();
    let home = resolve_home_dir(&ctx.env);
    let flags: Vec<String> = OPENER_LAUNCH_FLAGS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let identity_owned = identity.to_owned();
    let paths = ctx.paths.clone();
    let env = ctx.env.clone();

    run_async_sync(move || async move {
        let params = WithIdentityClaudeParams {
            paths: &paths,
            cwd: &cwd,
            env: &env,
            home: &home,
            timeout: WINDOW_OPEN_TIMEOUT,
        };
        with_identity_claude(&params, &identity_owned, &flags, |run| async move {
            open_window(&run.launch, WINDOW_OPEN_TIMEOUT, run.abort)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .await
    })
    .map_err(CliError::Failure)
}

/// Executes hidden internal `__run-job <name> <identity>`.
///
/// # Errors
///
/// Returns [`CliError`] if the job is absent or its unattended execution fails.
pub fn handle_run_job(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let identity = parsed
        .args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <identity>.".to_owned()))?;
    let job = require_job(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    execute_job(ctx, name, identity, &job)
}

fn pid() -> u32 {
    std::process::id()
}

fn normalize_path(base: &Path, raw: Option<&str>) -> String {
    let joined = match raw {
        None => base.to_path_buf(),
        Some(p) => {
            let candidate = Path::new(p);
            if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                base.join(candidate)
            }
        }
    };
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else if !matches!(
                    stack.last(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    stack.push(comp);
                }
            }
            _ => stack.push(comp),
        }
    }
    let out: PathBuf = stack.into_iter().collect();
    if out.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        out.to_string_lossy().into_owned()
    }
}

fn format_trigger_anchors(at: &[Value]) -> String {
    let mut parts = Vec::new();
    for item in at {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let days: Vec<String> = obj
            .get("days")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let time = obj
            .get("time")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let time_zone = obj
            .get("timeZone")
            .and_then(Value::as_str)
            .map(str::to_owned);
        parts.push(format_anchor(&Anchor {
            days,
            time,
            time_zone,
        }));
    }
    parts.join(" ")
}

fn describe_trigger(job: &Value) -> String {
    let Some(trig) = job.get("trigger").and_then(Value::as_object) else {
        return String::new();
    };
    if let Some(at) = trig.get("at").and_then(Value::as_array) {
        format!("at {}", format_trigger_anchors(at))
    } else {
        let lead = trig.get("lead").and_then(Value::as_str).unwrap_or("");
        let win = trig
            .get("beforeReset")
            .and_then(Value::as_str)
            .unwrap_or("");
        format!("{lead} before the {win} window resets")
    }
}

fn describe_target(job: &Value) -> String {
    let Some(target) = job.get("target").and_then(Value::as_object) else {
        return String::new();
    };
    if let Some(id) = target.get("identity").and_then(Value::as_str) {
        format!("identity {id}")
    } else if let Some(pool) = target.get("pool").and_then(Value::as_str) {
        format!("the pick of pool {pool}")
    } else {
        String::new()
    }
}

fn job_from_options(parsed: &Parsed, cwd_base: &Path) -> Result<Value, CliError> {
    let identity = parsed.str_opt("identity");
    let pool = parsed.str_opt("pool");
    if identity.is_some() == pool.is_some() {
        return Err(CliError::Usage(
            "A job runs as one identity or one pool's pick: pass exactly one of --identity or --pool."
                .to_owned(),
        ));
    }

    let raw_at = parsed.str_list("at");
    let before_reset = parsed.str_opt("beforeReset");
    let lead_raw = parsed.str_opt("lead");

    if raw_at.is_some() == before_reset.is_some() {
        return Err(CliError::Usage(
            "A job needs exactly one trigger: pass --at (repeatable) or --before-reset with --lead."
                .to_owned(),
        ));
    }
    if before_reset.is_some() && lead_raw.is_none() {
        return Err(CliError::Usage(
            "--before-reset needs --lead, how long before the window resets the job runs."
                .to_owned(),
        ));
    }
    if raw_at.is_some() && lead_raw.is_some() {
        return Err(CliError::Usage(
            "--lead only goes with --before-reset.".to_owned(),
        ));
    }

    let Some(prompt) = parsed.str_opt("prompt") else {
        return Err(CliError::Usage(
            "A job needs --prompt, what to run, and --timeout, how long one run may take."
                .to_owned(),
        ));
    };
    let Some(timeout_raw) = parsed.str_opt("timeout") else {
        return Err(CliError::Usage(
            "A job needs --prompt, what to run, and --timeout, how long one run may take."
                .to_owned(),
        ));
    };
    let timeout = parse_duration_literal(timeout_raw)?;

    let target = match identity {
        Some(id) => json!({ "identity": id }),
        None => json!({ "pool": pool.unwrap_or("") }),
    };
    let trigger = match raw_at {
        Some(specs) => {
            let anchors: Vec<Value> = collect_anchors(specs)?.iter().map(anchor_to_json).collect();
            json!({ "at": anchors })
        }
        None => {
            let lead = parse_duration_literal(lead_raw.unwrap_or(""))?;
            json!({
                "beforeReset": before_reset.unwrap_or("fiveHour"),
                "lead": lead,
            })
        }
    };

    let mut obj = Map::new();
    obj.insert("target".to_owned(), target);
    obj.insert("trigger".to_owned(), trigger);
    obj.insert("prompt".to_owned(), Value::String(prompt.to_owned()));
    obj.insert(
        "cwd".to_owned(),
        Value::String(normalize_path(cwd_base, parsed.str_opt("cwd"))),
    );
    obj.insert("timeout".to_owned(), Value::String(timeout));
    if let Some(model) = parsed.str_opt("model") {
        obj.insert("model".to_owned(), Value::String(model.to_owned()));
    }
    if let Some(tools) = parsed.str_list("allowedTool") {
        obj.insert(
            "allowedTools".to_owned(),
            Value::Array(tools.iter().cloned().map(Value::String).collect()),
        );
    }
    Ok(Value::Object(obj))
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let defined = job_from_options(parsed, &ctx.cwd)?;
    if let Some(id) = defined
        .get("target")
        .and_then(|t| t.get("identity"))
        .and_then(Value::as_str)
    {
        require_identity_names(&RealConfigFs, &ctx.paths, &[id.to_owned()], &is_time_zone)?;
    } else if let Some(pool) = defined
        .get("target")
        .and_then(|t| t.get("pool"))
        .and_then(Value::as_str)
    {
        require_pool(&RealConfigFs, &ctx.paths, pool, &is_time_zone)?;
    }

    let created = add_job(
        &RealConfigFs,
        &ctx.paths,
        name,
        &defined,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Created,
            kind: "job",
            name: name.to_owned(),
            value: Some(created.clone()),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Created job \"{name}\": runs as {}, {}.",
                describe_target(&created),
                describe_trigger(&created)
            ));
        },
    );
    Ok(())
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let entries = list_jobs(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    if json_out {
        let items: Vec<Value> = entries
            .iter()
            .map(|e| {
                let mut obj = e.job.as_object().cloned().unwrap_or_default();
                obj.insert("name".to_owned(), Value::String(e.name.clone()));
                Value::Object(obj)
            })
            .collect();
        print_json(&mut ctx.io, &Value::Array(items));
        return Ok(());
    }
    if entries.is_empty() {
        ctx.io
            .out_line("No jobs yet. Run `agent-shim job add <name> ...` to create one.");
        return Ok(());
    }
    for entry in &entries {
        ctx.io.out_line(&format!(
            "{}: {}, {}",
            entry.name,
            describe_target(&entry.job),
            describe_trigger(&entry.job)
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
    let entry = require_job(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    if json_out {
        let mut obj = entry.as_object().cloned().unwrap_or_default();
        obj.insert("name".to_owned(), Value::String(name.to_owned()));
        print_json(&mut ctx.io, &Value::Object(obj));
        return Ok(());
    }
    ctx.io.out_line(&format!("Job: {name}"));
    ctx.io
        .out_line(&format!("Runs as: {}", describe_target(&entry)));
    ctx.io
        .out_line(&format!("Trigger: {}", describe_trigger(&entry)));
    let dir = entry.get("cwd").and_then(Value::as_str).unwrap_or("");
    let timeout = entry.get("timeout").and_then(Value::as_str).unwrap_or("");
    let prompt = entry.get("prompt").and_then(Value::as_str).unwrap_or("");
    ctx.io.out_line(&format!("Directory: {dir}"));
    ctx.io.out_line(&format!("Timeout: {timeout}"));
    if let Some(model) = entry.get("model").and_then(Value::as_str) {
        ctx.io.out_line(&format!("Model: {model}"));
    }
    if let Some(tools) = entry.get("allowedTools").and_then(Value::as_array) {
        let list: Vec<&str> = tools.iter().filter_map(Value::as_str).collect();
        ctx.io
            .out_line(&format!("Allowed tools: {}", list.join(", ")));
    }
    ctx.io.out_line(&format!("Prompt: {prompt}"));
    let log_path = Path::new(&ctx.paths.job_logs_dir).join(format!("{name}.log"));
    ctx.io.out_line(&format!("Results: {}", log_path.display()));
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
    require_job(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    confirm_removal(ctx, yes, &format!("job \"{name}\""))?;
    remove_job(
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
            kind: "job",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| {
            io.out_line(&format!("Removed job \"{name}\"."));
        },
    );
    Ok(())
}

fn append_job_log(ctx: &CliContext<'_>, name: &str, identity: &str, outcome: &str) {
    let farm_fs = RealFarmFs::new();
    farm_fs.mkdir_private(&ctx.paths.job_logs_dir);
    let log_file = Path::new(&ctx.paths.job_logs_dir).join(format!("{name}.log"));
    let stamp = iso_of(now_epoch_ms()).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
    let entry = format!(
        "{stamp} job {name} as {identity}\n{}\n\n",
        outcome.trim_end()
    );
    farm_fs.append_file_private(&log_file.to_string_lossy(), &entry);
}

fn execute_job(
    ctx: &CliContext<'_>,
    name: &str,
    identity: &str,
    job: &Value,
) -> Result<(), CliError> {
    let timeout_str = job.get("timeout").and_then(Value::as_str).unwrap_or("");
    let timeout_ms = parse_duration(timeout_str).map_err(CliError::Usage)?;
    if !timeout_ms.is_finite() || timeout_ms <= 0.0 {
        return Err(CliError::Usage(format!(
            "Invalid timeout \"{timeout_str}\" on job \"{name}\"."
        )));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let timeout = Duration::from_millis(timeout_ms.ceil() as u64);

    let cwd = job
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or(".")
        .to_owned();
    let prompt = job
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let model = job.get("model").and_then(Value::as_str).map(str::to_owned);
    let allowed_tools = job
        .get("allowedTools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });

    let flags: Vec<String> = JOB_LAUNCH_FLAGS.iter().map(|s| (*s).to_owned()).collect();
    let paths = ctx.paths.clone();
    let env = ctx.env.clone();
    let home = resolve_home_dir(&ctx.env);
    let identity_owned = identity.to_owned();

    let res = run_async_sync(move || async move {
        let params = WithIdentityClaudeParams {
            paths: &paths,
            cwd: &cwd,
            env: &env,
            home: &home,
            timeout,
        };
        let opts = RunJobOptions {
            prompt,
            model,
            allowed_tools,
            timeout,
        };
        with_identity_claude(&params, &identity_owned, &flags, |run| async move {
            run_job(&run.launch, &opts, run.abort)
                .await
                .map_err(|e| e.to_string())
        })
        .await
    });

    match res {
        Ok(text) => {
            append_job_log(ctx, name, identity, &text);
            Ok(())
        }
        Err(err) => {
            append_job_log(ctx, name, identity, &format!("FAILED: {err}"));
            Err(CliError::Failure(err))
        }
    }
}

fn resolve_job_identity(ctx: &CliContext<'_>, job: &Value) -> Result<Option<String>, CliError> {
    if let Some(id) = job
        .get("target")
        .and_then(|t| t.get("identity"))
        .and_then(Value::as_str)
    {
        return Ok(Some(id.to_owned()));
    }
    let Some(pool_name) = job
        .get("target")
        .and_then(|t| t.get("pool"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };

    let pools_map = read_pools(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let pools = parse_pool_definitions(Some(&Value::Object(pools_map)));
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
        None,
        None,
        dir_profile.as_deref(),
        global_profile.as_deref(),
    );
    let (sticky, _) = read_sticky_pick(
        &RealConfigFs,
        Path::new(&ctx.paths.usage_picks_file),
        &cwd_str,
    );
    let id_of = |member: &str| {
        identity_id_of(&RealConfigFs, &ctx.paths, member)
            .ok()
            .flatten()
    };
    let graph = rank_pool_graph(&RankPoolGraphInput {
        fs: &RealConfigFs,
        paths: &ctx.paths,
        pools: &pools,
        pool_name,
        now_ms: now_epoch_ms(),
        sticky: sticky.as_ref(),
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &id_of,
        provider_of: Some(resolver.as_ref()),
    })
    .map_err(|err| match err {
        PoolGraphError::UndefinedPool { message, .. } | PoolGraphError::Cycle { message, .. } => {
            CliError::Usage(message)
        }
        PoolGraphError::Io(message) => CliError::Failure(message),
    })?;
    Ok(graph.ranking.pick.map(|c| c.identity))
}

fn cmd_run(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let entry = require_job(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
    let Some(identity) = resolve_job_identity(ctx, &entry)? else {
        return Err(CliError::Usage(
            "No member of the job's pool can be picked right now.".to_owned(),
        ));
    };
    execute_job(ctx, name, &identity, &entry)?;
    let log_path = Path::new(&ctx.paths.job_logs_dir).join(format!("{name}.log"));
    ctx.io.out_line(&format!(
        "Ran job \"{name}\" as {identity}; the result is in {}.",
        log_path.display()
    ));
    Ok(())
}
