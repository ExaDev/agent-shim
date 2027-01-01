//! The door's own client attachment to a session's stream: what it owes the host, when it tries again and when it waits.

#![allow(clippy::tests_outside_test_module)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_door::events::RcEventFanout;
use agent_shim_door::rc_sessions::{ObservedRcExchangeInput, RcSessionTracker};
use agent_shim_door::rc_stream::{
    RcOpenStreamAnswer, RcStreamDial, RcStreamHub, RcStreamHubConfig,
};
use agent_shim_door::rc_writes::{BoxFuture, RcDialAnswer};
use agent_shim_net::http_client::channel_body;
use bytes::Bytes;
use serde_json::json;
use tokio::sync::{mpsc, watch};

const SID: &str = "cse_00000000-0000-4000-8000-000000000030";

/// What the host answers one stream request: its status, and the chunks sent before the stream ends, which it does not when `held`.
struct Stream {
    status: u16,
    chunks: Vec<String>,
    held: bool,
}

#[derive(Default)]
struct Host {
    streams: Mutex<VecDeque<Stream>>,
    presence: Mutex<VecDeque<Result<u16, String>>>,
    /// The bearer and cursor of each stream asked for.
    asked: Mutex<Vec<(String, Option<u64>)>>,
    pulses: Mutex<Vec<(String, bool)>>,
    receipts: Mutex<Vec<String>>,
    receipts_fail: bool,
    open: Mutex<Vec<mpsc::Sender<Result<Bytes, std::io::Error>>>>,
}

impl RcStreamDial for Host {
    fn announce_presence<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
        client_id: &'a str,
        clear: bool,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        self.pulses
            .lock()
            .unwrap()
            .push((client_id.to_owned(), clear));
        let answer = self.presence.lock().unwrap().pop_front().unwrap_or(Ok(200));
        Box::pin(async move {
            answer.map(|status| RcDialAnswer {
                status,
                body: "busy".to_owned(),
            })
        })
    }
    fn mark_read<'a>(
        &'a self,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
        event_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        self.receipts
            .lock()
            .unwrap()
            .extend(event_id.map(str::to_owned));
        Box::pin(async {
            if self.receipts_fail {
                return Err("no route".to_owned());
            }
            Ok(RcDialAnswer {
                status: 200,
                body: "{}".to_owned(),
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        _: &'a str,
        headers: &'a BTreeMap<String, String>,
        from: Option<u64>,
        _: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
        self.asked
            .lock()
            .unwrap()
            .push((headers["authorization"].clone(), from));
        let next = self.streams.lock().unwrap().pop_front();
        Box::pin(async move {
            let Some(next) = next else {
                return std::future::pending().await;
            };
            let (sender, chunks) = mpsc::channel(next.chunks.len().max(1));
            for chunk in next.chunks {
                sender.send(Ok(Bytes::from(chunk))).await.unwrap();
            }
            if next.held {
                self.open.lock().unwrap().push(sender);
            }
            Ok(RcOpenStreamAnswer {
                status: next.status,
                chunks: (next.status == 200).then(|| channel_body(chunks)),
            })
        })
    }
}

fn event(sequence: u64, kind: &str) -> String {
    format!(
        "event: client_event\nid: {sequence}\ndata: {}\n\n",
        json!({ "event_id": format!("e{sequence}"), "event_type": kind, "sequence_num": sequence, "source": "worker" })
    )
}

/// The session's own client making a call with `bearer`, as the door sees it.
fn observe(tracker: &Arc<RcSessionTracker>, url: &str, bearer: &str) {
    let seen = tracker
        .observe_exchange(&ObservedRcExchangeInput {
            method: "POST".to_owned(),
            url: url.to_owned(),
            headers: BTreeMap::from([("authorization".to_owned(), bearer.to_owned())]),
            identity: None,
        })
        .unwrap();
    seen.on_response(200, &BTreeMap::new());
    seen.on_body_chunk(json!({ "session": { "id": SID } }).to_string().as_bytes());
    seen.on_end();
}

struct Rig {
    host: Arc<Host>,
    tracker: Arc<RcSessionTracker>,
    hub: Arc<RcStreamHub>,
    logged: Arc<Mutex<Vec<String>>>,
}

const FIRST: &str = "Bearer sk-ant-oat-1";
const SECOND: &str = "Bearer sk-ant-oat-2";

fn attached(host: Host) -> Rig {
    let host = Arc::new(host);
    let tracker = RcSessionTracker::new(Default::default());
    observe(&tracker, "/v1/code/sessions", FIRST);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let hub = RcStreamHub::new(RcStreamHubConfig {
        dial: host.clone(),
        fanout: RcEventFanout::new(),
        tracker: Arc::clone(&tracker),
        store: None,
        backoff_ms: vec![1_000],
        presence_interval_ms: 3_600_000,
        log: {
            let logged = Arc::clone(&logged);
            Arc::new(move |line| logged.lock().unwrap().push(line.to_owned()))
        },
    });
    hub.reconcile();
    Rig {
        host,
        tracker,
        hub,
        logged,
    }
}

impl Rig {
    fn bearers(&self) -> Vec<String> {
        let asked = self.host.asked.lock().unwrap();
        asked.iter().map(|(bearer, _)| bearer.clone()).collect()
    }
}

fn refusing() -> Stream {
    Stream {
        status: 401,
        chunks: Vec::new(),
        held: false,
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_bearer_is_tried_once_more_and_then_not_until_a_fresh_one_is_seen() {
    let rig = attached(Host {
        streams: Mutex::new([refusing(), refusing()].into()),
        ..Host::default()
    });
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(rig.bearers(), [FIRST, FIRST]);
    observe(
        &rig.tracker,
        &format!("/v1/code/sessions/{SID}/events"),
        SECOND,
    );
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(rig.bearers(), [FIRST, FIRST, SECOND]);
    let logged = rig.logged.lock().unwrap();
    assert_eq!(
        logged
            .iter()
            .filter(|line| line.contains("waiting for a fresh one"))
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn a_stream_is_opened_only_once_the_host_has_taken_the_client() {
    let rig = attached(Host {
        presence: Mutex::new([Ok(500), Err("no route".to_owned())].into()),
        ..Host::default()
    });
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(rig.bearers(), Vec::<String>::new());
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(rig.bearers(), [FIRST]);
    assert_eq!(
        *rig.logged.lock().unwrap(),
        [
            format!(
                "rc stream {SID}: attachment failed (the presence call answered HTTP 500: busy); backing off"
            ),
            format!("rc stream {SID}: attachment failed (no route); backing off"),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn each_chunk_is_receipted_once_by_its_last_event_and_a_dropped_stream_resumes_after_it() {
    let rig = attached(Host {
        streams: Mutex::new(
            [Stream {
                status: 200,
                chunks: vec![
                    event(4, "user") + &event(5, "assistant") + &event(6, "mark_read"),
                    event(7, "mark_read"),
                    event(8, "assistant"),
                ],
                held: false,
            }]
            .into(),
        ),
        receipts_fail: true,
        ..Host::default()
    });
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(*rig.host.receipts.lock().unwrap(), ["e5", "e8"]);
    assert_eq!(
        *rig.host.asked.lock().unwrap(),
        [(FIRST.to_owned(), None), (FIRST.to_owned(), Some(8))]
    );
    let logged = rig.logged.lock().unwrap();
    assert_eq!(
        logged
            .iter()
            .filter(|line| line.contains("could not be sent (no route)"))
            .count(),
        1,
        "{logged:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn closing_retires_the_client_it_announced() {
    let rig = attached(Host {
        streams: Mutex::new(
            [Stream {
                status: 200,
                chunks: Vec::new(),
                held: true,
            }]
            .into(),
        ),
        ..Host::default()
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    rig.hub.close();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let pulses = rig.host.pulses.lock().unwrap();
    assert_eq!(pulses.len(), 2);
    assert_eq!((pulses[0].1, pulses[1].1), (false, true));
    assert_eq!(pulses[0].0, pulses[1].0);
    assert_eq!(rig.hub.active_count(), 0);
}
