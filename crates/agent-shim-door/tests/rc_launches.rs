//! Which launches and connections the self-hosted Remote Control mode answers for, and what it says to calls it has no answer to.
#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::rc_self_host::{
    RcSelfHostCredentialRecord, RcSelfHostLaunchCheck, RcSelfHostLaunchCheckDeps,
    create_rc_self_host_launch_check, is_rc_session_family_path, rc_self_host_offline_answer,
};
use agent_shim_door::state::RealDoorFs;
use serde_json::{Value, json};

/// What the door holds of the login it minted.
#[derive(Clone, Copy)]
enum Mint {
    None,
    /// One written before the record named its identity.
    Unnamed,
    Of(&'static str),
}

/// A door's state directory, removed when dropped.
struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Root {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rc-launches-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Self(root)
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.0.to_string_lossy())
    }

    /// The session entry the launcher `pid` wrote, and the launch record it left of the identity it runs.
    fn launch(&self, pid: u32, token: &str, config_dir: Option<&str>, identity: Option<&str>) {
        let paths = self.paths();
        let mut entry = json!({ "pid": pid, "startedAt": 1_700_000_000_000_u64, "token": token });
        if let Some(under) = config_dir {
            entry["configDir"] = format!("{}/{under}", paths.identities_dir).into();
        }
        let write = |dir: &str, name: String, value: &Value| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(PathBuf::from(dir).join(name), value.to_string()).unwrap();
        };
        write(&paths.frontdoor_sessions_dir, format!("{pid}.json"), &entry);
        if let Some(identity) = identity {
            let started = "2023-11-14T22:13:20.000Z";
            let record = json!({ "pid": pid, "identity": identity, "startedAt": started });
            write(&paths.launches_dir, format!("{pid}.one.json"), &record);
        }
    }

    /// The check of a door whose process is 4000, over the process `tree`; a connection's port is its client's pid and 1000 more.
    fn check(&self, mint: Mint, tree: Option<&[(u32, u32)]>) -> RcSelfHostLaunchCheck {
        let paths = self.paths();
        let tree: Option<BTreeMap<u32, u32>> = tree.map(|tree| tree.iter().copied().collect());
        let record = |identity: Option<&str>| RcSelfHostCredentialRecord {
            access_token: "minted".to_owned(),
            refresh_token: "refresh".to_owned(),
            organization_uuid: "organisation".to_owned(),
            account_uuid: "account".to_owned(),
            identity_id: identity.map(str::to_owned),
        };
        let held = tree
            .clone()
            .unwrap_or_else(|| TREE.iter().copied().collect());
        create_rc_self_host_launch_check(RcSelfHostLaunchCheckDeps {
            fs: Arc::new(RealDoorFs),
            sessions_dir: paths.frontdoor_sessions_dir.into(),
            launches_dir: paths.launches_dir.into(),
            identities_dir: paths.identities_dir.into(),
            minted_record: Arc::new(move || match mint {
                Mint::None => None,
                Mint::Unnamed => Some(record(None)),
                Mint::Of(identity) => Some(record(Some(identity))),
            }),
            peer_process_of: Arc::new(move |port| {
                let pid = u32::from(port) - 1_000;
                let pid = held.contains_key(&pid).then_some(pid);
                Box::pin(async move { pid })
            }),
            parent_table: Arc::new(move || {
                let tree = tree.clone();
                Box::pin(async move { tree })
            }),
            door_pid: 4_000,
        })
    }
}

/// Launchers 4101 and 4102, each client under a shell of its own, a process no launcher started and the door.
const TREE: &[(u32, u32)] = &[
    (5_101, 5_301),
    (5_301, 4_101),
    (4_101, 1),
    (5_102, 4_102),
    (4_102, 1),
    (5_200, 1),
    (4_000, 1),
];

/// A launch of `rig`, and one of `work-2`, whose entries name no directory.
fn two_launches(name: &str) -> Root {
    let root = Root::new(name);
    root.launch(4_101, "cap-rig", None, Some("rig"));
    root.launch(4_102, "cap-work", None, Some("work-2"));
    root
}

#[test]
fn a_launch_is_the_modes_when_it_runs_the_minted_identity_or_nothing_says_it_does_not() {
    let root = two_launches("records");
    for (mint, capability, owned) in [
        (Mint::Of("rig"), "cap-rig", true),
        (Mint::Of("rig"), "cap-work", false),
        (Mint::Of("work-2"), "cap-work", true),
        (Mint::Of("work-2"), "cap-rig", false),
        (Mint::Of("rig"), "cap-unknown", true),
        (Mint::Unnamed, "cap-work", true),
        (Mint::Unnamed, "cap-unknown", true),
        (Mint::None, "cap-rig", false),
        (Mint::None, "cap-unknown", false),
    ] {
        let check = root.check(mint, Some(TREE));
        assert_eq!(check.owns_launch(capability), owned, "{capability}");
    }
}

#[test]
fn the_directory_a_launch_names_decides_before_its_records_do() {
    let root = Root::new("directories");
    root.launch(4_201, "cap-own", Some("rig"), None);
    root.launch(4_202, "cap-spelled", Some("./rig/"), None);
    root.launch(4_203, "cap-other", Some("work-2"), None);
    root.launch(4_204, "cap-outside", Some("../elsewhere"), None);
    root.launch(4_205, "cap-says-nothing", None, None);
    // A launch whose pid a crashed launch of the minted identity had, and left its record under.
    root.launch(4_206, "cap-reused", Some("work-2"), Some("rig"));
    let check = root.check(Mint::Of("rig"), Some(TREE));
    for (capability, owned) in [
        ("cap-own", true),
        ("cap-spelled", true),
        ("cap-other", false),
        ("cap-outside", false),
        ("cap-says-nothing", true),
        ("cap-reused", false),
        ("cap-crashed", true),
    ] {
        assert_eq!(check.owns_launch(capability), owned, "{capability}");
    }
}

#[tokio::test]
async fn a_connection_is_the_modes_when_its_process_descends_from_such_a_launch() {
    let root = two_launches("peers");
    let (rig, work, outside, door, nobodys) = (6_101, 6_102, 6_200, 5_000, 6_999);
    for (mint, tree, port, owned) in [
        (Mint::Of("rig"), Some(TREE), rig, true),
        (Mint::Of("rig"), Some(TREE), work, false),
        (Mint::Of("rig"), Some(TREE), outside, false),
        (Mint::Of("rig"), Some(TREE), door, false),
        (Mint::Of("rig"), Some(TREE), nobodys, true),
        (Mint::Of("rig"), None, work, true),
        (Mint::Unnamed, Some(TREE), work, true),
        (Mint::None, Some(TREE), nobodys, false),
    ] {
        let owns = root.check(mint, tree).owns_peer(port).await;
        assert_eq!(owns, owned, "port {port}");
    }
}

#[test]
fn a_call_with_no_answer_here_is_told_so_and_never_that_its_login_is_bad() {
    for path in [
        "/api/claude_code_grove",
        "/api/frame/contract/latest",
        "/api/artifacts/mcp",
        "/api/oauth/organizations/one/referral/eligibility",
        "/v1/messages",
        "/anything/else",
    ] {
        let answer = rc_self_host_offline_answer(path);
        assert_eq!(answer.status, 404);
        assert_eq!(answer.body["error"]["type"], "not_found_error");
        assert!(
            answer.body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(path)
        );
    }
    for (path, family) in [
        ("/v1/code/sessions", true),
        ("/v1/code/sessions/cse_1/events", true),
        ("/v1/sessions", true),
        ("/v1/sessions/session_1", true),
        ("/v1/code/sessionsx", false),
        ("/v1/sessionsx", false),
        ("/v1/mcp_servers", false),
    ] {
        assert_eq!(is_rc_session_family_path(path), family, "{path}");
    }
}
