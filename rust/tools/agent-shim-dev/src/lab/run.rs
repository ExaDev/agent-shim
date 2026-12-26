//! The effects of the lab: its directory, its tmux server, the processes in it, and their teardown.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::sha256::hex;
use agent_shim_net::x509::random_bytes;
use agent_shim_os::process::{OsSignal, is_pid_alive, parent_table, send_signal};
use serde_json::json;

use super::pure::{
    self, DoorState, Env, PaneState, Route, State, base_env, door_state, git_egress,
    launch_variables, layout, non_loopback_sockets, pane_command, pane_state, read_capture,
    shell_quote,
};
use crate::free_port;
use crate::js;

const USAGE: &str = "usage: agent-shim-dev rc-self-host-lab up|check|down --dir <lab-dir> [--claude-version <v>] [--route launched|supervised|self-hosted] [--claude-binary <file>] [--agent-shim <file>] [--keep]";

/// The identity the lab creates and launches: one per lab home, so the name needs no uniqueness of its own.
const IDENTITY: &str = "lab";
/// The pool the supervised route launches through: the lab identity its one member, with `resumeOnLimit` so its launches run under a supervisor.
const POOL: &str = "lab-pool";
/// The provider file the lab writes, naming the mock provider.
const PROVIDER: &str = "mock";
/// The lab's tmux socket, inside the lab directory: a socket in tmux's shared directory under /tmp outlives the server once its panes have exited, and this one goes with the lab.
const TMUX_SOCKET_FILE: &str = "tmux.sock";
const MOCK_SESSION: &str = "mock";
const CLI_SESSION: &str = "cc";
/// The CLI pane's size: wide enough that the status lines the lab reads are never wrapped.
const PANE_COLUMNS: &str = "200";
const PANE_ROWS: &str = "50";
/// Where the launcher looks for installed Claude Code versions, relative to HOME.
const VERSIONS_PATH: &str = ".local/share/claude/versions";
/// The CLI's debug log inside the lab directory.
const DEBUG_LOG_FILE: &str = "claude-debug.txt";
/// How often the lab polls the pane, the logs and the state file while it waits: a person-scale cadence, since every wait is on a process start.
const POLL: Duration = Duration::from_secs(1);
/// The longest any one start-up wait lasts before the lab gives up loudly: the CLI's start on a heavily loaded machine is the slowest step, and it has been seen to take tens of seconds.
const START_DEADLINE: Duration = Duration::from_secs(180);
/// How long teardown gives each process to exit after SIGTERM before sending SIGKILL: the door drains its tunnels first.
const STOP_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Options {
    command: String,
    dir: String,
    claude_version: String,
    route: Route,
    claude_binary: Option<String>,
    agent_shim: Option<String>,
    keep: bool,
}

/// `value` as an absolute, normalised path.
pub fn resolve(value: &str) -> Result<String, String> {
    let absolute =
        std::path::absolute(value).map_err(|error| format!("cannot resolve {value}: {error}"))?;
    Ok(agent_shim_core::path_join::resolve_absolute(
        &absolute.to_string_lossy(),
    ))
}

fn parse_options(args: &[String]) -> Option<Options> {
    let (command, rest) = args.split_first()?;
    if !["up", "check", "down"].contains(&command.as_str()) {
        return None;
    }
    let mut dir = None;
    let mut claude_version = pure::PINNED_CLAUDE_VERSION.to_owned();
    let mut route = Route::Launched;
    let mut claude_binary = None;
    let mut agent_shim = None;
    let mut keep = false;
    let mut rest = rest.iter();
    while let Some(flag) = rest.next() {
        if flag == "--keep" {
            keep = true;
            continue;
        }
        let value = rest.next()?;
        match flag.as_str() {
            "--dir" => dir = Some(resolve(value).ok()?),
            "--claude-version" => claude_version.clone_from(value),
            "--claude-binary" => claude_binary = Some(resolve(value).ok()?),
            "--agent-shim" => agent_shim = Some(resolve(value).ok()?),
            "--route" => route = Route::parse(value)?,
            _ => return None,
        }
    }
    Some(Options {
        command: command.clone(),
        dir: dir?,
        claude_version,
        route,
        claude_binary,
        agent_shim,
        keep,
    })
}

/// Runs one command to completion with the lab's environment, failing loudly with its own output when it fails. Output is captured, never echoed: the lab prints only what it chooses to.
fn run_in(env: &Env, command: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(command)
        .args(args)
        .env_clear()
        .envs(env)
        .output()
        .map_err(|error| format!("cannot run {command}: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let code = output
            .status
            .code()
            .map_or_else(|| "null".to_owned(), |code| code.to_string());
        return Err(format!(
            "{command} {} exited {code}: {said}",
            args.join(" ")
        ));
    }
    Ok(stdout)
}

fn tmux(socket: &str, env: &Env, args: &[&str]) -> Result<String, String> {
    run_in(env, "tmux", &[&["-S", socket], args].concat())
}

/// Polls until `probe` answers a value, or fails naming what it waited for.
fn wait_for<T>(
    what: &str,
    mut probe: impl FnMut() -> Result<Option<T>, String>,
) -> Result<T, String> {
    let deadline = Instant::now() + START_DEADLINE;
    while Instant::now() < deadline {
        if let Some(value) = probe()? {
            return Ok(value);
        }
        std::thread::sleep(POLL);
    }
    Err(format!("timed out waiting for {what}"))
}

fn read_if_exists(file: &str) -> String {
    std::fs::read(file)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn read_state(dir: &str) -> Result<State, String> {
    let file = format!("{dir}/{}", pure::STATE_FILE);
    let text =
        std::fs::read_to_string(&file).map_err(|error| format!("cannot read {file}: {error}"))?;
    State::parse(&text).ok_or_else(|| format!("{file} is not a lab state file"))
}

/// The pid and every descendant of it alive now (the CLI's launcher spawns the real CLI, which spawns its own helpers).
fn with_descendants(root: u32) -> Result<Vec<u32>, String> {
    let table = parent_table().ok_or("cannot read the process table")?;
    let mut found = vec![root];
    let mut at = 0;
    while let Some(&parent) = found.get(at) {
        found.extend(
            table
                .iter()
                .filter(|&(pid, of)| *of == parent && !found.contains(pid))
                .map(|(&pid, _)| pid)
                .collect::<Vec<_>>(),
        );
        at += 1;
    }
    Ok(found)
}

/// The pane's own process, the shell tmux started the pane's command as.
fn pane_pid(socket: &str, env: &Env, session: &str) -> Result<u32, String> {
    let shown = tmux(
        socket,
        env,
        &["display-message", "-p", "-t", session, "#{pane_pid}"],
    )?;
    shown
        .trim()
        .parse()
        .ok()
        .filter(|&pid| pid > 0)
        .ok_or_else(|| format!("tmux named no pane pid for {session}"))
}

fn has_server(socket: &str, env: &Env) -> bool {
    tmux(socket, env, &["has-session"]).is_ok()
}

/// The leak checks, printed; answers whether all are clean.
fn check(state: &State) -> Result<bool, String> {
    let capture_path = format!(
        "{}/frontdoor-capture.jsonl",
        LayoutPaths::build(&state.home).logs_dir
    );
    let mut clean = true;
    if Path::new(&capture_path).exists() {
        let verdict = read_capture(&read_if_exists(&capture_path))?;
        if verdict.leaks.is_empty() {
            let refused = if verdict.refused_tunnels.is_empty() {
                String::new()
            } else {
                format!("; refused {}", verdict.refused_tunnels.join(", "))
            };
            println!(
                "capture check: clean ({} records, nothing forwarded upstream, no tunnel dialled{refused})",
                verdict.records
            );
        } else {
            clean = false;
            eprintln!(
                "rc-self-host-lab: LEAK: the lab door's capture shows {} request(s) leaving the machine:",
                verdict.leaks.len()
            );
            for leak in &verdict.leaks {
                eprintln!("  {}: {}", leak.kind, leak.detail);
            }
        }
    } else {
        clean = false;
        eprintln!(
            "rc-self-host-lab: no capture at {capture_path}; the lab door never recorded anything, so nothing can be said to have stayed local"
        );
    }
    let lab_dir = agent_shim_core::path_join::dirname(&state.home);
    let debug_log = read_if_exists(&format!("{lab_dir}/{DEBUG_LOG_FILE}"));
    let cloned = git_egress(&debug_log);
    if cloned.is_empty() {
        println!("git check: clean (the CLI's debug log names no repository git reached)");
    } else {
        clean = false;
        eprintln!(
            "rc-self-host-lab: LEAK: the CLI's git reached {}",
            cloned.join(", ")
        );
    }
    let mut pids = Vec::new();
    for pid in [state.door_pid, state.cli_pid, state.mock_pid] {
        if is_pid_alive(pid) {
            pids.extend(with_descendants(pid)?);
        }
    }
    if !pids.is_empty() {
        let listed = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        // lsof exits 1 when it finds no network file at all, which for these pids means no socket to report: the outcome a clean lab can have.
        let output = Command::new("lsof")
            .args(["-nP", "-a", "-p", &listed, "-i", "-F", "n"])
            .output()
            .map_err(|error| format!("cannot run lsof: {error}"))?;
        let fields = String::from_utf8_lossy(&output.stdout);
        let remote = non_loopback_sockets(&fields);
        if remote.is_empty() {
            println!(
                "socket check: clean (every socket of {} lab processes is loopback)",
                pids.len()
            );
        } else {
            clean = false;
            eprintln!(
                "rc-self-host-lab: LEAK: lab processes hold sockets off this machine: {}",
                remote.join(", ")
            );
        }
    }
    Ok(clean)
}

/// Stops one process tree by pid: SIGTERM to every member, then SIGKILL to any still alive at the deadline.
fn stop_tree(root: u32, what: &str) -> Result<(), String> {
    if !is_pid_alive(root) {
        return Ok(());
    }
    let members = with_descendants(root)?;
    let signal = |pid: u32, signal: OsSignal| {
        // A process that exits between the liveness check and the signal needs none.
        if let Err(error) = send_signal(pid, signal)
            && is_pid_alive(pid)
        {
            eprintln!("rc-self-host-lab: cannot signal {pid}: {error}");
        }
    };
    for &pid in members.iter().filter(|&&pid| is_pid_alive(pid)) {
        signal(pid, OsSignal::Term);
    }
    let deadline = Instant::now() + STOP_DEADLINE;
    while members.iter().any(|&pid| is_pid_alive(pid)) && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    let survivors: Vec<u32> = members
        .into_iter()
        .filter(|&pid| is_pid_alive(pid))
        .collect();
    for &pid in &survivors {
        signal(pid, OsSignal::Kill);
    }
    if !survivors.is_empty() {
        let listed = survivors
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("rc-self-host-lab: {what} (pids {listed}) ignored SIGTERM and was killed");
    }
    Ok(())
}

fn write_new(path: &str, content: &[u8], mode: u32) -> Result<(), String> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .and_then(|mut file| file.write_all(content))
        .map_err(|error| format!("cannot write {path}: {error}"))
}

fn create_dir(path: &str) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|error| format!("cannot create {path}: {error}"))
}

/// What `up` starts, in order, so a failed start can be undone.
struct Lab<'a> {
    options: &'a Options,
    agent_shim: String,
    paths: LayoutPaths,
    env: Env,
    socket: String,
}

impl Lab<'_> {
    fn agent_shim(&self, args: &[&str]) -> Result<String, String> {
        run_in(&self.env, &self.agent_shim, args)
    }

    fn start(&self, started: &mut Vec<u32>) -> Result<State, String> {
        let dir = &self.options.dir;
        let roots = layout(dir);
        let (env, socket) = (&self.env, self.socket.as_str());
        // The mock provider checks every request carries the provider file's own credential, so the lab mints one: random, lab-only, read by the mock from a file rather than its command line.
        let mock_port = free_port()?;
        let token_file = format!("{dir}/mock.token");
        let token = hex(&random_bytes(16).map_err(|error| error.to_string())?);
        write_new(&token_file, token.as_bytes(), 0o600)?;
        create_dir(&self.paths.providers_dir)?;
        let provider = json!({"displayName": "rc-self-host-lab mock", "baseUrl": format!("http://127.0.0.1:{mock_port}"), "credential": {"sources": [{"literal": token}]}});
        write_new(
            &format!("{}/{PROVIDER}.json", self.paths.providers_dir),
            js::stringify(&provider).as_bytes(),
            0o600,
        )?;

        let mock_log = format!("{dir}/mock.log");
        let tool = std::env::current_exe().map_err(|error| error.to_string())?;
        let mock = format!(
            "RC_MOCK_TOKEN=$(cat {}) exec {} rc-mock-provider --port {mock_port} >> {} 2>&1",
            shell_quote(&token_file),
            shell_quote(&tool.to_string_lossy()),
            shell_quote(&mock_log)
        );
        tmux(
            socket,
            env,
            &["new-session", "-d", "-s", MOCK_SESSION, "-c", dir, &mock],
        )?;
        wait_for("the mock provider to listen", || {
            Ok(read_if_exists(&mock_log)
                .contains("listening")
                .then_some(()))
        })?;
        // The pane's shell execs the mock, so the pane's pid is the mock's.
        let mock_pid = pane_pid(socket, env, MOCK_SESSION)?;
        started.push(mock_pid);
        // A pane whose process exits stays on the server, so a CLI that exits during start-up leaves its last screen for the failure to show.
        tmux(socket, env, &["set-option", "-g", "remain-on-exit", "on"])?;

        let debug_log = format!("{dir}/{DEBUG_LOG_FILE}");
        let target = if self.options.route == Route::Supervised {
            format!("@pool:{POOL}")
        } else {
            format!("@{IDENTITY}")
        };
        let launch = launch_variables(free_port()?);
        let command = pane_command(
            &launch,
            &[
                &self.agent_shim,
                "run",
                &target,
                "--claude-version",
                &self.options.claude_version,
                "--provider",
                PROVIDER,
                "--remote-control",
                "--debug-file",
                &debug_log,
            ],
        );
        tmux(
            socket,
            env,
            &[
                "new-session",
                "-d",
                "-s",
                CLI_SESSION,
                "-x",
                PANE_COLUMNS,
                "-y",
                PANE_ROWS,
                "-c",
                &roots.work,
                &command,
            ],
        )?;
        let cli_pid = pane_pid(socket, env, CLI_SESSION)?;
        started.push(cli_pid);
        wait_for("Remote Control to come up in the CLI pane", || {
            let pane = tmux(socket, env, &["capture-pane", "-p", "-t", CLI_SESSION])?;
            let state = pane_state(&pane);
            let keys: &[&str] = match state {
                // The trust prompt's default is "No, exit": the lab moves to "Yes" before confirming.
                PaneState::Trust => &["Down", "Enter"],
                PaneState::Confirm => &["Enter"],
                PaneState::Active | PaneState::Starting => &[],
            };
            for key in keys {
                tmux(socket, env, &["send-keys", "-t", CLI_SESSION, key])?;
            }
            if !is_pid_alive(cli_pid) {
                return Err(format!(
                    "the CLI pane exited before Remote Control came up; its last screen:\n{pane}"
                ));
            }
            Ok((state == PaneState::Active).then_some(()))
        })?;

        if self.options.route == Route::SelfHosted {
            // The launch recorded where its control plugin listens before the CLI started; with that record gone the door has no in-process channel into the session, and its own surface is the route it takes. The lab home holds no other launch, so every record in it is this one's.
            let records: Vec<PathBuf> = std::fs::read_dir(&self.paths.launch_control_dir)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            if records.is_empty() {
                return Err(format!(
                    "the launch recorded no control plugin in {}, so the self-hosted route cannot be told apart from a launch that loads none",
                    self.paths.launch_control_dir
                ));
            }
            for record in records {
                let removed = if record.is_dir() {
                    std::fs::remove_dir_all(&record)
                } else {
                    std::fs::remove_file(&record)
                };
                removed.map_err(|error| format!("cannot remove {}: {error}", record.display()))?;
            }
        }

        let door: DoorState = wait_for("the lab door's state file", || {
            Ok(door_state(&read_if_exists(
                &self.paths.frontdoor_state_file,
            )))
        })?;
        let session_id = wait_for("the door to log the Remote Control session", || {
            Ok(pure::session_id(&read_if_exists(
                &self.paths.frontdoor_log_path,
            )))
        })?;
        Ok(State {
            socket: socket.to_owned(),
            home: roots.home,
            session_id,
            agent_shim: self.agent_shim.clone(),
            door_pid: door.supervisor_pid,
            cli_pid,
            mock_pid,
        })
    }

    fn report(&self, state: &State, door: DoorState) {
        let dir = &self.options.dir;
        println!("lab dir:        {dir}");
        println!(
            "tmux socket:    {} (attach: tmux -S {} attach -t {CLI_SESSION})",
            state.socket,
            shell_quote(&state.socket)
        );
        println!("door url:       https://127.0.0.1:{}", door.port);
        println!("door ca:        {}/ca.pem", self.paths.frontdoor_ca_dir);
        println!(
            "control token:  {}",
            self.paths.frontdoor_control_token_file
        );
        println!("session id:     {}", state.session_id);
        println!("claude version: {}", self.options.claude_version);
        println!("route:          {}", self.options.route.as_str());
        println!(
            "capture:        {}/frontdoor-capture.jsonl",
            self.paths.logs_dir
        );
        println!("cli debug log:  {dir}/{DEBUG_LOG_FILE}");
        println!(
            "pids:           door {}, cli pane {}, mock {}",
            state.door_pid, state.cli_pid, state.mock_pid
        );
        println!(
            "agent-shim:     env -u CLAUDE_CONFIG_DIR AGENT_SHIM_NATIVE=1 AGENT_SHIM_HOME={} {} frontdoor rc ...",
            shell_quote(&state.home),
            shell_quote(&self.agent_shim)
        );
    }
}

/// Fills the lab directory: its roots, the ssh stand-in and the Claude Code versions its HOME holds.
fn prepare(options: &Options) -> Result<(), String> {
    let roots = layout(&options.dir);
    for directory in [
        &roots.home,
        &roots.claude_home,
        &roots.work,
        &roots.tmp_dir,
        &roots.stub_bin,
    ] {
        create_dir(directory)?;
    }
    write_new(
        &format!("{}/ssh", roots.stub_bin),
        pure::SSH_STAND_IN.as_bytes(),
        0o700,
    )?;
    // The launcher finds Claude Code versions under HOME, and the lab's HOME is its own. A binary the caller names is the one version it holds, under the version's own name as Claude Code's installer lays them out; otherwise the operator's installed versions are linked in, the one thing of the operator's the lab's home then holds.
    let versions = format!("{}/{VERSIONS_PATH}", roots.user_home);
    create_dir(&agent_shim_core::path_join::dirname(&versions))?;
    match &options.claude_binary {
        None => {
            let installed = std::env::home_dir()
                .ok_or("there is no home directory")?
                .join(VERSIONS_PATH);
            std::os::unix::fs::symlink(installed, &versions)
                .map_err(|error| format!("cannot link {versions}: {error}"))?;
        }
        Some(binary) => {
            create_dir(&versions)?;
            // A copy, cloned where the filesystem can: the launcher takes only regular files from a versions directory, as the installer leaves them, so a link is not found.
            let installed = format!("{versions}/{}", options.claude_version);
            std::fs::copy(binary, &installed)
                .map_err(|error| format!("cannot copy {binary}: {error}"))?;
            std::fs::set_permissions(
                &installed,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn up(options: &Options, operator: &Env) -> Result<bool, String> {
    let dir = &options.dir;
    if Path::new(dir).exists() {
        return Err(format!(
            "{dir} already exists; a lab starts from an empty directory so nothing of an earlier one is reused"
        ));
    }
    let agent_shim = match &options.agent_shim {
        Some(named) => named.clone(),
        None => std::env::current_exe()
            .map_err(|error| error.to_string())?
            .with_file_name("agent-shim")
            .to_string_lossy()
            .into_owned(),
    };
    if !Path::new(&agent_shim).exists() {
        return Err(format!(
            "{agent_shim} is missing; build it with sh scripts/rust.sh build -p agent-shim"
        ));
    }
    prepare(options)?;
    let roots = layout(dir);
    let lab = Lab {
        options,
        agent_shim,
        paths: LayoutPaths::build(&roots.home),
        env: base_env(operator, &roots),
        socket: format!("{dir}/{TMUX_SOCKET_FILE}"),
    };
    lab.agent_shim(&["identity", "add", IDENTITY])?;
    lab.agent_shim(&["frontdoor", "rc", "selfhost", "mint", IDENTITY])?;
    if options.route == Route::Supervised {
        lab.agent_shim(&[
            "pool",
            "add",
            POOL,
            "--identity",
            IDENTITY,
            "--resume-on-limit",
        ])?;
    }
    // Everything started from here on is stopped again if the lab fails to come up, so a failed start leaves nothing running.
    let mut started = Vec::new();
    let outcome = lab.start(&mut started).and_then(|state| {
        let file = format!("{dir}/{}", pure::STATE_FILE);
        std::fs::write(&file, js::stringify_pretty(&state.to_json()))
            .map_err(|error| format!("cannot write {file}: {error}"))?;
        let door = door_state(&read_if_exists(&lab.paths.frontdoor_state_file))
            .ok_or("the lab door's state file is gone")?;
        lab.report(&state, door);
        check(&state)
    });
    if outcome.is_err() {
        for pid in started {
            stop_tree(pid, "a process the failed start left")?;
        }
        if let Some(door) = door_state(&read_if_exists(&lab.paths.frontdoor_state_file)) {
            stop_tree(door.supervisor_pid, "the lab door")?;
        }
        if has_server(&lab.socket, &lab.env) {
            tmux(&lab.socket, &lab.env, &["kill-server"])?;
        }
    }
    outcome
}

fn down(options: &Options, operator: &Env) -> Result<bool, String> {
    let state = read_state(&options.dir)?;
    let env = base_env(operator, &layout(&options.dir));
    let clean = check(&state)?;
    stop_tree(state.cli_pid, "the CLI")?;
    stop_tree(state.mock_pid, "the mock provider")?;
    // The door outlives its launch by design (it idles down on its own clock), so it is stopped by the pid its state file named at up, and only when that file still names it: a recycled pid is never signalled.
    let paths = LayoutPaths::build(&state.home);
    let current = door_state(&read_if_exists(&paths.frontdoor_state_file));
    if current.is_some_and(|door| door.supervisor_pid == state.door_pid) {
        stop_tree(state.door_pid, "the lab door")?;
    }
    // The panes are empty once their processes are gone; the lab's tmux server holds nothing else, so it goes with them.
    if has_server(&state.socket, &env) {
        tmux(&state.socket, &env, &["kill-server"])?;
    }
    // The server removes its own socket as it stops, so it may be gone already.
    if let Err(error) = std::fs::remove_file(&state.socket)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("cannot remove {}: {error}", state.socket));
    }
    let dir = &options.dir;
    if options.keep {
        println!("lab stopped; {dir} kept");
    } else {
        std::fs::remove_dir_all(dir).map_err(|error| format!("cannot remove {dir}: {error}"))?;
        println!("lab stopped and {dir} removed");
    }
    Ok(clean)
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(options) = parse_options(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let operator: Env = std::env::vars().collect();
    let operator_home = std::env::home_dir().unwrap_or_default();
    if let Some(refusal) = pure::refusal(&operator, &options.dir, &operator_home.to_string_lossy())
    {
        eprintln!("rc-self-host-lab: refusing to run: {refusal}");
        return ExitCode::from(2);
    }
    let outcome = match options.command.as_str() {
        "up" => up(&options, &operator),
        "down" => down(&options, &operator),
        _ => read_state(&options.dir).and_then(|state| check(&state)),
    };
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(fault) => {
            eprintln!("rc-self-host-lab: {fault}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_need_a_known_command_and_a_directory() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        let options =
            parse_options(&words("up --dir /a/b/../lab --route self-hosted --keep")).unwrap();
        assert_eq!(
            (options.dir.as_str(), options.route, options.keep),
            ("/a/lab", Route::SelfHosted, true)
        );
        assert_eq!(options.claude_version, pure::PINNED_CLAUDE_VERSION);
        for refused in [
            "up",
            "start --dir /lab",
            "up --dir /lab --route native",
            "up --dir",
            "up --dir /lab --nope x",
        ] {
            assert!(parse_options(&words(refused)).is_none(), "{refused}");
        }
    }
}
