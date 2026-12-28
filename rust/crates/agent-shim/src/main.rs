//! The `agent-shim` binary.

use std::io::Write;
use std::process::ExitCode;

use agent_shim::cli::error::EXIT_USAGE;
use agent_shim::entry::{environment, hand_over, invoked_as_claude};
use agent_shim::native;
use agent_shim::parse::{Outcome, parse};
use agent_shim::statusline;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = environment();
    // Under the client's own name the arguments are the launcher's and the client's, never this tool's commands.
    if invoked_as_claude() {
        if native::requested(&env) {
            return native::launch(&args, &env);
        }
        return hand_over(
            &args,
            "launching the client is not implemented in this build",
        );
    }
    // The shortcut is answered before any command is read, here as in the TypeScript, so it is never taken for an unknown command.
    if let Some(name) = native::shortcut_name(&args) {
        if native::requested(&env) {
            return native::shortcut(name, &env, env!("AGENT_SHIM_VERSION"));
        }
        return hand_over(
            &args,
            "the `@<name>` shortcut is not implemented in this build",
        );
    }
    match parse(&args, env!("AGENT_SHIM_VERSION"), &|name| {
        env.get(name).cloned()
    }) {
        Outcome::Stopped {
            stdout,
            stderr,
            code,
        } => {
            // A closed pipe is the reader's choice, not a failure of this command.
            let _ = std::io::stdout().write_all(stdout.as_bytes());
            let _ = std::io::stderr().write_all(stderr.as_bytes());
            // The parser stops with 0 for help and the version; any other stop is a command line that is itself wrong.
            ExitCode::from(if code == 0 { 0 } else { EXIT_USAGE })
        }
        Outcome::Command(parsed)
            if native::requested(&env)
                && matches!(parsed.path.as_slice(), [_, "statusline"])
                && parsed.args.is_empty() =>
        {
            statusline::run()
        }
        Outcome::Command(parsed) => {
            if native::requested(&env)
                && let Some(code) = native::run(&parsed, &env, env!("AGENT_SHIM_VERSION"))
            {
                return code;
            }
            hand_over(
                &args,
                &format!(
                    "`{}` is not implemented in this build",
                    parsed.path.last().copied().unwrap_or("")
                ),
            )
        }
    }
}
