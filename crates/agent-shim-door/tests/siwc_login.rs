//! The Sign in with `ChatGPT` commands' flow, over a scripted issuer: no call leaves this process. The ID tokens are signed by a synthetic key made for these tests (`fixtures/siwc-id-tokens.json`), whose claims name the client ids and nonces the scripted randomness below produces.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::doctor::checks::{SiwcFile, SiwcGrant};
#[cfg(unix)]
use agent_shim_door::codex::RealCodexAuthFs;
use agent_shim_door::codex::{
    CallbackListener, CodexAuthFs, CodexAuthStore, FetchError, LoopbackCallbackListener,
    SIWC_JWKS_URL, SIWC_PLAN_SCOPE, SIWC_REVOKE_URL, SIWC_TOKEN_URL, SiwcError, SiwcLoginPorts,
    SiwcPorts, SiwcStore, UpstreamFetch, UpstreamRequest, UpstreamResponse, parse_callback,
    run_siwc_login, run_siwc_logout, verify_id_token,
};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const ISSUED_CLIENT: &str = "fake-issued-client";
const SIGN_IN_FILE: &str = "/layout/chatgpt-sign-in.json";
const NOW_MS: f64 = 1_790_000_000_000.0;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/siwc-id-tokens.json")).expect("the fixtures parse")
}

fn token(name: &str) -> String {
    fixtures()["tokens"][name]
        .as_str()
        .expect("a fixture token of this name")
        .to_owned()
}

#[derive(Default)]
struct MemFs {
    files: Mutex<BTreeMap<PathBuf, String>>,
    writes: Mutex<Vec<String>>,
}

impl CodexAuthFs for MemFs {
    fn read(&self, file_path: &Path) -> Result<Option<String>, String> {
        Ok(self.files.lock().unwrap().get(file_path).cloned())
    }

    fn write_private(&self, file_path: &Path, contents: &str) -> Result<(), String> {
        self.writes.lock().unwrap().push(contents.to_owned());
        self.files
            .lock()
            .unwrap()
            .insert(file_path.to_path_buf(), contents.to_owned());
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), String> {
        let mut files = self.files.lock().unwrap();
        let contents = files.remove(from).ok_or("no temporary file")?;
        files.insert(to.to_path_buf(), contents);
        Ok(())
    }
}

type Respond = dyn Fn(&str, &str) -> Result<(u16, String), ()> + Send + Sync;

struct Issuer {
    respond: Box<Respond>,
    calls: Mutex<Vec<(String, String)>>,
}

impl UpstreamFetch for Issuer {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        init: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>> {
        let body = init.body.unwrap_or_default();
        self.calls
            .lock()
            .unwrap()
            .push((url.to_owned(), body.clone()));
        let answer = (self.respond)(url, &body);
        Box::pin(async move {
            answer
                .map(|(status, text)| {
                    UpstreamResponse::from_bytes(status, BTreeMap::new(), Bytes::from(text))
                })
                .map_err(|()| FetchError::Failed("offline".to_owned()))
        })
    }
}

/// The token answer a grant of `id_token` comes in, with `without` left out.
fn grant_answer(id_token: &str, scope: &str, without: &str) -> String {
    let mut answer = json!({
        "access_token": "fake-access",
        "refresh_token": "fake-refresh",
        "id_token": id_token,
        "expires_in": 3600,
        "scope": scope,
    });
    answer.as_object_mut().unwrap().remove(without);
    answer.to_string()
}

fn issuer(
    respond: impl Fn(&str, &str) -> Result<(u16, String), ()> + Send + Sync + 'static,
) -> Arc<Issuer> {
    Arc::new(Issuer {
        respond: Box::new(respond),
        calls: Mutex::default(),
    })
}

/// The key set, and the answer `token_answer` gives the nth token call.
fn signing_issuer(
    token_answer: impl Fn(usize) -> (u16, String) + Send + Sync + 'static,
) -> Arc<Issuer> {
    let calls = Mutex::new(0usize);
    issuer(move |url, _| match url {
        SIWC_JWKS_URL => Ok((200, json!({ "keys": [fixtures()["jwk"]] }).to_string())),
        SIWC_TOKEN_URL => {
            let mut at = calls.lock().unwrap();
            let answer = token_answer(*at);
            *at += 1;
            Ok(answer)
        }
        _ => Ok((404, String::new())),
    })
}

fn siwc_ports(fetch: Arc<Issuer>) -> Arc<SiwcPorts> {
    // Each draw is filled with its own number, so the state and nonce of each attempt are known: the fixtures carry them.
    let draws = AtomicU8::new(0);
    Arc::new(SiwcPorts {
        fetch,
        random_bytes: Arc::new(move |len| Ok(vec![draws.fetch_add(1, Ordering::SeqCst) + 1; len])),
        now_ms: Arc::new(|| NOW_MS),
    })
}

struct Scripted(String);

impl CallbackListener for Scripted {
    fn wait_for_callback<'a>(
        &'a self,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<String, SiwcError>> + Send + 'a>> {
        Box::pin(async move { Ok(self.0.clone()) })
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

struct Login {
    ports: SiwcLoginPorts,
    fs: Arc<MemFs>,
    store: Arc<SiwcStore>,
    printed: Arc<Mutex<Vec<String>>>,
    opened: Arc<Mutex<Vec<String>>>,
}

/// A sign-in whose redirect carries the state it was asked for, followed by `query`.
fn login(fetch: Arc<Issuer>, query: &'static str) -> Login {
    let fs = Arc::new(MemFs::default());
    let siwc = siwc_ports(fetch);
    let store = Arc::new(SiwcStore::new(
        PathBuf::from(SIGN_IN_FILE),
        Arc::clone(&fs) as Arc<dyn CodexAuthFs>,
        Arc::clone(&siwc),
        "t",
    ));
    let printed = Arc::new(Mutex::new(Vec::new()));
    let opened = Arc::new(Mutex::new(Vec::new()));
    let lines = Arc::clone(&printed);
    let urls = Arc::clone(&opened);
    let ports = SiwcLoginPorts {
        store: Arc::clone(&store),
        siwc,
        listen: Arc::new(move |_, state| {
            let url = format!("/auth/callback?state={state}&{query}");
            Box::pin(async move { Ok(Box::new(Scripted(url)) as Box<dyn CallbackListener>) })
        }),
        open_browser: Arc::new(move |url| {
            urls.lock().unwrap().push(url.to_owned());
            Ok(())
        }),
        print: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
    };
    Login {
        ports,
        fs,
        store,
        printed,
        opened,
    }
}

const GRANTED: &str = "code=c&client_id=fake-issued-client&scope=openid+chatgpt.tokens.use.direct";

fn planned(id_token: &str) -> String {
    grant_answer(id_token, "openid chatgpt.tokens.use.direct", "")
}

#[tokio::test]
async fn a_first_sign_in_records_the_issued_client_before_the_exchange_and_stores_a_verified_grant()
{
    let run = login(signing_issuer(|_| (200, planned(&token("first")))), GRANTED);
    let result = run_siwc_login(&run.ports, true).await.expect("signs in");
    assert_eq!(result.sub, "fake-subject");
    assert_eq!(result.email.as_deref(), Some("person@example.com"));
    assert!(run.opened.lock().unwrap()[0].contains("client_id=dynamic_agent_client"));
    assert_eq!(
        run.fs.writes.lock().unwrap()[0],
        "{\n  \"registeredClientId\": \"fake-issued-client\"\n}\n"
    );
    let stored = run.fs.writes.lock().unwrap()[1].clone();
    assert_eq!(
        stored,
        format!(
            "{{\n  \"registeredClientId\": \"fake-issued-client\",\n  \"grant\": {{\n    \"clientId\": \"fake-issued-client\",\n    \"sub\": \"fake-subject\",\n    \"email\": \"person@example.com\",\n    \"idToken\": \"{}\",\n    \"accessToken\": \"fake-access\",\n    \"refreshToken\": \"fake-refresh\",\n    \"scopes\": [\n      \"openid\",\n      \"chatgpt.tokens.use.direct\"\n    ],\n    \"expiresAt\": 1790003600000\n  }}\n}}\n",
            token("first")
        )
    );
}

#[tokio::test]
async fn an_address_is_printed_and_no_browser_opened_when_asked() {
    let run = login(signing_issuer(|_| (200, planned(&token("first")))), GRANTED);
    run_siwc_login(&run.ports, false).await.expect("signs in");
    assert!(run.opened.lock().unwrap().is_empty());
    assert!(
        run.printed.lock().unwrap()[0]
            .starts_with("Sign in at: https://auth.openai.com/api/accounts/authorize?")
    );
}

#[tokio::test]
async fn a_returning_sign_in_names_the_issued_client_and_hints_the_account() {
    let run = login(
        signing_issuer(|_| (200, planned(&token("old_client")))),
        "code=c&scope=openid+chatgpt.tokens.use.direct",
    );
    run.store
        .write(&SiwcFile {
            registered_client_id: Some("fake-old-client".to_owned()),
            grant: Some(SiwcGrant {
                client_id: "fake-old-client".to_owned(),
                sub: "fake-subject".to_owned(),
                email: Some("person@example.com".to_owned()),
                id_token: "fake-old-id".to_owned(),
                access_token: "a".to_owned(),
                refresh_token: "r".to_owned(),
                scopes: vec![SIWC_PLAN_SCOPE.to_owned()],
                expires_at: 0.0,
            }),
        })
        .unwrap();
    run_siwc_login(&run.ports, true).await.expect("signs in");
    let url = run.opened.lock().unwrap()[0].clone();
    assert!(url.contains(
        "client_id=fake-old-client&id_token_hint=fake-old-id&login_hint=person%40example.com"
    ));
    assert!(!url.contains("agent_name_hint"));
}

#[tokio::test]
async fn a_first_code_refused_as_invalid_grant_is_authorised_again_with_the_issued_client_once() {
    let refused = || (400, r#"{"error": "invalid_grant"}"#.to_owned());
    let run = login(
        signing_issuer(move |at| {
            if at == 0 {
                refused()
            } else {
                (200, planned(&token("second")))
            }
        }),
        GRANTED,
    );
    run_siwc_login(&run.ports, true).await.expect("signs in");
    let opened = run.opened.lock().unwrap().clone();
    assert_eq!(opened.len(), 2);
    assert!(opened[1].contains("client_id=fake-issued-client"));
    assert!(!opened[1].contains("agent_name_hint"));
    assert!(
        run.printed
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("authorising again"))
    );

    let run = login(signing_issuer(move |_| refused()), GRANTED);
    let error = run_siwc_login(&run.ports, true)
        .await
        .expect_err("refused twice");
    assert!(matches!(error, SiwcError::InvalidGrant(_)));
    assert_eq!(run.opened.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_grant_that_cannot_be_used_is_refused_and_not_stored() {
    let id = token("first");
    let kept = "the token endpoint did not return a refresh token and an ID token, so the sign-in cannot be kept";
    let shapeless =
        "the authorisation code exchange answered without an access token and a lifetime";
    for (answer, query, expected) in [
        (
            grant_answer(&id, "openid", ""),
            "code=c&client_id=fake-issued-client&scope=openid",
            "the sign-in was not granted permission to use your ChatGPT plan: run the login again and allow it",
        ),
        (
            grant_answer(&id, SIWC_PLAN_SCOPE, "refresh_token"),
            GRANTED,
            kept,
        ),
        (
            grant_answer(&id, SIWC_PLAN_SCOPE, "id_token"),
            GRANTED,
            kept,
        ),
        (
            grant_answer(&id, SIWC_PLAN_SCOPE, "access_token"),
            GRANTED,
            shapeless,
        ),
        (
            grant_answer(&id, SIWC_PLAN_SCOPE, "expires_in"),
            GRANTED,
            shapeless,
        ),
        (
            r#"{"access_token":"a","expires_in":3600,"refresh_token":""}"#.to_owned(),
            GRANTED,
            shapeless,
        ),
        (
            r#"{"access_token":"a","expires_in":3600,"id_token":null}"#.to_owned(),
            GRANTED,
            shapeless,
        ),
        (
            r#"{"access_token":"a","expires_in":3600,"scope":["openid"]}"#.to_owned(),
            GRANTED,
            shapeless,
        ),
    ] {
        let run = login(signing_issuer(move |_| (200, answer.clone())), query);
        let error = run_siwc_login(&run.ports, true).await.expect_err(expected);
        assert_eq!(error.message(), expected);
        assert!(run.store.read().unwrap().unwrap().grant.is_none());
    }
}

#[tokio::test]
async fn a_forged_or_refused_callback_reaches_no_token_call() {
    for (query, expected) in [
        (
            "error=access_denied&error_description=no+thanks",
            "the sign-in was refused: access_denied (no thanks)",
        ),
        (
            "code=",
            "the sign-in callback carried no authorization code",
        ),
        (
            "code=c",
            "the sign-in callback carried no client id and none was stored from an earlier sign-in",
        ),
    ] {
        let fetch = signing_issuer(|_| (200, String::new()));
        let run = login(Arc::clone(&fetch), query);
        let error = run_siwc_login(&run.ports, true).await.expect_err(expected);
        assert_eq!(error.message(), expected);
        assert!(fetch.calls.lock().unwrap().is_empty());
    }
    assert_eq!(
        parse_callback("/auth/callback?state=other&code=c", "expected")
            .expect_err("a mismatch")
            .message(),
        "the sign-in callback's state did not match the request, so it was discarded"
    );
}

#[tokio::test]
async fn a_refused_exchange_reports_the_status_and_a_call_that_gets_no_answer_fails_as_fetch_does()
{
    let run = login(
        signing_issuer(|_| (500, "upstream broke".to_owned())),
        GRANTED,
    );
    let error = run_siwc_login(&run.ports, true).await.expect_err("refused");
    assert_eq!(
        error,
        SiwcError::Other(
            "the authorisation code exchange failed with HTTP 500: upstream broke".to_owned()
        )
    );
    let run = login(issuer(|_, _| Err(())), GRANTED);
    let error = run_siwc_login(&run.ports, true).await.expect_err("offline");
    assert_eq!(error.message(), "fetch failed");
}

#[tokio::test]
async fn an_id_token_is_refused_for_its_signature_algorithm_shape_or_claims() {
    let ports = siwc_ports(signing_issuer(|_| (200, String::new())));
    let nonce = token_nonce();
    let verify = |name: &'static str| {
        let ports = Arc::clone(&ports);
        let nonce = nonce.clone();
        async move {
            verify_id_token(&ports, &token(name), ISSUED_CLIENT, Some(&nonce))
                .await
                .map(|identity| identity.sub)
                .map_err(|error| error.message().to_owned())
        }
    };
    for name in ["first", "listed_audience"] {
        assert_eq!(verify(name).await, Ok("fake-subject".to_owned()), "{name}");
    }
    for (name, expected) in [
        ("other_key", "the ID token's signature did not verify"),
        (
            "unsigned",
            "the ID token is signed with none, and only RS256 is accepted",
        ),
        (
            "wrong_issuer",
            "the ID token was issued by https://example.com, not https://auth.openai.com",
        ),
        (
            "wrong_audience",
            "the ID token was issued for a different client",
        ),
        ("expired", "the ID token has already expired"),
        (
            "wrong_nonce",
            "the ID token's nonce did not match the request",
        ),
        ("numeric_email", "the ID token's email is not text"),
        ("wrong_issuer_and_no_subject", "the ID token is missing sub"),
    ] {
        assert_eq!(verify(name).await, Err(expected.to_owned()), "{name}");
    }
    let malformed = verify_id_token(&ports, "a.b", ISSUED_CLIENT, None).await;
    assert_eq!(
        malformed.expect_err("two parts").message(),
        "the ID token is not a three-part JWT"
    );
}

/// The nonce of the first attempt: 32 bytes of the third draw.
fn token_nonce() -> String {
    "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM".to_owned()
}

#[tokio::test]
async fn signing_out_revokes_the_refresh_token_and_keeps_the_registered_client() {
    let signed_in = SiwcFile {
        registered_client_id: Some(ISSUED_CLIENT.to_owned()),
        grant: Some(SiwcGrant {
            client_id: ISSUED_CLIENT.to_owned(),
            sub: "s".to_owned(),
            email: None,
            id_token: "i".to_owned(),
            access_token: "a".to_owned(),
            refresh_token: "fake-refresh".to_owned(),
            scopes: vec![SIWC_PLAN_SCOPE.to_owned()],
            expires_at: 0.0,
        }),
    };
    for (answer, revoked) in [
        (Ok((200, String::new())), true),
        (Ok((400, String::new())), false),
        (Err(()), false),
    ] {
        let fetch = issuer(move |_, _| answer.clone());
        let siwc = siwc_ports(Arc::clone(&fetch));
        let store = SiwcStore::new(
            PathBuf::from(SIGN_IN_FILE),
            Arc::new(MemFs::default()),
            Arc::clone(&siwc),
            "t",
        );
        store.write(&signed_in).unwrap();
        let result = run_siwc_logout(&store, &siwc).await.unwrap();
        assert_eq!((result.had_grant, result.revoked), (true, revoked));
        let calls = fetch.calls.lock().unwrap().clone();
        assert_eq!(calls[0].0, SIWC_REVOKE_URL);
        assert_eq!(
            calls[0].1,
            "token=fake-refresh&token_type_hint=refresh_token&client_id=fake-issued-client"
        );
        let left = store.read().unwrap().unwrap();
        assert_eq!(left.registered_client_id.as_deref(), Some(ISSUED_CLIENT));
        assert!(left.grant.is_none());

        let again = run_siwc_logout(&store, &siwc).await.unwrap();
        assert!(!again.had_grant);
        assert_eq!(fetch.calls.lock().unwrap().len(), 1);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port()
}

async fn request(port: u16, line: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connects");
    stream
        .write_all(
            format!("{line} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .expect("writes");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.expect("reads");
    answer
}

#[tokio::test]
async fn only_the_callback_of_this_sign_in_ends_the_wait() {
    let port = free_port();
    let listener = LoopbackCallbackListener::bind(port, "the-state".to_owned())
        .await
        .expect("listens");
    for line in [
        "GET /auth/callback?code=old&state=stale",
        "GET /favicon.ico",
        "GET /other?code=c&state=the-state",
        "POST /auth/callback?code=c&state=the-state",
        "GET /auth/callback?code=c&state=the-state&state=the-state",
    ] {
        let answer = request(port, line).await;
        assert!(answer.starts_with("HTTP/1.1 404"), "{line}: {answer}");
        assert!(answer.ends_with("Not found"), "{line}: {answer}");
    }
    let answer = request(port, "GET /auth/callback?code=c&state=the-state").await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(
        answer.contains("content-type: text/html; charset=utf-8"),
        "{answer}"
    );
    assert!(
        answer.ends_with("<p>You can close this tab and return to the terminal.</p>"),
        "{answer}"
    );
    let url = listener
        .wait_for_callback(Duration::from_secs(10))
        .await
        .expect("delivered");
    assert_eq!(url, "/auth/callback?code=c&state=the-state");
    listener.close().await;
}

#[tokio::test]
async fn a_taken_callback_port_is_refused_and_no_other_is_used() {
    let port = free_port();
    let first = LoopbackCallbackListener::bind(port, "s".to_owned())
        .await
        .expect("listens");
    let error = LoopbackCallbackListener::bind(port, "s".to_owned())
        .await
        .expect_err("the port is taken");
    assert_eq!(
        error.message(),
        format!(
            "port {port} is in use (another sign-in, such as `codex login`, may be running): finish or stop it and try again"
        )
    );
    let expired = first.wait_for_callback(Duration::from_millis(1)).await;
    assert_eq!(
        expired.expect_err("nobody calls").message(),
        "timed out waiting for the browser sign-in to finish"
    );
    first.close().await;
    // A second authorisation listens on the same port straight after the first.
    LoopbackCallbackListener::bind(port, "s".to_owned())
        .await
        .expect("listens again")
        .close()
        .await;
}

#[cfg(unix)]
#[test]
fn the_sign_in_file_is_owner_only_and_its_directory_is_left_as_it_is() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("agent-shim-siwc-fs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let temp = dir.join("file.tmp");
    std::fs::write(&temp, "left by a crash").unwrap();
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o644)).unwrap();
    let file = dir.join("file");
    RealCodexAuthFs.write_private(&temp, "x\n").unwrap();
    RealCodexAuthFs.rename(&temp, &file).unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(&dir), 0o755);
    assert_eq!(RealCodexAuthFs.read(&file), Ok(Some("x\n".to_owned())));
    assert_eq!(RealCodexAuthFs.read(&temp), Ok(None));
    assert_eq!(
        RealCodexAuthFs.read(&dir),
        Err("EISDIR: illegal operation on a directory, read".to_owned())
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

const SIGN_IN: &str = "/state/chatgpt-sign-in.json";

/// A stored sign-in whose access token is `access` and lasts until `expires_at`.
fn signed_in(access: &str, expires_at: f64) -> SiwcFile {
    SiwcFile {
        registered_client_id: Some("registered".to_owned()),
        grant: Some(SiwcGrant {
            client_id: "registered".to_owned(),
            sub: "subject".to_owned(),
            email: None,
            id_token: "id".to_owned(),
            access_token: access.to_owned(),
            refresh_token: "fake-refresh-old".to_owned(),
            scopes: vec![SIWC_PLAN_SCOPE.to_owned()],
            expires_at,
        }),
    }
}

/// A store over `fs` whose refresh is answered by `answer`.
fn stored(
    fs: &Arc<MemFs>,
    answer: impl Fn() -> (u16, String) + Send + Sync + 'static,
) -> (SiwcStore, Arc<Issuer>) {
    let fetch = issuer(move |_, _| Ok(answer()));
    let files = Arc::clone(fs) as Arc<dyn CodexAuthFs>;
    let store = SiwcStore::new(SIGN_IN.into(), files, siwc_ports(Arc::clone(&fetch)), "s1");
    (store, fetch)
}

fn refreshed() -> (u16, String) {
    (200, grant_answer("id-new", SIWC_PLAN_SCOPE, ""))
}

#[tokio::test]
async fn a_login_is_refreshed_once_for_everyone_and_only_when_it_runs_out() {
    let fs = Arc::new(MemFs::default());
    let (store, fetch) = stored(&fs, refreshed);
    store
        .write(&signed_in("fake-access-old", NOW_MS + 3_600_000.0))
        .unwrap();
    let fresh = store.current().await.unwrap();
    assert_eq!(
        (fresh.access_token.as_str(), fresh.account_id),
        ("fake-access-old", None)
    );
    assert!(fetch.calls.lock().unwrap().is_empty());

    store.write(&signed_in("fake-access-old", NOW_MS)).unwrap();
    let (one, two) = tokio::join!(store.current(), store.current());
    assert_eq!(one.unwrap().access_token, "fake-access");
    assert_eq!(two.unwrap().access_token, "fake-access");
    assert_eq!(fetch.calls.lock().unwrap().len(), 1);
    let kept = store.read().unwrap().unwrap();
    assert_eq!(kept.registered_client_id.as_deref(), Some("registered"));
    assert_eq!(kept.grant.unwrap().refresh_token, "fake-refresh");

    // A token another process has already replaced is not refreshed again.
    let replaced = store.refresh("fake-access-old").await.unwrap();
    assert_eq!(replaced.access_token, "fake-access");
    assert_eq!(fetch.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_sign_in_or_out_during_a_refresh_outlives_it() {
    let other = signed_in("fake-access-other", NOW_MS + 3_600_000.0);
    let signed_out = SiwcFile {
        grant: None,
        ..signed_in("", 0.0)
    };
    for (meanwhile, expected) in [(other, Some("fake-access-other")), (signed_out, None)] {
        let fs = Arc::new(MemFs::default());
        let (store, _) = stored(&fs, refreshed);
        store.write(&meanwhile).unwrap();
        let written = fs.files.lock().unwrap()[Path::new(SIGN_IN)].clone();
        let (during, text) = (Arc::clone(&fs), written.clone());
        let (store, _) = stored(&fs, move || {
            during
                .files
                .lock()
                .unwrap()
                .insert(SIGN_IN.into(), text.clone());
            refreshed()
        });
        store.write(&signed_in("fake-access-old", NOW_MS)).unwrap();
        let answer = store.refresh("fake-access-old").await;
        match expected {
            Some(token) => assert_eq!(answer.unwrap().access_token, token),
            None => assert!(
                answer
                    .unwrap_err()
                    .0
                    .contains("no Sign in with ChatGPT login")
            ),
        }
        assert_eq!(fs.files.lock().unwrap()[Path::new(SIGN_IN)], written);
    }
}

#[tokio::test]
async fn a_login_that_cannot_be_used_says_to_sign_in_and_shows_no_token() {
    let fs = Arc::new(MemFs::default());
    let (store, _) = stored(&fs, || (400, r#"{"error":"invalid_grant"}"#.to_owned()));
    let absent = store.current().await.unwrap_err().0;
    store
        .write(&SiwcFile {
            grant: None,
            ..signed_in("", 0.0)
        })
        .unwrap();
    let registered_only = store.current().await.unwrap_err().0;
    store.write(&signed_in("fake-access-old", NOW_MS)).unwrap();
    let refused = store.current().await.unwrap_err().0;
    let mut unplanned = signed_in("fake-access-old", NOW_MS);
    unplanned.grant.as_mut().unwrap().scopes.clear();
    store.write(&unplanned).unwrap();
    let not_allowed = store.current().await.unwrap_err().0;
    for message in [absent, registered_only, refused, not_allowed] {
        assert!(message.contains("agent-shim codex login"), "{message}");
        assert!(!message.contains("fake-"), "{message}");
    }
}
