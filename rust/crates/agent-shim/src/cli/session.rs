//! CLI handlers for `agent-shim session <list|show>` matching `src/agents/commands.ts`
//! and `src/agents/realFs.ts`.

use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use agent_shim_core::agents::read::{AgentDirEntry, AgentFs, AgentNode, SessionSummary};
use agent_shim_core::agents::sessions::{
    IdentityStoreInput, SessionView, collect_session_list, show_session,
};
use agent_shim_core::stores::identities::{identity_directory, list_identities};
use serde_json::{Map, Value, json};

use crate::launcher::real_ports::RealConfigFs;
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};
use super::parsers::is_time_zone;

/// Production filesystem adapter for reading session transcripts and realpath-based shared history.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealAgentFs;

impl AgentFs for RealAgentFs {
    fn read_dir_entries(&self, dir: &Path) -> Result<Vec<AgentDirEntry>, String> {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.to_string()),
        };
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|err| err.to_string())?;
            let path = entry.path();
            let meta = std::fs::metadata(&path);
            let is_dir = meta.as_ref().is_ok_and(std::fs::Metadata::is_dir);
            let is_file = meta.as_ref().is_ok_and(std::fs::Metadata::is_file);
            out.push(AgentDirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_file,
                is_dir,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Ok(Some(raw)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn mtime_ms(&self, path: &Path) -> Option<f64> {
        std::fs::symlink_metadata(path)
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64() * 1000.0)
    }

    fn realpath(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }
}

/// Formats `session list` lines matching `src/agents/commands.ts::formatSessionList`.
#[must_use]
pub fn format_session_list(sessions: &[SessionSummary]) -> Vec<String> {
    if sessions.is_empty() {
        return vec!["no sessions with agents or workflow runs found".to_owned()];
    }
    sessions
        .iter()
        .map(|session| {
            let identity_label = match session.identities.len() {
                0 => "-".to_owned(),
                1 => session.identities[0].clone(),
                n => format!("{} +{}", session.identities[0], n - 1),
            };
            let updated = session.updated_at.as_deref().unwrap_or("-");
            let state = if session.superseded {
                " superseded"
            } else {
                ""
            };
            format!(
                "{identity_label}  {}  {updated}  agents={} runs={}{state}  {}",
                session.session_id,
                session.agent_count,
                session.workflow_run_count,
                session.project
            )
        })
        .collect()
}

fn format_agent_node(node: &AgentNode, depth: usize, lines: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    let mut parts = Vec::new();
    parts.push(format!(
        "{indent}- [{}] {} {}",
        node.kind.as_str(),
        node.agent_type,
        node.id
    ));

    if let Some(desc) = node.description.as_deref().filter(|s| !s.is_empty()) {
        parts.push(desc.to_owned());
    } else if let Some(name) = node.name.as_deref().filter(|s| !s.is_empty()) {
        parts.push(name.to_owned());
    }

    let mut attrs: Vec<&str> = Vec::new();
    if node.background == Some(true) {
        attrs.push("background");
    }
    if let Some(wf) = node.workflow_run_id.as_deref().filter(|s| !s.is_empty()) {
        attrs.push(wf);
    }
    if let Some(phase) = node.workflow_phase.as_deref().filter(|s| !s.is_empty()) {
        attrs.push(phase);
    }
    if let Some(team) = node.team_name.as_deref().filter(|s| !s.is_empty()) {
        attrs.push(team);
    }
    if node.stopped_by_user == Some(true) {
        attrs.push("stopped");
    }
    if !attrs.is_empty() {
        parts.push(format!("({})", attrs.join(", ")));
    }

    lines.push(parts.join("  "));
    for child in &node.children {
        format_agent_node(child, depth + 1, lines);
    }
}

/// Formats `session show` output lines matching `src/agents/commands.ts::formatSessionTree`.
#[must_use]
pub fn format_session_tree(view: &SessionView) -> Vec<String> {
    let tree = &view.tree;
    let superseded = if tree.superseded { " (superseded)" } else { "" };
    let mut lines = vec![format!(
        "session {}{}  identities {}  project {}",
        tree.session_id,
        superseded,
        view.identities.join(","),
        tree.project
    )];

    if tree.agents.is_empty() {
        lines.push("agents: none".to_owned());
    } else {
        lines.push("agents:".to_owned());
        for node in &tree.agents {
            format_agent_node(node, 1, &mut lines);
        }
    }

    if !tree.workflow_runs.is_empty() {
        lines.push("workflow runs:".to_owned());
        for run in &tree.workflow_runs {
            let wf_name = run.workflow_name.as_deref().unwrap_or("-");
            let status = run.status.as_deref().unwrap_or("-");
            let phases = if run.phases.is_empty() {
                "-".to_owned()
            } else {
                run.phases.join(" > ")
            };
            lines.push(format!(
                "  {}  {wf_name}  {status}  phases: {phases}",
                run.run_id
            ));
        }
    }

    if !tree.tasks.is_empty() {
        lines.push("tasks:".to_owned());
        for task in &tree.tasks {
            lines.push(format!("  [{}] {}  {}", task.status, task.id, task.subject));
        }
    }

    if !tree.problems.is_empty() {
        lines.push("problems:".to_owned());
        for problem in &tree.problems {
            lines.push(format!("  {}: {}", problem.path, problem.reason));
        }
    }

    lines
}

fn identity_store_inputs(ctx: &CliContext<'_>) -> Result<Vec<IdentityStoreInput>, CliError> {
    let entries = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    Ok(entries
        .into_iter()
        .map(|entry| IdentityStoreInput {
            name: entry.name,
            config_dir: identity_directory(&ctx.paths, &entry.id),
        })
        .collect())
}

fn session_view_to_json(view: &SessionView) -> Value {
    let mut obj = Map::new();
    obj.insert("identities".to_owned(), json!(view.identities));
    if let Value::Object(tree_map) = view.tree.to_json() {
        for (k, v) in tree_map {
            obj.insert(k, v);
        }
    }
    Value::Object(obj)
}

/// Executes `agent-shim session <list|show>`.
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, unknown identity, ambiguous prefix, missing session,
/// or config read errors.
pub fn handle_session(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    handle_session_with_fs(parsed, ctx, &RealAgentFs)
}

/// Executes `agent-shim session <list|show>` using the supplied [`AgentFs`] implementation.
///
/// # Errors
///
/// Returns [`CliError`] on invalid subcommand, lookup error, or store failure.
pub fn handle_session_with_fs(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    fs: &dyn AgentFs,
) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    let identities = identity_store_inputs(ctx)?;
    let filter_identity = parsed.str_opt("identity");
    let json = parsed.flag("json");

    match verb {
        "list" => {
            let include_all = parsed.flag("all");
            let sessions = collect_session_list(fs, &identities, filter_identity, include_all)
                .map_err(|err| CliError::Failure(err.message))?;
            if json {
                let arr: Vec<Value> = sessions.iter().map(SessionSummary::to_json).collect();
                print_json(&mut ctx.io, &Value::Array(arr));
            } else {
                for line in format_session_list(&sessions) {
                    ctx.io.out_line(&line);
                }
            }
            Ok(())
        }
        "show" => {
            let query = parsed.args.first().map(String::as_str).ok_or_else(|| {
                CliError::Usage("Missing required argument <session>.".to_owned())
            })?;
            let view = show_session(fs, &identities, query, filter_identity, &[])
                .map_err(|err| CliError::Failure(err.message))?;
            if json {
                print_json(&mut ctx.io, &session_view_to_json(&view));
            } else {
                for line in format_session_tree(&view) {
                    ctx.io.out_line(&line);
                }
            }
            Ok(())
        }
        _ => Err(CliError::Usage(format!(
            "Unknown session subcommand \"{verb}\"."
        ))),
    }
}
