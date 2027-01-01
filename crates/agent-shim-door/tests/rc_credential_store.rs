//! What the door keeps of a Remote Control session for the door that follows it: the person's login and how far the event stream was read.
#![cfg(unix)]
#![allow(clippy::tests_outside_test_module)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use agent_shim_door::rc_sessions::{FsRcCredentialStore, RcCredentialStore};
use agent_shim_door::rc_writes::RcObservedCredential;
use agent_shim_door::state::RealDoorFs;

const SESSION: &str = "cse_00000000-0000-4000-8000-000000000001";

/// A store over a directory of its own, removed when dropped.
struct Kept {
    dir: PathBuf,
    store: FsRcCredentialStore,
}

impl Kept {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rc-kept-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir");
        let dir = root.join("credentials");
        let store = FsRcCredentialStore::new(Arc::new(RealDoorFs), dir.clone());
        Self { dir, store }
    }

    fn holds(&self, contents: &str) {
        std::fs::write(self.dir.join(format!("{SESSION}.json")), contents).expect("write");
    }

    fn files(&self) -> Vec<String> {
        (std::fs::read_dir(&self.dir).expect("list"))
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.dir.parent().expect("a parent"));
    }
}

fn login(authorization: &str) -> RcObservedCredential {
    RcObservedCredential {
        authorization: Some(authorization.to_owned()),
        anthropic_version: Some("2023-06-01".to_owned()),
        anthropic_client_platform: None,
    }
}

#[test]
fn a_login_is_kept_in_a_file_of_its_owner_alone_until_replaced_or_forgotten() {
    let kept = Kept::new("login");
    assert_eq!(kept.store.read(SESSION), None);

    kept.store.write(SESSION, &login("Bearer first"));
    kept.store.write(SESSION, &login("Bearer second"));
    assert_eq!(kept.store.read(SESSION), Some(login("Bearer second")));
    assert_eq!(kept.files(), [format!("{SESSION}.json")]);
    let file = std::fs::metadata(kept.dir.join(format!("{SESSION}.json"))).expect("stat");
    assert_eq!(file.permissions().mode() & 0o777, 0o600);
    let dir = std::fs::metadata(&kept.dir).expect("stat");
    assert_eq!(dir.permissions().mode() & 0o777, 0o700);

    kept.store.remove(SESSION);
    assert_eq!(kept.store.read(SESSION), None);
    kept.store.remove(SESSION);
}

#[test]
fn the_login_and_the_place_in_the_stream_are_written_apart_and_kept_together() {
    let kept = Kept::new("halves");
    kept.store.write_cursor(SESSION, 7);
    assert_eq!(kept.store.read(SESSION), None);
    kept.store.write(SESSION, &login("Bearer one"));
    assert_eq!(kept.store.read_cursor(SESSION), Some(7));
    kept.store.write_cursor(SESSION, 12);
    assert_eq!(kept.store.read(SESSION), Some(login("Bearer one")));
    assert_eq!(kept.store.read_cursor(SESSION), Some(12));

    for unusable in ["-1", "1.5", "\"12\"", "null"] {
        kept.holds(&format!(
            r#"{{ "authorization": "Bearer one", "highestSequenceNum": {unusable} }}"#
        ));
        assert_eq!(kept.store.read_cursor(SESSION), None, "{unusable}");
        let read = kept.store.read(SESSION).expect("the login beside it");
        assert_eq!(read.authorization.as_deref(), Some("Bearer one"));
    }
}

#[test]
fn a_file_that_holds_no_login_says_nothing() {
    let kept = Kept::new("unusable");
    for contents in [
        "{",
        "[]",
        "null",
        "{}",
        r#"{ "authorization": "" }"#,
        r#"{ "authorization": 7 }"#,
    ] {
        kept.holds(contents);
        assert_eq!(kept.store.read(SESSION), None, "{contents}");
    }
}

#[test]
fn a_session_id_that_could_name_another_file_is_kept_nowhere() {
    let kept = Kept::new("escape");
    let outside = kept.dir.parent().expect("a parent").join("outside.json");
    std::fs::write(&outside, r#"{ "authorization": "Bearer outside" }"#).expect("write");
    for id in ["../outside", "a/b", "", ".", "cse_1\0"] {
        kept.store.write(id, &login("Bearer one"));
        kept.store.write_cursor(id, 3);
        kept.store.remove(id);
        assert_eq!(kept.store.read(id), None, "{id:?}");
        assert_eq!(kept.store.read_cursor(id), None, "{id:?}");
    }
    assert!(outside.exists());
    assert!(kept.files().is_empty());
}
