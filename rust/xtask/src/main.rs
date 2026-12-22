//! Repository tasks, run through `scripts/rust.sh xtask <task>` (the entry point that runs every cargo command):
//!
//! - `lint-config` fails unless every workspace member takes the shared lint table and package settings.
//! - `corpus scrub-check` fails when a file under `conformance/` holds something shaped like a real credential,
//!   identifier, address or home-directory path.
//! - `corpus scrub-suggest` prints the exceptions the current findings of an allowable class would need.
//! - `corpus scrub-classes` prints the list of classes the corpus README holds between its markers.
//! - `schema` writes the published `schema/*.schema.json` files from the types that read the configuration; `schema --check` fails when the files held in the repository are not what the types write, and `schema --out <directory>` writes them elsewhere.
//! - `parity <binary> <typescript executable> [<part of a scenario name>]` fails when a command the binary runs itself answers or leaves behind anything the TypeScript does not.
//! - `npm` builds the wasm files of the package from the binding crate, into `wasm/` at the repository root.

mod error;
mod lint_config;
mod npm;
mod numbers;
mod parity;
mod schemas;
mod schemas_module;
mod scrub;
mod sha256;

use std::path::Path;
use std::process::ExitCode;

/// Exit status for a task that could not run, apart from one that ran and found problems.
const USAGE_OR_FAULT: u8 = 2;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let outcome = match arguments.as_slice() {
        ["lint-config"] => lint_config::run(),
        ["corpus", "scrub-check"] => scrub::run(),
        ["corpus", "scrub-suggest"] => return print_lines(scrub::suggest()),
        ["corpus", "scrub-classes"] => return print_lines(Ok(scrub::class_lines())),
        ["npm"] => npm::run(),
        ["parity", binary, typescript] => {
            parity::run(Path::new(binary), Path::new(typescript), None)
        }
        ["parity", binary, typescript, only] => {
            parity::run(Path::new(binary), Path::new(typescript), Some(only))
        }
        ["schema"] => schemas::run(&schemas::Mode::Write),
        ["schema", "--check"] => schemas::run(&schemas::Mode::Check),
        ["schema", "--out", directory] => schemas::run(&schemas::Mode::WriteTo(directory.into())),
        ["schema", "--stamp", tag] => schemas::run(&schemas::Mode::Stamp {
            tag: (*tag).to_owned(),
            out: None,
        }),
        ["schema", "--stamp"] => {
            let tag = std::env::var("GITHUB_REF_NAME").unwrap_or_default();
            schemas::run(&schemas::Mode::Stamp { tag, out: None })
        }
        ["schema", "--stamp", tag, "--out", directory]
        | ["schema", "--out", directory, "--stamp", tag] => schemas::run(&schemas::Mode::Stamp {
            tag: (*tag).to_owned(),
            out: Some(directory.into()),
        }),
        _ => {
            eprintln!(
                "usage: xtask lint-config | corpus scrub-check | corpus scrub-suggest | corpus scrub-classes | npm | parity <binary> <typescript executable> [<part of a scenario name>] | schema [--check | --out <directory> | --stamp [<tag>] [--out <directory>]]"
            );
            return ExitCode::from(USAGE_OR_FAULT);
        }
    };
    match outcome {
        Ok(problems) if problems.is_empty() => ExitCode::SUCCESS,
        Ok(problems) => {
            for problem in problems {
                println!("{problem}");
            }
            ExitCode::FAILURE
        }
        Err(fault) => {
            eprintln!("xtask: {fault}");
            ExitCode::from(USAGE_OR_FAULT)
        }
    }
}

/// Prints the lines of a task whose output is the result and not a list of problems.
fn print_lines(lines: Result<Vec<String>, error::TaskError>) -> ExitCode {
    match lines {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(fault) => {
            eprintln!("xtask: {fault}");
            ExitCode::from(USAGE_OR_FAULT)
        }
    }
}
