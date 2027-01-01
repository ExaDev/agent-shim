//! A launch the front door plans for itself (a usage probe, a window opening, a job) shares the door's threads with every session, so planning one neither blocks them nor waits for a lock.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_shim::launcher::claude::{WithIdentityClaudeParams, with_identity_claude};
use agent_shim_core::paths::LayoutPaths;
use serde_json::{Value, json};

struct World {
    base: PathBuf,
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
}

impl World {
    /// The identity `work`, whose token `command` prints, and a `claude` on PATH.
    fn new(name: &str, command: &Value) -> Self {
        let base =
            std::env::temp_dir().join(format!("agent-shim-in-door-{name}-{}", std::process::id()));
        let paths = LayoutPaths::build(&base.join("state").to_string_lossy());
        for directory in ["home/.claude", "bin"] {
            std::fs::create_dir_all(base.join(directory)).unwrap();
        }
        let claude = base.join("bin/claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let identity = PathBuf::from(&paths.identities_dir).join("work/identity.json");
        std::fs::create_dir_all(identity.parent().unwrap()).unwrap();
        let credential = json!({ "target": "oauthToken", "sources": [{ "command": command }] });
        let stored = json!({ "name": "work", "credential": credential });
        std::fs::write(identity, stored.to_string()).unwrap();
        let path = std::env::var("PATH").unwrap();
        let env = BTreeMap::from([
            (
                "PATH".to_owned(),
                format!("{}:{path}", base.join("bin").display()),
            ),
            ("AGENT_SHIM_HOME".to_owned(), paths.root.clone()),
            // Inherited from a session the door may have been started from; the identity named outranks it.
            ("CLAUDE_CONFIG_DIR".to_owned(), "/inherited".to_owned()),
        ]);
        Self { base, paths, env }
    }

    async fn configuration_directory(&self) -> Result<String, String> {
        let home = self.base.join("home").to_string_lossy().into_owned();
        let params = WithIdentityClaudeParams {
            paths: &self.paths,
            cwd: &home,
            env: &self.env,
            home: &home,
            timeout: Duration::from_secs(60),
        };
        let flags = ["--no-track-usage", "--no-headroom"].map(str::to_owned);
        with_identity_claude(&params, "work", &flags, |run| async move {
            Ok(run.launch.env["CLAUDE_CONFIG_DIR"].clone())
        })
        .await
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_doors_other_work_goes_on_while_a_launch_is_planned() {
    let gate = std::env::temp_dir().join(format!("agent-shim-in-door-gate-{}", std::process::id()));
    let _ = std::fs::remove_file(&gate);
    // The credential's command ends only once the runtime's one thread has gone on with other work.
    let wait = format!(
        "until test -e '{}'; do sleep 0.01; done; printf token",
        gate.display()
    );
    let world = World::new("busy", &json!(["sh", "-c", wait]));
    let turns = Arc::new(AtomicUsize::new(0));
    let other = {
        let (turns, gate) = (Arc::clone(&turns), gate.clone());
        async move {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(1)).await;
                turns.fetch_add(1, Ordering::Relaxed);
            }
            std::fs::write(gate, "").unwrap();
        }
    };
    let (planned, ()) = tokio::join!(world.configuration_directory(), other);
    let directory = planned.unwrap();
    assert_eq!(directory, format!("{}/work", world.paths.identities_dir));
    assert_eq!(turns.load(Ordering::Relaxed), 5);
    std::fs::remove_file(gate).unwrap();
}

#[tokio::test]
async fn a_lock_another_operation_holds_is_not_waited_for() {
    let world = World::new("locked", &json!(["printf", "token"]));
    let holder = json!({ "identity": "identity-names", "pid": std::process::id(), "token": "held", "acquiredAtMs": 0 });
    for (file, why) in [
        (
            format!("{}/.identity-names.lock", world.paths.root),
            "Another agent-shim identity operation",
        ),
        (
            format!("{}/.work.lock", world.paths.identities_dir),
            "Another agent-shim resync is already running",
        ),
    ] {
        let mut record = holder.clone();
        record["acquiredAtMs"] = json!(4_102_444_800_000_u64);
        std::fs::write(&file, record.to_string()).unwrap();
        let refused = world.configuration_directory().await.unwrap_err();
        assert!(refused.contains(why), "{refused}");
        std::fs::remove_file(file).unwrap();
    }
}
