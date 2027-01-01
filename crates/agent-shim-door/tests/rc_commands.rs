//! The goal, compaction and turn verbs on a session's control plugin and on the door's own surface: what each confirms before it says it worked, and what it says when it did not.

#![allow(clippy::tests_outside_test_module)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::version_discovery::RC_SESSION_COMMAND_VERIFIED_VERSIONS;
use agent_shim_door::control_api::{RcCommandResult, RcRefusalKind};
use agent_shim_door::events::{RcEventFanout, RcStreamEvent};
use agent_shim_door::rc_session_commands::{
    LocalCompactReport, LocalTargetLookup, RcLocalCommandTarget, RcSelfHostCommandDeps,
    RcSessionCommandDeps, RcSessionCommands, TranscriptGoal, parse_rc_goal_output,
};
use agent_shim_door::rc_sessions::{ObservedRcExchangeInput, RcSessionTracker};
use agent_shim_door::rc_writes::{
    BoxFuture, RcDialAnswer, RcEventDial, RcSessionLifecycleAction, RcWriteStatePort,
};
use serde_json::{Value, json};

const SID: &str = "cse_00000000-0000-4000-8000-000000000020";

/// A session whose transcript a test writes: `goal` is what it records now and `after_run` what it records some reads after a command ran.
#[derive(Default)]
struct Session {
    goal: Mutex<Option<Option<TranscriptGoal>>>,
    after_run: Mutex<Option<Option<TranscriptGoal>>>,
    reads_since_run: AtomicUsize,
    ran: Mutex<Vec<String>>,
    fails: Option<&'static str>,
}

fn goal(condition: &str) -> TranscriptGoal {
    TranscriptGoal {
        condition: condition.to_owned(),
        iterations: 0,
        last_check: None,
    }
}

/// The reads of the transcript before a command's row lands in it.
const ROW_LANDS_AFTER: usize = 2;

impl RcLocalCommandTarget for Session {
    fn version(&self) -> Option<&str> {
        Some(RC_SESSION_COMMAND_VERIFIED_VERSIONS[0])
    }
    fn goal<'a>(&'a self) -> BoxFuture<'a, Result<Option<Option<TranscriptGoal>>, String>> {
        Box::pin(async {
            if !self.ran.lock().unwrap().is_empty()
                && self.reads_since_run.fetch_add(1, Ordering::SeqCst) + 1 >= ROW_LANDS_AFTER
                && let Some(after) = self.after_run.lock().unwrap().take()
            {
                *self.goal.lock().unwrap() = Some(after);
            }
            Ok(self.goal.lock().unwrap().clone())
        })
    }
    fn run_goal<'a>(&'a self, args: &'a str, _: Option<u64>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async {
            self.ran.lock().unwrap().push(args.to_owned());
            self.fails.map_or(Ok(()), |why| Err(why.to_owned()))
        })
    }
    fn compact<'a>(
        &'a self,
        _: Option<&'a str>,
        wait_ms: Option<u64>,
    ) -> BoxFuture<'a, Result<LocalCompactReport, String>> {
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms.unwrap_or(0))).await;
            Err("aborted".to_owned())
        })
    }
    fn submit_turn<'a>(
        &'a self,
        text: &'a str,
        _: Option<u64>,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async {
            self.ran.lock().unwrap().push(text.to_owned());
            Ok("uuid-1".to_owned())
        })
    }
}

fn plugin(session: Session) -> (Arc<Session>, Arc<RcSessionCommands>) {
    let session = Arc::new(session);
    let found = Arc::clone(&session);
    let commands = RcSessionCommands::new(RcSessionCommandDeps {
        supervised_of: Arc::new(move |ids| {
            let found = Arc::clone(&found);
            Box::pin(async move {
                ids.into_iter()
                    .map(|id| {
                        let target: Arc<dyn RcLocalCommandTarget> = found.clone();
                        (id, LocalTargetLookup::Found(target))
                    })
                    .collect::<HashMap<_, _>>()
            })
        }),
        launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
        self_host_version_of: Arc::new(|_| None),
        is_observed: Arc::new(|_| true),
        self_host: None,
    });
    (session, commands)
}

fn refused(result: RcCommandResult) -> (String, Option<RcRefusalKind>) {
    match result {
        RcCommandResult::Err(failure) => (failure.message, failure.refusal),
        RcCommandResult::Ok(report) => panic!("it reported success: {report}"),
    }
}

fn reported(result: RcCommandResult) -> Value {
    match result {
        RcCommandResult::Ok(report) => report,
        RcCommandResult::Err(failure) => panic!("{}", failure.message),
    }
}

#[tokio::test(start_paused = true)]
async fn a_goal_is_set_or_cleared_only_once_the_transcript_says_so() {
    let (_, set) = plugin(Session {
        goal: Mutex::new(Some(Some(goal("old")))),
        after_run: Mutex::new(Some(Some(goal("new")))),
        ..Session::default()
    });
    let report = reported(set.goal_set(SID, " new ", Some(5_000)).await);
    assert_eq!(
        (&report["condition"], &report["superseded"]),
        (&json!("new"), &json!("old"))
    );
    let report = reported(set.goal_get(SID, None).await);
    assert_eq!(report["goal"]["condition"], "new");

    let (_, clear) = plugin(Session {
        goal: Mutex::new(Some(Some(goal("old")))),
        after_run: Mutex::new(Some(None)),
        ..Session::default()
    });
    let report = reported(clear.goal_clear(SID, Some(5_000)).await);
    assert_eq!(report["cleared"], "old");

    let (_, unmoved) = plugin(Session {
        goal: Mutex::new(Some(Some(goal("old")))),
        ..Session::default()
    });
    assert_eq!(
        refused(unmoved.goal_set(SID, "new", Some(1_000)).await).0,
        format!("session {SID} ran /goal but its transcript does not record the goal as set")
    );
    assert_eq!(
        refused(unmoved.goal_clear(SID, Some(1_000)).await).0,
        format!("session {SID} ran /goal clear but its transcript still records the goal \"old\"")
    );
}

#[tokio::test]
async fn nothing_runs_when_there_is_no_goal_to_clear_or_no_transcript_to_confirm_from() {
    let (session, none) = plugin(Session {
        goal: Mutex::new(Some(None)),
        ..Session::default()
    });
    assert_eq!(
        reported(none.goal_clear(SID, None).await)["cleared"],
        Value::Null
    );
    assert!(session.ran.lock().unwrap().is_empty());

    let (session, unrecorded) = plugin(Session::default());
    for result in [
        unrecorded.goal_get(SID, None).await,
        unrecorded.goal_set(SID, "x", None).await,
        unrecorded.goal_clear(SID, None).await,
        unrecorded.turn(SID, "hello", None).await,
    ] {
        let (message, refusal) = refused(result);
        assert!(
            message.contains("'s transcript has not been recorded yet, which is where "),
            "{message}"
        );
        assert_eq!(refusal, Some(RcRefusalKind::SessionState));
    }
    assert!(session.ran.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_plugin_that_fails_is_told_apart_from_one_that_never_answered() {
    let (_, failing) = plugin(Session {
        goal: Mutex::new(Some(None)),
        fails: Some("it is not ready"),
        ..Session::default()
    });
    assert_eq!(
        refused(failing.goal_set(SID, "x", None).await).0,
        format!("session {SID}'s control plugin did not complete the request: it is not ready")
    );
    let (message, _) = refused(failing.compact(SID, None, Some(700)).await);
    assert!(
        message.starts_with(&format!(
            "session {SID}'s control plugin did not answer within 700 ms. "
        )),
        "{message}"
    );
}

#[test]
fn every_goal_line_the_worker_answers_with_is_read() {
    let parsed =
        |text: &str| parse_rc_goal_output(text).map(|goal| goal.map(|goal| goal.to_json()));
    assert_eq!(
        parsed("No goal set. Usage: `/goal <condition>`"),
        Some(None)
    );
    assert_eq!(
        parsed("Goal active: ship it (not yet evaluated)"),
        Some(Some(json!({ "condition": "ship it", "iterations": 0 })))
    );
    assert_eq!(
        parsed("Goal active: ship it (1 turn)\nLast check: no\nLast check: still no"),
        Some(Some(
            json!({ "condition": "ship it", "iterations": 1, "lastCheck": "no\nLast check: still no" })
        ))
    );
    assert_eq!(parsed("Goal active: ship it (soon)"), None);
}

/// A self-hosted worker that answers each write with the payloads scripted for it.
struct Worker {
    fanout: RcEventFanout,
    script: Mutex<VecDeque<Vec<Value>>>,
    written: Mutex<Vec<String>>,
}

impl RcEventDial for Worker {
    fn write_events<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let body: Value = serde_json::from_str(body).unwrap();
        let text = body["events"][0]["payload"]["message"]["content"]
            .as_str()
            .unwrap();
        self.written.lock().unwrap().push(text.to_owned());
        // Published before the write is answered, as an event can arrive.
        for payload in self.script.lock().unwrap().pop_front().unwrap_or_default() {
            self.fanout.publish(&RcStreamEvent {
                session: SID.to_owned(),
                envelope: json!({ "sequence_num": 41, "source": "worker", "payload": payload }),
            });
        }
        Box::pin(async {
            Ok(RcDialAnswer {
                status: 200,
                body: r#"{"results":[{"sequence_num":"40"}]}"#.to_owned(),
            })
        })
    }
    fn write_teleport_events<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
        _: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        unreachable!("no verb here teleports")
    }
    fn read_session<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        unreachable!("no verb here reads the session")
    }
    fn post_session_lifecycle<'a>(
        &'a self,
        _: &'a str,
        _: RcSessionLifecycleAction,
        _: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        unreachable!("no verb here archives")
    }
    fn put_session_title<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
        _: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        unreachable!("no verb here renames")
    }
}

fn self_hosted(script: Vec<Vec<Value>>) -> (Arc<Worker>, Arc<RcSessionCommands>) {
    let tracker = RcSessionTracker::new(Default::default());
    let create = tracker
        .observe_exchange(&ObservedRcExchangeInput {
            method: "POST".to_owned(),
            url: "/v1/code/sessions".to_owned(),
            headers: BTreeMap::from([(
                "authorization".to_owned(),
                "Bearer sk-ant-oat-1".to_owned(),
            )]),
            identity: None,
        })
        .unwrap();
    create.on_response(200, &BTreeMap::new());
    create.on_body_chunk(json!({ "session": { "id": SID } }).to_string().as_bytes());
    create.on_end();
    let fanout = RcEventFanout::new();
    let worker = Arc::new(Worker {
        fanout: fanout.clone(),
        script: Mutex::new(script.into()),
        written: Mutex::new(Vec::new()),
    });
    let commands = RcSessionCommands::new(RcSessionCommandDeps {
        supervised_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
        launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
        self_host_version_of: Arc::new(|_| {
            Some(RC_SESSION_COMMAND_VERIFIED_VERSIONS[0].to_owned())
        }),
        is_observed: Arc::new(|_| true),
        self_host: Some(Arc::new(RcSelfHostCommandDeps {
            unavailable: Arc::new(|| None),
            fanout,
            state: tracker as Arc<dyn RcWriteStatePort>,
            dial: worker.clone(),
            default_wait_ms: 300,
        })),
    });
    (worker, commands)
}

fn answer(args: &str, text: &str) -> Value {
    json!({ "type": "assistant", "local_command_run": { "command": "goal", "args": args }, "message": { "content": [{ "type": "text", "text": text }] } })
}

fn user(kind: &str, text: &str) -> Value {
    json!({ "type": "user", "uuid": "u-1", "origin": { "kind": kind }, "message": { "role": "user", "content": text } })
}

#[tokio::test]
async fn a_goal_set_on_the_doors_surface_names_the_one_it_replaced_and_what_the_worker_set() {
    let (worker, commands) = self_hosted(vec![
        vec![answer("", "Goal active: old (not yet evaluated)")],
        vec![answer("new", "Goal set: new")],
        vec![answer("", "No goal set")],
        vec![answer("new", "Goals are disabled here")],
        vec![answer("clear", "No goal set")],
        vec![answer("", "something else")],
    ]);
    let report = reported(commands.goal_set(SID, "new", None).await);
    assert_eq!(
        (&report["condition"], &report["superseded"]),
        (&json!("new"), &json!("old"))
    );
    assert_eq!(*worker.written.lock().unwrap(), ["/goal", "/goal new"]);
    assert_eq!(
        refused(commands.goal_set(SID, "new", None).await).0,
        "the worker did not set the goal: Goals are disabled here"
    );
    assert_eq!(
        reported(commands.goal_clear(SID, None).await)["cleared"],
        Value::Null
    );
    assert_eq!(
        refused(commands.goal_get(SID, None).await).0,
        "the worker answered /goal with text the verified versions never produce: something else"
    );
}

#[tokio::test]
async fn only_this_writes_own_text_taken_as_a_peers_fails_it() {
    let (_, commands) = self_hosted(vec![
        vec![
            user("peer", "another session's message"),
            answer("", "No goal set"),
        ],
        vec![user("peer", "From a session: /goal")],
        vec![user("peer", "unrelated"), user("human", "hello")],
    ]);
    assert_eq!(
        reported(commands.goal_get(SID, None).await)["goal"],
        Value::Null
    );
    assert_eq!(
        refused(commands.goal_get(SID, None).await).0,
        format!(
            "session {SID}'s worker passed /goal to its model as a peer's message, so it did not read the write as a person's"
        )
    );
    assert_eq!(
        reported(commands.turn(SID, "hello", None).await)["uuid"],
        "u-1"
    );
}

#[tokio::test(start_paused = true)]
async fn one_deadline_covers_both_commands_of_a_goal_set() {
    let (_, commands) = self_hosted(vec![vec![answer("", "No goal set")]]);
    assert_eq!(
        refused(commands.goal_set(SID, "new", Some(400)).await).0,
        format!(
            "session {SID}'s worker did not answer within 400 ms in all; it may still be queued behind a running turn, so read the session's stream before asking again"
        )
    );
}
