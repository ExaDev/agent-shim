//! What the door learns of a Remote Control session from the registry Claude Code keeps, over real files it does not own.
#![cfg(unix)]

use std::collections::HashSet;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_door::rc_sessions::{
    RC_REGISTRY_ENTRY_MAX_BYTES, RcRegistryIdentity, RcSessionRegistryReader,
    RealRcSessionRegistryFs, with_identity_names, with_registered_session_facts,
};
use serde_json::{Value, json};

struct Home {
    root: PathBuf,
    identities: Arc<Mutex<Vec<RcRegistryIdentity>>>,
    alive: Arc<Mutex<HashSet<u32>>>,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Home {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-rc-registry-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self {
            root,
            identities: Arc::default(),
            alive: Arc::new(Mutex::new((1..100).collect())),
        }
    }

    /// Adds an identity with a registry of its own and returns where its entries go.
    fn identity(&self, name: &str) -> PathBuf {
        let config_dir = self.root.join(name);
        let sessions = config_dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        self.names(name, config_dir);
        sessions
    }

    fn names(&self, name: &str, config_dir: PathBuf) {
        let name = name.to_owned();
        let identity = RcRegistryIdentity { name, config_dir };
        self.identities.lock().unwrap().push(identity);
    }

    /// What the registry says of `cse_<id>`, as the facts it adds to a status that has none.
    fn facts(&self, id: &str) -> Value {
        let (identities, alive) = (Arc::clone(&self.identities), Arc::clone(&self.alive));
        let reader = RcSessionRegistryReader::new(
            Arc::new(RealRcSessionRegistryFs),
            Arc::new(move || identities.lock().unwrap().clone()),
            Arc::new(move |pid| alive.lock().unwrap().contains(&pid)),
        );
        let status = json!({ "id": format!("cse_{id}") });
        with_registered_session_facts(vec![status], &reader.read()).remove(0)
    }
}

fn entry(pid: u32, id: &str) -> Value {
    json!({"sessionId": "local", "pid": pid, "bridgeSessionId": format!("session_{id}")})
}

fn with(mut entry: Value, more: &Value) -> Value {
    let fields = entry.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    entry
}

fn put(dir: &Path, name: &str, entry: &Value) {
    std::fs::write(dir.join(name), entry.to_string()).unwrap();
}

#[test]
fn a_session_is_found_by_either_form_of_its_id_in_whichever_identity_holds_it() {
    let home = Home::new();
    let (work, personal) = (home.identity("work"), home.identity("personal"));
    let named = json!({"name": "fix the build", "cwd": "/src"});
    put(&work, "1.json", &with(entry(1, "a"), &named));
    let unconverted = json!({"bridgeSessionId": "cse_b", "name": ""});
    put(&personal, "2.json", &with(entry(2, "b"), &unconverted));
    assert_eq!(
        home.facts("a"),
        json!({"id": "cse_a", "pid": 1, "cwd": "/src", "name": "fix the build", "identity": "work"})
    );
    assert_eq!(
        home.facts("b"),
        json!({"id": "cse_b", "pid": 2, "identity": "personal"})
    );
    assert_eq!(home.facts("none"), json!({"id": "cse_none"}));

    let later = home.identity("later");
    put(&later, "3.json", &entry(3, "c"));
    assert_eq!(home.facts("c")["identity"], "later");
}

#[test]
fn a_registry_identities_share_says_nothing_of_whose_a_session_is() {
    let home = Home::new();
    let work = home.identity("work");
    put(&work, "1.json", &entry(1, "a"));
    let personal = home.root.join("personal");
    std::fs::create_dir(&personal).unwrap();
    symlink(&work, personal.join("sessions")).unwrap();
    home.names("personal", personal);
    assert_eq!(home.facts("a"), json!({"id": "cse_a", "pid": 1}));
}

#[test]
fn of_two_entries_for_a_session_the_live_then_the_later_then_the_higher_pid_is_used() {
    let home = Home::new();
    let sessions = home.identity("work");
    let at = |pid, updated: u64| with(entry(pid, "a"), &json!({"updatedAt": updated}));
    for (first, second, chosen) in [
        (at(1, 20), at(2, 10), 1),
        (at(1, 10), at(2, 20), 2),
        (at(1, 10), at(2, 10), 2),
        (at(2, 10), at(1, 10), 2),
        (at(2, 0), entry(1, "a"), 2),
        (at(200, 99), at(1, 10), 1),
    ] {
        put(&sessions, "1.json", &first);
        put(&sessions, "2.json", &second);
        assert_eq!(home.facts("a")["pid"], chosen, "{first} {second}");
    }
}

#[test]
fn a_file_that_is_no_entry_hides_no_other() {
    let home = Home::new();
    let sessions = home.identity("work");
    put(&sessions, "1.json", &entry(1, "a"));
    std::fs::write(sessions.join("2.json"), "{ half").unwrap();
    std::fs::write(sessions.join("notes.txt"), entry(3, "text").to_string()).unwrap();
    for (pid, field, value) in [
        (3, "sessionId", Value::Null),
        (4, "bridgeSessionId", json!("other")),
        (5, "pid", json!(0)),
        (6, "bridgeSessionId", Value::Null),
    ] {
        let damaged = with(entry(pid, "damaged"), &json!({ field: value }));
        put(&sessions, &format!("{pid}.json"), &damaged);
    }
    std::fs::create_dir(sessions.join("7.json")).unwrap();
    let padding = json!({"padding": "x".repeat(RC_REGISTRY_ENTRY_MAX_BYTES)});
    put(&sessions, "8.json", &with(entry(8, "large"), &padding));
    put(&home.root, "elsewhere", &entry(9, "linked"));
    symlink(home.root.join("elsewhere"), sessions.join("9.json")).unwrap();
    put(&sessions, "10.json", &entry(10, "closed"));
    let closed = std::fs::Permissions::from_mode(0o000);
    std::fs::set_permissions(sessions.join("10.json"), closed).unwrap();
    // Reading a pipe nobody writes to would block for ever.
    let pipe = std::process::Command::new("mkfifo")
        .arg(sessions.join("11.json"))
        .status();
    assert!(pipe.unwrap().success());

    assert_eq!(home.facts("a")["pid"], 1);
    for id in ["text", "damaged", "large", "linked", "closed"] {
        assert_eq!(home.facts(id), json!({ "id": format!("cse_{id}") }));
    }
    assert_eq!(home.facts("other"), json!({"id": "cse_other"}));
}

#[test]
fn what_the_door_saw_for_itself_comes_first() {
    let home = Home::new();
    let sessions = home.identity("work");
    put(
        &sessions,
        "1.json",
        &with(entry(1, "a"), &json!({"cwd": "/registry", "name": "named"})),
    );
    let identities = Arc::clone(&home.identities);
    let reader = RcSessionRegistryReader::new(
        Arc::new(RealRcSessionRegistryFs),
        Arc::new(move || identities.lock().unwrap().clone()),
        Arc::new(|_| true),
    );
    let seen = json!({"id": "cse_a", "cwd": "/init", "identity": "observed"});
    let statuses = with_registered_session_facts(vec![seen], &reader.read());
    assert_eq!(
        statuses,
        [json!({"id": "cse_a", "cwd": "/init", "identity": "observed", "pid": 1, "name": "named"})]
    );
}

#[test]
fn an_identitys_id_is_shown_as_its_name_or_not_at_all() {
    let statuses = vec![
        json!({"id": "a", "identity": "work-1f"}),
        json!({"id": "b", "identity": "gone"}),
        json!({"id": "c"}),
    ];
    let named = with_identity_names(statuses, |id| (id == "work-1f").then(|| "work".to_owned()));
    assert_eq!(
        named,
        [
            json!({"id": "a", "identity": "work"}),
            json!({"id": "b"}),
            json!({"id": "c"})
        ]
    );
}
