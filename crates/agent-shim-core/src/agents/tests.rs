use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::agents::live_tasks::{
    LIVE_TASK_CAP, LiveTask, apply_agent_task_event, merge_live_tasks,
};
use crate::agents::read::{
    AgentDirEntry, AgentFs, AgentKind, list_session_refs, list_sessions, read_session_agent_tree,
};
use crate::agents::sessions::{
    IdentityStoreInput, collect_session_list, history_stores, locate_session, show_session,
};
use crate::runtime_shapes::{agent_tree_result, merged_agent_tree_result};

const CONFIG: &str = "/cfg";
const PROJECT: &str = "-work-repo";
const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const SESSION_DIR: &str = "/cfg/projects/-work-repo/00000000-0000-4000-8000-000000000001";
const CSE: &str = "cse_00000000-0000-4000-8000-000000000001";

#[derive(Default)]
struct FakeAgentFs {
    files: BTreeMap<PathBuf, String>,
    mtimes: BTreeMap<PathBuf, f64>,
    realpaths: BTreeMap<PathBuf, PathBuf>,
    read_errors: BTreeMap<PathBuf, String>,
    dir_errors: BTreeMap<PathBuf, String>,
    extra_dirs: BTreeSet<PathBuf>,
}

impl FakeAgentFs {
    fn put(&mut self, path: &str, text: &str) {
        self.files.insert(PathBuf::from(path), text.to_owned());
    }

    fn put_with_mtime(&mut self, path: &str, text: &str, mtime_ms: f64) {
        let p = PathBuf::from(path);
        self.files.insert(p.clone(), text.to_owned());
        self.mtimes.insert(p, mtime_ms);
    }

    fn all_known_dirs(&self) -> BTreeSet<PathBuf> {
        let mut dirs = self.extra_dirs.clone();
        for p in self.files.keys() {
            let mut cur = p.parent();
            while let Some(d) = cur {
                if d.as_os_str().is_empty() {
                    break;
                }
                dirs.insert(d.to_path_buf());
                cur = d.parent();
            }
        }
        dirs
    }
}

impl AgentFs for FakeAgentFs {
    fn read_dir_entries(&self, dir: &Path) -> Result<Vec<AgentDirEntry>, String> {
        if let Some(err) = self.dir_errors.get(dir) {
            return Err(err.clone());
        }
        let known_dirs = self.all_known_dirs();
        let mut names: BTreeMap<String, (bool, bool)> = BTreeMap::new();
        for file in self.files.keys() {
            if let Ok(rel) = file.strip_prefix(dir) {
                let mut comps = rel.components();
                let Some(first) = comps.next() else {
                    continue;
                };
                let name = first.as_os_str().to_string_lossy().into_owned();
                let is_leaf = comps.next().is_none();
                let entry = names.entry(name).or_insert((false, false));
                if is_leaf {
                    entry.0 = true;
                } else {
                    entry.1 = true;
                }
            }
        }
        for d in &known_dirs {
            if let Ok(rel) = d.strip_prefix(dir) {
                let mut comps = rel.components();
                if let Some(first) = comps.next()
                    && comps.next().is_none()
                {
                    let name = first.as_os_str().to_string_lossy().into_owned();
                    let entry = names.entry(name).or_insert((false, false));
                    entry.1 = true;
                }
            }
        }
        Ok(names
            .into_iter()
            .map(|(name, (is_file, is_dir))| AgentDirEntry {
                name,
                is_file,
                is_dir,
            })
            .collect())
    }

    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
        if let Some(err) = self.read_errors.get(path) {
            return Err(err.clone());
        }
        Ok(self.files.get(path).cloned())
    }

    fn mtime_ms(&self, path: &Path) -> Option<f64> {
        self.mtimes.get(path).copied()
    }

    fn realpath(&self, path: &Path) -> Option<PathBuf> {
        if let Some(target) = self.realpaths.get(path) {
            return Some(target.clone());
        }
        self.all_known_dirs()
            .contains(path)
            .then(|| path.to_path_buf())
    }
}

fn put_agent(fs: &mut FakeAgentFs, dir: &str, id: &str, meta: &Value, transcript: &str) {
    fs.put(&format!("{dir}/agent-{id}.meta.json"), &meta.to_string());
    fs.put(&format!("{dir}/agent-{id}.jsonl"), transcript);
}

#[test]
fn list_sessions_and_archived_copies() {
    let mut fs = FakeAgentFs::default();
    fs.put(&format!("{CONFIG}/projects/{PROJECT}/aaa.jsonl"), "");
    fs.put(
        &format!("{CONFIG}/projects/{PROJECT}/bbb/subagents/agent-x.meta.json"),
        "{}",
    );
    fs.put(
        &format!("{CONFIG}/projects/{PROJECT}/ccc.superseded-1788265839607/workflows/wf_1.json"),
        "{}",
    );
    fs.put(
        &format!("{CONFIG}/projects/{PROJECT}/ddd.orphaned-1788265839607-1a2b3c.jsonl"),
        "",
    );
    fs.put(
        &format!("{CONFIG}/projects/{PROJECT}/memory/note.md"),
        "ignored",
    );

    let refs = list_session_refs(&fs, Path::new(CONFIG));
    assert_eq!(refs.len(), 4);
    assert_eq!(refs[0].session_id, "aaa");
    assert!(!refs[0].superseded);
    assert_eq!(refs[1].session_id, "bbb");
    assert!(!refs[1].superseded);
    assert_eq!(refs[2].session_id, "ccc");
    assert!(refs[2].superseded);
    assert_eq!(refs[2].entry, "ccc.superseded-1788265839607");
    assert_eq!(refs[3].session_id, "ddd");
    assert!(refs[3].superseded);

    let summaries = list_sessions(&fs, Path::new(CONFIG), "work");
    assert_eq!(summaries.len(), 4);
    assert_eq!(summaries[1].agent_count, 1);
    assert_eq!(summaries[2].workflow_run_count, 1);
    assert_eq!(summaries[0].identities, vec!["work".to_owned()]);
}

#[test]
fn read_session_agent_tree_classifies_resolves_parents_tasks_and_workflows() {
    let sub = format!("{SESSION_DIR}/subagents");
    let mut fs = FakeAgentFs::default();
    put_agent(
        &mut fs,
        &sub,
        "a1",
        &json!({
            "agentType": "Explore",
            "description": "look",
            "spawnDepth": 1,
            "toolUseId": "toolu_a",
            "model": "sonnet",
            "requestShape": "background",
            "someFutureField": { "nested": true }
        }),
        "{\"type\":\"assistant\",\"id\":\"toolu_child\"}",
    );
    put_agent(
        &mut fs,
        &sub,
        "a2",
        &json!({ "agentType": "fork", "isFork": true, "name": "tidy", "spawnDepth": 1 }),
        "",
    );
    put_agent(
        &mut fs,
        &sub,
        "a3",
        &json!({ "agentType": "general-purpose", "taskKind": "in_process_teammate", "teamName": "squad" }),
        "",
    );
    put_agent(
        &mut fs,
        &format!("{sub}/workflows/wf_run1"),
        "a4",
        &json!({ "agentType": "workflow-subagent", "spawnDepth": 1, "workflowPhase": "plan" }),
        "",
    );
    put_agent(
        &mut fs,
        &sub,
        "child_by_transcript",
        &json!({ "agentType": "Plan", "spawnDepth": 2, "toolUseId": "toolu_child" }),
        "",
    );
    put_agent(
        &mut fs,
        &sub,
        "child_explicit",
        &json!({ "agentType": "Plan", "spawnDepth": 2, "parentAgentId": "a2" }),
        "",
    );

    // Task lists: full session id, short session-xxxxxxxx, team list, extra list, plus bad task
    fs.put(
        &format!("{CONFIG}/tasks/{SESSION}/1.json"),
        &json!({ "id": "1", "subject": "own", "status": "completed", "blocks": ["2"] }).to_string(),
    );
    fs.put(
        &format!("{CONFIG}/tasks/session-00000000/2.json"),
        &json!({ "id": "2", "subject": "short", "status": "pending", "owner": "tidy" }).to_string(),
    );
    fs.put(
        &format!("{CONFIG}/tasks/squad/3.json"),
        &json!({ "id": "3", "subject": "shared", "status": "in_progress", "taskList": "ignored" })
            .to_string(),
    );
    fs.put(
        &format!("{CONFIG}/tasks/extra/4.json"),
        &json!({ "id": "4", "subject": "ext", "status": "pending" }).to_string(),
    );
    fs.put(&format!("{CONFIG}/tasks/{SESSION}/.lock"), "");
    fs.put(
        &format!("{SESSION_DIR}/workflows/wf_run1.json"),
        &json!({
            "runId": "wf_run1",
            "workflowName": "review",
            "status": "completed",
            "startTime": 5,
            "phases": [{ "title": "Plan" }, { "title": "Do" }],
            "summary": "done",
            "extra": "kept_out"
        })
        .to_string(),
    );

    let extra = vec!["extra".to_owned(), "extra".to_owned(), SESSION.to_owned()];
    let tree = read_session_agent_tree(&fs, Path::new(CONFIG), PROJECT, SESSION, &extra);
    assert!(tree.problems.is_empty(), "problems: {:?}", tree.problems);
    assert_eq!(tree.agents.len(), 4);

    let a1 = tree.agents.iter().find(|n| n.id == "a1").expect("a1");
    assert_eq!(a1.kind, AgentKind::Subagent);
    assert_eq!(a1.background, Some(true));
    assert_eq!(a1.children.len(), 1);
    assert_eq!(a1.children[0].id, "child_by_transcript");

    let a2 = tree.agents.iter().find(|n| n.id == "a2").expect("a2");
    assert_eq!(a2.kind, AgentKind::Fork);
    assert_eq!(a2.children.len(), 1);
    assert_eq!(a2.children[0].id, "child_explicit");

    let a3 = tree.agents.iter().find(|n| n.id == "a3").expect("a3");
    assert_eq!(a3.kind, AgentKind::Teammate);

    let a4 = tree.agents.iter().find(|n| n.id == "a4").expect("a4");
    assert_eq!(a4.kind, AgentKind::WorkflowAgent);
    assert_eq!(a4.workflow_run_id.as_deref(), Some("wf_run1"));

    assert_eq!(tree.tasks.len(), 4);
    assert_eq!(tree.tasks[0].task_list, None);
    assert_eq!(tree.tasks[1].owner.as_deref(), Some("tidy"));
    assert_eq!(tree.tasks[2].task_list.as_deref(), Some("squad"));
    assert_eq!(tree.tasks[3].task_list.as_deref(), Some("extra"));
    assert_eq!(tree.workflow_runs.len(), 1);
    assert_eq!(tree.workflow_runs[0].phases, vec!["Plan", "Do"]);

    // Validates cleanly against published AgentTree schema.
    assert!(
        agent_tree_result(&tree.to_json()).is_ok(),
        "schema check failed: {:?}",
        agent_tree_result(&tree.to_json())
    );
}

#[test]
fn read_session_reports_cycles_ambiguity_missing_transcripts_and_bad_files() {
    let sub = format!("{SESSION_DIR}/subagents");
    let mut fs = FakeAgentFs::default();
    put_agent(
        &mut fs,
        &sub,
        "c1",
        &json!({ "agentType": "Plan", "spawnDepth": 2, "parentAgentId": "c2" }),
        "",
    );
    put_agent(
        &mut fs,
        &sub,
        "c2",
        &json!({ "agentType": "Plan", "spawnDepth": 2, "parentAgentId": "c1" }),
        "",
    );
    put_agent(
        &mut fs,
        &sub,
        "dup1",
        &json!({ "agentType": "Plan", "spawnDepth": 1 }),
        "toolu_ambig",
    );
    put_agent(
        &mut fs,
        &sub,
        "dup2",
        &json!({ "agentType": "Plan", "spawnDepth": 1 }),
        "toolu_ambig",
    );
    put_agent(
        &mut fs,
        &sub,
        "ambig",
        &json!({ "agentType": "Explore", "spawnDepth": 2, "toolUseId": "toolu_ambig" }),
        "",
    );
    put_agent(
        &mut fs,
        &sub,
        "orphan",
        &json!({ "agentType": "Explore", "spawnDepth": 2, "toolUseId": "toolu_missing" }),
        "",
    );
    fs.put(&format!("{sub}/agent-bad.meta.json"), "not json");
    fs.put(&format!("{sub}/agent-notype.meta.json"), "{}");
    fs.put(&format!("{CONFIG}/tasks/{SESSION}/3.json"), "[]");
    fs.read_errors.insert(
        PathBuf::from(format!("{sub}/agent-locked.meta.json")),
        "EACCES: permission denied".to_owned(),
    );
    fs.put(&format!("{sub}/agent-locked.meta.json"), "{}");

    let tree = read_session_agent_tree(&fs, Path::new(CONFIG), PROJECT, SESSION, &[]);
    let reasons: Vec<&str> = tree.problems.iter().map(|p| p.reason.as_str()).collect();
    assert!(reasons.iter().any(|r| r.contains("cycle")));
    assert!(reasons.iter().any(|r| r.contains("more than one agent")));
    assert!(reasons.iter().any(|r| r.contains("no agent transcript")));
    assert!(reasons.iter().any(|r| r.contains("agentType")));
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("task file is not a task"))
    );
    assert!(reasons.iter().any(|r| r.contains("EACCES")));
}

#[test]
fn live_tasks_eviction_and_merge_match_disk_tree_and_validate_schema() {
    let mut store: Vec<LiveTask> = Vec::new();
    apply_agent_task_event(
        &mut store,
        CSE,
        &json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "a1",
            "run_id": "r1",
            "tool_use_id": "toolu_1",
            "description": "from stream",
            "task_type": "local_agent",
            "subagent_type": "Explore",
            "spawn_depth": 1,
            "is_backgrounded": true
        }),
        1.0,
    );
    apply_agent_task_event(
        &mut store,
        CSE,
        &json!({
            "type": "system",
            "subtype": "task_progress",
            "task_id": "a1",
            "last_tool_name": "Read",
            "usage": { "total_tokens": 5, "tool_uses": 1, "duration_ms": 9 }
        }),
        2.0,
    );
    apply_agent_task_event(
        &mut store,
        CSE,
        &json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "bg1",
            "status": "completed",
            "output_file": format!("/tmp/proj/{SESSION}/tasks/bg1.output"),
            "summary": "bg done"
        }),
        3.0,
    );
    apply_agent_task_event(
        &mut store,
        CSE,
        &json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "foreign",
            "output_file": "/tmp/proj/99999999-0000-4000-8000-000000000000/tasks/f.output"
        }),
        4.0,
    );

    let sub = format!("{SESSION_DIR}/subagents");
    let mut fs = FakeAgentFs::default();
    put_agent(&mut fs, &sub, "a1", &json!({ "agentType": "Explore" }), "");
    put_agent(&mut fs, &sub, "a2", &json!({ "agentType": "Plan" }), "");
    let tree = read_session_agent_tree(&fs, Path::new(CONFIG), PROJECT, SESSION, &[]);
    let merged = merge_live_tasks(&tree, &store);

    assert_eq!(merged.agents.len(), 2);
    assert_eq!(merged.agents[0].id, "a1");
    assert_eq!(merged.agents[0].provenance.as_str(), "both");
    assert!(merged.agents[0].description.is_none()); // disk wins
    assert_eq!(merged.agents[1].provenance.as_str(), "disk");
    assert_eq!(merged.live_only.len(), 1);
    assert_eq!(merged.live_only[0].task_id, "bg1");
    assert_eq!(merged.remote_sessions, vec![CSE.to_owned()]);
    assert!(
        merged_agent_tree_result(&merged.to_json()).is_ok(),
        "schema check failed: {:?}",
        merged_agent_tree_result(&merged.to_json())
    );

    // Cap eviction: keeps running tasks, evicts oldest finished first.
    let mut cap_store = Vec::new();
    apply_agent_task_event(
        &mut cap_store,
        CSE,
        &json!({ "type": "system", "subtype": "task_started", "task_id": "running" }),
        0.0,
    );
    let cap_u32 = u32::try_from(LIVE_TASK_CAP).expect("cap fits u32");
    for i in 0..cap_u32 {
        let id = format!("t{i}");
        apply_agent_task_event(
            &mut cap_store,
            CSE,
            &json!({ "type": "system", "subtype": "task_started", "task_id": id }),
            f64::from(i + 1),
        );
        apply_agent_task_event(
            &mut cap_store,
            CSE,
            &json!({ "type": "system", "subtype": "task_updated", "task_id": format!("t{i}"), "patch": { "status": "completed" } }),
            f64::from(i + 1),
        );
    }
    assert_eq!(cap_store.len(), LIVE_TASK_CAP);
    assert!(cap_store.iter().any(|t| t.task_id == "running"));
    assert!(!cap_store.iter().any(|t| t.task_id == "t0"));
}

#[test]
fn sessions_dedup_history_stores_and_locate_by_prefix() {
    let mut fs = FakeAgentFs::default();
    fs.put_with_mtime(
        &format!("/home/.agent-shim/identities/work/projects/{PROJECT}/{SESSION}.jsonl"),
        "",
        1_700_000_000_000.0,
    );
    fs.put(
        &format!("/home/.agent-shim/identities/work/projects/{PROJECT}/{SESSION}/subagents/agent-a.meta.json"),
        &json!({ "agentType": "Explore" }).to_string(),
    );
    fs.put(
        &format!("/home/.agent-shim/identities/work/projects/{PROJECT}/11111111-0000-4000-8000-000000000002.jsonl"),
        "",
    );
    fs.realpaths.insert(
        PathBuf::from("/home/.agent-shim/identities/personal/projects"),
        PathBuf::from("/home/.agent-shim/identities/work/projects"),
    );

    let identities = vec![
        IdentityStoreInput {
            name: "work".to_owned(),
            config_dir: PathBuf::from("/home/.agent-shim/identities/work"),
        },
        IdentityStoreInput {
            name: "personal".to_owned(),
            config_dir: PathBuf::from("/home/.agent-shim/identities/personal"),
        },
    ];
    let stores = history_stores(&fs, &identities);
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].identities, vec!["work", "personal"]);

    let listed = collect_session_list(&fs, &identities, None, false).expect("listed");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, SESSION);

    let all = collect_session_list(&fs, &identities, None, true).expect("all");
    assert_eq!(all.len(), 2);

    let found = locate_session(&all, "0000").expect("prefix match");
    assert_eq!(found.session_id, SESSION);

    let shown = show_session(&fs, &identities, SESSION, Some("work"), &[]).expect("show");
    assert_eq!(shown.identities, vec!["work"]);
    assert_eq!(shown.tree.agents.len(), 1);
}
