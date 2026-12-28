//! Detecting Claude Code subcommands in passthrough argv so non-session invocations skip session flags.

const CLAUDE_SUBCOMMANDS: [&str; 28] = [
    "agents",
    "attach",
    "auth",
    "auto-mode",
    "doctor",
    "edit-hook",
    "gateway",
    "import",
    "import-conversations",
    "install",
    "kill",
    "logs",
    "mcp",
    "plugin",
    "plugins",
    "project",
    "purge",
    "rc",
    "remote-control",
    "respawn",
    "rm",
    "sandbox",
    "setup-token",
    "stop",
    "ultrareview",
    "update",
    "upgrade",
    "workspace-trust",
];

const FIRST_ARGUMENT_SUBCOMMANDS: [&str; 6] = [
    "bridge",
    "daemon",
    "remote",
    "self-hosted-agent-proxy",
    "self-hosted-runner",
    "sync",
];

const FLAGS_BEFORE_DAEMON: [&str; 2] = [
    "--allow-dangerously-skip-permissions",
    "--dangerously-skip-permissions",
];

const VALUE_OPTIONS: [&str; 25] = [
    "--agent",
    "--agents",
    "--append-system-prompt",
    "--autocompact",
    "--debug-file",
    "--effort",
    "--environment",
    "--fallback-model",
    "--input-format",
    "--json-schema",
    "--max-budget-usd",
    "--model",
    "--name",
    "-n",
    "--output-format",
    "--permission-mode",
    "--permission-prompts",
    "--plugin-dir",
    "--plugin-url",
    "--remote-control-session-name-prefix",
    "--session-id",
    "--setting-sources",
    "--settings",
    "--system-prompt",
    "--system-prompt-snapshot",
];

const VARIADIC_OPTIONS: [&str; 9] = [
    "--add-dir",
    "--allowed-tools",
    "--allowedTools",
    "--betas",
    "--disallowed-tools",
    "--disallowedTools",
    "--file",
    "--mcp-config",
    "--tools",
];

const OPTIONAL_VALUE_OPTIONS: [&str; 11] = [
    "--cloud",
    "--debug",
    "-d",
    "--from-pr",
    "--prompt-suggestions",
    "--remote-control",
    "--resume",
    "-r",
    "--teleport",
    "--worktree",
    "-w",
];

fn is_option_value(token: Option<&String>) -> bool {
    token.is_some_and(|t| !t.starts_with('-'))
}

/// Returns `true` when `passthrough` runs a Claude Code subcommand rather than starting a session.
#[must_use]
pub fn is_claude_subcommand(passthrough: &[String]) -> bool {
    if passthrough
        .first()
        .is_some_and(|first| FIRST_ARGUMENT_SUBCOMMANDS.contains(&first.as_str()))
    {
        return true;
    }
    if passthrough
        .iter()
        .find(|token| !FLAGS_BEFORE_DAEMON.contains(&token.as_str()))
        .is_some_and(|token| token == "daemon")
    {
        return true;
    }

    let mut index = 0usize;
    while index < passthrough.len() {
        let token = &passthrough[index];
        if token == "--" {
            return false;
        }
        if !token.starts_with('-') {
            return CLAUDE_SUBCOMMANDS.contains(&token.as_str());
        }
        index += 1;
        if token.contains('=') {
            continue;
        }
        if VALUE_OPTIONS.contains(&token.as_str()) {
            index += 1;
        } else if VARIADIC_OPTIONS.contains(&token.as_str()) {
            while is_option_value(passthrough.get(index)) {
                index += 1;
            }
        } else if OPTIONAL_VALUE_OPTIONS.contains(&token.as_str())
            && is_option_value(passthrough.get(index))
        {
            index += 1;
        }
    }
    false
}
