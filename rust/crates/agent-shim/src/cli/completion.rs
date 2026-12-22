//! CLI handler and shell script generators for `agent-shim completion <shell>`,
//! matching `src/completion.ts`.

use agent_shim_core::launcher_core::argv::LAUNCHER_FLAG_NAMES;
use agent_shim_core::shell_quote::shell_quoted;

use crate::help::visible_options;
use crate::model::Cmd;
use crate::parse::Parsed;
use crate::table::ROOT;

use super::error::CliError;
use super::format::CliContext;

/// Legacy command alias kept in generated completions alongside `agent-shim`.
const LEGACY_COMMAND_NAME: &str = "claude-use";
const COMPLETION_COMMANDS: [&str; 2] = ["agent-shim", LEGACY_COMMAND_NAME];

/// Shells supported by `agent-shim completion <shell>`.
pub const COMPLETION_SHELLS: [&str; 3] = ["bash", "zsh", "fish"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionOption {
    flag: &'static str,
    description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionChild {
    name: &'static str,
    description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionTransition {
    parent_path: String,
    word: &'static str,
    target_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionNode {
    path: String,
    children: Vec<CompletionChild>,
    options: Vec<CompletionOption>,
    transitions: Vec<CompletionTransition>,
}

/// The first sentence of a command or option description: what fits a completion menu.
fn first_sentence(text: &str) -> String {
    for (idx, ch) in text.char_indices() {
        if ch == '.' {
            let next = text[idx + ch.len_utf8()..].chars().next();
            if next.is_none_or(char::is_whitespace) {
                return text[..idx].to_owned();
            }
        }
    }
    text.to_owned()
}

fn collect_nodes(cmd: &Cmd, path: &str, out: &mut Vec<CompletionNode>) {
    if cmd.hidden {
        return;
    }

    let visible_children: Vec<&Cmd> = cmd.children.iter().filter(|child| !child.hidden).collect();
    let children = visible_children
        .iter()
        .map(|child| CompletionChild {
            name: child.name,
            description: first_sentence(child.description),
        })
        .collect();

    let transitions = visible_children
        .iter()
        .map(|child| CompletionTransition {
            parent_path: path.to_owned(),
            word: child.name,
            target_path: format!("{path}/{}", child.name),
        })
        .collect();

    // Commander forwards a `run` command's arguments untouched, so every command named `run` below the root completes the launcher's flags.
    let options = if cmd.name == "run" && path != "root" {
        LAUNCHER_FLAG_NAMES
            .iter()
            .map(|&flag| CompletionOption {
                flag,
                description: "agent-shim launch flag".to_owned(),
            })
            .collect()
    } else {
        visible_options(cmd)
            .into_iter()
            .filter_map(|opt| {
                opt.long.map(|flag| CompletionOption {
                    flag,
                    description: first_sentence(opt.description),
                })
            })
            .collect()
    };

    out.push(CompletionNode {
        path: path.to_owned(),
        children,
        options,
        transitions,
    });

    for child in visible_children {
        let child_path = format!("{path}/{}", child.name);
        collect_nodes(child, &child_path, out);
    }
}

fn escape_zsh_pair(name: &str, description: &str) -> String {
    let escaped_desc = description.replace(':', "\\:");
    shell_quoted(&format!("{name}:{escaped_desc}"))
}

fn escape_fish_single_quoted(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("\\'"),
            other => escaped.push(other),
        }
    }
    escaped.push('\'');
    escaped
}

fn bash_script(nodes: &[CompletionNode]) -> String {
    let mut out = String::new();
    out.push_str("# agent-shim bash completion. Load with: source <(agent-shim completion bash)\n");
    out.push_str("_agent_shim() {\n");
    out.push_str("  local cur=\"${COMP_WORDS[COMP_CWORD]}\" node=root candidates=\"\" i\n");
    out.push_str("  for ((i = 1; i < COMP_CWORD; i++)); do\n");
    out.push_str("    case \"${node}:${COMP_WORDS[i]}\" in\n");
    for node in nodes {
        for tr in &node.transitions {
            out.push_str(&format!(
                "      '{}:{}') node='{}' ;;\n",
                tr.parent_path, tr.word, tr.target_path
            ));
        }
    }
    out.push_str("    esac\n");
    out.push_str("  done\n");
    out.push_str("  case \"${node}\" in\n");
    for node in nodes {
        let mut words: Vec<&str> = node.children.iter().map(|c| c.name).collect();
        words.extend(node.options.iter().map(|o| o.flag));
        out.push_str(&format!(
            "    '{}') candidates='{}' ;;\n",
            node.path,
            words.join(" ")
        ));
    }
    out.push_str("  esac\n");
    out.push_str("  COMPREPLY=($(compgen -W \"${candidates}\" -- \"${cur}\"))\n");
    out.push_str("}\n");
    out.push_str(&format!(
        "complete -o default -F _agent_shim {}\n",
        COMPLETION_COMMANDS.join(" ")
    ));
    out
}

fn zsh_script(nodes: &[CompletionNode]) -> String {
    let mut out = String::new();
    out.push_str(&format!("#compdef {}\n", COMPLETION_COMMANDS.join(" ")));
    out.push_str(
        "# agent-shim zsh completion. Load with: source <(agent-shim completion zsh), after compinit.\n",
    );
    out.push_str("_agent_shim() {\n");
    out.push_str("  local node=root word\n");
    out.push_str("  local -a candidates\n");
    out.push_str("  for word in \"${(@)words[2,CURRENT-1]}\"; do\n");
    out.push_str("    case \"${node}:${word}\" in\n");
    for node in nodes {
        for tr in &node.transitions {
            out.push_str(&format!(
                "      '{}:{}') node='{}' ;;\n",
                tr.parent_path, tr.word, tr.target_path
            ));
        }
    }
    out.push_str("    esac\n");
    out.push_str("  done\n");
    out.push_str("  case \"${node}\" in\n");
    for node in nodes {
        let mut entries: Vec<String> = node
            .children
            .iter()
            .map(|c| escape_zsh_pair(c.name, &c.description))
            .collect();
        entries.extend(
            node.options
                .iter()
                .map(|o| escape_zsh_pair(o.flag, &o.description)),
        );
        out.push_str(&format!(
            "    '{}') candidates=({}) ;;\n",
            node.path,
            entries.join(" ")
        ));
    }
    out.push_str("  esac\n");
    out.push_str("  _describe -t commands 'agent-shim' candidates\n");
    out.push_str("}\n");
    out.push_str("if [ \"${funcstack[1]}\" = \"_agent_shim\" ]; then\n");
    out.push_str("  _agent_shim \"$@\"\n");
    out.push_str("else\n");
    out.push_str(&format!(
        "  compdef _agent_shim {}\n",
        COMPLETION_COMMANDS.join(" ")
    ));
    out.push_str("fi\n");
    out
}

fn fish_script(nodes: &[CompletionNode]) -> String {
    let mut out = String::new();
    out.push_str("# agent-shim fish completion. Load with: agent-shim completion fish | source\n");
    out.push_str("function __agent_shim_node\n");
    out.push_str("    set -l node root\n");
    out.push_str("    for word in (commandline -opc)[2..-1]\n");
    out.push_str("        switch \"$node:$word\"\n");
    for node in nodes {
        for tr in &node.transitions {
            out.push_str(&format!(
                "            case '{}:{}'\n",
                tr.parent_path, tr.word
            ));
            out.push_str(&format!("                set node '{}'\n", tr.target_path));
        }
    }
    out.push_str("        end\n");
    out.push_str("    end\n");
    out.push_str("    echo $node\n");
    out.push_str("end\n");
    out.push_str(&format!("complete -c {} -f\n", COMPLETION_COMMANDS[0]));

    for node in nodes {
        for child in &node.children {
            let desc = escape_fish_single_quoted(&child.description);
            for cmd_name in COMPLETION_COMMANDS {
                out.push_str(&format!(
                    "complete -c {cmd_name} -n 'test (__agent_shim_node) = {}' -a '{}' -d {desc}\n",
                    node.path, child.name
                ));
            }
        }
        for opt in &node.options {
            let long_name = opt.flag.trim_start_matches("--");
            let desc = escape_fish_single_quoted(&opt.description);
            for cmd_name in COMPLETION_COMMANDS {
                out.push_str(&format!(
                    "complete -c {cmd_name} -n 'test (__agent_shim_node) = {}' -l '{long_name}' -d {desc}\n",
                    node.path
                ));
            }
        }
    }

    out
}

/// Generates a shell completion script for `shell` (`bash`, `zsh`, or `fish`).
///
/// # Errors
///
/// Returns `CliError::Usage` when `shell` is not one of [`COMPLETION_SHELLS`].
pub fn build_completion_script(shell: &str) -> Result<String, CliError> {
    let mut nodes = Vec::new();
    collect_nodes(&ROOT, "root", &mut nodes);
    match shell {
        "bash" => Ok(bash_script(&nodes)),
        "zsh" => Ok(zsh_script(&nodes)),
        "fish" => Ok(fish_script(&nodes)),
        _ => Err(CliError::Usage(format!(
            "Unsupported shell \"{shell}\". Supported shells: {}.",
            COMPLETION_SHELLS.join(", ")
        ))),
    }
}

/// Executes `agent-shim completion <shell>`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `<shell>` is missing or unsupported.
pub fn handle_completion(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let shell = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <shell>.".to_owned()))?;
    let script = build_completion_script(shell)?;
    ctx.io.out_line(script.trim_end_matches('\n'));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sentence_strips_second_sentence_and_trailing_period() {
        assert_eq!(
            first_sentence("Manage shim. Off by default."),
            "Manage shim"
        );
        assert_eq!(
            first_sentence("Use claude.ai login\nfor features."),
            "Use claude.ai login\nfor features"
        );
    }

    #[test]
    fn every_run_command_below_the_root_completes_the_launcher_flags() {
        let script = build_completion_script("bash").unwrap();
        for node in ["root/run", "root/job/run"] {
            let arm = script
                .lines()
                .find(|line| line.trim_start().starts_with(&format!("'{node}')")))
                .unwrap_or_else(|| panic!("no arm for {node}"));
            assert!(arm.contains("--identity"), "{arm}");
            assert!(!arm.contains("--help"), "{arm}");
        }
    }

    #[test]
    fn unsupported_shell_returns_usage_error() {
        let err = build_completion_script("pwsh").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Unsupported shell \"pwsh\". Supported shells: bash, zsh, fish."
        );
    }
}
