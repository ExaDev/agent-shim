//! The pure half of the lab: the environment a lab process starts with, the reading of the lab door's capture for anything that left the machine, and the reading of the CLI's pane and the door's log and state. Everything here takes text and returns values, so the rules the lab enforces are tested without a door, a CLI or tmux.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::js;

/// The only variables a lab process inherits from the environment that runs the lab: enough for a shell, the toolchains on `PATH` and a terminal, and nothing that names an account, a configuration directory, a proxy or a credential. Everything else is left behind on purpose: an inherited `CLAUDE_CONFIG_DIR` makes the launched CLI run as the operator's real login (ExaDev/agent-shim#725), an inherited `HTTPS_PROXY` would route the CLI around the lab door, and the session running the lab carries provider keys of its own.
pub const INHERITED_VARIABLES: [&str; 6] = ["PATH", "USER", "LOGNAME", "SHELL", "LANG", "TERM"];

#[cfg(unix)]
/// The Claude Code version the lab runs unless told otherwise: the release the self-hosted surface's protocol and the isolation work were verified against. A pin the machine does not have installed fails the launch loudly rather than falling back to another version.
pub const PINNED_CLAUDE_VERSION: &str = "2.1.319";

#[cfg(unix)]
/// The lab's state file inside the lab directory: what `up` records and `check`, `down` and a caller driving the lab's session read back.
pub const STATE_FILE: &str = "lab.json";

/// The script the lab's `ssh` stand-in runs: it fails the way a refused connection does (exit 255) without opening one. The CLI probes `ssh -T git@github.com` itself before it clones a plugin marketplace, outside git and so outside `GIT_SSH_COMMAND`, and OpenSSH reads `~/.ssh` from the passwd entry rather than `HOME`, so only a stand-in found first on `PATH` keeps that probe from reaching GitHub with the operator's keys.
pub const SSH_STAND_IN: &str = "#!/bin/sh\nexit 255\n";

/// Where each of the lab's own roots lives inside its directory.
#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    /// The throwaway `AGENT_SHIM_HOME`.
    pub home: String,
    /// The empty directory the lab's farm treats as `~/.claude` (`AGENT_SHIM_CLAUDE_HOME`), so no farm entry can point into the operator's real one.
    pub claude_home: String,
    /// The lab's own `HOME`: the CLI reads user-level files (`~/.claude/CLAUDE.md`, `~/.ssh`, `~/.gitconfig`) from `HOME` whatever its configuration directory, so the operator's are out of reach only under a home of the lab's own.
    pub user_home: String,
    /// The directory the CLI runs in.
    pub work: String,
    /// The lab's own temporary directory (`TMPDIR`): the launcher stages each launch's control plugin there, and the CLI writes its own scratch files there, so neither lands in a temporary directory other sessions share.
    pub tmp_dir: String,
    /// The directory holding the `ssh` stand-in, first on every lab process's `PATH`.
    pub stub_bin: String,
}

/// The lab's roots inside `dir`, the same for every command.
pub fn layout(dir: &str) -> Layout {
    Layout {
        home: format!("{dir}/home"),
        claude_home: format!("{dir}/claude-home"),
        user_home: format!("{dir}/user-home"),
        work: format!("{dir}/work"),
        tmp_dir: format!("{dir}/tmp"),
        stub_bin: format!("{dir}/bin"),
    }
}

pub type Env = BTreeMap<String, String>;

/// Why the lab refuses to run in this environment, or `None` when it may: `CLAUDE_CONFIG_DIR` set (a launched CLI would run as the operator's real login, so the operator runs the lab under `env -u CLAUDE_CONFIG_DIR` and the refusal proves they did); `AGENT_SHIM_HOME` set to anything but the lab's own home; or a lab directory inside a real state root or under `/tmp`, where the lab's minted credential and transcripts would outlive it or mix with real state.
pub fn refusal(operator: &Env, lab_dir: &str, operator_home: &str) -> Option<String> {
    if operator.contains_key("CLAUDE_CONFIG_DIR") {
        return Some("CLAUDE_CONFIG_DIR is set; run the lab under env -u CLAUDE_CONFIG_DIR so nothing it starts can run as a real login".to_owned());
    }
    let lab_home = layout(lab_dir).home;
    if let Some(home) = operator
        .get("AGENT_SHIM_HOME")
        .filter(|&home| *home != lab_home)
    {
        return Some(format!(
            "AGENT_SHIM_HOME is set to {home}; unset it, since the lab makes its own throwaway home at {lab_home}"
        ));
    }
    let inside = |root: &str| lab_dir == root || lab_dir.starts_with(&format!("{root}/"));
    let real_root = [".agent-shim", ".claude-use", ".claude"]
        .iter()
        .map(|name| format!("{operator_home}/{name}"))
        .find(|root| inside(root));
    if let Some(root) = real_root {
        return Some(format!(
            "{lab_dir} is inside {root}, a real state root; put the lab somewhere of its own"
        ));
    }
    (inside("/tmp") || inside("/private/tmp")).then(|| {
        format!("{lab_dir} is under /tmp; keep the lab out of it, since it holds a minted credential until down removes it")
    })
}

/// The environment every lab process starts with: the inherited minimum, the lab's own `HOME`, `TMPDIR`, `AGENT_SHIM_HOME` and `AGENT_SHIM_CLAUDE_HOME`, Claude Code's updater off, git's SSH transport disabled, an `ssh` stand-in first on `PATH`, and a terminal type the CLI renders against. `CLAUDE_CONFIG_DIR` is never in it, whatever the operator's environment holds.
pub fn base_env(operator: &Env, layout: &Layout) -> Env {
    let mut env: Env = INHERITED_VARIABLES
        .iter()
        .filter_map(|&name| Some((name.to_owned(), operator.get(name)?.clone())))
        .collect();
    let path = match env.get("PATH") {
        Some(path) => format!("{}:{path}", layout.stub_bin),
        None => layout.stub_bin.clone(),
    };
    let set = [
        ("TERM", "xterm-256color"),
        ("PATH", &path),
        ("HOME", &layout.user_home),
        ("TMPDIR", &layout.tmp_dir),
        // The lab runs one pinned version, and its HOME's versions directory is a link to the operator's own: an update the CLI installed would land among the operator's installed versions and move their `claude` link, so the updater never runs in the lab.
        ("DISABLE_AUTOUPDATER", "1"),
        ("AGENT_SHIM_HOME", &layout.home),
        ("AGENT_SHIM_CLAUDE_HOME", &layout.claude_home),
        // While the binary still hands commands to the TypeScript unless asked not to, the lab asks: it is the Rust agent-shim the lab exercises.
        ("AGENT_SHIM_NATIVE", "1"),
        // Git over SSH ignores HTTPS_PROXY, so the CLI's plugin marketplace clone would dial out around the door: every SSH transport is replaced by one that fails before connecting, and git never prompts for what it lacks.
        ("GIT_SSH_COMMAND", "false"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ];
    env.extend(set.map(|(name, value)| (name.to_owned(), value.to_owned())));
    env
}

/// The variables the launch adds to the base: the self-hosted mode, the transparent surface the door's own client half dials, the door's capture (which the leak check reads), and every configuration category unshared so the lab identity sees nothing of the operator's `~/.claude`. All of them are read by the door at start, which is why the launch that starts the lab's door is the one that must carry them.
pub fn launch_variables(transparent_port: u16) -> [(&'static str, String); 4] {
    [
        ("AGENT_SHIM_FRONTDOOR_RC_SELF_HOST", "1".to_owned()),
        (
            "AGENT_SHIM_TRANSPARENT_SURFACE",
            transparent_port.to_string(),
        ),
        ("AGENT_SHIM_FRONTDOOR_CAPTURE", "1".to_owned()),
        ("AGENT_SHIM_CATEGORY_OVERRIDE", "all=false".to_owned()),
    ]
}

/// The Remote Control route a lab session is brought up for (see `docs/rc-slash-commands.md`): `launched`, a session the launcher starts with no supervisor, which loads the in-process control plugin; `supervised`, a session of a pool with `resumeOnLimit`, which loads its supervisor's plugin; `self-hosted`, a launched session whose control record the lab removes once it is up, so no plugin reaches it and the door's own surface is the one route left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Launched,
    Supervised,
    SelfHosted,
}

impl Route {
    pub const ALL: [Self; 3] = [Self::Launched, Self::Supervised, Self::SelfHosted];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Launched => "launched",
            Self::Supervised => "supervised",
            Self::SelfHosted => "self-hosted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|route| route.as_str() == value)
    }
}

/// One word quoted for a POSIX shell: single quotes, with an embedded single quote closed, escaped and reopened.
pub fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The shell command tmux runs for the CLI pane: `env -u CLAUDE_CONFIG_DIR` first (the variable is already absent from the base, and naming it here keeps that true even if the pane's shell profile sets it), then the launch variables, then the command. Every word is quoted.
pub fn pane_command(variables: &[(&str, String)], command: &[&str]) -> String {
    ["env", "-u", "CLAUDE_CONFIG_DIR"]
        .map(str::to_owned)
        .into_iter()
        .chain(
            variables
                .iter()
                .map(|(name, value)| format!("{name}={}", shell_quote(value))),
        )
        .chain(command.iter().map(|word| shell_quote(word)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One thing the capture shows leaving the machine.
#[derive(Debug, PartialEq, Eq)]
pub struct Leak {
    /// `forwarded`: a request, upgrade relay or tapped stream piped to an intercepted host's real upstream, which carries whatever credential the CLI presented. `tunnel`: a blind CONNECT tunnel the door dialled to a host outside the intercept set.
    pub kind: &'static str,
    pub detail: String,
}

/// What the capture says about the lab: everything that left the machine, the tunnels the door refused instead, and how many records were read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    pub records: usize,
    pub leaks: Vec<Leak>,
    /// The `host:port` of every CONNECT the door refused for the self-hosted session: attempted, never dialled.
    pub refused_tunnels: Vec<String>,
}

fn text(record: &Value, name: &str) -> String {
    match record.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(number @ Value::Number(_)) => js::stringify(number),
        _ => "?".to_owned(),
    }
}

/// Reads the door's capture (`logs/frontdoor-capture.jsonl`, one JSON object per line) for anything that left the machine. A `request` record is a piped exchange to an intercepted host's real upstream (the door records one only for a request it forwards), a `routed-forward` record a request the routed pipeline's pass-through sent to the real API, a `stream` record is a tapped host's channel or a relayed upgrade, both pumped to the real host, and a `connect` record with `intercepted: false` is a blind tunnel to some other host; each is a leak, with no exemption, since a self-hosted session's door refuses every blind tunnel (a `connect-refused` record, reported but nothing dialled). A line that is not a JSON object is an error rather than a skip, and so is a capture with no records at all, since a door that served a session always records its tunnels: a capture the check cannot read, or one the door never wrote to, cannot be said to be clean.
pub fn read_capture(capture: &str) -> Result<Verdict, String> {
    let mut verdict = Verdict::default();
    for (index, line) in capture.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line)
            .map_err(|_| format!("capture line {} is not JSON", index + 1))?;
        if !record.is_object() {
            return Err(format!("capture line {} is not a JSON object", index + 1));
        }
        verdict.records += 1;
        let kind = record
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let at = || format!("{}:{}", text(&record, "host"), text(&record, "port"));
        match kind {
            "request" | "routed-forward" => {
                let routed = if kind == "routed-forward" {
                    " (routed pass-through)"
                } else {
                    ""
                };
                verdict.leaks.push(Leak {
                    kind: "forwarded",
                    detail: format!(
                        "{} {}{routed}",
                        text(&record, "method"),
                        text(&record, "url")
                    ),
                });
            }
            "stream" => verdict.leaks.push(Leak {
                kind: "forwarded",
                detail: format!("stream to {}", text(&record, "host")),
            }),
            "connect" if record.get("intercepted") == Some(&Value::Bool(false)) => {
                verdict.leaks.push(Leak {
                    kind: "tunnel",
                    detail: at(),
                });
            }
            "connect-refused" => verdict.refused_tunnels.push(at()),
            _ => {}
        }
    }
    if verdict.records == 0 {
        return Err("the capture holds no records; the lab door never recorded the session, so nothing can be said to have stayed local".to_owned());
    }
    Ok(verdict)
}

/// Where the CLI pane is in its start-up: Remote Control up; the folder-trust prompt, whose default is to exit; another first-run screen the lab confirms with its default (the theme picker, the security notes, the project MCP-server and external-import prompts, whose defaults all decline what they offer); or none of these yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneState {
    Active,
    Trust,
    Confirm,
    Starting,
}

pub fn pane_state(pane: &str) -> PaneState {
    if pane.contains("/remote-control is active") {
        PaneState::Active
    } else if pane.contains("Yes, I trust this folder") {
        PaneState::Trust
    } else if [
        "Enter to confirm",
        "Press Enter to continue",
        "Syntax theme:",
    ]
    .iter()
    .any(|screen| pane.contains(screen))
    {
        PaneState::Confirm
    } else {
        PaneState::Starting
    }
}

/// The session id the door's log names for the most recent Remote Control session created on its own surface.
pub fn session_id(door_log: &str) -> Option<String> {
    door_log
        .match_indices("rc selfhost cse_")
        .filter_map(|(at, marker)| {
            let rest = &door_log[at + marker.len()..];
            let end =
                rest.find(|c: char| !(c.is_ascii_digit() || ('a'..='f').contains(&c) || c == '-'))?;
            (end > 0 && rest[end..].starts_with(": session created on the door's own surface"))
                .then(|| format!("cse_{}", &rest[..end]))
        })
        .last()
}

/// The two facts the lab reads from the door's state file: the provider listener's port (the door URL) and the supervisor's pid (what teardown stops).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoorState {
    pub port: u16,
    pub supervisor_pid: u32,
}

/// The door's `frontdoor/state.json`, or `None` while the door has not written a complete one.
pub fn door_state(state: &str) -> Option<DoorState> {
    let parsed: Value = serde_json::from_str(state).ok()?;
    Some(DoorState {
        port: u16::try_from(parsed.get("port")?.as_u64()?).ok()?,
        supervisor_pid: u32::try_from(parsed.get("supervisorPid")?.as_u64()?).ok()?,
    })
}

/// Whether one socket endpoint address (lsof's `host:port` form, IPv6 bracketed) is on this machine: loopback, or a listening wildcard.
fn local(endpoint: &str) -> bool {
    let host = endpoint.rsplit_once(':').map_or(endpoint, |(host, _)| host);
    matches!(host, "[::1]" | "localhost" | "*") || host.starts_with("127.")
}

/// The network endpoints in `lsof -nP -i -F n` output (one `n<local>` or `n<local>-><remote>` line per socket) that are not on this machine: every socket a lab process holds must be loopback, so any remote address here is traffic leaving the machine at the moment of reading, whatever the capture recorded.
pub fn non_loopback_sockets(fields: &str) -> Vec<&str> {
    fields
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter(|name| !name.split("->").all(local))
        .collect()
}

/// The repositories the CLI's debug log says it cloned or fetched (`git clone succeeded: <url>`, the line Claude Code writes after its plugin marketplace clone): git dials its remote itself, around the door and its capture, and a clone is over before a socket check could see it, so a success here is traffic that left the machine.
pub fn git_egress(debug_log: &str) -> Vec<&str> {
    let mut found: Vec<(usize, &str)> = ["clone", "fetch", "pull"]
        .iter()
        .flat_map(|verb| {
            let marker = format!("git {verb} succeeded: ");
            debug_log
                .match_indices(&marker)
                .filter_map(|(at, matched)| {
                    let url = debug_log[at + matched.len()..]
                        .split(char::is_whitespace)
                        .next()?;
                    (!url.is_empty()).then_some((at, url))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    found.sort_by_key(|&(at, _)| at);
    found.into_iter().map(|(_, url)| url).collect()
}

/// What `up` records: where the lab lives, its Remote Control session, the agent-shim its door runs, and the pid of every process it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub socket: String,
    pub home: String,
    /// The `cse_` id of the session the lab brought up.
    pub session_id: String,
    /// The agent-shim the lab launched through, which is also the one that speaks to its door. Written as `cliBundle`, the name its readers know it by.
    pub agent_shim: String,
    pub door_pid: u32,
    pub cli_pid: u32,
    pub mock_pid: u32,
}

impl State {
    pub fn to_json(&self) -> Value {
        json!({"socket": self.socket, "home": self.home, "sessionId": self.session_id, "cliBundle": self.agent_shim, "doorPid": self.door_pid, "cliPid": self.cli_pid, "mockPid": self.mock_pid})
    }

    /// The lab's state file, or `None` for anything that is not one.
    pub fn parse(text: &str) -> Option<Self> {
        let parsed: Value = serde_json::from_str(text).ok()?;
        let string = |name: &str| parsed.get(name).and_then(Value::as_str).map(str::to_owned);
        let pid = |name: &str| u32::try_from(parsed.get(name)?.as_u64()?).ok();
        Some(Self {
            socket: string("socket")?,
            home: string("home")?,
            session_id: string("sessionId")?,
            agent_shim: string("cliBundle")?,
            door_pid: pid("doorPid")?,
            cli_pid: pid("cliPid")?,
            mock_pid: pid("mockPid")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|&(n, v)| (n.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    fn the_environment_keeps_only_the_inherited_minimum_and_the_labs_own_roots() {
        let operator = env(&[
            ("HOME", "/h"),
            ("TMPDIR", "/shared-tmp"),
            ("PATH", "/bin"),
            ("CLAUDE_CONFIG_DIR", "/real"),
            ("HTTPS_PROXY", "http://x"),
            ("ANTHROPIC_API_KEY", "k"),
            ("AGENT_SHIM_HOME", "/real-home"),
        ]);
        assert_eq!(
            base_env(&operator, &layout("/lab")),
            env(&[
                ("HOME", "/lab/user-home"),
                ("TMPDIR", "/lab/tmp"),
                ("DISABLE_AUTOUPDATER", "1"),
                ("PATH", "/lab/bin:/bin"),
                ("TERM", "xterm-256color"),
                ("AGENT_SHIM_HOME", "/lab/home"),
                ("AGENT_SHIM_CLAUDE_HOME", "/lab/claude-home"),
                ("AGENT_SHIM_NATIVE", "1"),
                ("GIT_SSH_COMMAND", "false"),
                ("GIT_TERMINAL_PROMPT", "0")
            ])
        );
    }

    #[test]
    fn routes_are_read_by_name_and_the_ssh_stand_in_fails_as_a_refused_connection_does() {
        assert_eq!(
            ["launched", "supervised", "self-hosted"].map(Route::parse),
            Route::ALL.map(Some)
        );
        assert_eq!(Route::parse("native"), None);
        let status = std::process::Command::new("sh")
            .args(["-c", SSH_STAND_IN])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(255));
    }

    #[test]
    fn a_real_login_a_foreign_home_and_a_real_root_or_tmp_are_refused() {
        let none = env(&[]);
        assert_eq!(refusal(&none, "/work/lab1", "/u"), None);
        assert_eq!(
            refusal(
                &env(&[("AGENT_SHIM_HOME", "/work/lab1/home")]),
                "/work/lab1",
                "/u"
            ),
            None
        );
        let refused = |operator: &Env, dir: &str| refusal(operator, dir, "/u").unwrap_or_default();
        assert!(
            refused(&env(&[("CLAUDE_CONFIG_DIR", "/u/.claude")]), "/work/lab1")
                .contains("CLAUDE_CONFIG_DIR is set")
        );
        assert!(
            refused(&env(&[("AGENT_SHIM_HOME", "/u/.agent-shim")]), "/work/lab1")
                .contains("AGENT_SHIM_HOME is set")
        );
        for dir in ["/u/.agent-shim/lab", "/u/.claude-use", "/u/.claude/x"] {
            assert!(refused(&none, dir).contains("a real state root"), "{dir}");
        }
        assert!(refused(&none, "/private/tmp/lab").contains("under /tmp"));
        assert_eq!(refusal(&none, "/u/.claude-elsewhere", "/u"), None);
    }

    #[test]
    fn the_pane_command_unsets_the_configuration_directory_first_and_quotes_every_word() {
        assert_eq!(
            pane_command(&[("A", "x y".to_owned())], &["node", "it's"]),
            "env -u CLAUDE_CONFIG_DIR A='x y' 'node' 'it'\\''s'"
        );
        let launch = launch_variables(4321);
        assert_eq!(
            launch[1],
            ("AGENT_SHIM_TRANSPARENT_SURFACE", "4321".to_owned())
        );
    }

    fn line(record: Value) -> String {
        record.to_string()
    }

    #[test]
    fn every_forwarded_exchange_stream_and_dialled_tunnel_is_a_leak() {
        let clean = [
            line(json!({"kind": "connect", "host": "api.anthropic.com", "port": 443, "intercepted": true})),
            line(json!({"kind": "upgrade", "method": "GET", "url": "/x"})),
            String::new(),
        ]
        .join("\n");
        assert_eq!(
            read_capture(&clean).unwrap(),
            Verdict {
                records: 2,
                ..Verdict::default()
            }
        );
        let capture = [
            line(json!({"kind": "request", "method": "GET", "url": "/api/claude_code_grove"})),
            line(json!({"kind": "stream", "host": "platform.claude.com"})),
            line(json!({"kind": "connect", "host": "downloads.example.test", "port": 443, "intercepted": false})),
            line(json!({"kind": "connect-refused", "host": "refused.example.test", "port": 443})),
            line(json!({"kind": "routed-forward", "method": "GET", "url": "/v1/mcp_servers"})),
        ]
        .join("\n");
        let verdict = read_capture(&capture).unwrap();
        assert_eq!(verdict.refused_tunnels, ["refused.example.test:443"]);
        let leaks: Vec<(&str, &str)> = verdict
            .leaks
            .iter()
            .map(|l| (l.kind, l.detail.as_str()))
            .collect();
        assert_eq!(
            leaks,
            [
                ("forwarded", "GET /api/claude_code_grove"),
                ("forwarded", "stream to platform.claude.com"),
                ("tunnel", "downloads.example.test:443"),
                ("forwarded", "GET /v1/mcp_servers (routed pass-through)")
            ]
        );
    }

    #[test]
    fn a_capture_that_cannot_be_read_is_never_called_clean() {
        assert_eq!(
            read_capture("not json\n").unwrap_err(),
            "capture line 1 is not JSON"
        );
        assert_eq!(
            read_capture("[1]\n").unwrap_err(),
            "capture line 1 is not a JSON object"
        );
        assert!(
            read_capture("")
                .unwrap_err()
                .contains("the capture holds no records")
        );
    }

    #[test]
    fn git_successes_and_remote_sockets_are_named() {
        let log = "2026 git clone: url=git@github.example:o/r.git\n2026 [DEBUG] git clone succeeded: git@github.example:o/r.git\n2026 git clone failed: x";
        assert_eq!(git_egress(log), ["git@github.example:o/r.git"]);
        assert!(git_egress("").is_empty());
        let fields = [
            "p101",
            "f12",
            "n127.0.0.1:5000",
            "n127.0.0.1:5001->127.0.0.1:5002",
            "n*:5003",
            "n[::1]:5004->[::1]:5005",
            "n192.168.1.20:6000->160.79.104.10:443",
        ]
        .join("\n");
        assert_eq!(
            non_loopback_sockets(&fields),
            ["192.168.1.20:6000->160.79.104.10:443"]
        );
    }

    #[test]
    fn the_pane_the_log_and_the_state_files_are_read() {
        assert_eq!(
            pane_state("❯ No, exit\n  Yes, I trust this folder\n Enter to confirm"),
            PaneState::Trust
        );
        assert_eq!(
            pane_state("❯ No, disable external imports\n Enter to confirm"),
            PaneState::Confirm
        );
        assert_eq!(pane_state(" Press Enter to continue…"), PaneState::Confirm);
        assert_eq!(
            pane_state("  Syntax theme: Monokai Extended"),
            PaneState::Confirm
        );
        assert_eq!(
            pane_state("  /remote-control is active · Continue here"),
            PaneState::Active
        );
        assert_eq!(pane_state("Claude Code v2"), PaneState::Starting);
        let log = "x rc selfhost cse_aaa: session created on the door's own surface, attached\nx rc selfhost cse_bbb-1: session created on the door's own surface, attached";
        assert_eq!(session_id(log).as_deref(), Some("cse_bbb-1"));
        assert_eq!(session_id("nothing yet"), None);
        assert_eq!(
            door_state(r#"{"supervisorPid":7,"port":5000}"#),
            Some(DoorState {
                port: 5000,
                supervisor_pid: 7
            })
        );
        assert_eq!(door_state("{"), None);
        assert_eq!(door_state(r#"{"port":5000}"#), None);
        let state = State {
            socket: "/lab/tmux.sock".to_owned(),
            home: "/lab/home".to_owned(),
            session_id: "cse_1".to_owned(),
            agent_shim: "/b/agent-shim".to_owned(),
            door_pid: 1,
            cli_pid: 2,
            mock_pid: 3,
        };
        assert_eq!(State::parse(&state.to_json().to_string()), Some(state));
        assert_eq!(State::parse(r#"{"socket":"s"}"#), None);
        assert_eq!(State::parse("not json"), None);
        assert_eq!(layout("/lab").stub_bin, "/lab/bin");
    }
}
