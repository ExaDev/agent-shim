//! Live subagent and background task stream state and disk-tree merge.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::read::{
    AgentKind, AgentNode, AgentTreeProblem, SessionAgentTree, TaskItem, WorkflowRun, cmp_utf16,
};
use crate::numbers::js_number_string;

/// Maximum number of live tasks retained per session before oldest finished tasks are evicted.
pub const LIVE_TASK_CAP: usize = 512;

const RUNNING_STATUS: &str = "running";
const MAX_SAFE_INTEGER_F64: f64 = 9_007_199_254_740_991.0;

/// Cumulative live resource counters for a running/completed task.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveTaskUsage {
    pub total_tokens: Option<f64>,
    pub tool_uses: Option<f64>,
    pub duration_ms: Option<f64>,
}

impl LiveTaskUsage {
    /// Serializes usage counters into `{ totalTokens?, toolUses?, durationMs? }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(total_tokens) = self.total_tokens {
            obj.insert("totalTokens".to_owned(), json!(total_tokens));
        }
        if let Some(tool_uses) = self.tool_uses {
            obj.insert("toolUses".to_owned(), json!(tool_uses));
        }
        if let Some(duration_ms) = self.duration_ms {
            obj.insert("durationMs".to_owned(), json!(duration_ms));
        }
        Value::Object(obj)
    }
}

/// Live subagent or background task observed on a Remote Control event stream.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveTask {
    pub task_id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub tool_use_id: Option<String>,
    pub task_type: Option<String>,
    pub description: Option<String>,
    pub subagent_type: Option<String>,
    pub spawn_depth: Option<u64>,
    pub parent_task_id: Option<String>,
    pub backgrounded: Option<bool>,
    pub status: String,
    pub output_file: Option<String>,
    pub summary: Option<String>,
    pub last_tool_name: Option<String>,
    pub usage: Option<LiveTaskUsage>,
    pub observed_at: f64,
}

impl LiveTask {
    /// Serializes this live task into JSON matching `LiveTaskSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("taskId".to_owned(), Value::String(self.task_id.clone()));
        obj.insert(
            "sessionId".to_owned(),
            Value::String(self.session_id.clone()),
        );
        if let Some(run_id) = &self.run_id {
            obj.insert("runId".to_owned(), Value::String(run_id.clone()));
        }
        if let Some(tool_use_id) = &self.tool_use_id {
            obj.insert("toolUseId".to_owned(), Value::String(tool_use_id.clone()));
        }
        if let Some(task_type) = &self.task_type {
            obj.insert("taskType".to_owned(), Value::String(task_type.clone()));
        }
        if let Some(description) = &self.description {
            obj.insert("description".to_owned(), Value::String(description.clone()));
        }
        if let Some(subagent_type) = &self.subagent_type {
            obj.insert(
                "subagentType".to_owned(),
                Value::String(subagent_type.clone()),
            );
        }
        if let Some(spawn_depth) = self.spawn_depth {
            obj.insert("spawnDepth".to_owned(), json!(spawn_depth));
        }
        if let Some(parent_task_id) = &self.parent_task_id {
            obj.insert(
                "parentTaskId".to_owned(),
                Value::String(parent_task_id.clone()),
            );
        }
        if let Some(backgrounded) = self.backgrounded {
            obj.insert("backgrounded".to_owned(), Value::Bool(backgrounded));
        }
        obj.insert("status".to_owned(), Value::String(self.status.clone()));
        if let Some(output_file) = &self.output_file {
            obj.insert("outputFile".to_owned(), Value::String(output_file.clone()));
        }
        if let Some(summary) = &self.summary {
            obj.insert("summary".to_owned(), Value::String(summary.clone()));
        }
        if let Some(last_tool_name) = &self.last_tool_name {
            obj.insert(
                "lastToolName".to_owned(),
                Value::String(last_tool_name.clone()),
            );
        }
        if let Some(usage) = &self.usage {
            obj.insert("usage".to_owned(), usage.to_json());
        }
        obj.insert("observedAt".to_owned(), json!(self.observed_at));
        Value::Object(obj)
    }
}

/// Source provenance of a [`MergedAgentNode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentProvenance {
    Disk,
    Both,
}

impl AgentProvenance {
    /// Lowercase wire string (`"disk"` or `"both"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::Both => "both",
        }
    }
}

/// Agent node merging authoritative disk state with matched live stream telemetry.
#[derive(Clone, Debug, PartialEq)]
pub struct MergedAgentNode {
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
    pub provenance: AgentProvenance,
    pub live: Option<LiveTask>,
    pub children: Vec<Self>,
}

impl MergedAgentNode {
    /// Serializes this merged node to JSON matching `MergedAgentNodeSchema`.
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
            "provenance".to_owned(),
            Value::String(self.provenance.as_str().to_owned()),
        );
        if let Some(live) = &self.live {
            obj.insert("live".to_owned(), live.to_json());
        }
        obj.insert(
            "children".to_owned(),
            Value::Array(self.children.iter().map(Self::to_json).collect()),
        );
        Value::Object(obj)
    }
}

/// Complete session agent tree enriched with live stream telemetry.
#[derive(Clone, Debug, PartialEq)]
pub struct MergedAgentTree {
    pub project: String,
    pub session_id: String,
    pub superseded: bool,
    pub agents: Vec<MergedAgentNode>,
    pub tasks: Vec<TaskItem>,
    pub workflow_runs: Vec<WorkflowRun>,
    pub problems: Vec<AgentTreeProblem>,
    pub remote_sessions: Vec<String>,
    pub live_only: Vec<LiveTask>,
}

impl MergedAgentTree {
    /// Serializes this merged tree to JSON matching `MergedAgentTree` schema
    /// (`schema/MergedAgentTree.schema.json`).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "project": self.project,
            "sessionId": self.session_id,
            "superseded": self.superseded,
            "agents": self.agents.iter().map(MergedAgentNode::to_json).collect::<Vec<_>>(),
            "tasks": self.tasks.iter().map(TaskItem::to_json).collect::<Vec<_>>(),
            "workflowRuns": self.workflow_runs.iter().map(WorkflowRun::to_json).collect::<Vec<_>>(),
            "problems": self.problems.iter().map(AgentTreeProblem::to_json).collect::<Vec<_>>(),
            "remoteSessions": self.remote_sessions,
            "liveOnly": self.live_only.iter().map(LiveTask::to_json).collect::<Vec<_>>(),
        })
    }
}

fn non_empty_str(obj: &Map<String, Value>, field: &str) -> Option<String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn finite_num(obj: &Map<String, Value>, field: &str) -> Option<f64> {
    obj.get(field)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
}

fn nonneg_int_num(obj: &Map<String, Value>, field: &str) -> Option<u64> {
    let val = obj.get(field)?;
    if let Some(u) = val.as_u64() {
        return (u <= 9_007_199_254_740_991).then_some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= MAX_SAFE_INTEGER_F64 {
        js_number_string(f).parse::<u64>().ok()
    } else {
        None
    }
}

fn bool_field(obj: &Map<String, Value>, field: &str) -> Option<bool> {
    obj.get(field).and_then(Value::as_bool)
}

fn usage_of(obj: &Map<String, Value>) -> Option<LiveTaskUsage> {
    let raw = obj.get("usage")?.as_object()?;
    let total_tokens = finite_num(raw, "total_tokens");
    let tool_uses = finite_num(raw, "tool_uses");
    let duration_ms = finite_num(raw, "duration_ms");
    if total_tokens.is_none() && tool_uses.is_none() && duration_ms.is_none() {
        return None;
    }
    Some(LiveTaskUsage {
        total_tokens,
        tool_uses,
        duration_ms,
    })
}

#[derive(Default)]
struct TaskPatch {
    run_id: Option<String>,
    tool_use_id: Option<String>,
    task_type: Option<String>,
    description: Option<String>,
    subagent_type: Option<String>,
    spawn_depth: Option<u64>,
    parent_task_id: Option<String>,
    backgrounded: Option<bool>,
    status: Option<String>,
    output_file: Option<String>,
    summary: Option<String>,
    last_tool_name: Option<String>,
    usage: Option<LiveTaskUsage>,
}

fn upsert_task(
    store: &mut Vec<LiveTask>,
    session_id: &str,
    task_id: &str,
    observed_at: f64,
    patch: TaskPatch,
) {
    let apply_patch = |task: &mut LiveTask| {
        if let Some(v) = patch.run_id {
            task.run_id = Some(v);
        }
        if let Some(v) = patch.tool_use_id {
            task.tool_use_id = Some(v);
        }
        if let Some(v) = patch.task_type {
            task.task_type = Some(v);
        }
        if let Some(v) = patch.description {
            task.description = Some(v);
        }
        if let Some(v) = patch.subagent_type {
            task.subagent_type = Some(v);
        }
        if let Some(v) = patch.spawn_depth {
            task.spawn_depth = Some(v);
        }
        if let Some(v) = patch.parent_task_id {
            task.parent_task_id = Some(v);
        }
        if let Some(v) = patch.backgrounded {
            task.backgrounded = Some(v);
        }
        if let Some(v) = patch.status {
            task.status = v;
        }
        if let Some(v) = patch.output_file {
            task.output_file = Some(v);
        }
        if let Some(v) = patch.summary {
            task.summary = Some(v);
        }
        if let Some(v) = patch.last_tool_name {
            task.last_tool_name = Some(v);
        }
        if let Some(v) = patch.usage {
            task.usage = Some(v);
        }
        task.observed_at = observed_at;
    };

    if let Some(existing) = store.iter_mut().find(|t| t.task_id == task_id) {
        apply_patch(existing);
    } else {
        let mut fresh = LiveTask {
            task_id: task_id.to_owned(),
            session_id: session_id.to_owned(),
            run_id: None,
            tool_use_id: None,
            task_type: None,
            description: None,
            subagent_type: None,
            spawn_depth: None,
            parent_task_id: None,
            backgrounded: None,
            status: RUNNING_STATUS.to_owned(),
            output_file: None,
            summary: None,
            last_tool_name: None,
            usage: None,
            observed_at,
        };
        apply_patch(&mut fresh);
        store.push(fresh);
    }
}

fn evict_over_cap(store: &mut Vec<LiveTask>) {
    if store.len() <= LIVE_TASK_CAP {
        return;
    }
    let mut finished_indices: Vec<(usize, f64)> = store
        .iter()
        .enumerate()
        .filter(|(_, task)| task.status != RUNNING_STATUS)
        .map(|(idx, task)| (idx, task.observed_at))
        .collect();
    finished_indices.sort_by(|(_, left_at), (_, right_at)| left_at.total_cmp(right_at));
    let excess = store.len() - LIVE_TASK_CAP;
    let to_remove: BTreeSet<usize> = finished_indices
        .into_iter()
        .take(excess)
        .map(|(idx, _)| idx)
        .collect();
    if to_remove.is_empty() {
        return;
    }
    let mut idx = 0usize;
    store.retain(|_| {
        let keep = !to_remove.contains(&idx);
        idx += 1;
        keep
    });
}

/// Folds a single Remote Control stream event into `store`, ignoring non-task payloads and
/// evicting oldest finished tasks if `store.len()` exceeds [`LIVE_TASK_CAP`].
pub fn apply_agent_task_event(
    store: &mut Vec<LiveTask>,
    remote_session_id: &str,
    event: &Value,
    observed_at: f64,
) {
    let Some(obj) = event.as_object() else {
        return;
    };
    if obj.get("type").and_then(Value::as_str) != Some("system") {
        return;
    }
    let Some(subtype) = obj.get("subtype").and_then(Value::as_str) else {
        return;
    };
    match subtype {
        "background_tasks_changed" => {
            if let Some(tasks) = obj.get("tasks").and_then(Value::as_array) {
                for raw in tasks {
                    if let Some(item) = raw.as_object()
                        && let Some(task_id) = non_empty_str(item, "task_id")
                    {
                        upsert_task(
                            store,
                            remote_session_id,
                            &task_id,
                            observed_at,
                            TaskPatch {
                                run_id: non_empty_str(item, "run_id"),
                                task_type: non_empty_str(item, "task_type"),
                                description: non_empty_str(item, "description"),
                                ..TaskPatch::default()
                            },
                        );
                    }
                }
            }
            evict_over_cap(store);
        }
        "task_started" => {
            let Some(task_id) = non_empty_str(obj, "task_id") else {
                return;
            };
            upsert_task(
                store,
                remote_session_id,
                &task_id,
                observed_at,
                TaskPatch {
                    run_id: non_empty_str(obj, "run_id"),
                    tool_use_id: non_empty_str(obj, "tool_use_id"),
                    description: non_empty_str(obj, "description"),
                    task_type: non_empty_str(obj, "task_type"),
                    subagent_type: non_empty_str(obj, "subagent_type"),
                    spawn_depth: nonneg_int_num(obj, "spawn_depth"),
                    parent_task_id: non_empty_str(obj, "parent_task_id"),
                    backgrounded: bool_field(obj, "is_backgrounded"),
                    ..TaskPatch::default()
                },
            );
            evict_over_cap(store);
        }
        "task_progress" => {
            let Some(task_id) = non_empty_str(obj, "task_id") else {
                return;
            };
            upsert_task(
                store,
                remote_session_id,
                &task_id,
                observed_at,
                TaskPatch {
                    run_id: non_empty_str(obj, "run_id"),
                    tool_use_id: non_empty_str(obj, "tool_use_id"),
                    description: non_empty_str(obj, "description"),
                    subagent_type: non_empty_str(obj, "subagent_type"),
                    last_tool_name: non_empty_str(obj, "last_tool_name"),
                    usage: usage_of(obj),
                    ..TaskPatch::default()
                },
            );
            evict_over_cap(store);
        }
        "task_updated" => {
            let Some(task_id) = non_empty_str(obj, "task_id") else {
                return;
            };
            let patch_status = obj
                .get("patch")
                .and_then(Value::as_object)
                .and_then(|p| non_empty_str(p, "status"));
            upsert_task(
                store,
                remote_session_id,
                &task_id,
                observed_at,
                TaskPatch {
                    run_id: non_empty_str(obj, "run_id"),
                    status: patch_status,
                    ..TaskPatch::default()
                },
            );
            evict_over_cap(store);
        }
        "task_notification" => {
            let Some(task_id) = non_empty_str(obj, "task_id") else {
                return;
            };
            upsert_task(
                store,
                remote_session_id,
                &task_id,
                observed_at,
                TaskPatch {
                    run_id: non_empty_str(obj, "run_id"),
                    tool_use_id: non_empty_str(obj, "tool_use_id"),
                    description: non_empty_str(obj, "description"),
                    status: non_empty_str(obj, "status"),
                    output_file: non_empty_str(obj, "output_file"),
                    summary: non_empty_str(obj, "summary"),
                    usage: usage_of(obj),
                    ..TaskPatch::default()
                },
            );
            evict_over_cap(store);
        }
        _ => {}
    }
}

fn merge_node(
    node: &AgentNode,
    by_task_id: &BTreeMap<&str, &LiveTask>,
    by_tool_use_id: &BTreeMap<&str, &LiveTask>,
    claimed: &mut BTreeSet<String>,
) -> MergedAgentNode {
    let matched = by_task_id.get(node.id.as_str()).copied().or_else(|| {
        node.tool_use_id
            .as_deref()
            .and_then(|id| by_tool_use_id.get(id).copied())
    });
    if let Some(task) = matched {
        claimed.insert(task.task_id.clone());
    }
    let children = node
        .children
        .iter()
        .map(|child| merge_node(child, by_task_id, by_tool_use_id, claimed))
        .collect();
    MergedAgentNode {
        id: node.id.clone(),
        kind: node.kind,
        agent_type: node.agent_type.clone(),
        description: node.description.clone(),
        name: node.name.clone(),
        tool_use_id: node.tool_use_id.clone(),
        spawn_depth: node.spawn_depth,
        model: node.model.clone(),
        background: node.background,
        workflow_run_id: node.workflow_run_id.clone(),
        workflow_phase: node.workflow_phase.clone(),
        team_name: node.team_name.clone(),
        stopped_by_user: node.stopped_by_user,
        transcript: node.transcript.clone(),
        provenance: if matched.is_some() {
            AgentProvenance::Both
        } else {
            AgentProvenance::Disk
        },
        live: matched.cloned(),
        children,
    }
}

/// Merges authoritative on-disk session tree state with live task stream records.
#[must_use]
pub fn merge_live_tasks(tree: &SessionAgentTree, live: &[LiveTask]) -> MergedAgentTree {
    let mut by_task_id: BTreeMap<&str, &LiveTask> = BTreeMap::new();
    let mut by_tool_use_id: BTreeMap<&str, &LiveTask> = BTreeMap::new();
    for task in live {
        by_task_id.insert(task.task_id.as_str(), task);
        if let Some(ref tool_use_id) = task.tool_use_id {
            by_tool_use_id.insert(tool_use_id.as_str(), task);
        }
    }
    let mut claimed = BTreeSet::new();
    let agents = tree
        .agents
        .iter()
        .map(|node| merge_node(node, &by_task_id, &by_tool_use_id, &mut claimed))
        .collect();

    let session_marker = format!("/{}/", tree.session_id);
    let live_only: Vec<LiveTask> = live
        .iter()
        .filter(|task| {
            !claimed.contains(&task.task_id)
                && task
                    .output_file
                    .as_deref()
                    .is_some_and(|file| file.contains(&session_marker))
        })
        .cloned()
        .collect();

    let mut remote_sessions_set: BTreeSet<String> = BTreeSet::new();
    for task_id in &claimed {
        if let Some(task) = by_task_id.get(task_id.as_str()) {
            remote_sessions_set.insert(task.session_id.clone());
        }
    }
    for task in &live_only {
        if let Some(t) = by_task_id.get(task.task_id.as_str()) {
            remote_sessions_set.insert(t.session_id.clone());
        }
    }
    let mut remote_sessions: Vec<String> = remote_sessions_set.into_iter().collect();
    remote_sessions.sort_by(|l, r| cmp_utf16(l, r));

    MergedAgentTree {
        project: tree.project.clone(),
        session_id: tree.session_id.clone(),
        superseded: tree.superseded,
        agents,
        tasks: tree.tasks.clone(),
        workflow_runs: tree.workflow_runs.clone(),
        problems: tree.problems.clone(),
        remote_sessions,
        live_only,
    }
}
