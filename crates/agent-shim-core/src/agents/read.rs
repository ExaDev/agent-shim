//! Pure on-disk session, subagent tree, task list, and workflow run reader.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::iso_time::iso_of;
use crate::numbers::js_number_string;

const PROJECTS_DIR: &str = "projects";
const TASKS_DIR: &str = "tasks";
const SUBAGENTS_DIR: &str = "subagents";
const WORKFLOWS_DIR: &str = "workflows";
const AGENT_FILE_PREFIX: &str = "agent-";
const META_SUFFIX: &str = ".meta.json";
const TRANSCRIPT_SUFFIX: &str = ".jsonl";
const SHORT_SESSION_ID_LENGTH: usize = 8;
const SHORT_SESSION_LIST_PREFIX: &str = "session-";
const JSON_SUFFIX: &str = ".json";
const WORKFLOW_RUN_PREFIX: &str = "wf_";
const FORK_AGENT_TYPE: &str = "fork";
const WORKFLOW_AGENT_TYPE: &str = "workflow-subagent";
const TEAMMATE_TASK_KIND: &str = "in_process_teammate";
const BACKGROUND_REQUEST_SHAPE: &str = "background";
const SESSION_SPAWN_DEPTH: u64 = 1;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_SAFE_INTEGER_F64: f64 = 9_007_199_254_740_991.0;

/// Directory entry returned by [`AgentFs::read_dir_entries`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentDirEntry {
    pub name: String,
    pub is_file: bool,
    pub is_dir: bool,
}

/// Operating-system-free filesystem port for reading Claude Code agent trees.
pub trait AgentFs {
    /// Lists immediate entries of `dir`. Implementations must return `Ok(Vec::new())` when `dir`
    /// does not exist, and `Err(reason)` only when an existing directory cannot be listed.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error message on permission or I/O failures.
    fn read_dir_entries(&self, dir: &Path) -> Result<Vec<AgentDirEntry>, String>;

    /// Reads a UTF-8 file, returning `Ok(None)` when absent or `Err(reason)` when unreadable.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error message when reading an existing entry fails.
    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String>;

    /// Modification time in Unix epoch milliseconds (`lstat`), or `None` when absent.
    fn mtime_ms(&self, path: &Path) -> Option<f64>;

    /// Resolves symbolic links, or returns `None` when the target does not exist.
    fn realpath(&self, path: &Path) -> Option<PathBuf>;
}

/// Session reference discovered under `projects/<project>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRef {
    pub project: String,
    pub session_id: String,
    pub superseded: bool,
    pub entry: String,
}

/// Cheap listing summary of one session (from directory entries and transcript stat only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub project: String,
    pub session_id: String,
    pub superseded: bool,
    pub entry: String,
    pub agent_count: u64,
    pub workflow_run_count: u64,
    pub updated_at: Option<String>,
    pub identities: Vec<String>,
}

impl SessionSummary {
    /// Serializes this summary to the exact `SessionSummarySchema` JSON representation.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("project".to_owned(), Value::String(self.project.clone()));
        obj.insert(
            "sessionId".to_owned(),
            Value::String(self.session_id.clone()),
        );
        obj.insert("superseded".to_owned(), Value::Bool(self.superseded));
        obj.insert("entry".to_owned(), Value::String(self.entry.clone()));
        obj.insert("agentCount".to_owned(), json!(self.agent_count));
        obj.insert(
            "workflowRunCount".to_owned(),
            json!(self.workflow_run_count),
        );
        if let Some(updated_at) = &self.updated_at {
            obj.insert("updatedAt".to_owned(), Value::String(updated_at.clone()));
        }
        obj.insert(
            "identities".to_owned(),
            Value::Array(self.identities.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(obj)
    }
}

/// Agent kind derived from `.meta.json` and directory placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentKind {
    Subagent,
    Fork,
    WorkflowAgent,
    Teammate,
}

impl AgentKind {
    /// Kebab-case wire label matching `AgentKindSchema`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Subagent => "subagent",
            Self::Fork => "fork",
            Self::WorkflowAgent => "workflow-agent",
            Self::Teammate => "teammate",
        }
    }
}

/// Leniently parsed `.meta.json` fields (ignoring unknown fields).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMeta {
    pub agent_type: String,
    pub is_fork: Option<bool>,
    pub description: Option<String>,
    pub name: Option<String>,
    pub tool_use_id: Option<String>,
    pub spawn_depth: Option<u64>,
    pub parent_agent_id: Option<String>,
    pub model: Option<String>,
    pub request_shape: Option<String>,
    pub request_non_interactive: Option<bool>,
    pub workflow_phase: Option<String>,
    pub task_kind: Option<String>,
    pub team_name: Option<String>,
    pub worktree_path: Option<String>,
    pub worktree_branch: Option<String>,
    pub stopped_by_user: Option<bool>,
}

/// One node in a session's on-disk agent tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentNode {
    pub id: String,
    pub kind: AgentKind,
    pub agent_type: String,
    pub description: Option<String>,
    pub name: Option<String>,
    pub tool_use_id: Option<String>,
    pub spawn_depth: Option<u64>,
    pub model: Option<String>,
    pub background: Option<bool>,
    pub workflow_run_id: Option<String>,
    pub workflow_phase: Option<String>,
    pub team_name: Option<String>,
    pub stopped_by_user: Option<bool>,
    pub transcript: String,
    pub children: Vec<Self>,
}

impl AgentNode {
    /// Serializes this node (and recursively its children) to JSON matching `AgentNodeSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        obj.insert(
            "kind".to_owned(),
            Value::String(self.kind.as_str().to_owned()),
        );
        obj.insert(
            "agentType".to_owned(),
            Value::String(self.agent_type.clone()),
        );
        if let Some(description) = &self.description {
            obj.insert("description".to_owned(), Value::String(description.clone()));
        }
        if let Some(name) = &self.name {
            obj.insert("name".to_owned(), Value::String(name.clone()));
        }
        if let Some(tool_use_id) = &self.tool_use_id {
            obj.insert("toolUseId".to_owned(), Value::String(tool_use_id.clone()));
        }
        if let Some(spawn_depth) = self.spawn_depth {
            obj.insert("spawnDepth".to_owned(), json!(spawn_depth));
        }
        if let Some(model) = &self.model {
            obj.insert("model".to_owned(), Value::String(model.clone()));
        }
        if let Some(background) = self.background {
            obj.insert("background".to_owned(), Value::Bool(background));
        }
        if let Some(workflow_run_id) = &self.workflow_run_id {
            obj.insert(
                "workflowRunId".to_owned(),
                Value::String(workflow_run_id.clone()),
            );
        }
        if let Some(workflow_phase) = &self.workflow_phase {
            obj.insert(
                "workflowPhase".to_owned(),
                Value::String(workflow_phase.clone()),
            );
        }
        if let Some(team_name) = &self.team_name {
            obj.insert("teamName".to_owned(), Value::String(team_name.clone()));
        }
        if let Some(stopped_by_user) = self.stopped_by_user {
            obj.insert("stoppedByUser".to_owned(), Value::Bool(stopped_by_user));
        }
        obj.insert(
            "transcript".to_owned(),
            Value::String(self.transcript.clone()),
        );
        obj.insert(
            "children".to_owned(),
            Value::Array(self.children.iter().map(Self::to_json).collect()),
        );
        Value::Object(obj)
    }
}

/// Task entry read from `tasks/<scope>/<n>.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskItem {
    pub id: String,
    pub subject: String,
    pub description: Option<String>,
    pub status: String,
    pub active_form: Option<String>,
    pub owner: Option<String>,
    pub metadata: Option<Map<String, Value>>,
    pub blocks: Vec<String>,
    pub blocked_by: Vec<String>,
    pub task_list: Option<String>,
}

impl TaskItem {
    /// Serializes this task item to JSON matching `TaskItemSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        obj.insert("subject".to_owned(), Value::String(self.subject.clone()));
        if let Some(description) = &self.description {
            obj.insert("description".to_owned(), Value::String(description.clone()));
        }
        obj.insert("status".to_owned(), Value::String(self.status.clone()));
        if let Some(active_form) = &self.active_form {
            obj.insert("activeForm".to_owned(), Value::String(active_form.clone()));
        }
        if let Some(owner) = &self.owner {
            obj.insert("owner".to_owned(), Value::String(owner.clone()));
        }
        if let Some(metadata) = &self.metadata {
            obj.insert("metadata".to_owned(), Value::Object(metadata.clone()));
        }
        obj.insert(
            "blocks".to_owned(),
            Value::Array(self.blocks.iter().cloned().map(Value::String).collect()),
        );
        obj.insert(
            "blockedBy".to_owned(),
            Value::Array(self.blocked_by.iter().cloned().map(Value::String).collect()),
        );
        if let Some(task_list) = &self.task_list {
            obj.insert("taskList".to_owned(), Value::String(task_list.clone()));
        }
        Value::Object(obj)
    }
}

/// Workflow run summary read from `workflows/wf_<run-id>.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowRun {
    pub run_id: String,
    pub workflow_name: Option<String>,
    pub status: Option<String>,
    pub start_time: Option<f64>,
    pub phases: Vec<String>,
    pub summary: Option<String>,
}

impl WorkflowRun {
    /// Serializes this workflow run to JSON matching `WorkflowRunSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("runId".to_owned(), Value::String(self.run_id.clone()));
        if let Some(workflow_name) = &self.workflow_name {
            obj.insert(
                "workflowName".to_owned(),
                Value::String(workflow_name.clone()),
            );
        }
        if let Some(status) = &self.status {
            obj.insert("status".to_owned(), Value::String(status.clone()));
        }
        if let Some(start_time) = self.start_time {
            obj.insert("startTime".to_owned(), json!(start_time));
        }
        obj.insert(
            "phases".to_owned(),
            Value::Array(self.phases.iter().cloned().map(Value::String).collect()),
        );
        if let Some(summary) = &self.summary {
            obj.insert("summary".to_owned(), Value::String(summary.clone()));
        }
        Value::Object(obj)
    }
}

/// Problem encountered while reading files for a session's agent tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentTreeProblem {
    pub path: String,
    pub reason: String,
}

impl AgentTreeProblem {
    /// Serializes this problem to `{ "path": ..., "reason": ... }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "reason": self.reason,
        })
    }
}

/// Complete on-disk agent hierarchy, tasks, workflow runs, and problems for a session.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionAgentTree {
    pub project: String,
    pub session_id: String,
    pub superseded: bool,
    pub agents: Vec<AgentNode>,
    pub tasks: Vec<TaskItem>,
    pub workflow_runs: Vec<WorkflowRun>,
    pub problems: Vec<AgentTreeProblem>,
}

impl SessionAgentTree {
    /// Serializes this tree to JSON matching `AgentTree` schema (`schema/AgentTree.schema.json`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "project": self.project,
            "sessionId": self.session_id,
            "superseded": self.superseded,
            "agents": self.agents.iter().map(AgentNode::to_json).collect::<Vec<_>>(),
            "tasks": self.tasks.iter().map(TaskItem::to_json).collect::<Vec<_>>(),
            "workflowRuns": self.workflow_runs.iter().map(WorkflowRun::to_json).collect::<Vec<_>>(),
            "problems": self.problems.iter().map(AgentTreeProblem::to_json).collect::<Vec<_>>(),
        })
    }
}

pub(crate) fn cmp_utf16(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

fn parse_entry(project: &str, entry: &str) -> SessionRef {
    let mut split_at = None;
    for marker in [".superseded-", ".orphaned-"] {
        if let Some(pos) = entry.rfind(marker) {
            let after_dash = pos + marker.len();
            if pos > 0 && after_dash < entry.len() {
                match split_at {
                    None => split_at = Some(pos),
                    Some(prev) if pos > prev => split_at = Some(pos),
                    Some(_) => {}
                }
            }
        }
    }
    match split_at {
        Some(pos) => SessionRef {
            project: project.to_owned(),
            session_id: entry[..pos].to_owned(),
            superseded: true,
            entry: entry.to_owned(),
        },
        None => SessionRef {
            project: project.to_owned(),
            session_id: entry.to_owned(),
            superseded: false,
            entry: entry.to_owned(),
        },
    }
}

fn join_rel(segments: &[&str]) -> String {
    segments
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/")
}

fn fs_path_from_rel(config_dir: &Path, relative: &str) -> PathBuf {
    let mut out = config_dir.to_path_buf();
    for seg in relative.split('/').filter(|s| !s.is_empty()) {
        out.push(seg);
    }
    out
}

fn list_names_best_effort(fs: &dyn AgentFs, dir: &Path) -> Vec<String> {
    fs.read_dir_entries(dir)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

/// Discovers every session under `config_dir/projects/`, sorted by project then entry.
#[must_use]
pub fn list_session_refs(fs: &dyn AgentFs, config_dir: &Path) -> Vec<SessionRef> {
    let mut found = Vec::new();
    let projects_root = config_dir.join(PROJECTS_DIR);
    for project in list_names_best_effort(fs, &projects_root) {
        let project_dir = projects_root.join(&project);
        let mut entries = BTreeSet::new();
        for name in list_names_best_effort(fs, &project_dir) {
            if let Some(stem) = name.strip_suffix(TRANSCRIPT_SUFFIX) {
                entries.insert(stem.to_owned());
                continue;
            }
            let children = list_names_best_effort(fs, &project_dir.join(&name));
            if children
                .iter()
                .any(|c| c == SUBAGENTS_DIR || c == WORKFLOWS_DIR)
            {
                entries.insert(name);
            }
        }
        for entry in entries {
            found.push(parse_entry(&project, &entry));
        }
    }
    found.sort_by(|left, right| {
        cmp_utf16(&left.project, &right.project).then_with(|| cmp_utf16(&left.entry, &right.entry))
    });
    found
}

/// Lists and summarises every session under `config_dir`, attributing each to `identity_name`.
#[must_use]
pub fn list_sessions(
    fs: &dyn AgentFs,
    config_dir: &Path,
    identity_name: &str,
) -> Vec<SessionSummary> {
    list_session_refs(fs, config_dir)
        .into_iter()
        .map(|r| {
            summarise_session(
                fs,
                config_dir,
                &r.project,
                &r.entry,
                vec![identity_name.to_owned()],
            )
        })
        .collect()
}

/// Summarises a single session directory without reading any agent metadata files.
#[must_use]
pub fn summarise_session(
    fs: &dyn AgentFs,
    config_dir: &Path,
    project: &str,
    entry: &str,
    identities: Vec<String>,
) -> SessionSummary {
    let parsed = parse_entry(project, entry);
    let session_dir = config_dir.join(PROJECTS_DIR).join(project).join(entry);
    let subagents_dir = session_dir.join(SUBAGENTS_DIR);
    let workflows_under_subagents = subagents_dir.join(WORKFLOWS_DIR);
    let is_meta = |name: &str| name.starts_with(AGENT_FILE_PREFIX) && name.ends_with(META_SUFFIX);

    let mut agent_count: u64 = u64::try_from(
        list_names_best_effort(fs, &subagents_dir)
            .into_iter()
            .filter(|name| is_meta(name))
            .count(),
    )
    .unwrap_or(u64::MAX);
    for run_dir in list_names_best_effort(fs, &workflows_under_subagents) {
        if run_dir.starts_with(WORKFLOW_RUN_PREFIX) {
            let count = u64::try_from(
                list_names_best_effort(fs, &workflows_under_subagents.join(&run_dir))
                    .into_iter()
                    .filter(|name| is_meta(name))
                    .count(),
            )
            .unwrap_or(u64::MAX);
            agent_count = agent_count.saturating_add(count);
        }
    }
    let workflow_run_count: u64 = u64::try_from(
        list_names_best_effort(fs, &session_dir.join(WORKFLOWS_DIR))
            .into_iter()
            .filter(|name| name.starts_with(WORKFLOW_RUN_PREFIX) && name.ends_with(JSON_SUFFIX))
            .count(),
    )
    .unwrap_or(u64::MAX);

    let transcript_path = config_dir
        .join(PROJECTS_DIR)
        .join(project)
        .join(format!("{entry}{TRANSCRIPT_SUFFIX}"));
    let updated_at = fs.mtime_ms(&transcript_path).and_then(iso_of);

    SessionSummary {
        project: parsed.project,
        session_id: parsed.session_id,
        superseded: parsed.superseded,
        entry: parsed.entry,
        agent_count,
        workflow_run_count,
        updated_at,
        identities,
    }
}

struct LocatedAgent {
    id: String,
    meta_path: String,
    transcript_path: String,
    workflow_run_id: Option<String>,
}

struct ReadAgent {
    located: LocatedAgent,
    meta: AgentMeta,
}

fn read_file_or_report(
    fs: &dyn AgentFs,
    config_dir: &Path,
    relative: &str,
    problems: &mut Vec<AgentTreeProblem>,
) -> Option<String> {
    let target = fs_path_from_rel(config_dir, relative);
    match fs.read_file_utf8(&target) {
        Ok(found) => found,
        Err(reason) => {
            problems.push(AgentTreeProblem {
                path: relative.to_owned(),
                reason: format!("could not be read: {reason}"),
            });
            None
        }
    }
}

fn list_dir_or_report(
    fs: &dyn AgentFs,
    config_dir: &Path,
    relative: &str,
    problems: &mut Vec<AgentTreeProblem>,
) -> Vec<String> {
    let target = fs_path_from_rel(config_dir, relative);
    match fs.read_dir_entries(&target) {
        Ok(entries) => entries.into_iter().map(|entry| entry.name).collect(),
        Err(reason) => {
            problems.push(AgentTreeProblem {
                path: relative.to_owned(),
                reason: format!("could not be listed: {reason}"),
            });
            Vec::new()
        }
    }
}

fn locate_agents(
    fs: &dyn AgentFs,
    config_dir: &Path,
    relative_dir: &str,
    workflow_run_id: Option<&str>,
    problems: &mut Vec<AgentTreeProblem>,
) -> Vec<LocatedAgent> {
    let mut located = Vec::new();
    for name in list_dir_or_report(fs, config_dir, relative_dir, problems) {
        if let Some(stem) = name
            .strip_prefix(AGENT_FILE_PREFIX)
            .and_then(|s| s.strip_suffix(META_SUFFIX))
        {
            let id = stem.to_owned();
            let transcript_name = format!("{AGENT_FILE_PREFIX}{id}{TRANSCRIPT_SUFFIX}");
            located.push(LocatedAgent {
                id,
                meta_path: join_rel(&[relative_dir, &name]),
                transcript_path: join_rel(&[relative_dir, &transcript_name]),
                workflow_run_id: workflow_run_id.map(str::to_owned),
            });
        }
    }
    located
}

fn opt_string_field(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

fn opt_bool_field(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, ()> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(()),
    }
}

fn opt_nonneg_int_field(obj: &Map<String, Value>, key: &str) -> Result<Option<u64>, ()> {
    match obj.get(key) {
        None => Ok(None),
        Some(val) => {
            if let Some(u) = val.as_u64() {
                return (u <= MAX_SAFE_INTEGER).then_some(Some(u)).ok_or(());
            }
            let Some(f) = val.as_f64() else {
                return Err(());
            };
            if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= MAX_SAFE_INTEGER_F64 {
                js_number_string(f).parse::<u64>().map(Some).map_err(|_| ())
            } else {
                Err(())
            }
        }
    }
}

fn parse_agent_meta(text: &str) -> Option<AgentMeta> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let agent_type = obj.get("agentType")?.as_str()?.to_owned();
    Some(AgentMeta {
        agent_type,
        is_fork: opt_bool_field(obj, "isFork").ok()?,
        description: opt_string_field(obj, "description").ok()?,
        name: opt_string_field(obj, "name").ok()?,
        tool_use_id: opt_string_field(obj, "toolUseId").ok()?,
        spawn_depth: opt_nonneg_int_field(obj, "spawnDepth").ok()?,
        parent_agent_id: opt_string_field(obj, "parentAgentId").ok()?,
        model: opt_string_field(obj, "model").ok()?,
        request_shape: opt_string_field(obj, "requestShape").ok()?,
        request_non_interactive: opt_bool_field(obj, "requestNonInteractive").ok()?,
        workflow_phase: opt_string_field(obj, "workflowPhase").ok()?,
        task_kind: opt_string_field(obj, "taskKind").ok()?,
        team_name: opt_string_field(obj, "teamName").ok()?,
        worktree_path: opt_string_field(obj, "worktreePath").ok()?,
        worktree_branch: opt_string_field(obj, "worktreeBranch").ok()?,
        stopped_by_user: opt_bool_field(obj, "stoppedByUser").ok()?,
    })
}

fn kind_of(meta: &AgentMeta, workflow_run_id: Option<&str>) -> AgentKind {
    if meta.is_fork == Some(true) || meta.agent_type == FORK_AGENT_TYPE {
        return AgentKind::Fork;
    }
    if workflow_run_id.is_some() || meta.agent_type == WORKFLOW_AGENT_TYPE {
        return AgentKind::WorkflowAgent;
    }
    if meta.task_kind.as_deref() == Some(TEAMMATE_TASK_KIND) || meta.team_name.is_some() {
        return AgentKind::Teammate;
    }
    AgentKind::Subagent
}

fn to_node(read: &ReadAgent, children: Vec<AgentNode>) -> AgentNode {
    let meta = &read.meta;
    let located = &read.located;
    AgentNode {
        id: located.id.clone(),
        kind: kind_of(meta, located.workflow_run_id.as_deref()),
        agent_type: meta.agent_type.clone(),
        description: meta.description.clone(),
        name: meta.name.clone(),
        tool_use_id: meta.tool_use_id.clone(),
        spawn_depth: meta.spawn_depth,
        model: meta.model.clone(),
        background: meta
            .request_shape
            .as_deref()
            .map(|shape| shape == BACKGROUND_REQUEST_SHAPE),
        workflow_run_id: located.workflow_run_id.clone(),
        workflow_phase: meta.workflow_phase.clone(),
        team_name: meta.team_name.clone(),
        stopped_by_user: meta.stopped_by_user,
        transcript: located.transcript_path.clone(),
        children,
    }
}

fn would_cycle(parent_of: &BTreeMap<String, String>, child: &str, parent: &str) -> bool {
    let mut cursor = Some(parent);
    while let Some(curr) = cursor {
        if curr == child {
            return true;
        }
        cursor = parent_of.get(curr).map(String::as_str);
    }
    false
}

fn attach_parent(
    parent_of: &mut BTreeMap<String, String>,
    problems: &mut Vec<AgentTreeProblem>,
    child: &ReadAgent,
    parent: &str,
) {
    if would_cycle(parent_of, &child.located.id, parent) {
        problems.push(AgentTreeProblem {
            path: child.located.meta_path.clone(),
            reason: format!("parent {parent} would make a cycle"),
        });
        return;
    }
    parent_of.insert(child.located.id.clone(), parent.to_owned());
}

fn resolve_parents(
    fs: &dyn AgentFs,
    config_dir: &Path,
    agents: &BTreeMap<String, ReadAgent>,
    problems: &mut Vec<AgentTreeProblem>,
) -> BTreeMap<String, String> {
    let mut parent_of = BTreeMap::new();
    let mut transcript_cache: BTreeMap<String, String> = BTreeMap::new();

    for agent in agents.values() {
        let meta = &agent.meta;
        let located = &agent.located;
        if let Some(ref explicit_parent) = meta.parent_agent_id
            && agents.contains_key(explicit_parent)
        {
            attach_parent(&mut parent_of, problems, agent, explicit_parent);
            continue;
        }
        let depth = meta.spawn_depth;
        if depth.is_some_and(|d| d <= SESSION_SPAWN_DEPTH) || meta.tool_use_id.is_none() {
            if let Some(ref explicit_parent) = meta.parent_agent_id {
                problems.push(AgentTreeProblem {
                    path: located.meta_path.clone(),
                    reason: format!(
                        "parentAgentId {explicit_parent} names no agent in this session"
                    ),
                });
            }
            continue;
        }
        let Some(ref tool_use_id) = meta.tool_use_id else {
            continue;
        };
        let mut owners: Vec<&ReadAgent> = Vec::new();
        for candidate in agents.values() {
            if candidate.located.id == located.id {
                continue;
            }
            let depth_match = match (depth, candidate.meta.spawn_depth) {
                (Some(d), Some(cd)) => cd == d.saturating_sub(1),
                _ => true,
            };
            if !depth_match || candidate.located.workflow_run_id != located.workflow_run_id {
                continue;
            }
            let transcript = if let Some(cached) = transcript_cache.get(&candidate.located.id) {
                cached.as_str()
            } else {
                let text = read_file_or_report(
                    fs,
                    config_dir,
                    &candidate.located.transcript_path,
                    problems,
                )
                .unwrap_or_default();
                transcript_cache.insert(candidate.located.id.clone(), text);
                transcript_cache
                    .get(&candidate.located.id)
                    .map_or("", String::as_str)
            };
            if transcript.contains(tool_use_id.as_str()) {
                owners.push(candidate);
            }
        }
        if owners.len() == 1 {
            attach_parent(&mut parent_of, problems, agent, &owners[0].located.id);
        } else if owners.len() > 1 {
            problems.push(AgentTreeProblem {
                path: located.meta_path.clone(),
                reason: "more than one agent transcript records the call that spawned it"
                    .to_owned(),
            });
        } else if depth.is_some() {
            problems.push(AgentTreeProblem {
                path: located.meta_path.clone(),
                reason: "no agent transcript records the call that spawned it".to_owned(),
            });
        }
    }
    parent_of
}

fn own_task_lists(session_id: &str) -> Vec<String> {
    let short_len = session_id.len().min(SHORT_SESSION_ID_LENGTH);
    vec![
        session_id.to_owned(),
        format!("{SHORT_SESSION_LIST_PREFIX}{}", &session_id[..short_len]),
    ]
}

fn opt_string_array_default_empty(obj: &Map<String, Value>, key: &str) -> Result<Vec<String>, ()> {
    match obj.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or(()))
            .collect(),
        Some(_) => Err(()),
    }
}

fn parse_task_item(text: &str, shared_list: Option<&str>) -> Option<TaskItem> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let id = obj.get("id")?.as_str()?.to_owned();
    let subject = obj.get("subject")?.as_str()?.to_owned();
    let status = obj.get("status")?.as_str()?.to_owned();
    let description = opt_string_field(obj, "description").ok()?;
    let active_form = opt_string_field(obj, "activeForm").ok()?;
    let owner = opt_string_field(obj, "owner").ok()?;
    let metadata = match obj.get("metadata") {
        None => None,
        Some(Value::Object(map)) => Some(map.clone()),
        Some(_) => return None,
    };
    let blocks = opt_string_array_default_empty(obj, "blocks").ok()?;
    let blocked_by = opt_string_array_default_empty(obj, "blockedBy").ok()?;
    Some(TaskItem {
        id,
        subject,
        description,
        status,
        active_form,
        owner,
        metadata,
        blocks,
        blocked_by,
        task_list: shared_list.map(str::to_owned),
    })
}

fn read_tasks(
    fs: &dyn AgentFs,
    config_dir: &Path,
    own_lists: &[String],
    shared_lists: &[String],
    problems: &mut Vec<AgentTreeProblem>,
) -> Vec<TaskItem> {
    let mut tasks = Vec::new();
    let own_count = own_lists.len();
    for (index, scope) in own_lists.iter().chain(shared_lists.iter()).enumerate() {
        let relative_dir = join_rel(&[TASKS_DIR, scope]);
        let mut names = list_dir_or_report(fs, config_dir, &relative_dir, problems);
        names.sort_by(|l, r| cmp_utf16(l, r));
        for name in names {
            if name.starts_with('.') || !name.ends_with(JSON_SUFFIX) {
                continue;
            }
            let relative = join_rel(&[&relative_dir, &name]);
            let Some(text) = read_file_or_report(fs, config_dir, &relative, problems) else {
                continue;
            };
            let shared_tag = (index >= own_count).then_some(scope.as_str());
            if let Some(task) = parse_task_item(&text, shared_tag) {
                tasks.push(task);
            } else {
                problems.push(AgentTreeProblem {
                    path: relative,
                    reason: "task file is not a task".to_owned(),
                });
            }
        }
    }
    tasks
}

fn parse_workflow_run(text: &str) -> Option<WorkflowRun> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let run_id = obj.get("runId")?.as_str()?.to_owned();
    let workflow_name = opt_string_field(obj, "workflowName").ok()?;
    let status = opt_string_field(obj, "status").ok()?;
    let start_time = match obj.get("startTime") {
        None => None,
        Some(v) => Some(v.as_f64().filter(|n| n.is_finite())?),
    };
    let phases = match obj.get("phases") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_object()?.get("title")?.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?,
        Some(_) => return None,
    };
    let summary = opt_string_field(obj, "summary").ok()?;
    Some(WorkflowRun {
        run_id,
        workflow_name,
        status,
        start_time,
        phases,
        summary,
    })
}

fn read_workflow_runs(
    fs: &dyn AgentFs,
    config_dir: &Path,
    relative_dir: &str,
    problems: &mut Vec<AgentTreeProblem>,
) -> Vec<WorkflowRun> {
    let mut runs = Vec::new();
    let mut names = list_dir_or_report(fs, config_dir, relative_dir, problems);
    names.sort_by(|l, r| cmp_utf16(l, r));
    for name in names {
        if !name.starts_with(WORKFLOW_RUN_PREFIX) || !name.ends_with(JSON_SUFFIX) {
            continue;
        }
        let relative = join_rel(&[relative_dir, &name]);
        let Some(text) = read_file_or_report(fs, config_dir, &relative, problems) else {
            continue;
        };
        if let Some(run) = parse_workflow_run(&text) {
            runs.push(run);
        } else {
            problems.push(AgentTreeProblem {
                path: relative,
                reason: "workflow run file is not a run record".to_owned(),
            });
        }
    }
    runs
}

fn build_node(
    id: &str,
    agents: &BTreeMap<String, ReadAgent>,
    children_of: &BTreeMap<String, Vec<String>>,
) -> AgentNode {
    let read = &agents[id];
    let mut child_ids = children_of.get(id).cloned().unwrap_or_default();
    child_ids.sort_by(|l, r| cmp_utf16(l, r));
    let children = child_ids
        .iter()
        .map(|child_id| build_node(child_id, agents, children_of))
        .collect();
    to_node(read, children)
}

/// Reads one session's complete agent hierarchy, task lists (including any team task lists and
/// `extra_task_list_ids`), workflow runs, and non-fatal read/schema problems.
#[must_use]
pub fn read_session_agent_tree(
    fs: &dyn AgentFs,
    config_dir: &Path,
    project: &str,
    entry: &str,
    extra_task_list_ids: &[String],
) -> SessionAgentTree {
    let parsed_ref = parse_entry(project, entry);
    let mut problems = Vec::new();
    let session_rel = join_rel(&[PROJECTS_DIR, &parsed_ref.project, &parsed_ref.entry]);
    let subagents_rel = join_rel(&[&session_rel, SUBAGENTS_DIR]);
    let workflows_under_subagents = join_rel(&[&subagents_rel, WORKFLOWS_DIR]);

    let mut located = locate_agents(fs, config_dir, &subagents_rel, None, &mut problems);
    for run_dir in list_dir_or_report(fs, config_dir, &workflows_under_subagents, &mut problems) {
        if run_dir.starts_with(WORKFLOW_RUN_PREFIX) {
            let run_rel = join_rel(&[&workflows_under_subagents, &run_dir]);
            located.extend(locate_agents(
                fs,
                config_dir,
                &run_rel,
                Some(&run_dir),
                &mut problems,
            ));
        }
    }

    let mut agents = BTreeMap::new();
    for candidate in located {
        let Some(text) = read_file_or_report(fs, config_dir, &candidate.meta_path, &mut problems)
        else {
            continue;
        };
        let Some(meta) = parse_agent_meta(&text) else {
            problems.push(AgentTreeProblem {
                path: candidate.meta_path,
                reason: "meta file is not a JSON object with an agentType".to_owned(),
            });
            continue;
        };
        agents.insert(
            candidate.id.clone(),
            ReadAgent {
                located: candidate,
                meta,
            },
        );
    }

    let mut team_names: Vec<String> = agents
        .values()
        .filter_map(|a| a.meta.team_name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    team_names.sort_by(|l, r| cmp_utf16(l, r));

    let parent_of = resolve_parents(fs, config_dir, &agents, &mut problems);
    let mut children_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut roots = Vec::new();
    for id in agents.keys() {
        match parent_of.get(id) {
            None => roots.push(id.clone()),
            Some(parent) => children_of
                .entry(parent.clone())
                .or_default()
                .push(id.clone()),
        }
    }
    roots.sort_by(|l, r| cmp_utf16(l, r));
    let root_nodes = roots
        .iter()
        .map(|id| build_node(id, &agents, &children_of))
        .collect();

    let own = own_task_lists(&parsed_ref.session_id);
    let mut shared = Vec::new();
    for list_id in team_names
        .into_iter()
        .chain(extra_task_list_ids.iter().cloned())
    {
        if !own.contains(&list_id) && !shared.contains(&list_id) {
            shared.push(list_id);
        }
    }
    let tasks = read_tasks(fs, config_dir, &own, &shared, &mut problems);
    let workflow_runs = read_workflow_runs(
        fs,
        config_dir,
        &join_rel(&[&session_rel, WORKFLOWS_DIR]),
        &mut problems,
    );

    SessionAgentTree {
        project: parsed_ref.project,
        session_id: parsed_ref.session_id,
        superseded: parsed_ref.superseded,
        agents: root_nodes,
        tasks,
        workflow_runs,
        problems,
    }
}
