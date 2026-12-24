//! The rules about what source files hold.

use std::path::Path;

use crate::error::TaskError;

/// The files that define or test the rule about cargo, which therefore hold what it refuses.
const CARGO_ENTRY_FILES: [&str; 3] = [
    "scripts/rust.sh",
    "scripts/check-cargo-entry.sh",
    "scripts/test-check-cargo-entry.sh",
];

/// Whether a line starts cargo as a command: cargo as a command word, or first in a list of arguments. Indirect forms such as `sh -c` are not detected.
fn runs_cargo(line: &str) -> bool {
    const NAME: &str = "cargo";
    let argument = |rest: &str| {
        let after = rest.trim_start_matches(char::is_whitespace);
        after.len() < rest.len()
            && after.starts_with(|c: char| c.is_alphabetic() || c == '+' || c == '-')
    };
    line.match_indices(NAME).any(|(index, _)| {
        let before = line[..index].trim_end();
        let command_position = before.is_empty()
            || before.ends_with([';', '&', '|', '(', '`'])
            || before.ends_with("run:")
            || before.ends_with("exec");
        if command_position && argument(&line[index + NAME.len()..]) {
            return true;
        }
        let quoted = |text: &str| text.starts_with(['"', '\'']);
        line[..index].ends_with(['"', '\''])
            && quoted(&line[index + NAME.len()..])
            && line[..index - 1].trim_end().ends_with('[')
    })
}

pub fn cargo_entry(root: &Path, files: &[String]) -> Result<Vec<String>, TaskError> {
    let mut found = Vec::new();
    for path in files {
        // Prose is reworded rather than parsed, and these formats hold names, not commands.
        if path.ends_with(".md")
            || path.ends_with(".lock")
            || path.ends_with("Cargo.toml")
            || path.starts_with("conformance/fixtures/")
            || CARGO_ENTRY_FILES.contains(&path.as_str())
        {
            continue;
        }
        let file = root.join(path);
        // A symlink that leads nowhere or a directory has no text to search.
        if !file.is_file() {
            continue;
        }
        let bytes = std::fs::read(&file).map_err(|source| TaskError::Io { path: file, source })?;
        for (number, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
            if runs_cargo(line) {
                found.push(format!(
                    "check-repo: {path}:{}: cargo is run outside scripts/rust.sh",
                    number + 1
                ));
            }
        }
    }
    Ok(found)
}

/// Where agent-shim starts a client that can spend tokens or start a window, and what a person configured that justifies it.
const CLIENT_SITES: [(&str, &str); 5] = [
    (
        "rust/crates/agent-shim/src/cli/job.rs",
        "opens a window or sends a job's prompt: only for what the person added",
    ),
    (
        "rust/crates/agent-shim/src/launcher/pool.rs",
        "asks for usage and sends no model request",
    ),
    (
        "rust/crates/agent-shim/src/supervise/compaction.rs",
        "sends one summarisation request: only for a pool set to compact",
    ),
    (
        "rust/crates/agent-shim-door/src/keepers.rs",
        "the door's own calls of the client, made for its keepers",
    ),
    (
        "rust/crates/agent-shim-door/src/runtime.rs",
        "the keepers: usage queries, and windows and jobs the person configured",
    ),
];

/// The operations of the client crate that start `claude`.
const CLIENT_OPERATIONS: [&str; 4] = ["probe_usage", "open_window", "run_job", "compact_session"];

/// The code of a module, without the test module that ends it.
fn without_tests(text: &str) -> &str {
    text.match_indices("#[cfg(test)]")
        .find(|(index, marker)| {
            let after = text[index + marker.len()..].trim_start();
            after.starts_with("mod ")
                && after.lines().next().is_some_and(|line| line.ends_with('{'))
        })
        .map_or(text, |(index, _)| &text[..index])
}

fn names(code: &str, word: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices(word).any(|(index, _)| {
        !code[..index].chars().next_back().is_some_and(part)
            && !code[index + word.len()..].chars().next().is_some_and(part)
    })
}

/// Whether the code starts the client.
fn starts_client(code: &str) -> bool {
    names(code, "agent_shim_claude_print") && CLIENT_OPERATIONS.iter().any(|word| names(code, word))
}

/// Whether the code builds a request to the messages endpoint.
fn builds_messages_request(code: &str) -> bool {
    code.lines().any(|line| {
        line.contains("/v1/messages") && (line.contains(".uri(") || line.contains("Request::post("))
    })
}

pub fn inference_sites(root: &Path, files: &[String]) -> Result<Vec<String>, TaskError> {
    let mut problems = Vec::new();
    let mut starting = Vec::new();
    for path in files {
        let library = path.starts_with("rust/crates/agent-shim-claude-print/");
        if !path.starts_with("rust/crates/")
            || !path.contains("/src/")
            || !path.ends_with(".rs")
            || path.ends_with("/tests.rs")
            || path.contains("/tests/")
            || library
        {
            continue;
        }
        let text = super::read(&root.join(path))?;
        let code = without_tests(&text);
        if starts_client(code) {
            starting.push(path.as_str());
        }
        // The door and the Codex translation serve the routes a person's own requests take.
        let serves = path.starts_with("rust/crates/agent-shim-door/")
            || path.starts_with("rust/crates/agent-shim-core/src/codex_core/");
        if !serves && builds_messages_request(code) {
            problems.push(format!(
                "check-repo: {path} builds a messages request outside the routes the door serves"
            ));
        }
    }
    for path in &starting {
        if !CLIENT_SITES.iter().any(|(site, _)| site == path) {
            problems.push(format!(
                "check-repo: {path} starts the client, and is not a configured site: add it with what justifies it"
            ));
        }
    }
    for (site, why) in CLIENT_SITES {
        if !starting.contains(&site) {
            problems.push(format!(
                "check-repo: {site} no longer starts the client, so remove it from the sites ({why})"
            ));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The command is assembled, so the rule does not refuse this file.
    fn command() -> String {
        ["car", "go"].concat()
    }

    #[test]
    fn a_command_word_or_a_first_argument_is_refused() {
        let cargo = command();
        for line in [
            format!("{cargo} build"),
            format!("  true && {cargo} +nightly fmt"),
            format!("run: {cargo} test"),
            format!("exec {cargo} --version"),
            format!("run([ \"{cargo}\", \"build\"])"),
            format!("x | {cargo} run"),
        ] {
            assert!(runs_cargo(&line), "{line}");
        }
    }

    #[test]
    fn other_mentions_of_the_name_pass() {
        let cargo = command();
        for line in [
            format!("the {cargo} build directory"),
            format!("sh scripts/rust.sh build # not {cargo}"),
            format!("{cargo}_home=x"),
            format!("{cargo}: yes"),
            format!("key = \"{cargo}\""),
        ] {
            assert!(!runs_cargo(&line), "{line}");
        }
    }

    #[test]
    fn only_code_outside_the_tests_starts_the_client() {
        let code = "use agent_shim_claude_print::operations::open_window;\n";
        assert!(starts_client(code));
        assert!(!starts_client(
            "use agent_shim_claude_print::AbortHandle; fn compact_session_after_move() {}"
        ));
        let tested = format!("fn a() {{}}\n#[cfg(test)]\nmod tests {{\n{code}}}\n");
        assert!(!starts_client(without_tests(&tested)));
        assert!(builds_messages_request(
            "Request::builder().uri(\"/v1/messages\")"
        ));
        assert!(!builds_messages_request("route == \"/v1/messages\""));
    }
}
