//! Which of a lender's stored logins the door reads, over a stand-in for the Keychain.
#![allow(clippy::tests_outside_test_module)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::credentials::lending::read_lender_login;
use agent_shim_door::lending::DoorLenderLoginPort;
use agent_shim_door::state::RealDoorFs;
use agent_shim_host::keychain::{SecurityOutput, SecurityRunner, claude_code_keychain_service};

/// A Keychain giving one answer, and keeping every command it was asked and how long it was given.
struct Keychain {
    status: Option<i32>,
    stderr: &'static str,
    asked: Mutex<Vec<(Vec<String>, Duration)>>,
}

impl SecurityRunner for Keychain {
    fn run(&self, args: &[&str], _stdin: Option<&str>, timeout: Duration) -> SecurityOutput {
        let words = args.iter().map(|&arg| arg.to_owned()).collect();
        self.asked.lock().unwrap().push((words, timeout));
        SecurityOutput {
            status: self.status,
            stdout: String::new(),
            stderr: self.stderr.to_owned(),
        }
    }
}

#[test]
fn a_lenders_login_is_the_keychains_and_else_its_credentials_file() {
    let held = r#"password: "{"claudeAiOauth":{"accessToken":"kept","expiresAt":9}}""#;
    let identities = std::env::temp_dir().join(format!("lender-login-{}", std::process::id()));
    let directory = identities.join("work");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"filed"}}"#,
    )
    .unwrap();
    for (status, stderr, expected) in [
        (Some(0), held, "kept"),
        (Some(0), r#"password: "not json""#, "filed"),
        (Some(0), "no password line", "filed"),
        (Some(44), "", "filed"),
        (Some(36), "", "filed"),
        (None, "", "filed"),
    ] {
        let keychain = Arc::new(Keychain {
            status,
            stderr,
            asked: Mutex::default(),
        });
        let port = DoorLenderLoginPort::with_keychain(
            Arc::new(RealDoorFs),
            Arc::clone(&keychain) as Arc<dyn SecurityRunner + Send + Sync>,
            Arc::new(|| Some("someone".to_owned())),
        );
        let login = read_lender_login(&port, &identities.to_string_lossy(), "work");
        assert_eq!(login.unwrap().token, expected, "{status:?} {stderr}");
        let service = claude_code_keychain_service(&directory.to_string_lossy());
        let command = [
            "find-generic-password",
            "-s",
            &service,
            "-a",
            "someone",
            "-g",
        ];
        assert_eq!(
            *keychain.asked.lock().unwrap(),
            [(command.map(str::to_owned).to_vec(), Duration::from_secs(5))],
            "{status:?} {stderr}"
        );
    }

    // A system user that could not be told once is asked for again at the next read.
    let asked = AtomicUsize::new(0);
    let port = DoorLenderLoginPort::with_keychain(
        Arc::new(RealDoorFs),
        Arc::new(Keychain {
            status: Some(0),
            stderr: held,
            asked: Mutex::default(),
        }),
        Arc::new(move || (asked.fetch_add(1, Ordering::Relaxed) > 0).then(|| "someone".to_owned())),
    );
    for expected in ["filed", "kept"] {
        let login = read_lender_login(&port, &identities.to_string_lossy(), "work");
        assert_eq!(login.unwrap().token, expected);
    }
    std::fs::remove_dir_all(&identities).unwrap();
}
