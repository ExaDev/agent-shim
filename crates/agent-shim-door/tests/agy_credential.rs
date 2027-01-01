//! The token the door takes from the Antigravity command's keychain item.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::credentials::{
    CredentialKeychainSpec, CredentialResolution, CredentialSource, CredentialTarget,
    ResolvedCredential,
};
use agent_shim_core::sha256::base64url;
use agent_shim_door::antigravity::{AgyCredentialResolver, AsyncCommandPort, CommandOutput};

const NOW_MS: f64 = 1_767_225_600_000.0;

/// Commands that answer in turn, noting what was run.
struct Answers {
    left: Mutex<VecDeque<(i32, String)>>,
    run: Mutex<Vec<String>>,
}

impl AsyncCommandPort for Answers {
    fn run_command<'a>(
        &'a self,
        argv: &'a [String],
        _timeout: Duration,
        _interactive: bool,
    ) -> Pin<Box<dyn Future<Output = CommandOutput> + Send + 'a>> {
        self.run.lock().unwrap().push(argv.join(" "));
        let (status, stdout) = self.left.lock().unwrap().pop_front().expect("an answer");
        Box::pin(async move {
            CommandOutput {
                status: Some(status),
                timed_out: false,
                stdout,
                stderr: String::new(),
            }
        })
    }
}

fn envelope(token: &str, expiry: &str) -> (i32, String) {
    let item = format!(r#"{{"token":{{"access_token":"{token}","expiry":"{expiry}"}}}}"#);
    let mut encoded = base64url(item.as_bytes())
        .replace('-', "+")
        .replace('_', "/");
    while !encoded.len().is_multiple_of(4) {
        encoded.push('=');
    }
    (0, format!("go-keyring-base64:{encoded}"))
}

fn credential(source: CredentialSource) -> CredentialResolution {
    CredentialResolution::Resolved(ResolvedCredential {
        target: CredentialTarget::Bearer,
        token: "as stored".to_owned(),
        source,
        warnings: Vec::new(),
        cached_at: None,
    })
}

fn keychain(service: &str) -> CredentialSource {
    CredentialSource::Keychain {
        keychain: CredentialKeychainSpec {
            service: service.to_owned(),
            account: Some("antigravity".to_owned()),
        },
        interactive: None,
        timeout_ms: None,
    }
}

/// What resolving `source` gives (its token, or why there is none) and the commands it ran.
async fn resolved(
    source: CredentialSource,
    answers: Vec<(i32, String)>,
) -> (Result<String, String>, Vec<String>) {
    let commands = Arc::new(Answers {
        left: Mutex::new(answers.into()),
        run: Mutex::default(),
    });
    let resolver = AgyCredentialResolver::new(
        Arc::clone(&commands) as Arc<dyn AsyncCommandPort>,
        Arc::new(|| NOW_MS),
    );
    let token = match resolver.resolve(credential(source)).await {
        CredentialResolution::Resolved(credential) => Ok(credential.token),
        CredentialResolution::Unavailable { message, .. } => Err(message),
    };
    let run = commands.run.lock().unwrap().clone();
    (token, run)
}

#[tokio::test]
async fn a_token_that_lasts_is_read_without_starting_the_command() {
    let (token, run) = resolved(
        keychain("gemini"),
        vec![envelope("fresh", "2026-01-01T00:02:00Z")],
    )
    .await;
    assert_eq!(token.as_deref(), Ok("fresh"));
    assert_eq!(run.len(), 1);
}

#[tokio::test]
async fn a_refresh_that_fails_gives_no_token_and_shows_nothing_the_command_printed() {
    let old = || envelope("old", "2025-12-31T23:59:59Z");
    for answers in [
        vec![old(), (1, "synthetic-secret".to_owned())],
        vec![old(), (0, String::new()), old()],
        vec![
            old(),
            (0, String::new()),
            (1, "synthetic-secret".to_owned()),
        ],
    ] {
        let (token, run) = resolved(keychain("gemini"), answers).await;
        assert!(!token.unwrap_err().contains("synthetic-secret"));
        assert_eq!(run[1], "agy models");
    }
}

#[tokio::test]
async fn any_other_credential_is_left_as_it_was() {
    let (token, run) = resolved(keychain("another"), Vec::new()).await;
    assert_eq!(token.as_deref(), Ok("as stored"));
    assert!(run.is_empty());
}
