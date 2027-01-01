//! A file operation the system refuses stops a resync, a lock or a launch record: none of them goes on as if the file were missing.

use std::collections::BTreeMap;
use std::io::ErrorKind;

use agent_shim_core::classify::shipped_map;
use agent_shim_core::launcher_core::claude_session::{
    latest_conversation_id, resumed_context_tokens,
};
use agent_shim_core::launcher_core::farm::{
    ClassificationPair, FarmFs, FarmLockOptions, MemoryFarmFs, ResyncFarmError, ResyncFarmParams,
    ResyncFarmResult, dangling_farm_links, resync_farm,
};
use agent_shim_core::launcher_core::launch_records::{LaunchRecordOwner, register_launch};
use agent_shim_core::launcher_core::lock::{
    AcquireIdentityLockParams, IdentityLockError, IdentityLockHandle, acquire_identity_lock,
};
use agent_shim_core::resolve::walk::CascadeInput;
use agent_shim_core::system_fault::SystemFault;

const IDENTITIES: &str = "/home/.agent-shim/identities";
const FARM: &str = "/home/.agent-shim/identities/w-id";
const MANIFEST: &str = "/home/.agent-shim/identities/w-id/.agent-shim-farm.json";
const LOCK: &str = "/home/.agent-shim/identities/.w-id.lock";

fn world() -> MemoryFarmFs {
    let fs = MemoryFarmFs::new();
    fs.write_file_utf8("/home/.claude/skills/my.md", "hi")
        .unwrap();
    fs.write_file_utf8("/home/.claude/settings.json", "{}")
        .unwrap();
    fs.write_file_utf8(&format!("{FARM}/.claude.json"), "{}")
        .unwrap();
    fs
}

fn resync(fs: &MemoryFarmFs, suffix: &str) -> Result<ResyncFarmResult, ResyncFarmError> {
    let defaults = shipped_map();
    resync_farm(&ResyncFarmParams {
        fs,
        identities_dir: IDENTITIES,
        identity: "w-id",
        config_profile: None,
        claude_home: "/home/.claude",
        home: "/home",
        cwd: "/home/proj",
        env: &BTreeMap::new(),
        branch: None,
        branch_detached: None,
        cascade: &CascadeInput {
            global_config: None,
            base_config_profile: None,
            load_profile: &|_| None,
            levels: Vec::new(),
            cli_override: None,
        },
        classification: ClassificationPair {
            defaults: &defaults,
            overlay: None,
        },
        now: &|| 5_000.0,
        unique_suffix: suffix,
        identity_exists: Some(&|| true),
        lock: FarmLockOptions {
            pid: 100,
            token: "token",
            is_running: &|_| true,
            sleep: &|_| {},
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(2),
        },
    })
}

fn refusal(result: Result<ResyncFarmResult, ResyncFarmError>) -> String {
    match result {
        Err(ResyncFarmError::Fs(fault)) => fault.to_string(),
        Err(other) => panic!("a different refusal: {other}"),
        Ok(_) => panic!("the resync went on"),
    }
}

fn acquire(fs: &MemoryFarmFs) -> Result<IdentityLockHandle, IdentityLockError> {
    acquire_identity_lock(&AcquireIdentityLockParams {
        identity: "w-id",
        dir: IDENTITIES,
        fs,
        now_ms: &|| 1_000.0,
        pid: 42,
        token: "token",
        is_running: &|_| true,
        sleep: &|_| {},
        stale_after_ms: None,
        retry_delay_ms: None,
        max_attempts: Some(2),
    })
}

#[test]
fn a_manifest_that_cannot_be_read_stops_the_resync_and_leaves_the_farm() {
    let fs = world();
    resync(&fs, "1.a").unwrap();
    fs.write_file_utf8("/home/.claude/skills/new.md", "new")
        .unwrap();
    fs.refuse("open", MANIFEST, ErrorKind::PermissionDenied);

    assert_eq!(
        refusal(resync(&fs, "1.b")),
        format!("EACCES: permission denied, open '{MANIFEST}'")
    );
    assert_eq!(fs.readdir(IDENTITIES).unwrap(), vec!["w-id".to_owned()]);
}

#[test]
fn a_swap_that_cannot_happen_is_reported_and_the_lock_released() {
    let fs = world();
    fs.refuse("rename", FARM, ErrorKind::PermissionDenied);

    assert!(refusal(resync(&fs, "1.a")).starts_with("EACCES: permission denied, rename"));
    assert!(fs.read_file_utf8(LOCK).unwrap().is_none());
    assert!(
        fs.read_file_utf8(&format!("{FARM}/.claude.json"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn an_entry_that_cannot_be_looked_at_is_not_left_out_of_the_farm() {
    let fs = world();
    fs.refuse("lstat", "/home/.claude/skills", ErrorKind::PermissionDenied);

    assert_eq!(
        refusal(resync(&fs, "1.a")),
        "EACCES: permission denied, lstat '/home/.claude/skills'"
    );
}

#[test]
fn a_lock_file_that_cannot_be_made_is_not_waited_for() {
    let fs = world();
    fs.refuse("open", LOCK, ErrorKind::PermissionDenied);

    assert_eq!(
        acquire(&fs).unwrap_err().to_string(),
        format!("EACCES: permission denied, open '{LOCK}'")
    );
}

#[test]
fn a_lock_that_cannot_be_read_is_not_taken_for_lost() {
    let fs = world();
    let lock = acquire(&fs).unwrap();
    fs.refuse("open", LOCK, ErrorKind::PermissionDenied);

    assert!(matches!(
        lock.refresh(&fs, 2_000.0),
        Err(IdentityLockError::Fs(_))
    ));
    assert!(matches!(lock.release(&fs), Err(IdentityLockError::Fs(_))));
}

#[test]
fn a_launch_that_cannot_be_recorded_is_told_so() {
    let fs = world();
    let record = "/launches/99.token.json";
    fs.refuse("open", record, ErrorKind::PermissionDenied);

    let refused = register_launch(
        &fs,
        "/launches",
        &LaunchRecordOwner {
            pid: 99,
            identity: "w-id".to_owned(),
            started_at_ms: 1_797_379_200_000.0,
            token: "token".to_owned(),
        },
        &|_| true,
    );

    assert_eq!(
        refused.unwrap_err().message,
        format!("EACCES: permission denied, open '{record}'")
    );
}

#[test]
fn a_conversation_that_cannot_be_read_has_no_size_of_none() {
    let fs = world();
    let directory = "/home/.claude/projects/-proj";
    let transcript = format!("{directory}/a.jsonl");
    fs.write_file_utf8(&transcript, "").unwrap();
    fs.refuse("open", &transcript, ErrorKind::PermissionDenied);
    let arguments = ["--continue".to_owned()];

    let refused: SystemFault =
        resumed_context_tokens(&fs, "/home/.claude", "/proj", &arguments).unwrap_err();
    assert_eq!(refused.code, Some("EACCES"));

    fs.refuse("scandir", directory, ErrorKind::PermissionDenied);
    assert!(latest_conversation_id(&fs, "/home/.claude", "/proj").is_err());
}

#[test]
fn links_of_a_farm_that_cannot_be_listed_are_not_none() {
    let fs = world();
    fs.refuse("scandir", FARM, ErrorKind::PermissionDenied);

    assert!(dangling_farm_links(&fs, FARM).is_err());
}
