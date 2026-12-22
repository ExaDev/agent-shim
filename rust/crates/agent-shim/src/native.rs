//! Running a command in this process instead of handing it to the TypeScript executable. Nothing reaches this unless [`NATIVE_VARIABLE`] asks for it, so what a user runs is unchanged until the two implementations are shown to agree; the parity task (`xtask parity`) sets it on one side of every comparison.

use std::collections::BTreeMap;
use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::ExitCode;

use agent_shim_core::paths::{LayoutPaths, resolve_agent_shim_home};
use agent_shim_host::tty_prompts::TtyPrompts;

use crate::cli::dispatch_config_command;
use crate::cli::error::{CliError, report_fatal_error};
use crate::cli::format::{CliContext, CliIo};
use crate::cli::identity::select_identity_shortcut;
use crate::parse::Parsed;

/// The environment variable that turns the native commands on: `1` runs every command this build implements in this process, and any other value or none hands them all over as before.
pub const NATIVE_VARIABLE: &str = "AGENT_SHIM_NATIVE";

/// Whether `env` asks for the native commands.
#[must_use]
pub fn requested(env: &BTreeMap<String, String>) -> bool {
    env.get(NATIVE_VARIABLE).is_some_and(|value| value == "1")
}

/// The context the commands run in: the state root `env` names, the working directory and the terminal.
fn context<'a>(
    env: &BTreeMap<String, String>,
    version: &str,
    prompts: &'a mut TtyPrompts,
) -> Result<CliContext<'a>, ExitCode> {
    let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let root = resolve_agent_shim_home(
        &|name| env.get(name).cloned(),
        &home.to_string_lossy(),
        &|path| std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()),
    );
    let cwd = std::env::current_dir().map_err(|error| {
        report(&CliError::Failure(format!(
            "cannot read the working directory: {error}"
        )))
    })?;
    Ok(CliContext {
        paths: LayoutPaths::build(&root),
        env: env.clone(),
        cwd,
        home,
        version: version.to_owned(),
        is_interactive: std::io::stdin().is_terminal(),
        prompts,
        io: CliIo::stdio(),
    })
}

/// Runs `parsed` here and returns its exit status, or `None` when this build has no implementation of it and it is to be handed over.
#[must_use]
pub fn run(parsed: &Parsed, env: &BTreeMap<String, String>, version: &str) -> Option<ExitCode> {
    let mut prompts = TtyPrompts;
    let mut ctx = match context(env, version, &mut prompts) {
        Ok(ctx) => ctx,
        Err(code) => return Some(code),
    };
    match dispatch_config_command(parsed, &mut ctx) {
        Ok(true) => Some(ExitCode::SUCCESS),
        Ok(false) => None,
        Err(error) => Some(report(&error)),
    }
}

/// The identity `args` selects when they are the `@<name>` shortcut for `identity use <name>` and nothing else, which the TypeScript answers before it reads any command.
#[must_use]
pub fn shortcut_name(args: &[String]) -> Option<&str> {
    let [token] = args else {
        return None;
    };
    token.strip_prefix('@').filter(|name| !name.is_empty())
}

/// Runs the `@<name>` shortcut here and returns its exit status.
pub fn shortcut(name: &str, env: &BTreeMap<String, String>, version: &str) -> ExitCode {
    let mut prompts = TtyPrompts;
    let mut ctx = match context(env, version, &mut prompts) {
        Ok(ctx) => ctx,
        Err(code) => return code,
    };
    match select_identity_shortcut(name, &mut ctx) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => report(&error),
    }
}

/// Prints a failure as the TypeScript does and gives its exit status.
fn report(error: &CliError) -> ExitCode {
    ExitCode::from(report_fatal_error(error, &mut |line| eprintln!("{line}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_value_one_turns_the_native_commands_on() {
        let asked = |value: Option<&str>| {
            requested(
                &value
                    .map(|value| (NATIVE_VARIABLE.to_owned(), value.to_owned()))
                    .into_iter()
                    .collect(),
            )
        };
        assert!(asked(Some("1")));
        for value in [None, Some(""), Some("0"), Some("true")] {
            assert!(!asked(value), "{value:?}");
        }
    }
}
