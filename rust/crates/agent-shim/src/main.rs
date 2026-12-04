//! The `agent-shim` binary.

use std::io::Write;
use std::process::ExitCode;

use agent_shim::parse::{Outcome, parse};
use agent_shim::statusline;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args, env!("CARGO_PKG_VERSION"), &|name| {
        std::env::var(name).ok()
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
        Outcome::Command(_) => statusline::delegate_command(&args),
    }
}
