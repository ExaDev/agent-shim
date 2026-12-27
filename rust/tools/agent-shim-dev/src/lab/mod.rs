//! An isolated self-hosted Remote Control lab on this machine: a real Claude Code CLI (pinned to [`pure::PINNED_CLAUDE_VERSION`] unless `--claude-version` names another) with Remote Control on, launched through agent-shim against a throwaway `AGENT_SHIM_HOME`, served by that home's own door in self-hosted mode, with `rc-mock-provider` as its only inference provider, all in a tmux server on the lab's own socket. Nothing is shared with the operator's identities, sessions or `~/.claude`, and independent checks say whether anything left the machine: the door's capture (every request it forwarded and every tunnel it dialled, over the whole run) and `lsof` over every lab process (every socket open at the moment of the check).
//!
//! Usage: `agent-shim-dev rc-self-host-lab up --dir <lab-dir> [--claude-version <v>] [--route launched|supervised|self-hosted] [--claude-binary <file>] [--agent-shim <file>]` builds and starts the lab in `<lab-dir>` (which must not exist yet) with its session on the named Remote Control route (`launched` when none is named), waits for Remote Control, prints the lab's facts and runs the checks. `check --dir <lab-dir>` runs the checks again. `down --dir <lab-dir> [--keep]` runs them, stops every lab process by its pid, and deletes `<lab-dir>` unless `--keep`. Each command exits 1 when a check finds anything leaving the machine, naming it.
//!
//! The lab refuses to start while `CLAUDE_CONFIG_DIR` or a foreign `AGENT_SHIM_HOME` is set, or for a lab directory inside a real state root or under /tmp. The CLI runs in `<lab-dir>/work` and, like any session, reads the project files of that directory's ancestors: the lab declines each first-run offer with the CLI's own default, and a lab directory outside every project tree starts from nothing at all.
//!
//! `--claude-binary` names the Claude Code executable of that version to run, which becomes the one version the lab's home holds; without it the lab's home links the operator's installed versions, and the pinned version must be among them. `--agent-shim` names the agent-shim executable the lab launches through and its door runs, the one built beside this tool when omitted.
//!
//! Requirements: tmux and lsof.

#[cfg(any(unix, test))]
pub mod pure;
#[cfg(unix)]
mod run;

#[cfg(unix)]
pub use run::{resolve, run};

/// The lab drives tmux, lsof and Unix processes.
#[cfg(not(unix))]
pub fn run(_args: &[String]) -> std::process::ExitCode {
    eprintln!("rc-self-host-lab: needs a Unix machine");
    std::process::ExitCode::from(1)
}
