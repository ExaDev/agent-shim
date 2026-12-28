//! How the binary is entered: the name it was invoked under and the environment with the old variable names aliased.

use std::collections::BTreeMap;

use agent_shim_core::legacy::{alias_legacy_env, is_invoked_as_claude};

use crate::table::ROOT;

const OWN_NAME: &str = "agent-shim";

/// What the name of every command the binary runs only for itself starts with.
const OWN_COMMAND_PREFIX: &str = "__";

/// The public commands the binary also runs itself with, matched whole, since neither is a command line the client takes: the update a launch applies, and the restart the front door gives itself.
const OWN_RESPAWNS: [&[&str]; 2] = [&["update", "--restart-door"], &["frontdoor", "restart"]];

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
