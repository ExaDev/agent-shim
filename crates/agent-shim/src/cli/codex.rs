//! CLI handlers for `agent-shim codex status`, `login` and `logout`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use agent_shim_core::config_parse::parse_provider;
use agent_shim_core::doctor::{SIWC_PLAN_SCOPE, parse_siwc_file};
use agent_shim_core::path_join::join_path;
use agent_shim_door::codex::{
    CallbackListener, CodexAuthFs, LoopbackCallbackListener, RealCodexAuthFs, SiwcLoginPorts,
    SiwcPorts, SiwcStore, run_siwc_login, run_siwc_logout,
};
use agent_shim_door::real_port::{real_is_process_running, run_async_sync};
use agent_shim_door::state::{
    FrontDoorSessionSummary, FrontDoorState, RealDoorFs, list_front_door_sessions,
    read_front_door_state,
};
use agent_shim_host::parse_url;
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::{DnsConfig, DoorLookup};
use agent_shim_net::http_client::PooledHttpClient;
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::{Map, Value, json};

use crate::launcher::real_ports::resolve_claude_home;
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};

/// The Sign in with ChatGPT login's state: none yet, signed in (with who and when the access token lapses), or a file that cannot be read.
enum SignInStatus {
    None,
    SignedIn {
        email: Option<String>,
        plan_scope: bool,
        access_token_expires_at: f64,
    },
    Unreadable(String),
}

/// Everything `agent-shim codex status` reports, collected read-only.
struct CodexStatus {
    front_door: FrontDoorState,
    supervisor_alive: bool,
    sessions: Vec<(FrontDoorSessionSummary, bool)>,
    codex_providers: Vec<String>,
    sign_in: SignInStatus,
    usage_snapshot_path: String,
    usage_snapshot_exists: bool,
    log_path: String,
    log_exists: bool,
}

/// A file that is there and cannot be read fails the whole status, as it does in agent-shim 18; one that reads and is no sign-in file is reported.
fn read_sign_in_status(file: &str) -> Result<SignInStatus, CliError> {
    let Some(raw) = RealCodexAuthFs
        .read(Path::new(file))
        .map_err(CliError::Failure)?
    else {
        return Ok(SignInStatus::None);
    };
    Ok(match parse_siwc_file(&raw, file) {
        Ok(parsed) => match parsed.grant {
            None => SignInStatus::None,
            Some(grant) => SignInStatus::SignedIn {
                email: grant.email,
                plan_scope: grant.scopes.iter().any(|scope| scope == SIWC_PLAN_SCOPE),
                access_token_expires_at: grant.expires_at,
            },
        },
        Err(message) => SignInStatus::Unreadable(message),
    })
}

/// The names of the provider files whose kind is `codex`, sorted; a file that does not validate is skipped, since the point is to name what is served and not to fail a status read.
fn codex_provider_names(providers_dir: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(providers_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file = entry.file_name().to_string_lossy().into_owned();
            let name = file.strip_suffix(".json")?.to_owned();
            let raw = std::fs::read_to_string(entry.path()).ok()?;
            if raw.trim().is_empty() {
                return None;
            }
            let value: Value = serde_json::from_str(&raw).ok()?;
            let validated = parse_provider(&value, &parse_url).ok()?;
            (validated.get("kind").and_then(Value::as_str) == Some("codex")).then_some(name)
        })
        .collect();
    names.sort();
    names
}

fn collect_codex_status(ctx: &CliContext<'_>) -> Result<CodexStatus, CliError> {
    let fs = RealDoorFs;
    let paths = &ctx.paths;
    let front_door = read_front_door_state(&fs, Path::new(&paths.frontdoor_state_file), false)
        .ok()
        .flatten()
        .unwrap_or_default();
    let supervisor_alive = front_door
        .supervisor_pid
        .is_some_and(real_is_process_running);
    let sessions = list_front_door_sessions(&fs, Path::new(&paths.frontdoor_sessions_dir))
        .map_err(|err| {
            CliError::Failure(format!(
                "could not list {}: {err}",
                paths.frontdoor_sessions_dir
            ))
        })?
        .into_iter()
        .map(|session| {
            let alive = real_is_process_running(session.pid);
            (session, alive)
        })
        .collect();
    let home = ctx.home.to_string_lossy();
    let usage_snapshot_path = join_path(&resolve_claude_home(&ctx.env, &home), "codex-quota.json");
    let sign_in = read_sign_in_status(&paths.chatgpt_sign_in_file)?;
    let usage_snapshot_exists = RealCodexAuthFs
        .read(Path::new(&usage_snapshot_path))
        .map_err(CliError::Failure)?
        .is_some();
    Ok(CodexStatus {
        front_door,
        supervisor_alive,
        sessions,
        codex_providers: codex_provider_names(&paths.providers_dir),
        sign_in,
        usage_snapshot_exists,
        usage_snapshot_path,
        log_path: paths.frontdoor_log_path.clone(),
        log_exists: std::fs::symlink_metadata(&paths.frontdoor_log_path).is_ok(),
    })
}

fn format_sign_in(sign_in: &SignInStatus) -> String {
    match sign_in {
        SignInStatus::None => {
            "chatgpt sign-in: not signed in (run `agent-shim codex login`)".to_owned()
        }
        SignInStatus::Unreadable(message) => format!("chatgpt sign-in: {message}"),
        SignInStatus::SignedIn {
            email, plan_scope, ..
        } => format!(
            "chatgpt sign-in: signed in{}{}",
            email
                .as_ref()
                .map_or_else(String::new, |email| format!(" as {email}")),
            if *plan_scope {
                ""
            } else {
                ", WITHOUT permission to use your ChatGPT plan (run `agent-shim codex login` again and allow it)"
            }
        ),
    }
}

fn format_codex_status(status: &CodexStatus) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(match status.front_door.supervisor_pid {
        None => "front door: not running".to_owned(),
        Some(pid) => format!(
            "front door: supervisor pid {pid} ({})",
            if status.supervisor_alive {
                "alive"
            } else {
                "NOT running"
            }
        ),
    });
    lines.push(match status.front_door.port {
        None => format!(
            "listener: not running{}",
            status
                .front_door
                .last_port
                .map_or_else(String::new, |port| format!(
                    " (next start on 127.0.0.1:{port})"
                ))
        ),
        Some(port) => format!(
            "listener: front door on 127.0.0.1:{port}, serving codex providers under /providers/<name>"
        ),
    });
    lines.push(if status.codex_providers.is_empty() {
        "codex providers: none defined".to_owned()
    } else {
        format!("codex providers: {}", status.codex_providers.join(", "))
    });
    if status.sessions.is_empty() {
        lines.push("sessions: none".to_owned());
    } else {
        let pids: Vec<String> = status
            .sessions
            .iter()
            .map(|(session, alive)| {
                format!("{}{}", session.pid, if *alive { "" } else { " (dead)" })
            })
            .collect();
        lines.push(format!(
            "sessions: {} registered ({})",
            status.sessions.len(),
            pids.join(", ")
        ));
    }
    if let Some(error) = &status.front_door.last_error {
        lines.push(format!("last error: {error}"));
    }
    lines.push(format_sign_in(&status.sign_in));
    lines.push(format!(
        "usage snapshot: {}{}",
        status.usage_snapshot_path,
        if status.usage_snapshot_exists {
            ""
        } else {
            " (not created yet)"
        }
    ));
    lines.push(format!(
        "daemon log: {}{}",
        status.log_path,
        if status.log_exists {
            ""
        } else {
            " (not created yet)"
        }
    ));
    lines
}

fn sign_in_json(sign_in: &SignInStatus) -> Value {
    match sign_in {
        SignInStatus::None => json!({ "state": "none" }),
        SignInStatus::Unreadable(message) => json!({ "state": "unreadable", "message": message }),
        SignInStatus::SignedIn {
            email,
            plan_scope,
            access_token_expires_at,
        } => {
            let mut object = Map::new();
            object.insert("state".to_owned(), json!("signed-in"));
            if let Some(email) = email {
                object.insert("email".to_owned(), json!(email));
            }
            object.insert("planScope".to_owned(), json!(plan_scope));
            object.insert(
                "accessTokenExpiresAt".to_owned(),
                json!(access_token_expires_at),
            );
            Value::Object(object)
        }
    }
}

fn status_json(status: &CodexStatus) -> Value {
    let sessions: Vec<Value> = status
        .sessions
        .iter()
        .map(|(session, alive)| {
            let mut object = Map::new();
            object.insert("pid".to_owned(), json!(session.pid));
            object.insert("startedAt".to_owned(), json!(session.started_at));
            if let Some(supervisor_pid) = session.supervisor_pid {
                object.insert("supervisorPid".to_owned(), json!(supervisor_pid));
            }
            object.insert("alive".to_owned(), json!(alive));
            Value::Object(object)
        })
        .collect();
    json!({
        "frontDoor": status.front_door.to_json(),
        "supervisorAlive": status.supervisor_alive,
        "sessions": sessions,
        "codexProviders": status.codex_providers,
        "signIn": sign_in_json(&status.sign_in),
        "usageSnapshotPath": status.usage_snapshot_path,
        "usageSnapshotExists": status.usage_snapshot_exists,
        "logPath": status.log_path,
        "logExists": status.log_exists,
    })
}

/// The command that opens `url` in the system browser.
fn browser_command(url: &str) -> (&'static str, Vec<&str>) {
    if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("cmd", vec!["/c", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    }
}

/// Opens the system browser at `url`, in a process group of its own so the sign-in never waits on it and a signal to the sign-in leaves it open.
fn open_in_browser(url: &str) -> Result<(), String> {
    let (file, args) = browser_command(url);
    let mut command = std::process::Command::new(file);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command.spawn().map(drop).map_err(|error| {
        format!(
            "spawn {file} {}",
            if error.kind() == std::io::ErrorKind::NotFound {
                "ENOENT".to_owned()
            } else {
                error.to_string()
            }
        )
    })
}

/// The real ports for a sign-in or sign-out: the sign-in file and this process's own HTTP client, with a temporary file suffix no other process shares.
fn siwc_session(file: PathBuf) -> (Arc<SiwcStore>, Arc<SiwcPorts>) {
    let lookup = Arc::new(DoorLookup::with_config(
        DnsConfig::system().unwrap_or_default(),
    ));
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    let siwc = Arc::new(SiwcPorts::with_pooled_http(Arc::new(
        PooledHttpClient::new(dialer),
    )));
    let store = Arc::new(SiwcStore::new(
        file,
        Arc::new(RealCodexAuthFs),
        Arc::clone(&siwc),
        format!("{}.{}", std::process::id(), random_uuid_v4()),
    ));
    (store, siwc)
}

/// `agent-shim codex login`: signs in through the browser and stores the grant.
fn login(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json = parsed.flag("json");
    let open = !parsed.is_negated("open");
    let file = PathBuf::from(&ctx.paths.chatgpt_sign_in_file);
    let result = run_async_sync(move || async move {
        let (store, siwc) = siwc_session(file);
        let ports = SiwcLoginPorts {
            store,
            siwc,
            listen: Arc::new(|port, state| {
                Box::pin(async move {
                    let listener = LoopbackCallbackListener::bind(port, state).await?;
                    Ok(Box::new(listener) as Box<dyn CallbackListener>)
                })
            }),
            open_browser: Arc::new(open_in_browser),
            // Under `--json` the output is the one result object, so neither the address nor the note of a second attempt is printed.
            print: Arc::new(move |line| {
                if !json {
                    println!("{line}");
                }
            }),
        };
        run_siwc_login(&ports, open).await
    })
    .map_err(|error| CliError::Failure(error.to_string()))?;
    if json {
        print_json(
            &mut ctx.io,
            &json!({ "action": "login", "email": result.email, "sub": result.sub }),
        );
    } else {
        ctx.io.out_line(&format!(
            "Signed in{}. Set \"codex\": {{ \"login\": \"chatgpt-sign-in\" }} on a codex provider to use it.",
            result
                .email
                .map_or_else(String::new, |email| format!(" as {email}"))
        ));
    }
    Ok(())
}

/// `agent-shim codex logout`: revokes the sign-in at the issuer and removes it from this machine.
fn logout(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let file = PathBuf::from(&ctx.paths.chatgpt_sign_in_file);
    let result = run_async_sync(move || async move {
        let (store, siwc) = siwc_session(file);
        run_siwc_logout(&store, &siwc).await
    })
    .map_err(|error| CliError::Failure(error.to_string()))?;
    if parsed.flag("json") {
        print_json(
            &mut ctx.io,
            &json!({ "action": "logout", "hadGrant": result.had_grant, "revoked": result.revoked }),
        );
    } else {
        ctx.io.out_line(if !result.had_grant {
            "Not signed in."
        } else if result.revoked {
            "Signed out and revoked the login at OpenAI."
        } else {
            "Signed out here, but OpenAI could not be told to revoke the login: revoke it in ChatGPT settings."
        });
    }
    Ok(())
}

/// Runs `agent-shim codex status`, `login` or `logout`. Returns `Ok(false)` for any other word.
///
/// # Errors
///
/// `status` fails only on a sign-in file or usage snapshot that is there and cannot be read. `login` and `logout` fail on a sign-in file that is not one or cannot be read or written, and `login` on a sign-in that is refused or not finished.
pub fn handle_codex(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    match parsed.path.get(2).copied() {
        Some("login") => login(parsed, ctx)?,
        Some("logout") => logout(parsed, ctx)?,
        Some("status") => {
            let status = collect_codex_status(ctx)?;
            if parsed.flag("json") {
                print_json(&mut ctx.io, &status_json(&status));
            } else {
                for line in format_codex_status(&status) {
                    ctx.io.out_line(&line);
                }
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}
