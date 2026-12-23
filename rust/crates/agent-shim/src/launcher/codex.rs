//! Codex launch orchestration, prefix argv parser, boundary flag validation, farm resync,
//! and parent signal forwarding matching `src/codex/launch.ts`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use agent_shim_core::codex_core::identity::{
    CodexCredentialGuardResult, canonical_codex_home, codex_categories, codex_credential_guard,
};
use agent_shim_core::config_store::{
    ConfigFs, ConfigStoreError, note_ignored_keys, read_json_file, strip_unknown_keys_and_parse,
};
use agent_shim_core::launcher_core::argv::{ParsedLauncherArgv, parse_launcher_argv};
use agent_shim_core::launcher_core::cli_override::{BuildCliOverrideParams, build_cli_override};
use agent_shim_core::launcher_core::farm::{
    ClassificationPair, FarmFs, FarmLockOptions, RecoverFarmParams, ResyncFarmParams,
    recover_farm_warning, resync_farm,
};
use agent_shim_core::launcher_core::identity::{
    DecideConfigProfileParams, decide_config_profile, load_profile_source,
    read_directory_selections,
};
use agent_shim_core::path_join::{join_path, resolve_absolute};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::types::Severity;
use agent_shim_core::resolve::walk::assemble_cascade;
use agent_shim_core::runtime_shapes::claude_shim_state_result;
use agent_shim_core::stores::identities::{read_identity_by_id, require_identity_id};
use agent_shim_core::stores::profiles::profile_json_path;
use agent_shim_door::real_port::real_is_process_running;
use agent_shim_host::is_time_zone;
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::Value;

use super::LaunchError;
use super::claude::{decide_from_disk, load_cascade, unread_file_message};
use super::real_ports::{
    RealConfigFs, RealFarmFs, RealRunPort, child_exit_code, current_ppid, mark_launched_child,
    next_token, now_epoch_ms, refuse_launch_loop, resolve_git_branch, resolve_home_dir,
    resolve_real_codex_binary, sleep_sync_u64, with_identity_names_lock,
};

#[cfg(unix)]
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;

/// Consumes only a leading `@<identity>` and prefix shim flags (`--identity`,
/// `--config-profile`, `--category`, `--share`, `--hide`), leaving all Codex
/// subcommands and flags (`-p`, `-c`, `--`) verbatim in `rest` (`src/codex/launch.ts::parseCodexArgv`).
///
/// # Errors
///
/// Returns [`LaunchError::Usage`] if a prefix valued flag lacks its argument or conflicts.
pub fn parse_codex_argv(argv: &[String]) -> Result<ParsedLauncherArgv, LaunchError> {
    let valued = [
        "--identity",
        "--config-profile",
        "--category",
        "--share",
        "--hide",
    ];
    let mut end = if argv.first().is_some_and(|a| a.starts_with('@')) {
        1
    } else {
        0
    };
    while end < argv.len() {
        let token = &argv[end];
        if valued.contains(&token.as_str()) {
            if end + 1 >= argv.len() {
                return Err(LaunchError::Usage(format!("{token} requires a value.")));
            }
            end += 2;
        } else if valued
            .iter()
            .any(|flag| token.starts_with(&format!("{flag}=")))
        {
            end += 1;
        } else {
            break;
        }
    }
    let mut parsed =
        parse_launcher_argv(&argv[..end]).map_err(|e| LaunchError::Usage(e.to_string()))?;
    parsed.rest = argv[end..].to_vec();
    Ok(parsed)
}

/// Rejects `-c` / `--config` overrides for `cli_auth_credentials_store` or `sqlite_home`,
/// stopping before `--` and without echoing config values (`src/codex/launch.ts::checkConfigArgs`).
///
/// # Errors
///
/// Returns [`LaunchError::Usage`] if an owned boundary key is overridden.
pub fn check_codex_config_args(args: &[String]) -> Result<(), LaunchError> {
    let mut i = 0usize;
    while i < args.len() && args[i] != "--" {
        let arg = &args[i];
        let mut config: Option<String> = None;
        if arg == "-c" || arg == "--config" {
            i += 1;
            config = args.get(i).cloned();
        } else if let Some(rest) = arg.strip_prefix("--config=") {
            config = Some(rest.to_owned());
        } else if let Some(rest) = arg.strip_prefix("-c")
            && !rest.is_empty()
        {
            config = Some(rest.strip_prefix('=').unwrap_or(rest).to_owned());
        }
        if let Some(raw) = config {
            let key = raw
                .split_once('=')
                .map_or(raw.as_str(), |(k, _)| k)
                .trim()
                .replace(['"', '\''], "");
            if key == "cli_auth_credentials_store" || key == "sqlite_home" {
                return Err(LaunchError::Usage(format!(
                    "Codex identity isolation owns {key}; remove that -c/--config override."
                )));
            }
        }
        i += 1;
    }
    Ok(())
}

/// Injected host state for planning a Codex launch (`src/codex/launch.ts::CodexLaunchOptions`).
pub struct CodexLaunchOptions<'a> {
    pub paths: &'a LayoutPaths,
    pub argv: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub cwd: &'a str,
    pub home: &'a str,
    pub fs: &'a dyn FarmFs,
    pub config_fs: &'a dyn ConfigFs,
    pub resolve_binary: &'a dyn Fn() -> Result<String, LaunchError>,
    pub now_ms: &'a dyn Fn() -> f64,
    pub pid: u32,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub sleep_u64: &'a dyn Fn(u64),
    pub unique_suffix: &'a str,
    pub branch: Option<&'a str>,
    pub branch_detached: Option<bool>,
    pub warn: &'a dyn Fn(&str),
}

/// Resolved Codex child invocation returned by [`prepare_codex_launch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexLaunchPlan {
    pub bin: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub codex_home: String,
}

/// `path` as `path.resolve` writes it from the directory `cwd`.
fn absolute_from(cwd: &str, path: &str) -> String {
    if Path::new(path).is_absolute() {
        resolve_absolute(path)
    } else {
        resolve_absolute(&join_path(cwd, path))
    }
}

/// Whether the absolute path `candidate` is `directory` or lies under it.
fn path_is_inside_or_equal(directory: &str, candidate: &str) -> bool {
    Path::new(candidate).starts_with(directory)
}

/// Validates and resyncs a Codex identity without importing canonical logins
/// (`src/codex/launch.ts::prepareCodexLaunch`).
///
/// # Errors
///
/// Returns [`LaunchError`] on missing/wrong-agent/pool selection, ambient credentials,
/// boundary overrides, canonical containment, or resync failures.
pub fn prepare_codex_launch(
    options: &CodexLaunchOptions<'_>,
) -> Result<CodexLaunchPlan, LaunchError> {
    let parsed = parse_codex_argv(options.argv)?;
    check_codex_config_args(&parsed.rest)?;

    let loaded = load_cascade(
        options.config_fs,
        options.paths,
        options.home,
        options.cwd,
        None,
        None,
    )?;
    let selections = read_directory_selections(&loaded.levels);

    // CLAUDE_CONFIG_DIR belongs to Claude Code and cannot bypass Codex identity selection.
    let mut env_for_identity = options.env.clone();
    env_for_identity.remove("CLAUDE_CONFIG_DIR");
    let decision = decide_from_disk(
        options.config_fs,
        options.paths,
        &env_for_identity,
        parsed.identity.as_deref(),
        selections.identity.as_deref(),
    )?;

    if decision.pool.is_some() {
        return Err(LaunchError::Usage(
            "Codex pool selection needs Codex quota ranking; select an individual Codex identity."
                .to_owned(),
        ));
    }
    let Some(name) = decision.name else {
        return Err(LaunchError::Usage(
            "No Codex identity selected. Create one with agent-shim identity add <name> --agent codex, then run --agent codex @<name>."
                .to_owned(),
        ));
    };

    let bin = (options.resolve_binary)()?;
    let lock_token = next_token();
    let names_ports = super::real_ports::IdentityNamesLockPorts {
        fs: options.fs,
        now_ms: options.now_ms,
        pid: options.pid,
        token: &lock_token,
        is_running: options.is_running,
        sleep: options.sleep_u64,
        max_attempts: None,
    };

    with_identity_names_lock(options.paths, &names_ports, || -> Result<CodexLaunchPlan, LaunchError> {
        let id = require_identity_id(options.config_fs, options.paths, &name)
            .map_err(|e| LaunchError::IdentityNotFound(e.to_string()))?;

        // Refuse wrong-agent identities before running recovery under Codex categories.
        if let Some(before) =
            read_identity_by_id(options.config_fs, options.paths, &id, &is_time_zone)
                .map_err(|e| store_failure(&e))?
            && before.get("agent").and_then(Value::as_str) != Some("codex")
        {
            return Err(LaunchError::Usage(format!(
                "Identity \"{name}\" belongs to Claude Code. Create a separate identity with --agent codex."
            )));
        }

        let codex_defaults = codex_categories();
        let rec_token = next_token();
        let lock = FarmLockOptions {
            pid: options.pid,
            token: &rec_token,
            is_running: options.is_running,
            sleep: options.sleep_u64,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        };
        recover_farm_warning(
            &RecoverFarmParams {
                fs: options.fs,
                identities_dir: &options.paths.identities_dir,
                identity: &id,
                now: options.now_ms,
                lock,
                classification: Some(ClassificationPair {
                    defaults: &codex_defaults,
                    overlay: None,
                }),
            },
            &mut |msg| (options.warn)(msg),
        )
        .map_err(|e| LaunchError::refused(e.to_string()))?;

        let identity = read_identity_by_id(options.config_fs, options.paths, &id, &is_time_zone)
            .map_err(|e| store_failure(&e))?;
        if identity
            .as_ref()
            .and_then(|v| v.get("agent"))
            .and_then(Value::as_str)
            != Some("codex")
        {
            return Err(LaunchError::Usage(format!(
                "Identity \"{name}\" is not a Codex identity."
            )));
        }
        let ident_val = identity.expect("checked agent == codex above");
        let has_claude_only = ["credential", "provider", "anchors"]
            .iter()
            .any(|k| ident_val.get(*k).is_some_and(|v| !v.is_null()));
        if has_claude_only {
            return Err(LaunchError::Usage(format!(
                "Codex identity \"{name}\" has Claude-only credential, provider or anchor settings. Remove them before launching Codex."
            )));
        }

        let allow_ambient = ident_val
            .get("allowAmbientCredential")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match codex_credential_guard(options.env, allow_ambient)
            .map_err(LaunchError::Usage)?
        {
            CodexCredentialGuardResult::Ok => {}
            CodexCredentialGuardResult::Refused { message, .. } => {
                return Err(LaunchError::Usage(message));
            }
        }

        let global_default_profile = loaded
            .global_config
            .as_ref()
            .and_then(|g| g.get("defaultConfigProfile"))
            .and_then(Value::as_str);
        let identity_default_profile = ident_val
            .get("defaultConfigProfile")
            .and_then(Value::as_str);
        let profile = decide_config_profile(&DecideConfigProfileParams {
            env: options.env,
            cli_flag_config_profile: parsed.config_profile.as_deref(),
            directory_rule_config_profile: selections.config_profile.as_deref(),
            identity_default_config_profile: identity_default_profile,
            global_default_config_profile: global_default_profile,
        });
        // Only that the profile is there is asked here; what it holds is judged when the cascade loads it.
        if let Some(ref pname) = profile.name
            && read_json_file(
                options.config_fs,
                &profile_json_path(options.paths, pname).map_err(|e| store_failure(&e))?,
                &|value| Ok(value.clone()),
            )
            .map_err(|e| store_failure(&e))?
            .is_none()
        {
            return Err(LaunchError::Usage(format!(
                "No configuration profile named \"{pname}\"."
            )));
        }

        let cli_override = build_cli_override(&BuildCliOverrideParams {
            env: options.env,
            provider_flag: None,
            category_flags: &parsed.category_flags,
            share_flags: &parsed.share_flags,
            hide_flags: &parsed.hide_flags,
        })?;

        let cascade_loaded = load_cascade(
            options.config_fs,
            options.paths,
            options.home,
            options.cwd,
            profile.name.clone(),
            cli_override,
        )?;

        let unread_profile = std::cell::RefCell::new(None);
        let load_profile = |pname: &str| {
            load_profile_source(options.config_fs, options.paths, pname)
                .map_err(|error| {
                    unread_profile.borrow_mut().get_or_insert(store_failure(&error));
                })
                .ok()
                .flatten()
        };
        let cascade_input = cascade_loaded.as_cascade_input(&load_profile);
        let assembled = assemble_cascade(&cascade_input);
        if let Some(refusal) = unread_profile.borrow_mut().take() {
            return Err(refusal);
        }
        let error_msgs: Vec<String> = assembled
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.message.clone())
            .collect();
        if !error_msgs.is_empty() {
            return Err(LaunchError::Usage(error_msgs.join("\n")));
        }

        let canonical = absolute_from(
            options.cwd,
            &canonical_codex_home(options.env, options.home),
        );
        let farm_root = join_path(&options.paths.identities_dir, &id);
        if path_is_inside_or_equal(&canonical, &absolute_from(options.cwd, &farm_root)) {
            return Err(LaunchError::Usage(
                "The canonical Codex home cannot contain an identity home.".to_owned(),
            ));
        }

        let resync_token = next_token();
        let resync_lock = FarmLockOptions {
            pid: options.pid,
            token: &resync_token,
            is_running: options.is_running,
            sleep: options.sleep_u64,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        };
        let unread_identity = std::cell::RefCell::new(None);
        let id_still_codex = || {
            read_identity_by_id(options.config_fs, options.paths, &id, &is_time_zone)
                .map_err(|error| *unread_identity.borrow_mut() = Some(store_failure(&error)))
                .ok()
                .flatten()
                .and_then(|v| v.get("agent").and_then(Value::as_str).map(str::to_owned))
                .as_deref()
                == Some("codex")
        };
        let res = resync_farm(&ResyncFarmParams {
            fs: options.fs,
            identities_dir: &options.paths.identities_dir,
            identity: &id,
            config_profile: profile.name.as_deref(),
            claude_home: &canonical,
            home: options.home,
            cwd: options.cwd,
            env: options.env,
            branch: options.branch.map(str::to_owned),
            branch_detached: options.branch_detached,
            cascade: &cascade_input,
            classification: ClassificationPair {
                defaults: &codex_defaults,
                overlay: None,
            },
            now: options.now_ms,
            unique_suffix: options.unique_suffix,
            identity_exists: Some(&id_still_codex),
            lock: resync_lock,
        });
        if let Some(refusal) = unread_identity.borrow_mut().take() {
            return Err(refusal);
        }
        let res = res.map_err(|e| LaunchError::refused(e.to_string()))?;

        for diag in &res.diagnostics {
            (options.warn)(&diag.message);
        }

        let sqlite_home_json =
            serde_json::to_string(&res.farm_root).map_err(|e| LaunchError::Io(e.to_string()))?;
        let mut args = vec![
            "-c".to_owned(),
            "cli_auth_credentials_store=\"file\"".to_owned(),
            "-c".to_owned(),
            format!("sqlite_home={sqlite_home_json}"),
        ];
        args.extend(parsed.rest);

        let mut env = options.env.clone();
        env.insert("CODEX_HOME".to_owned(), res.farm_root.clone());
        env.insert("CODEX_SQLITE_HOME".to_owned(), res.farm_root.clone());
        env.insert("AGENT_SHIM_IDENTITY".to_owned(), name);

        Ok(CodexLaunchPlan {
            bin,
            args,
            env,
            codex_home: res.farm_root,
        })
    })
    .map_err(|e| LaunchError::refused(e.to_string()))?
}

/// A store failure in the words the TypeScript reports it, which for a file the system refused are Node's.
fn store_failure(error: &ConfigStoreError) -> LaunchError {
    LaunchError::Store(unread_file_message(error))
}

/// Why `bin` could not be started, as Node's `spawn` words it.
fn spawn_failure(bin: &str, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => format!("spawn {bin} ENOENT"),
        std::io::ErrorKind::PermissionDenied => format!("spawn {bin} EACCES"),
        _ => format!("spawn {bin}: {error}"),
    }
}

/// Refuses a launch when the record of the installed shim is there but cannot be used, since which `codex` on `PATH` is this tool can then not be told.
fn check_shim_record(fs: &dyn ConfigFs, paths: &LayoutPaths) -> Result<(), LaunchError> {
    let file = PathBuf::from(&paths.claude_shim_file);
    let text = fs.read_utf8(&file).map_err(|error| {
        store_failure(&ConfigStoreError::Io {
            path: file.clone(),
            code: fs.fault_code(&error),
            message: error.to_string(),
        })
    })?;
    let Some(text) = text else {
        return Ok(());
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| store_failure(&ConfigStoreError::NotJson { file: file.clone() }))?;
    let (_, ignored) =
        strip_unknown_keys_and_parse(&value, &claude_shim_state_result).map_err(|issues| {
            store_failure(&ConfigStoreError::Validation {
                file: file.clone(),
                issues,
            })
        })?;
    note_ignored_keys(&paths.claude_shim_file, &ignored);
    Ok(())
}

/// Spawns Codex inheriting stdio and forwards `SIGINT`, `SIGTERM`, and `SIGHUP` on Unix
/// (`src/codex/launch.ts::runCodexChild`).
///
/// # Errors
///
/// Returns [`LaunchError::Io`] if spawning or waiting fails.
pub async fn run_codex_child(plan: &CodexLaunchPlan) -> Result<i32, LaunchError> {
    let marked = mark_launched_child(&plan.env, std::process::id());
    let mut cmd = tokio::process::Command::new(&plan.bin);
    cmd.args(&plan.args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env_clear();
    for (k, v) in &marked {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| LaunchError::Io(spawn_failure(&plan.bin, &err)))?;

    #[cfg(unix)]
    {
        use agent_shim_os::process::{OsSignal, send_signal};
        use tokio::signal::unix::{SignalKind, signal};

        let child_pid = child.id();
        let mut sigint = signal(SignalKind::interrupt())
            .map_err(|e| LaunchError::Io(format!("failed to install SIGINT handler: {e}")))?;
        let mut sigterm = signal(SignalKind::terminate())
            .map_err(|e| LaunchError::Io(format!("failed to install SIGTERM handler: {e}")))?;
        let mut sighup = signal(SignalKind::hangup())
            .map_err(|e| LaunchError::Io(format!("failed to install SIGHUP handler: {e}")))?;

        let status = loop {
            tokio::select! {
                res = child.wait() => {
                    break res.map_err(|e| LaunchError::Io(format!("wait failed for {}: {e}", plan.bin)))?;
                }
                _ = sigint.recv() => {
                    if let Some(pid) = child_pid {
                        let _ = send_signal(pid, OsSignal::Int);
                    }
                }
                _ = sigterm.recv() => {
                    if let Some(pid) = child_pid {
                        let _ = send_signal(pid, OsSignal::Term);
                    }
                }
                _ = sighup.recv() => {
                    if let Some(pid) = child_pid {
                        let _ = send_signal(pid, OsSignal::Hup);
                    }
                }
            }
        };
        Ok(child_exit_code(&status))
    }

    #[cfg(not(unix))]
    {
        let status = child
            .wait()
            .await
            .map_err(|e| LaunchError::Io(format!("wait failed for {}: {e}", plan.bin)))?;
        Ok(child_exit_code(&status))
    }
}

/// Real CLI entrypoint for `agent-shim run --agent codex` (`src/codex/launch.ts::runCodex`).
///
/// # Errors
///
/// Returns [`LaunchError`] on loop, argument, identity, resync, permission, or spawn failure.
pub async fn run_codex(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    argv: &[String],
) -> Result<i32, LaunchError> {
    refuse_launch_loop(env, current_ppid())?;
    let fs = RealConfigFs;
    check_shim_record(&fs, paths)?;

    let home = resolve_home_dir(env);
    let cwd = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(|_| LaunchError::refused("ENOENT: no such file or directory, uv_cwd"))?
        .to_string_lossy()
        .into_owned();

    let farm_fs = RealFarmFs::new();
    let git = resolve_git_branch(&RealRunPort, &cwd);
    // Names the farm a resync supersedes, in the form the TypeScript gives it.
    let unique_suffix = format!("{}.{}", std::process::id(), random_uuid_v4());
    let resolve_binary = || resolve_real_codex_binary(paths, env, &cwd);
    let warn_cb = |msg: &str| {
        eprintln!("agent-shim: {msg}");
    };

    let plan = prepare_codex_launch(&CodexLaunchOptions {
        paths,
        argv,
        env,
        cwd: &cwd,
        home: &home,
        fs: &farm_fs,
        config_fs: &fs,
        resolve_binary: &resolve_binary,
        now_ms: &now_epoch_ms,
        pid: std::process::id(),
        is_running: &real_is_process_running,
        sleep_u64: &sleep_sync_u64,
        unique_suffix: &unique_suffix,
        branch: git.branch.as_deref(),
        branch_detached: git.detached,
        warn: &warn_cb,
    })?;

    #[cfg(unix)]
    agent_shim_os::fs::chmod_mode(Path::new(&plan.codex_home), PRIVATE_DIRECTORY_MODE)
        .map_err(|e| LaunchError::Io(e.to_string()))?;

    run_codex_child(&plan).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_state_root_is_still_found_inside_the_canonical_home() {
        let identity_home = absolute_from("/root/project", "../home/.agent-shim/identities/cx");
        assert_eq!(identity_home, "/root/home/.agent-shim/identities/cx");
        for holding in ["/", "/root/home", &identity_home] {
            assert!(
                path_is_inside_or_equal(holding, &identity_home),
                "{holding}"
            );
        }
        for apart in ["/root/home/.codex", "/root/home/.agent", "/root/project"] {
            assert!(!path_is_inside_or_equal(apart, &identity_home), "{apart}");
        }
        assert_eq!(
            absolute_from("/root/project", "/root/home/x/../.codex/"),
            "/root/home/.codex"
        );
    }
}
