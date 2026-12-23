//! How the binary is entered: the name it was invoked under, the environment with the old variable names aliased, and handing a call it does not implement to the TypeScript executable.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use agent_shim_core::legacy::{alias_legacy_env, is_invoked_as_claude};
use agent_shim_core::paths::resolve_agent_shim_home;

use crate::embedded;
use crate::table::ROOT;

const OWN_NAME: &str = "agent-shim";

/// What the name of every command the binary runs only for itself starts with.
const OWN_COMMAND_PREFIX: &str = "__";

/// The public commands the binary also runs itself with, matched whole, since neither is a command line the client takes: the update a launch applies, and the restart the front door gives itself.
const OWN_RESPAWNS: [&[&str]; 2] = [&["update", "--restart-door"], &["frontdoor", "restart"]];

/// The environment variable naming the TypeScript executable a call is handed to when it is not answered natively.
pub const DELEGATE_VARIABLE: &str = "AGENT_SHIM_TS_EXECUTABLE";

/// The environment variable through which the TypeScript side learns the name this binary was invoked under, which Windows cannot hand over as an argument zero.
pub const INVOKED_VARIABLE: &str = "AGENT_SHIM_INVOKED_AS";

/// The environment variable through which the TypeScript side learns which executable to re-enter by, so a daemon it starts runs what is native.
pub const ENTRY_VARIABLE: &str = "AGENT_SHIM_ENTRY";

/// The process's environment with each `CLAUDE_USE_*` variable also under its `AGENT_SHIM_*` name, unless that is set.
pub fn environment() -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    alias_legacy_env(&mut env);
    env
}

/// The name the binary was invoked under: the last component of its first argument, or the tool's own name for a command it gave itself.
pub fn invoked_name() -> String {
    let given = std::env::args_os()
        .next()
        .and_then(|path| {
            std::path::Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| OWN_NAME.to_owned());
    let args: Vec<String> = std::env::args().skip(1).collect();
    name_for(given, &args)
}

/// A command the binary gives itself runs under whatever file started it: a daemon or hook started from a session launched through the `claude` shim carries that name, and read as the client's it would launch the client again, without end.
fn name_for(given: String, args: &[String]) -> String {
    let hidden_command = args.first().is_some_and(|first| {
        first.starts_with(OWN_COMMAND_PREFIX)
            && ROOT.children.iter().any(|command| command.name == first)
    });
    if hidden_command || OWN_RESPAWNS.iter().any(|respawn| args == *respawn) {
        OWN_NAME.to_owned()
    } else {
        given
    }
}

/// Whether the binary was invoked as the client's own command, which launches the client under an identity.
pub fn invoked_as_claude() -> bool {
    is_invoked_as_claude(&invoked_name())
}

/// The path of this running binary, which the TypeScript side re-enters by.
fn entry_path() -> OsString {
    std::env::current_exe()
        .map(PathBuf::into_os_string)
        .unwrap_or_default()
}

/// The TypeScript executable calls are handed to: the one `AGENT_SHIM_TS_EXECUTABLE` names, else the one this build carries, written out under the state root on first use.
pub fn delegate_target() -> Option<OsString> {
    if let Some(named) = std::env::var_os(DELEGATE_VARIABLE).filter(|path| !path.is_empty()) {
        return Some(named);
    }
    if embedded::EMBEDDED.is_empty() {
        return None;
    }
    let env = environment();
    let home = env
        .get("HOME")
        .cloned()
        .filter(|home| !home.is_empty())
        .unwrap_or_else(|| "/".to_owned());
    let root = resolve_agent_shim_home(&|name| env.get(name).cloned(), &home, &|path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
    });
    let name = if cfg!(windows) {
        "agent-shim-ts.exe"
    } else {
        "agent-shim-ts"
    };
    let token = format!("{}", std::process::id());
    embedded::extract(
        std::path::Path::new(&root),
        embedded::EMBEDDED,
        name,
        &token,
    )
    .ok()
    .map(PathBuf::into_os_string)
}

/// Replaces this process with the TypeScript executable: the same arguments, the aliased environment, and the name the binary was invoked under as its own, so what dispatches on the name sees the one it would have seen. The process id, the open descriptors and the signals are the TypeScript process's own. Returns only when that cannot be done.
#[cfg(unix)]
pub fn hand_over(args: &[String], explain: &str) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let Some(executable) = delegate_target() else {
        eprintln!(
            "agent-shim: {explain}, and this build carries no TypeScript executable and none is named in {DELEGATE_VARIABLE}"
        );
        return ExitCode::from(1);
    };
    let error = std::process::Command::new(&executable)
        .arg0(invoked_name())
        .args(args)
        .env_clear()
        .envs(environment())
        .env(ENTRY_VARIABLE, entry_path())
        .env(INVOKED_VARIABLE, invoked_name())
        .exec();
    eprintln!(
        "agent-shim: cannot run {}: {error}",
        executable.to_string_lossy()
    );
    ExitCode::from(1)
}

/// Runs the TypeScript executable with the same arguments and the aliased environment and exits as it does; the process cannot be replaced here.
#[cfg(not(unix))]
pub fn hand_over(args: &[String], explain: &str) -> ExitCode {
    let Some(executable) = delegate_target() else {
        eprintln!(
            "agent-shim: {explain}, and this build carries no TypeScript executable and none is named in {DELEGATE_VARIABLE}"
        );
        return ExitCode::from(1);
    };
    match std::process::Command::new(&executable)
        .args(args)
        .env_clear()
        .envs(environment())
        .env(ENTRY_VARIABLE, entry_path())
        .env(INVOKED_VARIABLE, invoked_name())
        .status()
    {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(error) => {
            eprintln!(
                "agent-shim: cannot run {}: {error}",
                executable.to_string_lossy()
            );
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        name_for("claude".to_owned(), &args)
    }

    #[test]
    fn a_command_the_binary_gives_itself_is_never_read_as_the_clients() {
        let own: Vec<_> = ROOT
            .children
            .iter()
            .filter(|command| command.name.starts_with(OWN_COMMAND_PREFIX))
            .collect();
        assert!(!own.is_empty());
        for command in own {
            assert!(command.hidden, "{}", command.name);
            assert_eq!(named(&[command.name]), OWN_NAME);
        }
        for respawn in OWN_RESPAWNS {
            assert_eq!(named(respawn), OWN_NAME);
        }
        for args in [
            &["-p"][..],
            &["__unknown"],
            &["run"],
            &["update"],
            &["frontdoor", "restart", "now"],
            &[],
        ] {
            assert_eq!(named(args), "claude");
        }
    }
}
