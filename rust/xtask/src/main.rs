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
//! - `dist-npm --version <version> --binaries-dir <directory> --out <directory> [--pack]` writes the npm packages of a release.
//! - `release [--dry-run | --execute]` reports, or performs, the release the commits since the last tag call for; `release replay <from> <to>` prints the notes between two tags.
//! - `hook commit-msg <file> | pre-commit | pre-push | filter-clean <path>` runs a git hook or the clean filter.
//! - `check-repo [--zero-js | --tool-pins]` fails when the repository's own files break a rule no compiler sees.
//! - `width-tables [--check] [--ucd <directory>]` writes, or compares, the Unicode tables of the display width.

mod check_repo;
mod conventional;
mod dist_npm;
mod error;
mod git;
mod hook;
mod lint_config;
mod npm;
mod numbers;
mod parity;
mod release;
mod schemas;
mod schemas_module;
mod scrub;
mod sha256;
mod width_tables;
mod yaml;

use std::path::Path;
use std::process::ExitCode;

/// Exit status for a task that could not run, apart from one that ran and found problems.
const USAGE_OR_FAULT: u8 = 2;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let outcome = match arguments.as_slice() {
        ["--help" | "-h" | "help"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ["lint-config"] => lint_config::run(),
        ["corpus", "scrub-check"] => scrub::run(),
        ["corpus", "scrub-suggest"] => return print_lines(scrub::suggest()),
        ["corpus", "scrub-classes"] => return print_lines(Ok(scrub::class_lines())),
        ["npm"] => npm::run(),
        ["dist-npm", rest @ ..] => match dist_npm::options(rest) {
            Some(options) => dist_npm::run(&options),
            None => return usage(),
        },
        ["release"] | ["release", "--dry-run"] => release::run(false),
        ["release", "--execute"] => release::run(true),
        ["release", "replay", from, to] => release::replay(from, to),
        ["hook", "commit-msg", file] => hook::commit_msg(file),
        ["hook", "pre-commit"] => hook::pre_commit(),
        // git passes the remote's name and address, which no check needs.
        ["hook", "pre-push", ..] => hook::pre_push(),
        ["hook", "filter-clean", path] => hook::filter_clean(path),
        ["check-repo"] => check_repo::run(false),
        ["check-repo", "--zero-js"] => check_repo::run(true),
        ["check-repo", "--tool-pins"] => check_repo::tool_pins(),
        ["width-tables"] => width_tables::run(false, None),
        ["width-tables", "--check"] => width_tables::run(true, None),
        ["width-tables", "--ucd", directory] => {
            width_tables::run(false, Some(Path::new(directory)))
        }
        ["width-tables", "--check", "--ucd", directory] => {
            width_tables::run(true, Some(Path::new(directory)))
        }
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
        _ => return usage(),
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

/// What `--help` prints, and what a command line no task accepts is answered with.
const USAGE: &str = "usage: sh scripts/rust.sh xtask <task> [arguments]

checks:
  lint-config                      every workspace member takes the shared lints
  check-repo [--zero-js | --tool-pins]
                                   rules about the repository's own files
  schema [--check | --out <directory> | --stamp [<tag>] [--out <directory>]]
                                   the published schema files
  width-tables [--check] [--ucd <directory>]
                                   the Unicode tables of the display width
  corpus scrub-check | scrub-suggest | scrub-classes
                                   no secrets in the conformance corpus
  parity <binary> <typescript executable> [<part of a scenario name>]
                                   the binary answers as the TypeScript does

releases:
  release [--dry-run | --execute]  the next version and its notes; writes only with --execute
  release replay <from> <to>       the notes between two tags
  dist-npm --version <version> --binaries-dir <directory> --out <directory> [--pack]
                                   the npm packages of a release
  npm                              the wasm files of the package

git:
  hook commit-msg <file> | pre-commit | pre-push
                                   what the git hooks run
  hook filter-clean <path>         redact secrets from standard input";

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(USAGE_OR_FAULT)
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
