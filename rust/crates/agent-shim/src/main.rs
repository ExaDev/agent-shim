//! The `agent-shim` binary.

use std::io::Write;
use std::process::ExitCode;

use agent_shim::cli::error::EXIT_USAGE;
use agent_shim::dispatch;
use agent_shim::entry::{environment, invoked_as_claude};
use agent_shim::parse::{Outcome, parse};
use agent_shim::statusline;

/// The version the binary was built as, which is the version a release is published under.
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = environment();
    // Under the client's own name the arguments are the launcher's and the client's, never this tool's commands.
    if invoked_as_claude() {
        return dispatch::launch(&args, &env);
    }
    // The shortcut is answered before any command is read, so it is never taken for an unknown command.
    if let Some(name) = dispatch::shortcut_name(&args) {
        return dispatch::shortcut(name, &env, VERSION);
    }
    match parse(&args, VERSION, &|name| env.get(name).cloned()) {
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
            if matches!(parsed.path.as_slice(), [_, "statusline"]) && parsed.args.is_empty() =>
        {
            statusline::run()
        }
        Outcome::Command(parsed) => dispatch::run(&parsed, &env, VERSION),
    }
}
