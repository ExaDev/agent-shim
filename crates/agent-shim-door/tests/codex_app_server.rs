//! Reading a Codex account from a real process that speaks the app-server's line protocol.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use agent_shim_door::codex::{
    CodexAccount, CodexAppServerError, CodexAppServerReadOptions, RealCodexAppServerPort,
    read_codex_account, read_codex_rate_limits,
};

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
