//! Which identities a session is mirrored to, and under what title, over a stand-in for the service each mirror is kept on.
#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::stores::identities::{GrantSessions, IdentityGrant};
use agent_shim_door::lending::LendingIdentity;
use agent_shim_door::rc_mirror::{
    MIRROR_FALLBACK_TITLE, MIRROR_MAX_CONSECUTIVE_FAILURES, MIRROR_TITLE_CHECK_INTERVAL_MS,
    RcControllerHeaders, RcMirrorHub, RcMirrorHubDeps,
};
use agent_shim_door::rc_stream::{
    RcOpenStreamAnswer, RcUpstreamHttpResponse, RcUpstreamPorts, RcUpstreamRequest,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

/// What the service does instead of serving.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Create,
    Bridge,
    /// The mirror's own web client has ended it.
    Ended,
    Retitle,
}

/// The service, noting each call as `<controller> <what>`.
struct Service {
    fault: Fault,
    calls: Arc<Mutex<Vec<String>>>,
}

fn answer(status: u16, body: &Value) -> RcUpstreamHttpResponse {
    RcUpstreamHttpResponse {
        status,
        body: body.to_string(),
        retry_after_seconds: None,
    }
}

impl RcUpstreamPorts for Service {
    fn request<'a>(
        &'a self,
        req: RcUpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RcUpstreamHttpResponse, String>> + Send + 'a>> {
        Box::pin(async move {
            let login = req.headers.get("authorization").cloned();
            let login = login.and_then(|login| login.strip_prefix("Bearer ").map(str::to_owned));
            let login = login.unwrap_or_default();
            let body: Value =
                serde_json::from_str(&req.body.unwrap_or_default()).unwrap_or_default();
            let note = |what: String| self.calls.lock().unwrap().push(format!("{login} {what}"));
            let refusal = || Ok(answer(500, &json!({})));
            let path = req.path.as_str();
            if path == "/v1/code/sessions" {
                note(format!("create {}", body["title"].as_str().unwrap()));
                if self.fault == Fault::Create {
                    return refusal();
                }
                return Ok(answer(
                    200,
                    &json!({ "session": { "id": format!("cse_of_{login}") } }),
                ));
            }
            if path.ends_with("/bridge") {
                let bridge = json!({ "worker_jwt": login, "worker_epoch": 1, "expires_in": 3600 });
                let malformed = self.fault == Fault::Bridge;
                return Ok(answer(200, if malformed { &Value::Null } else { &bridge }));
            }
            if path.ends_with("/archive") {
                note("archive".to_owned());
            } else if path.ends_with("/worker/events") {
                for event in body["events"].as_array().unwrap() {
                    note(format!(
                        "post {}",
                        event["payload"]["uuid"].as_str().unwrap()
                    ));
                }
            } else if req.method == "PUT" && !path.ends_with("/worker") {
                note(format!("retitle {}", body["title"].as_str().unwrap()));
                if self.fault == Fault::Retitle {
                    return refusal();
                }
            }
            Ok(answer(200, &json!({})))
        })
    }

    fn open_stream<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
        mut cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<RcOpenStreamAnswer, String>> + Send + 'a>> {
        Box::pin(async move {
            if self.fault == Fault::Ended {
                return Ok(RcOpenStreamAnswer {
                    status: 409,
                    chunks: None,
                });
            }
            let _ = cancel.wait_for(|cancelled| *cancelled).await;
            Err("cancelled".to_owned())
        })
    }
}

/// An identity that lends Remote Control, and the sessions it lends it for.
type Lender = (&'static str, Option<GrantSessions>);

struct World {
    hub: Arc<RcMirrorHub>,
    calls: Arc<Mutex<Vec<String>>>,
    /// Who lends Remote Control to `work`, and for which sessions.
    lenders: Arc<Mutex<Vec<Lender>>>,
    name: Arc<Mutex<Option<&'static str>>>,
    now: Arc<AtomicU64>,
    sent: AtomicU64,
}

const HOME: &[Lender] = &[("home", Some(GrantSessions::All))];

impl World {
    fn new(fault: Fault, lenders: &[Lender]) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let lenders = Arc::new(Mutex::new(lenders.to_vec()));
        let name = Arc::new(Mutex::new(None));
        let now = Arc::new(AtomicU64::new(0));
        let hub = RcMirrorHub::new(RcMirrorHubDeps {
            identities: {
                let lenders = Arc::clone(&lenders);
                Arc::new(move || {
                    let identity = |id: &str, grants| LendingIdentity {
                        id: id.to_owned(),
                        name: id.to_owned(),
                        grants,
                        tool_logins: BTreeMap::new(),
                    };
                    let mut all = vec![identity("work", Vec::new()), identity("other", Vec::new())];
                    for (id, sessions) in lenders.lock().unwrap().iter() {
                        let grant = IdentityGrant {
                            to: "work".to_owned(),
                            features: vec!["remote-control".to_owned()],
                            sessions: sessions.clone(),
                        };
                        all.push(identity(id, vec![grant]));
                    }
                    Ok(all)
                })
            },
            controller_headers: Arc::new(|id| {
                let login = BTreeMap::from([("authorization".to_owned(), format!("Bearer {id}"))]);
                let client = BTreeMap::new();
                Box::pin(async move { Some(RcControllerHeaders { login, client }) })
            }),
            ports: Arc::new(Service {
                fault,
                calls: Arc::clone(&calls),
            }),
            inject_client_event: Arc::new(|_, _| {}),
            sleep: Arc::new(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms)))),
            retry_ms: 5,
            now_ms: {
                let now = Arc::clone(&now);
                Arc::new(move || now.load(Ordering::SeqCst))
            },
            title_of: {
                let name = Arc::clone(&name);
                Arc::new(move |_| name.lock().unwrap().map(str::to_owned))
            },
            log: None,
            worker_for: None,
        });
        Self {
            hub,
            calls,
            lenders,
            name,
            now,
            sent: AtomicU64::new(0),
        }
    }

    async fn start(&self, session: &str, title: Option<&str>) {
        self.hub.session_started(session, "work", title);
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    /// The session's worker writes its next event, whose id is its number.
    async fn event(&self, session: &str) {
        let number = self.sent.fetch_add(1, Ordering::SeqCst) + 1;
        let payload = json!({ "type": "assistant", "uuid": number.to_string() });
        let payload: Map<String, Value> = payload.as_object().unwrap().clone();
        self.hub.worker_event(session, &payload);
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    fn named(&self, name: &'static str) {
        *self.name.lock().unwrap() = Some(name);
    }

    fn lent_by(&self, lenders: &[Lender]) {
        *self.lenders.lock().unwrap() = lenders.to_vec();
    }

    fn later(&self, ms: u64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }

    /// The calls in the order of their text, for those the hub makes side by side.
    fn sorted_calls(&self) -> Vec<String> {
        let mut calls = self.calls();
        calls.sort();
        calls
    }
}

fn only(sessions: &[&str]) -> Option<GrantSessions> {
    let sessions = sessions.iter().map(|id| (*id).to_owned());
    Some(GrantSessions::Sessions(sessions.collect()))
}

#[tokio::test(start_paused = true)]
async fn a_mirror_takes_the_name_the_session_has_when_it_opens() {
    for (name, title, shown) in [
        (Some("fix the build"), Some("the caller's"), "fix the build"),
        (None, Some("the caller's"), "the caller's"),
        (None, None, MIRROR_FALLBACK_TITLE),
    ] {
        let world = World::new(Fault::None, HOME);
        *world.name.lock().unwrap() = name;
        world.start("cse_1", title).await;
        assert_eq!(world.calls(), [format!("home create {shown}")]);
    }
    let world = World::new(Fault::None, &[]);
    world.start("cse_1", None).await;
    world.named("late name");
    world.lent_by(HOME);
    world.event("cse_1").await;
    assert_eq!(world.calls()[0], "home create late name");
}

#[tokio::test(start_paused = true)]
async fn a_mirror_follows_each_rename_of_its_session_once() {
    let world = World::new(Fault::None, HOME);
    world.start("cse_1", None).await;
    world.calls();
    world.named("first");
    world.later(MIRROR_TITLE_CHECK_INTERVAL_MS - 1);
    world.event("cse_1").await;
    assert_eq!(world.calls(), ["home post 1"], "looked for too soon");
    world.later(1);
    world.event("cse_1").await;
    assert_eq!(world.sorted_calls(), ["home post 2", "home retitle first"]);
    // A person may have renamed the mirror since, and the session's own name has not changed.
    world.later(MIRROR_TITLE_CHECK_INTERVAL_MS);
    world.event("cse_1").await;
    assert_eq!(world.calls(), ["home post 3"]);
    world.named("second");
    world.later(MIRROR_TITLE_CHECK_INTERVAL_MS);
    world.event("cse_1").await;
    assert_eq!(world.sorted_calls(), ["home post 4", "home retitle second"]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_retitle_is_tried_again_and_the_events_go_on() {
    let world = World::new(Fault::Retitle, HOME);
    world.start("cse_1", None).await;
    world.calls();
    world.named("second");
    for number in [1, 2] {
        world.later(MIRROR_TITLE_CHECK_INTERVAL_MS);
        world.event("cse_1").await;
        let sent = [
            format!("home post {number}"),
            "home retitle second".to_owned(),
        ];
        assert_eq!(world.sorted_calls(), sent);
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_is_mirrored_to_each_identity_while_it_lends() {
    let both = [
        ("home", Some(GrantSessions::All)),
        ("away", Some(GrantSessions::All)),
    ];
    let world = World::new(Fault::None, &both);
    world.start("cse_1", Some("title")).await;
    assert_eq!(
        world.sorted_calls(),
        ["away create title", "home create title"]
    );
    world.lent_by(&both[1..]);
    world.event("cse_1").await;
    // The event that shows the grant gone may still reach the mirror it ends.
    let mut calls = world.sorted_calls();
    calls.retain(|call| call != "home post 1");
    assert_eq!(calls, ["away post 1", "home archive"]);

    world.hub.session_ended("cse_1");
    world.event("cse_1").await;
    assert_eq!(world.calls(), ["away archive"]);
}

#[tokio::test(start_paused = true)]
async fn a_grant_mirrors_only_the_sessions_it_names() {
    let world = World::new(
        Fault::None,
        &[("home", only(&["cse_named"])), ("away", None)],
    );
    world.start("cse_other", Some("another client's")).await;
    world.start("cse_named", Some("named")).await;
    assert_eq!(world.calls(), ["home create named"]);
    world.lent_by(&[("home", only(&["cse_elsewhere"]))]);
    world.event("cse_named").await;
    assert!(world.calls().contains(&"home archive".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn stopping_archives_every_mirror_of_every_session_before_it_answers() {
    let world = World::new(Fault::None, HOME);
    world.start("cse_1", None).await;
    world.start("cse_2", None).await;
    world.calls();
    world.hub.stop_all().await;
    assert_eq!(world.calls(), ["home archive", "home archive"]);
    world.event("cse_1").await;
    assert_eq!(world.calls(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_mirror_that_cannot_be_kept_is_not_opened_again_until_it_is_lent_afresh() {
    let created = |calls: &[String]| calls.iter().filter(|call| call.contains("create")).count();
    for (fault, archived) in [(Fault::Bridge, true), (Fault::Ended, false)] {
        let world = World::new(fault, HOME);
        world.start("cse_1", None).await;
        for _ in 0..3 {
            world.event("cse_1").await;
        }
        let calls = world.calls();
        assert_eq!(created(&calls), 1, "{calls:?}");
        assert!(
            !archived || calls.contains(&"home archive".to_owned()),
            "{calls:?}"
        );
        world.lent_by(&[]);
        world.event("cse_1").await;
        world.lent_by(HOME);
        world.event("cse_1").await;
        assert_eq!(created(&world.calls()), 1);
    }

    let world = World::new(Fault::Create, HOME);
    world.start("cse_1", None).await;
    for _ in 0..MIRROR_MAX_CONSECUTIVE_FAILURES + 3 {
        world.event("cse_1").await;
    }
    let most = usize::try_from(MIRROR_MAX_CONSECUTIVE_FAILURES).unwrap();
    assert_eq!(created(&world.calls()), most);
}
