//! `agent-shim frontdoor rc events` against a door that answers with set streams: what is printed, and the cursor to resume after however the stream ends.
#![allow(clippy::tests_outside_test_module)]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::state::{FrontDoorState, RealDoorFs, write_front_door_state};
use agent_shim_net::http_client::{ListenSource, full_body};
use agent_shim_net::http_server::{HttpServerHandler, start_http_server};
use agent_shim_net::x509::{generate_ca, mint_leaf, now_unix_secs};
use http::Response;
use serde_json::{Value, json};

const SINCE: &str = "00000000-0000-4000-8000-0000000000aa.0";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn event(sequence: u32) -> Value {
    json!({
        "kind": "session-appeared",
        "cursor": format!("00000000-0000-4000-8000-0000000000aa.{sequence}"),
        "sequence": sequence,
        "session": "cse_made_up",
        "at": 1_767_323_045_000_u64,
    })
}

fn message(event: &Value) -> String {
    format!("event: message\ndata: {}\n\n", json!({ "json": event }))
}

/// Runs the command against a door whose event stream is `answer`, under `status`.
async fn follow(name: &str, status: u16, answer: String, args: &[&str]) -> Output {
    let root = std::env::temp_dir().join(format!("rc-events-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let scratch = Scratch(root);
    let paths = LayoutPaths::build(&scratch.0.join("state").to_string_lossy());
    let now = now_unix_secs();
    let ca = generate_ca(now).expect("a CA");
    let leaf = mint_leaf(&ca, &["127.0.0.1", "localhost"], now).expect("a leaf");
    let answers: HttpServerHandler = Arc::new(move |_, _, _| {
        let answer = answer.clone();
        Box::pin(async move {
            Response::builder()
                .status(status)
                .body(full_body(answer))
                .expect("an answer")
        })
    });
    let door = start_http_server(ListenSource::PreferredPort(None), Some(&leaf), answers)
        .await
        .expect("a door");
    let state = FrontDoorState {
        supervisor_pid: Some(std::process::id()),
        port: Some(door.port()),
        ..FrontDoorState::default()
    };
    write_front_door_state(&RealDoorFs, Path::new(&paths.frontdoor_state_file), &state)
        .expect("the state");
    for (file, contents) in [
        (&paths.frontdoor_ca_cert_file, ca.cert_pem.as_str()),
        (&paths.frontdoor_control_token_file, "made-up-control-token"),
    ] {
        let file = Path::new(file);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("mkdir");
        std::fs::write(file, contents).expect("write");
    }
    tokio::process::Command::new(env!("CARGO_BIN_EXE_agent-shim"))
        .args(["frontdoor", "rc", "events"])
        .args(args)
        .env("HOME", scratch.0.join("home"))
        .env("AGENT_SHIM_HOME", &paths.root)
        .output()
        .await
        .expect("run the command")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_ends_says_which_cursor_to_resume_after() {
    let both = message(&event(1)) + &message(&event(2));
    let ended = follow("ended", 200, both, &["--json"]).await;
    assert!(ended.status.success(), "{}", text(&ended.stderr));
    let printed: Vec<Value> = text(&ended.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect();
    assert_eq!(printed, [event(1), event(2)]);
    let resume = "agent-shim: the event stream ended; resume with --since 00000000-0000-4000-8000-0000000000aa.2";
    assert!(text(&ended.stderr).contains(resume));

    let nothing = follow("nothing", 200, String::new(), &["--since", SINCE]).await;
    assert!(nothing.status.success());
    assert_eq!(text(&nothing.stdout), "");
    assert!(text(&nothing.stderr).contains(&format!("resume with --since {SINCE}")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_fails_names_its_fault_and_the_last_cursor_printed() {
    let fault = json!({ "json": { "code": "INTERNAL_SERVER_ERROR", "status": 500, "message": "the log broke" } });
    let broken = message(&event(1)) + &format!("event: error\ndata: {fault}\n\n");
    let failed = follow("failed", 200, broken, &[]).await;
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        text(&failed.stdout),
        "00000000-0000-4000-8000-0000000000aa.1  2026-01-02T03:04:05.000Z  cse_made_up  session-appeared\n"
    );
    let said = text(&failed.stderr);
    assert!(said.contains("the log broke"), "{said}");
    assert!(
        said.contains("resume with --since 00000000-0000-4000-8000-0000000000aa.1"),
        "{said}"
    );

    let gone = json!({ "json": { "defined": false, "code": "GONE", "message": "the cursor is gone", "data": { "head": "h.9" } } });
    let expired = follow("expired", 410, gone.to_string(), &["--since", SINCE]).await;
    assert_eq!(expired.status.code(), Some(1));
    assert!(text(&expired.stderr).contains("the cursor is gone (resume with --since h.9)"));
}
