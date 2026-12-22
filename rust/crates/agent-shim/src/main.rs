//! The `agent-shim` binary.

use std::io::Write;
use std::process::ExitCode;

use agent_shim::entry::{environment, hand_over, invoked_as_claude};
use agent_shim::native;
use agent_shim::parse::{Outcome, parse};
use agent_shim::statusline;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The client's own command is the TypeScript's whole: its arguments are the client's, not this tool's.
    if invoked_as_claude() {
        return hand_over(
            &args,
            "launching the client is not implemented in this build",
        );
    }
    let env = environment();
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
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Outcome::Command(parsed)
            if matches!(parsed.path.as_slice(), [_, "statusline"]) && parsed.args.is_empty() =>
        {
            statusline::run(&args)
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
