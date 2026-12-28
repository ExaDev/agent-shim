//! The `statusline` command on the real machine: it reads the client's payload from standard input and answers it, or gives it to the renderer the environment names.

use std::io::{Read, Write};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::entry::environment;
use agent_shim_core::headroom::{HeadroomGet, HeadroomTarget, SocketTrust};
use agent_shim_core::paths::{LayoutPaths, resolve_agent_shim_home};
use agent_shim_core::statusline_command::{
    Machine, NativeStatuslineOutcome, run_statusline_native,
};
use agent_shim_core::stores::providers::list_providers;
use agent_shim_door::provider_route::DoorConfigFs;
use agent_shim_door::state::RealDoorFs;
use agent_shim_host::{
    HourCycle, RealPorts, RealSocketTrust, UnixHeadroomGet, WallClock, format_wall_clock,
    is_time_zone, locale_of, memory_use, time_zone_of,
};
use serde_json::Value;

/// The zone the time is told in when the machine names none the zone database holds.
const FALLBACK_ZONE: &str = "UTC";
/// The locale the time is told in when the machine's is one no time can be written in.
const FALLBACK_LOCALE: &str = "en-US";
/// The largest answer read from a headroom proxy named by URL: a session's row is a few hundred bytes.
const MAX_HEADROOM_ANSWER_BYTES: usize = 1 << 20;

/// The status of a command refused for how it was asked.
const USAGE_STATUS: u8 = 2;

/// The registered name of the provider whose display name is `shown`.
fn provider_named(paths: &LayoutPaths, shown: &str) -> Option<String> {
    let fs = DoorConfigFs(Arc::new(RealDoorFs));
    list_providers(
        &fs,
        paths,
        &agent_shim_host::parse_url,
        &mut |name, message| {
            eprintln!("agent-shim: providers/{name}.json is invalid and was skipped: {message}");
        },
    )
    .ok()?
    .into_iter()
    .find(|entry| entry.provider.get("displayName").and_then(Value::as_str) == Some(shown))
    .map(|entry| entry.name)
}

/// Asks headroom over its unix socket, or over the network when `HEADROOM_PROXY_URL` names it.
struct RealHeadroomGet;

impl HeadroomGet for RealHeadroomGet {
    fn get(
        &self,
        target: &HeadroomTarget,
        request_path: &str,
        timeout_ms: u64,
    ) -> Option<(u16, String)> {
        let HeadroomTarget::Http(base) = target else {
            return UnixHeadroomGet.get(target, request_path, timeout_ms);
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        // Only a successful answer carries stats, and the fetch refuses every other status.
        let (_, body) = runtime
            .block_on(
                agent_shim_net::http_client::fetch_bytes_following_redirects(
                    &format!("{base}{request_path}"),
                    "agent-shim",
                    Duration::from_millis(timeout_ms),
                    MAX_HEADROOM_ANSWER_BYTES,
                ),
            )
            .ok()?;
        Some((200, String::from_utf8_lossy(&body).into_owned()))
    }
}

/// Writes `line` to standard output. A closed pipe is the reader's choice, not a failure of this command.
fn print_line(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.write_all(b"\n");
}

/// Runs the renderer `command` with `input` on its standard input and exits as it does.
fn render_externally(command: &str, input: &str) -> ExitCode {
    let spawned = Command::new("/bin/sh")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            eprintln!("agent-shim: cannot run the statusline renderer: {error}");
            return ExitCode::from(1);
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A renderer that does not read its input closes the pipe, which is not a failure of this call.
        let _ = stdin.write_all(input.as_bytes());
    }
    match child.wait() {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(0)).unwrap_or(1)),
        Err(_) => ExitCode::from(1),
    }
}

/// Runs `agent-shim statusline`.
pub fn run() -> ExitCode {
    let mut input = Vec::new();
    // A client that closes standard input without writing sends an empty payload, which draws the line from what the door knows alone.
    let _ = std::io::stdin().read_to_end(&mut input);
    let stdin = String::from_utf8_lossy(&input).into_owned();
    let env = environment();
    let home = env
        .get("HOME")
        .cloned()
        .filter(|home| !home.is_empty())
        .or_else(|| {
            if cfg!(windows) {
                env.get("USERPROFILE")
                    .cloned()
                    .filter(|home| !home.is_empty())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "/".to_owned());
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|dir| dir.into_os_string().into_string().ok())
        .unwrap_or_else(|| "/".to_owned());
    let lookup = |name: &str| env.get(name).cloned();
    let root = resolve_agent_shim_home(&lookup, &home, &|path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
    });
    let paths = LayoutPaths::build(&root);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| (elapsed.as_secs_f64() * 1000.0).floor());
    let zone = time_zone_of(&env)
        .filter(|zone| is_time_zone(zone))
        .unwrap_or_else(|| FALLBACK_ZONE.to_owned());
    let mut clock = WallClock {
        locale: locale_of(&env),
        time_zone: zone.clone(),
    };
    if format_wall_clock(now_ms, now_ms, &clock, false, HourCycle::Auto).is_err() {
        FALLBACK_LOCALE.clone_into(&mut clock.locale);
    }
    let ports = RealPorts::new(
        paths.statusline_dir.clone(),
        home.clone(),
        cwd.clone(),
        zone,
    );
    let wall_clock = |at: f64, now: f64, seconds: bool, cycle: &str| {
        let cycle = HourCycle::named(cycle).unwrap_or(HourCycle::Auto);
        format_wall_clock(at, now, &clock, seconds, cycle).unwrap_or_default()
    };
    let headroom: &dyn HeadroomGet = &RealHeadroomGet;
    let trust: &dyn SocketTrust = &RealSocketTrust;
    let run_program =
        |file: &str, args: &[&str]| agent_shim_core::ports::Ports::run(&ports, file, args, &cwd);
    let provider_name_of = |shown: &str| provider_named(&paths, shown);
    let machine = Machine {
        ports: &ports,
        headroom,
        socket_trust: trust,
        wall_clock: &wall_clock,
        memory_use: &|| memory_use(&run_program),
        is_time_zone: &is_time_zone,
        provider_name_of: &provider_name_of,
    };
    match run_statusline_native(&stdin, &env, &machine, &paths, now_ms, &cwd, &home) {
        Ok(NativeStatuslineOutcome::Print { output, warning }) => {
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            print_line(&output);
            ExitCode::SUCCESS
        }
        Ok(NativeStatuslineOutcome::RunExternalRenderer {
            command,
            stdin_json,
        }) => render_externally(&command, &stdin_json),
        // The only refusal is of settings the caller put in the environment.
        Err(message) => {
            eprintln!("agent-shim: {message}");
            ExitCode::from(USAGE_STATUS)
        }
    }
}
