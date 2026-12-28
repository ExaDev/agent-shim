//! Verifies one Claude Code release for the goal, compaction and turn verbs, the checks `docs/rc-slash-commands.md` names, in the isolated self-hosted lab with its mock provider.
//!
//! - `agent-shim-dev verify-claude-code verify <version> --dir <work-dir> [--keep]` fetches that release's binary for this platform from the registry, builds a copy of this checkout's agent-shim with the version added to `RC_SESSION_COMMAND_VERIFIED_VERSIONS` (the build the version would ship in, so the launcher loads its control plugin and the door serves it), brings the lab up on the launched, supervised and self-hosted routes in turn, runs [`pure::LAB_CHECKS`] through the lab door's `frontdoor rc` verbs on each, and takes each lab down. It prints one line per check and exits 0 only when every check passed and every lab's leak checks were clean, and 1 naming each difference otherwise. `<work-dir>` must not exist yet, and is removed at the end unless `--keep`.
//! - `candidates` prints, as a JSON array, the published releases newer than the newest verified version.
//! - `newest` prints, as a JSON array of one, the newest verified version: what a change to the verification itself must keep passing.
//! - `record <version>...` adds the versions to the verified list of the Rust and TypeScript sources and to the supported versions sentence of `docs/rc-slash-commands.md`.
//!
//! The binary is read from the platform package's tarball straight off the registry, verified against the integrity the registry publishes for it, and only its executable is extracted: no package manager runs, so no lifecycle script of the main package ever does. The lab's own requirements apply (tmux, lsof, no `CLAUDE_CONFIG_DIR` and a work directory outside `/tmp` and every real state root).

#[cfg(any(unix, test))]
pub mod pure;
#[cfg(unix)]
mod run;

#[cfg(unix)]
pub use run::run;

/// The verification runs in the lab, which needs a Unix machine.
#[cfg(not(unix))]
pub fn run(_args: &[String]) -> std::process::ExitCode {
    eprintln!("verify-claude-code: needs a Unix machine");
    std::process::ExitCode::from(1)
}
