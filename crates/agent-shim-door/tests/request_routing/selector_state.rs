//! What a selector names, read from a person's own files with no session running.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_shim_core::iso_time::parse_iso_ms;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::selectors::{Expansion, Lookup, SelectorPorts, expand_selector_name};
use agent_shim_core::usage::pick::PoolReturnTarget;
use agent_shim_door::route_targets::{ConfigTargetPorts, TargetSources};
use agent_shim_door::selector_state::pool_refusal;
use serde_json::{Value, json};

use crate::world::FaultyFs;

const NOW: &str = "2026-11-13T12:00:00.000Z";

fn write(path: impl AsRef<Path>, content: &Value) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().expect("a parent")).unwrap();
    std::fs::write(path, content.to_string()).unwrap();
}

/// A person's configuration in a directory of the test's own, removed with it.
struct Config {
    root: PathBuf,
    paths: LayoutPaths,
    home: String,
    fs: Arc<FaultyFs>,
}

impl Drop for Config {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

impl Config {
    /// Provider `z`; profiles `base` on it, `child` extending `base`, `plain` on none and `broken`; identities `me`, `work` and `zid`, which is on `z`; and pool `subs` of `work`.
    fn new() -> Self {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "selector-state-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, Ordering::Relaxed)
        ));
        let paths = LayoutPaths::build(&root.to_string_lossy());
        let home = root.join("home").to_string_lossy().into_owned();
        std::fs::create_dir_all(&home).unwrap();
        write(
            Path::new(&paths.providers_dir).join("z.json"),
            &json!({
                "displayName": "Z",
                "baseUrl": "http://127.0.0.1:9",
                "credential": { "sources": [{ "literal": "t" }] },
                "env": { "ANTHROPIC_DEFAULT_SONNET_MODEL": "glm-4.7", "ANTHROPIC_DEFAULT_OPUS_MODEL": "glm-5.3" },
            }),
        );
        let config = Self {
            root,
            paths,
            home,
            fs: Arc::default(),
        };
        for (name, profile) in [
            ("base", json!({ "launch": { "provider": "z" } })),
            ("child", json!({ "extends": ["base"] })),
            ("plain", json!({})),
            ("broken", json!({ "launch": { "provider": 5 } })),
        ] {
            let file = format!("{name}.json");
            write(
                Path::new(&config.paths.config_profiles_dir).join(file),
                &profile,
            );
        }
        config.identity("me", &json!({ "name": "me" }));
        config.identity("work", &json!({ "name": "work" }));
        config.identity("zid", &json!({ "name": "zid", "provider": "z" }));
        config.pools(&json!({ "subs": { "identities": ["work"] } }));
        config
    }

    fn identity(&self, id: &str, content: &Value) {
        let directory = Path::new(&self.paths.identities_dir).join(id);
        write(directory.join("identity.json"), content);
    }

    fn login(&self, id: &str, account: &str, organisation: &str) {
        let account =
            json!({ "oauthAccount": { "accountUuid": account, "organizationUuid": organisation } });
        write(
            Path::new(&self.paths.identities_dir)
                .join(id)
                .join(".claude.json"),
            &account,
        );
    }

    fn pools(&self, pools: &Value) {
        write(&self.paths.global_config_file, &json!({ "pools": pools }));
    }

    fn claim_twice(&self, name: &str) {
        self.identity("dup-a", &json!({ "name": name }));
        self.identity("dup-b", &json!({ "name": name }));
    }

    fn ports(&self) -> ConfigTargetPorts {
        let now = parse_iso_ms(NOW).unwrap();
        let sources = TargetSources {
            fs: Arc::clone(&self.fs) as _,
            paths: self.paths.clone(),
            now_ms: Arc::new(move || now),
            home: self.home.clone(),
            offered: Vec::new(),
        };
        ConfigTargetPorts::live(sources, None, None)
    }

    fn expanded(&self, name: &str, identity_id: &str) -> Result<String, String> {
        match expand_selector_name(name, &self.ports(), Some(identity_id)) {
            Expansion::Expanded { name, .. } => Ok(name),
            Expansion::Refusal(reason) => Err(reason),
            Expansion::NotSelector => panic!("{name} is a selector"),
        }
    }

    /// Why `name` is refused, which never names a path or a directory.
    fn refusal_of(&self, name: &str) -> String {
        let refusal = self.expanded(name, "me").expect_err(name);
        self.names_no_path(&refusal);
        refusal
    }

    fn names_no_path(&self, reason: &str) {
        assert!(!reason.is_empty());
        assert!(!reason.contains(&*self.root.to_string_lossy()), "{reason}");
        assert!(!reason.contains("identities/"), "{reason}");
    }
}

/// What a lookup found, in a form that can be compared; an invalid entry is only its kind.
fn found<T>(lookup: Lookup<T>) -> Result<Option<T>, &'static str> {
    match lookup {
        Lookup::Found(value) => Ok(Some(value)),
        Lookup::Absent => Ok(None),
        Lookup::Invalid(_) => Err("invalid"),
    }
}

#[test]
fn profiles_identities_and_pools_are_read_from_their_files() {
    let config = Config::new();
    let ports = config.ports();
    let on_z = Ok(Some(Some("z".to_owned())));
    assert_eq!(found(ports.profile("child")), on_z);
    assert_eq!(found(ports.profile("plain")), Ok(Some(None)));
    assert_eq!(found(ports.profile("nothing")), Ok(None));
    assert_eq!(found(ports.profile("broken")), Err("invalid"));
    assert_eq!(found(ports.identity("zid")), on_z);
    assert_eq!(found(ports.identity("me")), Ok(Some(None)));
    assert_eq!(found(ports.identity("nobody")), Ok(None));
    assert_eq!(found(ports.pool("subs")), Ok(Some(())));
    assert_eq!(found(ports.pool("none")), Ok(None));
    assert_eq!(ports.pool_pick("subs"), Ok("work".to_owned()));
}

#[test]
fn a_selected_identity_is_the_sessions_by_its_id_or_by_its_login() {
    let config = Config::new();
    config.identity("twin", &json!({ "name": "twin" }));
    config.login("me", "acc-1", "org-1");
    config.login("twin", "acc-1", "org-1");
    config.login("work", "acc-1", "org-2");
    for (name, same) in [
        ("me", true),
        ("twin", true),
        ("work", false),
        ("zid", false),
        ("nobody", false),
    ] {
        assert_eq!(config.ports().same_login(name, "me"), Ok(same), "{name}");
    }

    // `work` is renamed `personal`, keeping its id, and another identity takes the name.
    config.identity("work", &json!({ "name": "personal" }));
    config.identity("work-2", &json!({ "name": "work" }));
    config.login("work", "acc-a", "org");
    config.login("work-2", "acc-b", "org");
    let ports = config.ports();
    assert_eq!(ports.same_login("work", "work"), Ok(false));
    assert_eq!(ports.same_login("personal", "work"), Ok(true));
    assert_eq!(ports.same_login("work", "work-2"), Ok(true));
    let expanded = |name: &str| config.expanded(name, "work").unwrap();
    assert_eq!(
        expanded("auto/work/claude-opus-5-5"),
        "acct:work/claude-opus-5-5"
    );
    assert_eq!(
        expanded("auto/personal/claude-opus-5-5"),
        "anthropic/claude-opus-5-5"
    );
}

#[test]
fn a_pool_that_picks_nobody_names_the_member_back_soonest() {
    let refused = "every member of pool \"subs\" is refused right now";
    let back = PoolReturnTarget {
        identity: "work".to_owned(),
        at_ms: parse_iso_ms("2026-11-13T15:00:00.000Z").unwrap(),
    };
    assert_eq!(
        pool_refusal("subs", Some(&back)),
        format!("{refused}; the earliest back is work at 2026-11-13T15:00:00.000Z")
    );
    assert_eq!(pool_refusal("subs", None), refused);
}

#[test]
fn a_pool_is_ranked_for_the_directory_it_is_given() {
    let config = Config::new();
    config.pools(&json!({ "both": { "identities": ["me", "work"] } }));
    let seen = "2026-11-13T11:30:00.000Z";
    let window = json!({ "utilization": 0.2, "resetsAt": "2026-11-14T12:00:00.000Z" });
    for id in ["me", "work"] {
        write(
            Path::new(&config.paths.usage_snapshots_dir).join(format!("{id}.json")),
            &json!({ "schemaVersion": 1, "identity": id, "updatedAt": seen, "providers": { "anthropic": {
                "lastRequestAt": seen,
                "lastStatus": 200,
                "rateLimit": { "observedAt": seen, "headers": {}, "unified": { "fiveHour": window, "sevenDay": window } },
            } } }),
        );
    }
    // A minute old, which is within the prompt cache's lifetime, so the pick holds.
    for picked in ["me", "work"] {
        let pick = json!({ "identity": picked, "at": "2026-11-13T11:59:00.000Z" });
        write(
            &config.paths.usage_picks_file,
            &json!({ "schemaVersion": 1, "picks": { config.home.clone(): pick } }),
        );
        assert_eq!(config.ports().pool_pick("both"), Ok(picked.to_owned()));
    }
}

#[test]
fn a_name_every_javascript_object_has_names_nothing() {
    let config = Config::new();
    let ports = config.ports();
    for name in [
        "constructor",
        "toString",
        "__proto__",
        "hasOwnProperty",
        "valueOf",
    ] {
        assert_eq!(found(ports.pool(name)), Ok(None), "{name}");
        assert_eq!(found(ports.profile(name)), Ok(None), "{name}");
        assert_eq!(found(ports.identity(name)), Ok(None), "{name}");
        assert_eq!(found(ports.provider(name)), Ok(None), "{name}");
        assert!(!ports.family(name), "{name}");
        let refusal = config.refusal_of(&format!("auto/{name}/opus"));
        assert!(refusal.contains("names nothing"), "{refusal}");
    }
}

#[test]
fn an_entry_that_cannot_be_used_is_refused_without_naming_a_path() {
    let config = Config::new();
    let broken = config.refusal_of("auto/profile:broken/claude-opus-5-5");
    assert!(broken.contains("broken"), "{broken}");

    config.claim_twice("dup");
    let claimed = config.refusal_of("auto/identity:dup/claude-opus-5-5");
    assert!(claimed.contains("dup"), "{claimed}");
    let login = config.ports().same_login("dup", "me").unwrap_err();
    assert!(login.contains("dup"), "{login}");
    config.names_no_path(&login);

    config.pools(&json!({ "a": { "identities": ["pool:b"] }, "b": { "identities": ["pool:a"] } }));
    let nested = config.refusal_of("auto/pool:a/claude-opus-5-5");
    assert!(nested.contains("\"a\""), "{nested}");

    config.pools(&json!({ "subs": { "identities": 5 } }));
    let Lookup::Invalid(table) = config.ports().pool("subs") else {
        panic!("a pool of no members is not usable");
    };
    assert!(table.contains("subs"), "{table}");
    config.names_no_path(&table);
}

#[test]
fn an_entry_that_cannot_be_read_for_the_moment_is_not_called_absent() {
    let config = Config::new();
    let identity = Path::new(&config.paths.identities_dir).join("zid/identity.json");
    for (file, name) in [
        (
            Path::new(&config.paths.providers_dir).join("z.json"),
            "provider:z",
        ),
        (
            Path::new(&config.paths.config_profiles_dir).join("plain.json"),
            "profile:plain",
        ),
        (identity, "identity:zid"),
        (PathBuf::from(&config.paths.global_config_file), "pool:subs"),
    ] {
        config.fs.fail(&file, Some("EMFILE"));
        let refusal = config.refusal_of(&format!("auto/{name}/opus"));
        assert!(refusal.contains("EMFILE"), "{name}: {refusal}");
        config.fs.fail(&file, None);
    }
}

#[test]
fn a_selector_expands_as_the_door_would_from_the_same_files() {
    let config = Config::new();
    for (name, expanded) in [
        ("auto/z/sonnet", "z/glm-4.7"),
        ("auto/z/opus", "z/glm-5.3"),
        ("auto/child/sonnet", "z/glm-4.7"),
        ("auto/zid/opus", "z/glm-5.3"),
        ("auto/subs/sonnet", "acct:work/sonnet"),
        ("auto/me/claude-opus-5-5", "anthropic/claude-opus-5-5"),
        ("auto/plain/claude-opus-5-5", "anthropic/claude-opus-5-5"),
    ] {
        assert_eq!(
            config.expanded(name, "me").as_deref(),
            Ok(expanded),
            "{name}"
        );
    }
}
