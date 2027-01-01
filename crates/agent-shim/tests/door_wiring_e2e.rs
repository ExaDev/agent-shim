//! What the door the command starts is wired to, seen from outside it: the credential cache, whether a person can be asked, and the provider a pool's member spends.
#![cfg(unix)]
#![allow(clippy::tests_outside_test_module)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::door_client::DoorClient;
use agent_shim_door::keepers::{
    CatalogueOwner, CatalogueRunStatus, catalogue_credential_fingerprint, read_catalogue_failure,
    read_catalogue_status,
};
use agent_shim_door::real_port::wait_for_catalogues;
use agent_shim_door::state::{
    FrontDoorSession, RealDoorFs, read_front_door_codex_record, read_front_door_state,
    write_front_door_session,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{HttpTarget, ListenSource, PooledHttpClient, full_body};
use agent_shim_net::http_server::{HttpServerHandler, start_http_server};
use http::{HeaderMap, HeaderValue, Method, Response};
use serde_json::{Value, json};

/// How long a local door may take to start or stop before the test says it never will.
const PATIENCE: Duration = Duration::from_secs(60);
const SESSION_TOKEN: &str = "wiring-session-token";

/// A door process over a state root of its own, stopped and waited for when dropped.
struct Door {
    root: PathBuf,
    paths: LayoutPaths,
    child: Option<Child>,
}

impl Door {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("door-wiring-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["home", "bin", "state"] {
            std::fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        let paths = LayoutPaths::build(&root.join("state").to_string_lossy());
        Self {
            root,
            paths,
            child: None,
        }
    }

    fn write(&self, relative: &str, contents: &Value) {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, contents.to_string()).expect("write");
    }

    /// A command on the door's `PATH` that notes each run in `<name>.runs` and prints a token.
    fn command(&self, name: &str) -> String {
        let file = self.root.join("bin").join(name);
        let runs = self.root.join(format!("{name}.runs"));
        let script = format!("#!/bin/sh\necho run >> '{}'\necho token\n", runs.display());
        std::fs::write(&file, script).expect("write the command");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        file.to_string_lossy().into_owned()
    }

    fn runs(&self, name: &str) -> usize {
        std::fs::read_to_string(self.root.join(format!("{name}.runs")))
            .map_or(0, |text| text.lines().count())
    }

    /// Starts the door with `env` and answers where its provider listener is.
    async fn start(&mut self, env: &[(&str, &str)]) -> HttpTarget {
        let path = std::env::var("PATH").unwrap_or_default();
        let child = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
            .arg("__frontdoor-supervisor")
            .env_clear()
            .env(
                "PATH",
                format!("{}:{path}", self.root.join("bin").display()),
            )
            .env("HOME", self.root.join("home"))
            .env("AGENT_SHIM_HOME", &self.paths.root)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the supervisor");
        let pid = child.id();
        self.child = Some(child);
        let deadline = Instant::now() + PATIENCE;
        let port = loop {
            let state = read_front_door_state(
                &RealDoorFs,
                Path::new(&self.paths.frontdoor_state_file),
                false,
            );
            if let Ok(Some(port)) = state.map(|state| state.and_then(|state| state.port)) {
                break port;
            }
            assert!(Instant::now() < deadline, "no door: {}", self.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        write_front_door_session(
            &RealDoorFs,
            Path::new(&self.paths.frontdoor_sessions_dir),
            &FrontDoorSession {
                pid: std::process::id(),
                started_at: 1_700_000_000_000,
                token: SESSION_TOKEN.to_owned(),
                supervisor_pid: Some(pid),
                session_id: Some("sess-1".to_owned()),
                identity: None,
                models: None,
                config_dir: None,
                claude_version: None,
            },
        )
        .expect("write the session");
        let mut target = HttpTarget::https("127.0.0.1", port);
        target.ca_only = true;
        target.extra_ca_pems =
            vec![std::fs::read_to_string(&self.paths.frontdoor_ca_cert_file).expect("a CA")];
        target
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.paths.frontdoor_log_path).unwrap_or_default()
    }
}

impl Drop for Door {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill").arg(child.id().to_string()).status();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn client() -> PooledHttpClient {
    PooledHttpClient::new(Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(DoorLookup::with_custom_resolver(|_| async {
            Ok(vec![std::net::Ipv4Addr::LOCALHOST])
        })),
    )))
}

/// Sends one message to `provider` through the door and answers its status and body.
async fn message(client: &PooledHttpClient, door: &HttpTarget, provider: &str) -> (u16, String) {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        agent_shim_door::route::AUTH_HEADER,
        HeaderValue::from_static(SESSION_TOKEN),
    );
    let body = json!({ "model": "m", "max_tokens": 1, "messages": [] }).to_string();
    let path = format!("/providers/{provider}/v1/messages");
    let (status, _, body) = client
        .send_bytes(door, Method::POST, &path, headers, body.into())
        .await
        .expect("an answer");
    (status.as_u16(), String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_requests_credential_is_cached_and_a_person_at_the_desktop_can_be_asked_for_one() {
    let answers: HttpServerHandler = Arc::new(|_, _, _| {
        Box::pin(async {
            Response::builder()
                .header("content-type", "application/json")
                .body(full_body(json!({ "type": "message" }).to_string()))
                .expect("a response")
        })
    });
    let upstream = start_http_server(ListenSource::PreferredPort(None), None, answers)
        .await
        .expect("an upstream");
    let base = format!("http://127.0.0.1:{}", upstream.port());
    let mut door = Door::new("credentials");
    let kept = door.command("kept");
    door.command("op");
    let provider = |credential: &Value| json!({ "displayName": "P", "baseUrl": base, "credential": credential });
    door.write(
        "state/providers/kept.json",
        &provider(&json!({ "sources": [{ "command": [kept] }], "cache": { "ttl": "1h", "store": "file" } })),
    );
    door.write(
        "state/providers/asked.json",
        &provider(&json!({ "sources": [{ "op": "op://vault/item/field" }] })),
    );
    // A Mac says for itself whether a desktop session is there, and a display elsewhere is one.
    let target = door.start(&[("DISPLAY", ":0")]).await;
    let client = client();

    for _ in 0..2 {
        let (status, body) = message(&client, &target, "kept").await;
        assert_eq!(status, 200, "{body} {}", door.log());
    }
    assert_eq!(
        door.runs("kept"),
        1,
        "the second request uses the kept token"
    );

    #[cfg(not(target_os = "macos"))]
    {
        let (status, body) = message(&client, &target, "asked").await;
        assert_eq!((status, door.runs("op")), (200, 1), "{body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_pick_counts_the_provider_a_launch_from_the_directory_would_use() {
    let mut door = Door::new("pool");
    let directory = door.root.join("work");
    door.write(
        "state/providers/paid.json",
        &json!({ "displayName": "Paid", "baseUrl": "http://127.0.0.1:9", "credential": { "sources": [{ "literal": "placeholder" }] } }),
    );
    door.write(
        "state/config-profiles/spends.json",
        &json!({ "launch": { "provider": "paid" } }),
    );
    door.write(
        "work/.agent-shim.json",
        &json!({ "configProfile": "spends" }),
    );
    for name in ["first", "second"] {
        door.write(
            &format!("state/identities/{name}/identity.json"),
            &json!({ "name": name }),
        );
    }
    // The first member's own account is refused, which does not matter to a launch that spends the provider's quota.
    door.write(
        "state/usage/snapshots/first.json",
        &json!({
            "schemaVersion": 1,
            "identity": "first",
            "updatedAt": "2026-01-01T00:00:00.000Z",
            "providers": { "anthropic": {
                "lastRequestAt": "2026-01-01T00:00:00.000Z",
                "lastStatus": 429,
                "rateLimit": {
                    "observedAt": "2026-01-01T00:00:00.000Z",
                    "headers": {},
                    "unified": {
                        "status": "rejected",
                        "fiveHour": { "utilization": 1.0, "status": "rejected", "resetsAt": "2999-01-01T00:00:00.000Z" },
                        "resetAt": "2999-01-01T00:00:00.000Z",
                    },
                },
                "lastLimit": {
                    "kind": "quota-exhausted",
                    "resetAt": "2999-01-01T00:00:00.000Z",
                    "window": "five_hour",
                    "evidence": ["status:429"],
                    "observedAt": "2026-01-01T00:00:00.000Z",
                    "status": 429,
                },
            } },
        }),
    );
    door.write(
        "state/config.json",
        &json!({ "pools": { "subs": { "identities": ["first", "second"], "preference": "listed" } } }),
    );
    assert!(
        Path::new(&door.paths.usage_snapshots_dir)
            .join("first.json")
            .exists()
    );
    door.start(&[]).await;
    let client = DoorClient::from_state(&RealDoorFs, &door.paths).expect("a client");
    let mut picks = Vec::new();
    for from in [&directory, &door.root.join("home")] {
        let input = json!({ "pool": "subs", "path": from });
        let report = client
            .call_rpc("pool/pick", Some(&input))
            .await
            .expect("a report");
        picks.push(report["pick"].clone());
    }
    assert_eq!(picks, ["first", "second"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mint_that_names_no_identity_is_given_the_one_that_holds_it() {
    let mut door = Door::new("mint");
    let record = "state/frontdoor/rc-selfhost/credential.json";
    door.write(
        record,
        &json!({ "accessToken": "minted", "refreshToken": "r", "organizationUuid": "o", "accountUuid": "a" }),
    );
    door.write(
        "state/identities/stored-id/identity.json",
        &json!({ "name": "work" }),
    );
    door.write(
        "state/identities/stored-id/.credentials.json",
        &json!({ "claudeAiOauth": { "accessToken": "minted" } }),
    );
    door.start(&[("AGENT_SHIM_FRONTDOOR_RC_SELF_HOST", "1")])
        .await;
    let kept = std::fs::read_to_string(door.root.join(record)).expect("the record");
    let kept: Value = serde_json::from_str(&kept).expect("JSON");
    assert_eq!(kept["identityId"], "stored-id", "{}", door.log());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_web_search_is_refused_while_who_lends_for_it_cannot_be_read() {
    let mut door = Door::new("lending");
    door.write(
        "state/identities/stored-id/identity.json",
        &json!({ "name": "work" }),
    );
    let target = door.start(&[]).await;
    write_front_door_session(
        &RealDoorFs,
        Path::new(&door.paths.frontdoor_sessions_dir),
        &FrontDoorSession {
            pid: std::process::id(),
            started_at: 1_700_000_000_000,
            token: "borrowing-token".to_owned(),
            supervisor_pid: door.child.as_ref().map(Child::id),
            session_id: Some("sess-2".to_owned()),
            identity: Some("stored-id".to_owned()),
            models: None,
            config_dir: None,
            claude_version: None,
        },
    )
    .expect("write the session");
    // A directory where the name of the active identity is kept fails the listing.
    std::fs::create_dir(&door.paths.active_identity_file).expect("mkdir");
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        agent_shim_door::route::AUTH_HEADER,
        HeaderValue::from_static("borrowing-token"),
    );
    let body = json!({ "model": "m", "tools": [{ "type": "web_search_20250305" }] }).to_string();
    headers.insert("content-length", HeaderValue::from(body.len()));
    let (status, _, _) = client()
        .send_bytes(&target, Method::POST, "/v1/messages", headers, body.into())
        .await
        .expect("an answer");
    assert_eq!(status.as_u16(), 500, "{}", door.log());
    assert!(
        door.log().contains("request POST /v1/messages failed: "),
        "{}",
        door.log()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_door_keeps_a_providers_model_list_as_soon_as_it_serves() {
    let answers: HttpServerHandler = Arc::new(|_, _, _| {
        Box::pin(async {
            let list = json!({ "data": [{ "id": "listed-model" }] });
            Response::builder()
                .header("content-type", "application/json")
                .body(full_body(list.to_string()))
                .expect("a response")
        })
    });
    let upstream = start_http_server(ListenSource::PreferredPort(None), None, answers)
        .await
        .expect("an upstream");
    let mut door = Door::new("catalogue");
    door.write(
        "state/providers/listed.json",
        &json!({
            "displayName": "Listed",
            "baseUrl": format!("http://127.0.0.1:{}", upstream.port()),
            "credential": { "sources": [{ "literal": "placeholder" }] },
            "catalogue": { "tier": "sonnet" },
        }),
    );
    door.start(&[]).await;
    let lists = Path::new(&door.paths.catalogue_dir);
    let kept = || {
        let found = Command::new("grep")
            .args(["-rl", "listed-model"])
            .arg(lists)
            .output();
        !found.expect("grep").stdout.is_empty()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !kept() {
        assert!(Instant::now() < deadline, "no list: {}", door.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn epoch_ms() -> f64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.expect("a clock after 1970").as_secs_f64() * 1000.0
}

/// A launch that waits for providers added while the door served wakes its refresh, and learns what each refresh came to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_wakes_the_refresh_of_providers_added_since_and_learns_that_it_failed() {
    let mut door = Door::new("refresh");
    door.write(
        "codex-home/auth.json",
        &json!({ "tokens": { "access_token": "fake-token", "account_id": "fake-account" } }),
    );
    let codex_home = door.root.join("codex-home").to_string_lossy().into_owned();
    let started = epoch_ms();
    // The path has no codex command, without which a Codex list cannot be asked for.
    door.start(&[("CODEX_HOME", &codex_home), ("PATH", "/usr/bin:/bin")])
        .await;
    door.write(
        "state/providers/plain.json",
        &json!({
            "displayName": "Plain",
            "baseUrl": "http://127.0.0.1:1",
            "credential": { "sources": [{ "env": "MISSING_CATALOGUE_TEST_TOKEN" }] },
            "catalogue": { "tier": "sonnet" },
        }),
    );
    door.write(
        "state/providers/codex.json",
        &json!({
            "kind": "codex",
            "displayName": "Codex",
            "credential": { "sources": [{ "env": "TOKEN" }] },
        }),
    );
    let pid = door.child.as_ref().expect("a door").id();
    let (paths, home) = (door.paths.clone(), door.root.join("home"));
    let warned = tokio::task::spawn_blocking(move || {
        wait_for_catalogues(&paths, pid, &std::collections::BTreeMap::new(), &home)
    })
    .await
    .expect("the wait");
    assert!(
        warned.is_some_and(|warning| warning.contains("plain") && warning.contains("codex")),
        "{}",
        door.log()
    );

    let record = read_front_door_codex_record(
        &RealDoorFs,
        Path::new(&door.paths.frontdoor_dir),
        pid,
        false,
    );
    let owner = CatalogueOwner {
        pid,
        generation: record.expect("read").expect("a generation").generation,
    };
    let status = |name| {
        let status = read_catalogue_status(Arc::new(RealDoorFs), &door.paths, &owner, name);
        status.expect("a status")
    };
    let plain = status("plain");
    assert_eq!(plain.status, CatalogueRunStatus::Failed);
    let recorded = plain.recorded_at.expect("a time");
    assert!((started..=epoch_ms()).contains(&recorded));
    assert!(read_catalogue_failure(Arc::new(RealDoorFs), &door.paths, &owner, "plain").is_some());
    let codex = status("codex");
    assert_eq!(codex.status, CatalogueRunStatus::Failed);
    assert_eq!(
        codex.fingerprint,
        Some(catalogue_credential_fingerprint(
            true,
            "fake-token",
            Some("fake-account")
        ))
    );
}
