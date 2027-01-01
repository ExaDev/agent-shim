//! Reading a Codex account from a real process that speaks the app-server's line protocol.
#![cfg(unix)]

use std::collections::VecDeque;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_door::codex::{
    CodexAccount, CodexAppServerConnection, CodexAppServerError, CodexAppServerPort,
    CodexAppServerReadOptions, OpenAppServerFuture, RealCodexAppServerPort, read_codex_account,
    read_codex_rate_limits,
};
use serde_json::{Value, json};
use tokio::sync::watch;

/// A stand-in `codex`: notifies and logs before each answer, gives its `CODEX_HOME` as the account's email, and refuses the rate limits.
const FAKE_CODEX: &str = r#"#!/bin/sh
while read -r line; do
  id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  echo '{"method":"remoteControl/status/changed","params":{"status":"disabled"}}'
  echo 'not json, a log line'
  case "$line" in
    *'"initialize"'*) echo "{\"id\":$id,\"result\":{\"userAgent\":\"agent-shim/9.9.9 (test)\"}}" ;;
    *'"account/read"'*) echo "{\"id\":$id,\"result\":{\"account\":{\"type\":\"chatgpt\",\"email\":\"$CODEX_HOME\",\"planType\":\"pro\"},\"requiresOpenaiAuth\":true}}" ;;
    *) echo "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"codex account authentication required\"}}" ;;
  esac
done
"#;

struct Directory(PathBuf);

impl Directory {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("codex-app-server-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let codex = root.join("codex");
        std::fs::write(&codex, FAKE_CODEX).unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self(root)
    }

    fn running(&self, bin: &str) -> CodexAppServerReadOptions {
        CodexAppServerReadOptions {
            codex_home: "/some/codex/home".to_owned(),
            bin: Some(self.0.join(bin).to_string_lossy().into_owned()),
            ..CodexAppServerReadOptions::default()
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn an_account_is_read_from_a_codex_started_on_its_own_home() {
    let directory = Directory::new("account");
    let read = read_codex_account(&RealCodexAppServerPort, &directory.running("codex"))
        .await
        .expect("an account");
    assert!(read.requires_openai_auth);
    assert_eq!(
        read.account,
        Some(CodexAccount::Chatgpt {
            email: Some("/some/codex/home".to_owned()),
            plan_type: "pro".to_owned(),
        })
    );
}

#[tokio::test]
async fn a_refusal_is_the_servers_own_and_a_missing_codex_is_unavailable() {
    let directory = Directory::new("refusal");
    let refused = read_codex_rate_limits(&RealCodexAppServerPort, &directory.running("codex"))
        .await
        .expect_err("a refusal");
    assert!(format!("{refused:?}").contains("-32600"), "{refused:?}");
    let missing = read_codex_account(&RealCodexAppServerPort, &directory.running("missing"))
        .await
        .expect_err("no such program");
    assert!(
        matches!(missing, CodexAppServerError::Unavailable(_)),
        "{missing:?}"
    );
}

/// What the scripted server does when a request other than `initialize` arrives.
#[derive(Clone)]
enum Reply {
    Result(Value),
    Ends,
    Silence,
}

/// A server that answers each request after `delay`, noting what it was sent.
#[derive(Clone)]
struct Scripted {
    reply: Reply,
    delay: Duration,
    sent: Arc<Mutex<Vec<Value>>>,
    waiting: Arc<Mutex<VecDeque<Value>>>,
    opened: Arc<Mutex<Vec<(String, String)>>>,
    closed: Arc<Mutex<u32>>,
}

impl Scripted {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            delay: Duration::ZERO,
            sent: Arc::default(),
            waiting: Arc::default(),
            opened: Arc::default(),
            closed: Arc::default(),
        }
    }

    fn closed(&self) -> u32 {
        *self.closed.lock().unwrap()
    }
}

impl CodexAppServerConnection for Scripted {
    fn send<'a>(
        &'a self,
        message: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), CodexAppServerError>> + Send + 'a>> {
        self.sent.lock().unwrap().push(message.clone());
        if message.get("id").is_some() {
            self.waiting.lock().unwrap().push_back(message);
        }
        Box::pin(async { Ok(()) })
    }

    fn receive<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
        Box::pin(async move {
            let asked = self.waiting.lock().unwrap().pop_front();
            let Some(asked) = asked else {
                return std::future::pending().await;
            };
            tokio::time::sleep(self.delay).await;
            let result = match &self.reply {
                _ if asked["method"] == "initialize" => {
                    json!({ "userAgent": "agent-shim/9.9.9 (test)" })
                }
                Reply::Result(result) => result.clone(),
                Reply::Ends => return None,
                Reply::Silence => return std::future::pending().await,
            };
            Some(json!({ "id": asked["id"], "result": result }))
        })
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        *self.closed.lock().unwrap() += 1;
        Box::pin(async {})
    }
}

impl CodexAppServerPort for Scripted {
    fn open<'a>(&'a self, bin: &'a str, codex_home: &'a str) -> OpenAppServerFuture<'a> {
        let opened = (bin.to_owned(), codex_home.to_owned());
        self.opened.lock().unwrap().push(opened);
        let connection: Box<dyn CodexAppServerConnection> = Box::new(self.clone());
        Box::pin(async move { Ok(connection) })
    }
}

fn of_home() -> CodexAppServerReadOptions {
    CodexAppServerReadOptions {
        codex_home: "/some/codex/home".to_owned(),
        ..CodexAppServerReadOptions::default()
    }
}

#[tokio::test]
async fn a_read_shakes_hands_before_it_asks_and_ends_the_server() {
    let server = Scripted::new(Reply::Result(
        json!({ "account": null, "requiresOpenaiAuth": true }),
    ));
    let read = read_codex_account(&server, &of_home()).await.unwrap();
    assert_eq!(read.account, None);
    let sent = server.sent.lock().unwrap().clone();
    let methods: Vec<_> = sent
        .iter()
        .map(|message| message["method"].as_str().unwrap())
        .collect();
    assert_eq!(methods, ["initialize", "initialized", "account/read"]);
    assert_eq!(sent[0]["params"]["clientInfo"]["name"], "agent-shim");
    assert!(sent[1].get("id").is_none(), "{}", sent[1]);
    let opened = server.opened.lock().unwrap().clone();
    assert_eq!(
        opened,
        [("codex".to_owned(), "/some/codex/home".to_owned())]
    );
    assert_eq!(server.closed(), 1);
}

#[tokio::test]
async fn the_windows_and_the_banked_reset_credits_are_read() {
    let window = |used, mins| json!({ "usedPercent": used, "resetsAt": 1_700_000_000, "windowDurationMins": mins });
    let server = Scripted::new(Reply::Result(json!({
        "rateLimits": { "primary": window(12, 300), "secondary": window(40, 10_080), "planType": "pro" },
        "rateLimitResetCredits": { "availableCount": 1, "credits": [{ "id": "c1", "grantedAt": 1, "expiresAt": null, "resetType": "weekly", "status": "available" }] },
    })));
    let limits = read_codex_rate_limits(&server, &of_home()).await.unwrap();
    let weekly = limits.rate_limits.secondary.unwrap();
    assert_eq!(
        (weekly.used_percent, weekly.window_duration_mins),
        (40.0, Some(10_080.0))
    );
    let banked = limits.rate_limit_reset_credits.unwrap();
    assert_eq!(banked.available_count, 1.0);
    assert_eq!(banked.credits.unwrap()[0].id, "c1");
}

#[tokio::test]
async fn an_answer_of_another_shape_names_both_versions() {
    let window =
        |name: &str| json!({ "rateLimits": { "primary": { "usedPercent": 1, name: "soon" } } });
    let credit = |name: &str| {
        let mut credit =
            json!({ "id": "c1", "grantedAt": 1, "resetType": "weekly", "status": "available" });
        credit[name] = json!({});
        json!({ "rateLimits": {}, "rateLimitResetCredits": { "availableCount": 1, "credits": [credit] } })
    };
    for answer in [
        json!({ "rateLimits": "none" }),
        window("resetsAt"),
        window("windowDurationMins"),
        credit("expiresAt"),
        credit("title"),
        credit("description"),
    ] {
        let server = Scripted::new(Reply::Result(answer.clone()));
        let refused = read_codex_rate_limits(&server, &of_home()).await;
        let refused = refused.expect_err(&answer.to_string()).to_string();
        let named = "account/rateLimits/read answered in a shape this reader does not know (installed Codex 9.9.9, shapes generated against 0.160.0)";
        assert!(refused.contains(named), "{refused}");
        assert_eq!(server.closed(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_that_gets_no_answer_ends_the_server_and_says_why() {
    let server = Scripted::new(Reply::Ends);
    let ended = read_codex_account(&server, &of_home()).await.unwrap_err();
    assert!(
        ended
            .to_string()
            .contains("it ended before answering account/read"),
        "{ended}"
    );
    assert_eq!(server.closed(), 1);

    let server = Scripted::new(Reply::Silence);
    let (stop, stopped) = watch::channel(false);
    let options = CodexAppServerReadOptions {
        abort: Some(stopped),
        ..of_home()
    };
    let read = read_codex_account(&server, &options);
    let stop = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.send(true).unwrap();
    };
    let (read, ()) = tokio::join!(read, stop);
    assert!(
        matches!(read, Err(CodexAppServerError::Aborted(_))),
        "{read:?}"
    );
    assert_eq!(server.closed(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_time_allowed_covers_the_whole_read() {
    let mut server = Scripted::new(Reply::Result(
        json!({ "account": null, "requiresOpenaiAuth": true }),
    ));
    server.delay = Duration::from_millis(600);
    let options = CodexAppServerReadOptions {
        timeout_ms: Some(1000),
        ..of_home()
    };
    let late = read_codex_account(&server, &options).await.unwrap_err();
    assert!(
        late.to_string()
            .contains("it did not answer within 1000 ms"),
        "{late}"
    );
    assert_eq!(server.closed(), 1);
}
