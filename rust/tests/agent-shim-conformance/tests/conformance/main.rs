//! The harness that runs the conformance corpus against the Rust crates.
//!
//! It is a plain `main` (the test target sets `harness = false`) so that, once a case fails, the output names the case id. A corpus case is run when every function its steps name is registered below, and counted as not yet run otherwise, so a module's cases start running in the change that ports it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agent_shim::parse::{Outcome, parse};
use serde_json::{Value, json};

/// What the corpus writes where the program's version stands.
const VERSION_PLACEHOLDER: &str = "<version>";

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../conformance")
}

/// What the command line did for `args`, in the shape the cases record: what it printed, its status, and the arguments `run` forwarded to the launcher.
fn command_line(args: &[String]) -> Value {
    match parse(args, VERSION_PLACEHOLDER, &|_| None) {
        Outcome::Stopped {
            stdout,
            stderr,
            code,
        } => json!({ "stdout": stdout, "stderr": stderr, "code": code, "forwarded": null }),
        Outcome::Command(parsed) => {
            json!({ "stdout": "", "stderr": "", "code": 0, "forwarded": parsed.args })
        }
    }
}

/// Whether the function `name` is registered.
fn registered(name: &str) -> bool {
    matches!(name, "commandHelp" | "commandUsage")
}

/// The result of calling the registered function `name`.
fn call(name: &str, args: &[String]) -> Option<Value> {
    match name {
        "commandHelp" => {
            let mut with_help = args.to_vec();
            with_help.push("--help".to_owned());
            Some(command_line(&with_help))
        }
        "commandUsage" => Some(command_line(args)),
        _ => None,
    }
}

fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn main() -> ExitCode {
    let root = corpus_root();
    let mut failures: Vec<String> = Vec::new();
    let mut ran = 0usize;
    let mut not_run = 0usize;
    let mut files: Vec<PathBuf> = match fs::read_dir(root.join("function")) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect(),
        Err(error) => {
            eprintln!("cannot read the corpus: {error}");
            return ExitCode::FAILURE;
        }
    };
    files.sort();
    for file in files {
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(text) = fs::read_to_string(&file) else {
            failures.push(format!("{name}: unreadable"));
            continue;
        };
        let Ok(document) = serde_json::from_str::<Value>(&text) else {
            failures.push(format!("{name}: not JSON"));
            continue;
        };
        for case in document["cases"].as_array().cloned().unwrap_or_default() {
            let id = case["id"].as_str().unwrap_or("?").to_owned();
            let steps = case["steps"].as_array().cloned().unwrap_or_default();
            if !steps
                .iter()
                .all(|step| registered(step["fn"].as_str().unwrap_or("")))
            {
                not_run += 1;
                continue;
            }
            ran += 1;
            for step in steps {
                let function = step["fn"].as_str().unwrap_or("");
                let args = texts(&step["args"]);
                let actual = call(function, &args);
                let expected = step["expect"]["value"].clone();
                if actual.as_ref() != Some(&expected) {
                    let shown =
                        actual.map_or_else(|| "nothing".to_owned(), |value| value.to_string());
                    failures.push(format!(
                        "{id}: {function}({args:?})\n  expected {expected}\n  actual   {shown}"
                    ));
                }
            }
        }
    }
    println!(
        "{ran} corpus cases run, {not_run} not run because their functions are not ported yet"
    );
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        for failure in &failures {
            eprintln!("FAIL {failure}");
        }
        ExitCode::FAILURE
    }
}
