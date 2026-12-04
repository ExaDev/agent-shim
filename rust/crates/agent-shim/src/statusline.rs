//! The `statusline` command on the real machine: it reads the client's payload from standard input, answers it natively when it can, and otherwise hands the whole call to the TypeScript build.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_shim_core::headroom::{HeadroomGet, SocketTrust};
use agent_shim_core::paths::{LayoutPaths, resolve_agent_shim_home};
use agent_shim_core::statusline_command::{Machine, Outcome, run_statusline};
use agent_shim_host::{
    HourCycle, RealPorts, RealSocketTrust, UnixHeadroomGet, WallClock, format_wall_clock,
    local_day, locale_of, memory_use, time_zone_of,
};

/// The environment variable naming the TypeScript executable a call is handed to when it is not answered natively.
const DELEGATE_VARIABLE: &str = "AGENT_SHIM_TS_EXECUTABLE";

fn environment() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Hands the call to the TypeScript executable with the same arguments and the standard input already read, exiting as it does.
pub fn delegate(args: &[String], stdin: &[u8], reason: &str) -> ExitCode {
    let Some(executable) = std::env::var_os(DELEGATE_VARIABLE).filter(|path| !path.is_empty())
    else {
        eprintln!(
            "agent-shim: this call needs the TypeScript implementation ({reason}), and this build has none: set {DELEGATE_VARIABLE} to its executable"
        );
        return ExitCode::from(1);
    };
    let spawned = Command::new(&executable)
        .args(args)
        .stdin(Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else {
        eprintln!("agent-shim: cannot run {}", executable.to_string_lossy());
        return ExitCode::from(1);
    };
    if let Some(mut input) = child.stdin.take() {
        // A child that does not read its input closes the pipe, which is not a failure of this call.
        let _ = input.write_all(stdin);
    }
    match child.wait() {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(_) => ExitCode::from(1),
    }
}

/// Runs `agent-shim statusline`: its output, or the TypeScript implementation's.
pub fn run(args: &[String]) -> ExitCode {
    let mut input = Vec::new();
    // A client that closes standard input without writing sends an empty payload, which draws the line from what the door knows alone.
    let _ = std::io::stdin().read_to_end(&mut input);
    let stdin = String::from_utf8_lossy(&input).into_owned();
    let env = environment();
    let home = env
        .get("HOME")
        .cloned()
        .filter(|home| !home.is_empty())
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
        .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
    let (Some(zone), locale) = (time_zone_of(&env), locale_of(&env)) else {
        return delegate(args, &input, "the time zone is not known");
    };
    let clock = WallClock {
        locale,
        time_zone: zone.clone(),
    };
    if format_wall_clock(now_ms, now_ms, &clock, false, HourCycle::Auto).is_err()
        || local_day(now_ms, &zone).is_err()
    {
        return delegate(
            args,
            &input,
            "the locale or time zone is not one this build knows",
        );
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
    let headroom: &dyn HeadroomGet = &UnixHeadroomGet;
    let trust: &dyn SocketTrust = &RealSocketTrust;
    let run_program =
        |file: &str, args: &[&str]| agent_shim_core::ports::Ports::run(&ports, file, args, &cwd);
    let machine = Machine {
        ports: &ports,
        headroom,
        socket_trust: trust,
        wall_clock: &wall_clock,
        memory_use: &|| memory_use(&run_program),
        is_time_zone: &agent_shim_host::is_time_zone,
    };
    match run_statusline(&stdin, &env, &machine, &paths, now_ms, &cwd, &home) {
        Outcome::Print(line) => {
            let mut stdout = std::io::stdout().lock();
            // A closed pipe is the reader's choice, not a failure of this command.
            let _ = stdout.write_all(line.as_bytes());
            let _ = stdout.write_all(b"\n");
            ExitCode::SUCCESS
        }
        Outcome::Delegate(reason) => delegate(args, &input, reason),
    }
}

/// Hands a command this build does not implement to the TypeScript executable, which reads the terminal itself.
pub fn delegate_command(args: &[String]) -> ExitCode {
    let Some(executable) = std::env::var_os(DELEGATE_VARIABLE).filter(|path| !path.is_empty())
    else {
        eprintln!(
            "agent-shim: `{}` is not implemented in this build, and no TypeScript executable is set in {DELEGATE_VARIABLE}",
            args.join(" ")
        );
        return ExitCode::from(1);
    };
    match Command::new(&executable).args(args).status() {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(_) => {
            eprintln!("agent-shim: cannot run {}", executable.to_string_lossy());
            ExitCode::from(1)
        }
    }
}
