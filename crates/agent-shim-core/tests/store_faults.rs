//! What a command that changes the store, or ranks over it, does when it cannot read or remove something: it says so, and never goes on as if the thing were not there.

use std::collections::BTreeMap;
use std::path::Path;

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, MemoryConfigFs};
use agent_shim_core::identity_rename::{LockOptions, LockPorts, acquire_identity_lock};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{id_keyed_files, remove_identity};
use agent_shim_core::stores::providers::selected_provider_name;
use agent_shim_core::usage::pick::RankPreference;
use agent_shim_core::usage::pool_pick::{PoolDefinition, RankPoolGraphInput, rank_pool_graph};
use serde_json::json;

struct Alive;

impl LockPorts for Alive {
    fn now_ms(&self) -> u64 {
        1_000
    }
    fn pid(&self) -> u32 {
        42
    }
    fn is_running(&self, _: u32) -> bool {
        true
    }
    fn sleep_ms(&self, _: u64) {}
}

fn world() -> (MemoryConfigFs, LayoutPaths) {
    let fs = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/state");
    let file = Path::new(&paths.identities_dir).join("work/identity.json");
    fs.create_dir_all(file.parent().unwrap()).unwrap();
    fs.write_utf8(&file, r#"{"name":"work"}"#).unwrap();
    (fs, paths)
}

fn code<T>(result: Result<T, ConfigStoreError>) -> Option<String> {
    result.err()?.io_code().map(str::to_owned)
}

#[test]
fn a_lock_that_cannot_be_read_is_reported_and_left() {
    let (fs, _) = world();
    let dir = Path::new("/state");
    let take = || {
        acquire_identity_lock(
            &fs,
            dir,
            "names",
            &Alive,
            LockOptions::default(),
            "seed",
            false,
        )
    };
    let held = take().unwrap();
    fs.inject_read_fault(&held.path, "EMFILE");

    assert!(take().unwrap_err().to_string().contains("EMFILE"));
    assert!(fs.lstat_kind(&held.path).unwrap().is_some());
}

#[test]
fn a_removal_that_cannot_read_a_cached_credential_says_so() {
    let (fs, paths) = world();
    let cached = id_keyed_files(&paths, "work")
        .into_iter()
        .find(|file| file.to_string_lossy().contains("credential-cache"))
        .unwrap();
    fs.create_dir_all(cached.parent().unwrap()).unwrap();
    fs.write_utf8(&cached, "{}").unwrap();
    fs.inject_read_fault(&cached, "EMFILE");

    let removed = remove_identity(&fs, &paths, "work", &[], None, &|_| true, 42, "token");
    assert_eq!(code(removed).as_deref(), Some("EMFILE"));
}

#[test]
fn a_pool_is_not_ranked_without_a_member_whose_identity_cannot_be_told() {
    let (fs, paths) = world();
    let pool = PoolDefinition {
        identities: vec![json!("work")],
        preference: RankPreference::Score,
    };
    let pools = BTreeMap::from([("main".to_owned(), pool)]);
    let untold = |_: &str| {
        Err(ConfigStoreError::Io {
            path: "/state/identities".into(),
            code: Some("EMFILE".to_owned()),
            message: "too many open files".to_owned(),
        })
    };
    let ranked = rank_pool_graph(&RankPoolGraphInput {
        fs: &fs,
        paths: &paths,
        pools: &pools,
        pool_name: "main",
        now_ms: 0.0,
        sticky: None,
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &untold,
        provider_of: None,
    });
    assert!(
        ranked
            .unwrap_err()
            .to_string()
            .contains("too many open files")
    );
}

#[test]
fn a_provider_no_file_defines_is_not_named_while_the_former_names_cannot_be_read() {
    let (fs, paths) = world();
    let aliases = Path::new(&paths.root).join("provider-aliases.json");
    fs.write_utf8(&aliases, r#"{"old":"new"}"#).unwrap();
    let named = || selected_provider_name(&fs, &paths, Some("old"), None, None, &|_| None);
    assert_eq!(named().unwrap().as_deref(), Some("new"));
    fs.inject_read_fault(&aliases, "EMFILE");
    assert_eq!(code(named()).as_deref(), Some("EMFILE"));
}
