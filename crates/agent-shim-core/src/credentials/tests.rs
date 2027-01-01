use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::config_store::{ConfigFs, MemoryConfigFs};
use crate::paths::LayoutPaths;
use crate::stores::identities::{GrantSessions, IdentityGrant};

use super::cache::{
    CacheMergeOutcome, CachedCredential, CachedCredentialState, CredentialCacheConfig,
    CredentialCacheEnv, CredentialCachePort, CredentialCacheRequest, CredentialCacheStore,
    FileCredentialCache, KEYCHAIN_CACHE_SERVICE, cache_age_ms, describe_cached_credential,
    effective_store, format_age, format_cached_credential_state, identity_entry_after_owner,
    is_abandoned_temp_file, is_fresh, is_readable_by_another_owner, keychain_cache_delete_args,
    merge_credential_cache, parse_cached_credential, serialised_for, serialised_without_owner,
    shares_cache_file, ttl_ms,
};
use super::lending::{
    ArtifactFrameEntry, ArtifactRoute, ArtifactSource, BorrowedLogin, ConnectorEntry,
    ConnectorLenderList, ConnectorOwner, ConnectorOwnersMemo, IdentityGrantView, LenderLogin,
    LenderLoginPort, LentRequest, McpCall, RcController, WEB_SEARCH_BODY_CAP_BYTES,
    artifact_grant_covers, artifact_owner_of, artifact_route_of, connector_lenders_of,
    connector_proxy_server_id, is_web_search_request_body, lender_login_usable, logins_lent_to,
    mcp_call_of, merge_artifact_frames, merge_connector_lists, merged_artifact_list,
    parse_stored_login, rc_controllers_of, read_lender_login, select_lending_bearer,
    slug_of_frame_body, tool_surface_of_path,
};
use super::*;

struct MockCredentialPort<'a> {
    files: RefCell<BTreeMap<String, SecretFileRead>>,
    cmd_results: RefCell<BTreeMap<Vec<String>, CredentialCommandResult>>,
    cmd_calls: RefCell<Vec<(Vec<String>, CredentialCommandOptions)>>,
    person: Cell<bool>,
    cache_env: Option<CredentialCacheEnv<'a>>,
}

impl<'a> MockCredentialPort<'a> {
    fn new(cache_env: Option<CredentialCacheEnv<'a>>) -> Self {
        Self {
            files: RefCell::new(BTreeMap::new()),
            cmd_results: RefCell::new(BTreeMap::new()),
            cmd_calls: RefCell::new(Vec::new()),
            person: Cell::new(true),
            cache_env,
        }
    }
}

impl CredentialPort for MockCredentialPort<'_> {
    fn read_secret_file(&self, file_path: &str) -> SecretFileRead {
        self.files
            .borrow()
            .get(file_path)
            .cloned()
            .unwrap_or(SecretFileRead::Missing)
    }

    fn run_command(
        &self,
        argv: &[String],
        options: CredentialCommandOptions,
    ) -> CredentialCommandResult {
        self.cmd_calls.borrow_mut().push((argv.to_vec(), options));
        self.cmd_results
            .borrow()
            .get(argv)
            .cloned()
            .unwrap_or(CredentialCommandResult {
                status: Some(1),
                stdout: String::new(),
                stderr: "unexpected command".to_owned(),
                timed_out: false,
            })
    }

    fn person_present(&self) -> bool {
        self.person.get()
    }

    fn cache(&self) -> Option<CredentialCacheEnv<'_>> {
        self.cache_env.as_ref().map(|e| CredentialCacheEnv {
            port: e.port,
            is_macos: e.is_macos,
            now_ms: e.now_ms,
        })
    }
}

#[derive(Default)]
struct MemoryCachePort {
    entries: RefCell<BTreeMap<(u8, String), CachedCredential>>,
    fail_keychain_read: Cell<bool>,
    fail_write: Cell<bool>,
}

impl MemoryCachePort {
    fn key(store: CredentialCacheStore, owner: &str) -> (u8, String) {
        let idx = match store {
            CredentialCacheStore::File => 0,
            CredentialCacheStore::Keychain => 1,
        };
        (idx, owner.to_owned())
    }
}

impl CredentialCachePort for MemoryCachePort {
    fn read(
        &self,
        store: CredentialCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredential>, String> {
        if store == CredentialCacheStore::Keychain && self.fail_keychain_read.get() {
            return Err(
                "the keychain credential store needs macOS; use --credential-cache-store file"
                    .to_owned(),
            );
        }
        Ok(self
            .entries
            .borrow()
            .get(&MemoryCachePort::key(store, owner))
            .cloned())
    }

    fn write(
        &self,
        store: CredentialCacheStore,
        owner: &str,
        entry: &CachedCredential,
    ) -> Result<(), String> {
        if self.fail_write.get() {
            return Err("cache write failed".to_owned());
        }
        self.entries
            .borrow_mut()
            .insert(MemoryCachePort::key(store, owner), entry.clone());
        Ok(())
    }

    fn remove(&self, store: CredentialCacheStore, owner: &str) -> Result<(), String> {
        self.entries
            .borrow_mut()
            .remove(&MemoryCachePort::key(store, owner));
        Ok(())
    }
}

#[test]
fn resolves_all_six_sources_fallback_warnings_and_keyring_envelope() {
    let port = MockCredentialPort::new(None);
    port.files.borrow_mut().insert(
        "~/.secrets/open.tok".to_owned(),
        SecretFileRead::Found {
            content: "loose-token\n".to_owned(),
            mode: Some(0o644),
        },
    );
    port.files.borrow_mut().insert(
        "/etc/win.tok".to_owned(),
        SecretFileRead::Found {
            content: "windows-token\n".to_owned(),
            mode: None,
        },
    );
    // eyJ0b2tlbiI6eyJhY2Nlc3NfdG9rZW4iOiJzay1hbnQtdGVzdC0xMjMifX0= holds, as {"token":{"access_token":...}}, the token expected below.
    let wrapped =
        "go-keyring-base64:eyJ0b2tlbiI6eyJhY2Nlc3NfdG9rZW4iOiJzay1hbnQtdGVzdC0xMjMifX0=\n";
    let env = BTreeMap::from([("WRAPPED".to_owned(), wrapped.to_owned())]);

    // Env unpacks go-keyring-base64 envelope.
    let cred = CredentialBlock {
        target: None,
        sources: vec![CredentialSource::Env {
            env: "WRAPPED".to_owned(),
        }],
        cache: None,
    };
    let res = resolve_credential(&ResolveCredentialParams {
        credential: &cred,
        env: &env,
        port: &port,
        subject: "identity work",
        cache_key: None,
        refresh: false,
    });
    assert_eq!(
        res,
        CredentialResolution::Resolved(ResolvedCredential {
            target: CredentialTarget::Bearer,
            token: concat!("sk-", "ant-test-123").to_owned(),
            source: CredentialSource::Env {
                env: "WRAPPED".to_owned()
            },
            warnings: vec![],
            cached_at: None,
        })
    );

    // Loose file warns & declines; falls back to Windows (mode: None) file.
    let cred2 = CredentialBlock {
        target: Some(CredentialTarget::ApiKey),
        sources: vec![
            CredentialSource::File {
                file: "~/.secrets/open.tok".to_owned(),
            },
            CredentialSource::File {
                file: "/etc/win.tok".to_owned(),
            },
        ],
        cache: None,
    };
    let res2 = resolve_credential(&ResolveCredentialParams {
        credential: &cred2,
        env: &BTreeMap::new(),
        port: &port,
        subject: "provider z",
        cache_key: None,
        refresh: false,
    });
    assert_eq!(
        res2,
        CredentialResolution::Resolved(ResolvedCredential {
            target: CredentialTarget::ApiKey,
            token: "windows-token".to_owned(),
            source: CredentialSource::File {
                file: "/etc/win.tok".to_owned()
            },
            warnings: vec![
                "agent-shim: provider z: skipped file ~/.secrets/open.tok is readable or writable by group or others (mode 644); run `chmod 600 ~/.secrets/open.tok`".to_owned()
            ],
            cached_at: None,
        })
    );

    // Command, op, keychain, literal.
    port.cmd_results.borrow_mut().insert(
        vec!["op".to_owned(), "read".to_owned(), "op://V/I/t".to_owned()],
        CredentialCommandResult {
            status: Some(0),
            stdout: "  from-op\n".to_owned(),
            stderr: String::new(),
            timed_out: false,
        },
    );
    port.cmd_results.borrow_mut().insert(
        vec![
            "security".to_owned(),
            "find-generic-password".to_owned(),
            "-s".to_owned(),
            "svc".to_owned(),
            "-a".to_owned(),
            "acct".to_owned(),
            "-w".to_owned(),
        ],
        CredentialCommandResult {
            status: Some(0),
            stdout: "from-kc\n".to_owned(),
            stderr: String::new(),
            timed_out: false,
        },
    );

    // Op interactive when OP_SERVICE_ACCOUNT_TOKEN unset, non-interactive when set.
    let op_src = CredentialSource::Op {
        op: "op://V/I/t".to_owned(),
        interactive: None,
        timeout_ms: None,
    };
    assert!(is_interactive_source(&op_src, &BTreeMap::new()));
    assert!(!is_interactive_source(
        &op_src,
        &BTreeMap::from([("OP_SERVICE_ACCOUNT_TOKEN".to_owned(), "tok".to_owned())])
    ));

    let op_res = resolve_credential(&ResolveCredentialParams {
        credential: &CredentialBlock {
            target: Some(CredentialTarget::OauthToken),
            sources: vec![op_src],
            cache: None,
        },
        env: &BTreeMap::new(),
        port: &port,
        subject: "identity work",
        cache_key: None,
        refresh: false,
    });
    assert!(matches!(
        op_res,
        CredentialResolution::Resolved(ResolvedCredential {
            target: CredentialTarget::OauthToken,
            ref token,
            ..
        }) if token == "from-op"
    ));

    let kc_res = resolve_credential(&ResolveCredentialParams {
        credential: &CredentialBlock {
            target: None,
            sources: vec![CredentialSource::Keychain {
                keychain: CredentialKeychainSpec {
                    service: "svc".to_owned(),
                    account: Some("acct".to_owned()),
                },
                interactive: Some(true),
                timeout_ms: Some(45_000),
            }],
            cache: None,
        },
        env: &BTreeMap::new(),
        port: &port,
        subject: "identity work",
        cache_key: None,
        refresh: false,
    });
    assert!(matches!(
        kc_res,
        CredentialResolution::Resolved(ResolvedCredential { ref token, .. }) if token == "from-kc"
    ));
    let calls = port.cmd_calls.borrow();
    assert_eq!(
        calls[0].1,
        CredentialCommandOptions {
            timeout_ms: CREDENTIAL_INTERACTIVE_TIMEOUT_MS,
            interactive: true,
        }
    );
    assert_eq!(
        calls[1].1,
        CredentialCommandOptions {
            timeout_ms: 45_000,
            interactive: true,
        }
    );
    drop(calls);

    let lit_cred = CredentialBlock {
        target: None,
        sources: vec![CredentialSource::Literal {
            literal: "sk-secret-value".to_owned(),
        }],
        cache: None,
    };
    assert!(!describe_credential(&lit_cred).contains("sk-secret-value"));
    assert_eq!(
        describe_credential(&lit_cred),
        "bearer from literal (non-secret placeholder)"
    );
    assert_eq!(
        unpack_keyring_token("go-keyring-base64:not-valid!"),
        "go-keyring-base64:not-valid!"
    );
}

#[test]
fn failure_messages_warm_hints_and_credential_variables() {
    let port = MockCredentialPort::new(None);
    port.person.set(false);
    port.files.borrow_mut().insert(
        "/empty".to_owned(),
        SecretFileRead::Found {
            content: "   ".to_owned(),
            mode: Some(0o600),
        },
    );
    port.cmd_results.borrow_mut().insert(
        vec!["tool".to_owned(), "get".to_owned()],
        CredentialCommandResult {
            status: Some(2),
            stdout: "LEAK-SHOULD-NOT-APPEAR".to_owned(),
            stderr: "locked vault".to_owned(),
            timed_out: false,
        },
    );
    port.cmd_results.borrow_mut().insert(
        vec!["slow".to_owned()],
        CredentialCommandResult {
            status: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: true,
        },
    );
    port.cmd_results.borrow_mut().insert(
        vec!["blank".to_owned()],
        CredentialCommandResult {
            status: Some(0),
            stdout: "\n".to_owned(),
            stderr: String::new(),
            timed_out: false,
        },
    );

    let block = CredentialBlock {
        target: None,
        sources: vec![
            CredentialSource::Env {
                env: "MISSING".to_owned(),
            },
            CredentialSource::File {
                file: "/absent".to_owned(),
            },
            CredentialSource::File {
                file: "/empty".to_owned(),
            },
            CredentialSource::Op {
                op: "op://V/I/k".to_owned(),
                interactive: None,
                timeout_ms: None,
            },
            CredentialSource::Command {
                command: vec!["tool".to_owned(), "get".to_owned()],
                interactive: None,
                timeout_ms: None,
            },
            CredentialSource::Command {
                command: vec!["slow".to_owned()],
                interactive: None,
                timeout_ms: Some(500),
            },
            CredentialSource::Command {
                command: vec!["blank".to_owned()],
                interactive: None,
                timeout_ms: None,
            },
        ],
        cache: Some(CredentialCacheConfig {
            ttl: Some("12h".to_owned()),
            store: Some(CredentialCacheStore::File),
        }),
    };
    let res = resolve_credential(&ResolveCredentialParams {
        credential: &block,
        env: &BTreeMap::new(),
        port: &port,
        subject: "provider z",
        cache_key: None,
        refresh: false,
    });
    match res {
        CredentialResolution::Unavailable { message, exit_code } => {
            assert_eq!(exit_code, CREDENTIAL_UNAVAILABLE_EXIT);
            assert!(!message.contains("LEAK-SHOULD-NOT-APPEAR"));
            assert!(message.starts_with("provider z has no usable credential: "));
            assert!(message.contains("env MISSING is unset or empty"));
            assert!(message.contains("file /absent does not exist"));
            assert!(message.contains("file /empty is empty"));
            assert!(message.contains("needs a person to approve it"));
            assert!(message.contains("command tool exited with status 2: locked vault"));
            assert!(message.contains("command slow timed out after 500ms"));
            assert!(message.contains("command blank printed no token"));
            assert!(message.ends_with(
                "; fill the cache from a terminal with `agent-shim credential warm --provider z`"
            ));
        }
        CredentialResolution::Resolved(_) => panic!("expected unavailable"),
    }

    // Identity warm hint + describe_credential with cache clause.
    assert_eq!(
        describe_credential(&block),
        "bearer from env MISSING, then file /absent, then file /empty, then op op://V/I/k, then command tool, then command slow, then command blank, cached for 12h in the file store"
    );
    let id_fail = resolve_credential(&ResolveCredentialParams {
        credential: &CredentialBlock {
            target: None,
            sources: vec![CredentialSource::Env {
                env: "MISSING".to_owned(),
            }],
            cache: Some(CredentialCacheConfig::default()),
        },
        env: &BTreeMap::new(),
        port: &port,
        subject: "identity work",
        cache_key: Some("identity id-1"),
        refresh: false,
    });
    assert!(matches!(
        id_fail,
        CredentialResolution::Unavailable { ref message, .. }
            if message.ends_with("with `agent-shim credential warm work`")
    ));

    // credential_variables clears siblings.
    assert_eq!(
        credential_variables(CredentialTarget::ApiKey, "secret"),
        CredentialEnvVars {
            anthropic_auth_token: None,
            anthropic_api_key: Some("secret".to_owned()),
            claude_code_oauth_token: None,
        }
    );
}

#[test]
fn cache_schema_freshness_state_merge_and_owner_isolated_file_cache() {
    let mem_cache = MemoryCachePort::default();
    let now = Cell::new(1_000_000u64);
    let now_fn = || now.get();
    let port = MockCredentialPort::new(Some(CredentialCacheEnv {
        port: &mem_cache,
        is_macos: false,
        now_ms: &now_fn,
    }));
    let cached_block = CredentialBlock {
        target: None,
        sources: vec![CredentialSource::Env {
            env: "TOK".to_owned(),
        }],
        cache: Some(CredentialCacheConfig {
            ttl: Some("1h".to_owned()),
            store: None,
        }),
    };

    // First resolve misses cache and populates under `cache_key` ("identity id-work").
    let first = resolve_credential(&ResolveCredentialParams {
        credential: &cached_block,
        env: &BTreeMap::from([("TOK".to_owned(), "tok-1".to_owned())]),
        port: &port,
        subject: "identity work",
        cache_key: Some("identity id-work"),
        refresh: false,
    });
    assert!(matches!(
        first,
        CredentialResolution::Resolved(ResolvedCredential {
            ref token,
            cached_at: None,
            ..
        }) if token == "tok-1"
    ));

    // Second resolve hits cache even when env is now unset.
    now.set(1_000_000 + 30 * 60_000);
    let hit = resolve_credential(&ResolveCredentialParams {
        credential: &cached_block,
        env: &BTreeMap::new(),
        port: &port,
        subject: "identity work",
        cache_key: Some("identity id-work"),
        refresh: false,
    });
    assert!(matches!(
        hit,
        CredentialResolution::Resolved(ResolvedCredential {
            ref token,
            cached_at: Some(1_000_000),
            ..
        }) if token == "tok-1"
    ));

    // refresh: true bypasses cache and overwrites.
    let refreshed = resolve_credential(&ResolveCredentialParams {
        credential: &cached_block,
        env: &BTreeMap::from([("TOK".to_owned(), "tok-2".to_owned())]),
        port: &port,
        subject: "identity work",
        cache_key: Some("identity id-work"),
        refresh: true,
    });
    assert!(matches!(
        refreshed,
        CredentialResolution::Resolved(ResolvedCredential {
            ref token,
            cached_at: None,
            ..
        }) if token == "tok-2"
    ));

    // State & formatting coverage across all branches.
    let cfg_12h = CredentialCacheConfig {
        ttl: Some("12h".to_owned()),
        store: Some(CredentialCacheStore::File),
    };
    assert_eq!(ttl_ms(&cfg_12h), Ok(Some(12 * 3_600_000)));
    assert_eq!(effective_store(&cfg_12h, true), CredentialCacheStore::File);
    assert_eq!(
        effective_store(&CredentialCacheConfig::default(), true),
        CredentialCacheStore::Keychain
    );
    assert_eq!(format_age(45 * 60_000), "45m");
    assert_eq!(format_age(5 * 3_600_000), "5h");
    assert_eq!(format_age(3 * 86_400_000), "3d");

    let empty = describe_cached_credential(&mem_cache, false, "missing", &cfg_12h, 2_000_000);
    assert_eq!(
        format_cached_credential_state(&empty),
        "no cached entry in the file store yet"
    );

    mem_cache.fail_keychain_read.set(true);
    let unreadable = describe_cached_credential(
        &mem_cache,
        true,
        "identity id-work",
        &CredentialCacheConfig::default(),
        2_000_000,
    );
    assert!(
        format_cached_credential_state(&unreadable)
            .starts_with("the keychain store cannot be read here:")
    );

    let entry = mem_cache
        .read(CredentialCacheStore::File, "identity id-work")
        .expect("read")
        .expect("present");
    assert_eq!(cache_age_ms(&entry, entry.fetched_at + 100), 100);
    assert_eq!(is_fresh(&entry, &cfg_12h, entry.fetched_at - 1), Ok(false));

    assert_eq!(
        format_cached_credential_state(&CachedCredentialState::Present {
            store: CredentialCacheStore::File,
            fresh: false,
            age_ms: 0,
            expires_in_ms: Some(12 * 3_600_000),
        }),
        "cached with a timestamp in the future, treated as expired"
    );
    assert_eq!(
        format_cached_credential_state(&CachedCredentialState::Present {
            store: CredentialCacheStore::File,
            fresh: true,
            age_ms: 3 * 3_600_000,
            expires_in_ms: None,
        }),
        "cached 3h ago, no expiry"
    );
    assert_eq!(
        format_cached_credential_state(&CachedCredentialState::Present {
            store: CredentialCacheStore::File,
            fresh: true,
            age_ms: 3 * 3_600_000,
            expires_in_ms: Some(9 * 3_600_000),
        }),
        "cached 3h ago, expires in 9h"
    );
    assert_eq!(
        format_cached_credential_state(&CachedCredentialState::Present {
            store: CredentialCacheStore::File,
            fresh: false,
            age_ms: 14 * 3_600_000,
            expires_in_ms: Some(-2 * 3_600_000),
        }),
        "cached 14h ago, expired 2h ago"
    );

    // Byte serialization parity & strict parser.
    let ser = serialised_for(&entry, "identity id-work");
    let bare = serialised_without_owner(&entry);
    assert_eq!(
        format!(
            r#"{{"owner":"identity id-work",{}"#,
            identity_entry_after_owner(&entry)
        ),
        ser
    );
    assert!(parse_cached_credential(&ser).is_some());
    assert!(parse_cached_credential(&bare).is_some());
    assert!(
        parse_cached_credential(r#"{"token":"t","fetchedAt":1.5,"source":{"env":"X"}}"#).is_none()
    );
    assert!(
        parse_cached_credential(r#"{"token":"t","fetchedAt":1,"source":{"env":"X"},"extra":1}"#)
            .is_none()
    );
    assert!(
        parse_cached_credential(r#"{"token":"","fetchedAt":1,"source":{"env":"X"}}"#).is_none()
    );

    // merge_credential_cache
    assert_eq!(
        merge_credential_cache(&CredentialCacheRequest::default(), None),
        Ok(CacheMergeOutcome::Unchanged)
    );
    assert_eq!(
        merge_credential_cache(
            &CredentialCacheRequest {
                enabled: Some(false),
                ..Default::default()
            },
            Some(&cfg_12h)
        ),
        Ok(CacheMergeOutcome::Remove)
    );
    assert_eq!(
        merge_credential_cache(
            &CredentialCacheRequest {
                ttl: Some("2d".to_owned()),
                ..Default::default()
            },
            Some(&cfg_12h)
        ),
        Ok(CacheMergeOutcome::Set(CredentialCacheConfig {
            ttl: Some("2d".to_owned()),
            store: Some(CredentialCacheStore::File),
        }))
    );
    assert!(
        merge_credential_cache(
            &CredentialCacheRequest {
                ttl: Some("0h".to_owned()),
                ..Default::default()
            },
            None
        )
        .is_err()
    );

    // Keychain args + FileCredentialCache owner isolation & abandoned temp sweep.
    assert_eq!(
        keychain_cache_delete_args("identity work"),
        vec![
            "delete-generic-password",
            "-s",
            KEYCHAIN_CACHE_SERVICE,
            "-a",
            "identity work"
        ]
    );
    assert!(shares_cache_file("identity a@b", "identity a_b"));

    let paths = LayoutPaths::build("/tmp/cache-test");
    let fs = MemoryConfigFs::new();
    let cache_dir = std::path::Path::new(&paths.root).join("credential-cache");
    fs.create_dir_private(&cache_dir).expect("mkdir");
    let dead_temp = cache_dir.join(".tmp-999-11111111-1111-1111-1111-111111111111");
    let alive_temp = cache_dir.join("identity_x.json.777.tmp");
    fs.write_private(&dead_temp, "stale-secret", false)
        .expect("w");
    fs.write_private(&alive_temp, "live-secret", false)
        .expect("w");

    let live_pids = BTreeSet::from([777u32]);
    let is_running = |pid: u32| live_pids.contains(&pid);
    assert!(is_abandoned_temp_file(
        ".tmp-999-11111111-1111-1111-1111-111111111111",
        &is_running
    ));
    assert!(!is_abandoned_temp_file(
        "identity_x.json.777.tmp",
        &is_running
    ));

    let file_cache = FileCredentialCache::new(&fs, &paths, 123, &is_running);
    file_cache
        .write(CredentialCacheStore::File, "identity a@b", &entry)
        .expect("write");
    assert!(fs.read_utf8(&dead_temp).expect("ok").is_none());
    assert!(fs.read_utf8(&alive_temp).expect("ok").is_some());
    assert!(
        file_cache
            .read(CredentialCacheStore::File, "identity a_b")
            .expect("ok")
            .is_none()
    );
    assert!(
        file_cache
            .read(CredentialCacheStore::File, "identity a@b")
            .expect("ok")
            .is_some()
    );

    let owned_entry = file_cache
        .read(CredentialCacheStore::File, "identity a@b")
        .expect("ok")
        .expect("some");
    assert!(is_readable_by_another_owner(&owned_entry, "identity a_b"));
    // Removing colliding owner must preserve a@b's entry.
    file_cache
        .remove(CredentialCacheStore::File, "identity a_b")
        .expect("remove");
    assert!(
        file_cache
            .read(CredentialCacheStore::File, "identity a@b")
            .expect("ok")
            .is_some()
    );
    // Removing own owner deletes it.
    file_cache
        .remove(CredentialCacheStore::File, "identity a@b")
        .expect("remove own");
    assert!(
        file_cache
            .read(CredentialCacheStore::File, "identity a@b")
            .expect("ok")
            .is_none()
    );
}

struct MockLoginPort {
    files: BTreeMap<String, String>,
    keychains: BTreeMap<String, String>,
}

impl LenderLoginPort for MockLoginPort {
    fn read_credentials_file(&self, identity_dir: &str) -> Option<String> {
        self.files.get(identity_dir).cloned()
    }
    fn read_keychain_login(&self, identity_dir: &str) -> Option<String> {
        self.keychains.get(identity_dir).cloned()
    }
}

#[test]
fn lending_logins_rc_artifacts_connectors_tool_surfaces_and_web_search() {
    // 1. parse_stored_login + grace + file-then-keychain fallback
    let nested = r#"{"claudeAiOauth":{"accessToken":"sk-ant-lender","expiresAt":100000}}"#;
    let parsed = parse_stored_login(nested).expect("login");
    assert_eq!(
        parsed,
        LenderLogin {
            token: "sk-ant-lender".to_owned(),
            expires_at: Some(100_000),
        }
    );
    assert!(lender_login_usable(&parsed, 69_999, 30_000));
    assert!(!lender_login_usable(&parsed, 70_000, 30_000));

    let small_exp = LenderLogin {
        token: "t".to_owned(),
        expires_at: Some(10_000),
    };
    assert!(!lender_login_usable(&small_exp, 0, 30_000));

    let login_port = MockLoginPort {
        files: BTreeMap::from([
            (
                "/ids/lender-a".to_owned(),
                r#"{"accessToken":"stale-file"}"#.to_owned(),
            ),
            (
                "/ids/lender-c".to_owned(),
                r#"{"accessToken":"from-file"}"#.to_owned(),
            ),
            (
                "/ids/lender-d".to_owned(),
                r#"{"accessToken":"only-file"}"#.to_owned(),
            ),
            ("/ids/lender-e".to_owned(), "not json".to_owned()),
        ]),
        keychains: BTreeMap::from([
            (
                "/ids/lender-a".to_owned(),
                r#"{"accessToken":"from-keychain"}"#.to_owned(),
            ),
            ("/ids/lender-c".to_owned(), "not json".to_owned()),
            ("/ids/lender-b".to_owned(), nested.to_owned()),
        ]),
    };
    let read = |id: &str| read_lender_login(&login_port, "/ids", id).map(|login| login.token);
    assert_eq!(read("lender-a").as_deref(), Some("from-keychain"));
    assert_eq!(read("lender-b").as_deref(), Some("sk-ant-lender"));
    assert_eq!(read("lender-c").as_deref(), Some("from-file"));
    assert_eq!(read("lender-d").as_deref(), Some("only-file"));
    assert_eq!(read("lender-e"), None);
    assert_eq!(read("lender-f"), None);

    // 2. Grant views, logins_lent_to, rc_controllers_of
    let g_a = vec![IdentityGrant {
        to: "borrower".to_owned(),
        features: vec![
            "remote-control".to_owned(),
            "artifacts".to_owned(),
            "connectors".to_owned(),
            "server-tools".to_owned(),
        ],
        sessions: Some(GrantSessions::Sessions(vec!["cse_1".to_owned()])),
    }];
    let g_b = vec![
        IdentityGrant {
            to: "borrower".to_owned(),
            features: vec!["remote-control".to_owned()],
            sessions: Some(GrantSessions::All),
        },
        IdentityGrant {
            to: "lender-b".to_owned(),
            features: vec!["remote-control".to_owned()],
            sessions: Some(GrantSessions::All),
        },
    ];
    let borrower_tools = BTreeMap::from([("design".to_owned(), "lender-a".to_owned())]);
    let empty_tools = BTreeMap::new();
    let views = vec![
        IdentityGrantView {
            id: "lender-a",
            name: "work",
            grants: &g_a,
            tool_logins: &empty_tools,
        },
        IdentityGrantView {
            id: "lender-b",
            name: "lab",
            grants: &g_b,
            tool_logins: &empty_tools,
        },
        IdentityGrantView {
            id: "borrower",
            name: "guest",
            grants: &[],
            tool_logins: &borrower_tools,
        },
    ];

    let lent = logins_lent_to(&views, "borrower");
    assert_eq!(
        lent,
        vec![
            BorrowedLogin {
                from: "work".to_owned(),
                features: g_a[0].features.clone(),
                sessions: g_a[0].sessions.clone(),
            },
            BorrowedLogin {
                from: "lab".to_owned(),
                features: vec!["remote-control".to_owned()],
                sessions: Some(GrantSessions::All),
            },
        ]
    );
    assert_eq!(
        rc_controllers_of(&views, "borrower", "cse_1"),
        vec![
            RcController {
                identity_id: "lender-a".to_owned(),
                name: "work".to_owned()
            },
            RcController {
                identity_id: "lender-b".to_owned(),
                name: "lab".to_owned()
            },
        ]
    );
    assert_eq!(
        rc_controllers_of(&views, "borrower", "cse_2"),
        vec![RcController {
            identity_id: "lender-b".to_owned(),
            name: "lab".to_owned()
        }]
    );
    assert!(rc_controllers_of(&views, "lender-b", "cse_1").is_empty());
    let unscoped = [
        IdentityGrant {
            to: "borrower".to_owned(),
            features: vec!["remote-control".to_owned()],
            sessions: None,
        },
        IdentityGrant {
            to: "borrower".to_owned(),
            features: vec!["artifacts".to_owned()],
            sessions: Some(GrantSessions::All),
        },
    ];
    for grant in unscoped.chunks(1) {
        let lender = [IdentityGrantView {
            id: "lender-c",
            name: "spare",
            grants: grant,
            tool_logins: &BTreeMap::new(),
        }];
        assert!(rc_controllers_of(&lender, "borrower", "cse_1").is_empty());
    }

    // 3. Artifacts routes, MCP merging, frame owner lookup
    assert_eq!(
        artifact_route_of(Some("GET"), Some("/api/frame/my%20slug/info?x=1")),
        Some(ArtifactRoute::Path {
            slug: "my slug".to_owned()
        })
    );
    assert_eq!(
        artifact_route_of(Some("GET"), Some("/api/frame/contract/latest")),
        None
    );
    assert_eq!(
        artifact_route_of(Some("POST"), Some("/api/frame/deploy/direct")),
        Some(ArtifactRoute::Body)
    );
    assert_eq!(
        artifact_route_of(Some("POST"), Some("/api/artifacts/mcp")),
        Some(ArtifactRoute::Mcp)
    );
    assert_eq!(
        slug_of_frame_body(r#"{"slug":"demo-app"}"#),
        Some("demo-app".to_owned())
    );
    assert_eq!(
        mcp_call_of(r#"{"method":"tools/call","params":{"name":"list_artifacts"}}"#),
        McpCall::List
    );
    assert_eq!(
        mcp_call_of(
            r#"{"method":"tools/call","params":{"name":"read","arguments":{"slug":"s1"}}}"#
        ),
        McpCall::Slug("s1".to_owned())
    );
    assert!(artifact_grant_covers("lender-a", "borrower", &views));
    assert!(!artifact_grant_covers("lender-b", "borrower", &views));

    let own_frames = vec![ArtifactFrameEntry {
        slug: "mine".to_owned(),
        owner_account: None,
        extra: BTreeMap::new(),
    }];
    let lender_sources = vec![ArtifactSource {
        identity_id: "lender-a".to_owned(),
        frames: vec![ArtifactFrameEntry {
            slug: "shared".to_owned(),
            owner_account: None,
            extra: BTreeMap::new(),
        }],
    }];
    assert_eq!(merge_artifact_frames(&own_frames, &lender_sources).len(), 2);
    assert_eq!(
        artifact_owner_of("shared", "borrower", &own_frames, &lender_sources),
        Some("lender-a".to_owned())
    );
    let list_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "content": [
                { "type": "text", "text": "banner" },
                { "type": "text", "text": r#"{"artifacts":[{"slug":"mine","rel":"mine"}]}"# }
            ]
        }
    });
    let merged = merged_artifact_list(
        &list_body,
        &[
            json!({"slug":"mine","rel":"shared-dup"}),
            json!({"slug":"from-lender","rel":"mine"}),
        ],
    )
    .expect("merged");
    let merged_json: Value = serde_json::from_str(
        merged["result"]["content"][1]["text"]
            .as_str()
            .expect("text"),
    )
    .expect("json");
    assert_eq!(merged_json["artifacts"].as_array().expect("arr").len(), 2);
    assert_eq!(merged_json["artifacts"][0]["rel"], "mine");
    assert_eq!(merged_json["artifacts"][1]["slug"], "from-lender");

    // 4. Connectors merging, owner memo, proxy id
    let own_conns = vec![ConnectorEntry {
        id: "srv-1".to_owned(),
        display_name: Some("Own".to_owned()),
        extra: BTreeMap::new(),
    }];
    let merged_conns = merge_connector_lists(
        &own_conns,
        &[ConnectorLenderList {
            identity: "lender-a".to_owned(),
            name: "work".to_owned(),
            data: vec![
                ConnectorEntry {
                    id: "srv-1".to_owned(),
                    display_name: Some("Dup".to_owned()),
                    extra: BTreeMap::new(),
                },
                ConnectorEntry {
                    id: "srv-2".to_owned(),
                    display_name: None,
                    extra: BTreeMap::new(),
                },
            ],
        }],
    );
    assert_eq!(merged_conns.data.len(), 2);
    assert_eq!(
        merged_conns.data[1].display_name.as_deref(),
        Some("srv-2 (work)")
    );
    assert_eq!(
        merged_conns.owners.get("srv-2"),
        Some(&ConnectorOwner::Lent {
            lender_id: "lender-a".to_owned()
        })
    );
    let mut memo = ConnectorOwnersMemo::new();
    memo.learn(
        "borrower",
        "srv-2",
        ConnectorOwner::Lent {
            lender_id: "lender-a".to_owned(),
        },
    );
    assert!(memo.lookup("borrower", "srv-2").is_some());
    memo.remember("borrower", BTreeMap::new());
    assert!(memo.lookup("borrower", "srv-2").is_none());
    assert_eq!(connector_lenders_of(&views, "borrower").len(), 1);
    assert_eq!(
        connector_proxy_server_id("/v1/mcp/srv%2F2/tools/call?foo=1"),
        Some("srv/2".to_owned())
    );

    // 5. Tool surface + web search
    assert_eq!(tool_surface_of_path("/v1/design"), Some("design"));
    assert_eq!(tool_surface_of_path("/v1/designs"), None);
    assert_eq!(
        tool_surface_of_path("/v1/code/webhook-triggers/123?x=1"),
        Some("triggers")
    );
    let selected = select_lending_bearer(&views, &login_port, "/ids", "borrower", "design", 10_000);
    assert_eq!(
        selected,
        Some((
            "from-keychain".to_owned(),
            LentRequest {
                surface: "design".to_owned(),
                borrower: "guest".to_owned(),
                lender: "work".to_owned(),
            }
        ))
    );
    assert!(
        select_lending_bearer(&views, &login_port, "/ids", "borrower", "pages", 10_000).is_none()
    );
    assert_eq!(WEB_SEARCH_BODY_CAP_BYTES, 65_536);
    assert!(is_web_search_request_body(
        r#"{"tools":[{"type":"web_search_20250305","name":"web_search"}]}"#
    ));
    assert!(!is_web_search_request_body(
        r#"{"tools":[{"type":"custom","name":"web_search_20250305"}]}"#
    ));
    assert!(is_web_search_request_body(
        r#"{"tools":[{"type":"web_search_20991231","name":"web_search"}]}"#
    ));
    for other in [
        r#"{"tools":[{"name":"WebSearch","input_schema":{}}]}"#,
        r#"{"messages":[{"role":"user","content":"use web_search_20250305 please"}]}"#,
        r#"{"messages":[{"role":"user","content":"\"type\":\"web_search_20250305\""}],"tools":[]}"#,
        r#"{"tools":"web_search_20250305"}"#,
        "not json",
        "[]",
        "null",
    ] {
        assert!(!is_web_search_request_body(other), "{other}");
    }
}

#[test]
fn a_secret_file_that_cannot_be_read_ends_the_search() {
    let port = MockCredentialPort::new(None);
    port.files.borrow_mut().insert(
        "/secret".to_owned(),
        SecretFileRead::Unreadable("cannot be read (denied)".to_owned()),
    );
    let credential = CredentialBlock {
        target: None,
        sources: vec![
            CredentialSource::File {
                file: "/secret".to_owned(),
            },
            CredentialSource::Literal {
                literal: "another-login".to_owned(),
            },
        ],
        cache: None,
    };
    let resolved = resolve_credential(&ResolveCredentialParams {
        credential: &credential,
        env: &BTreeMap::new(),
        port: &port,
        subject: "provider p",
        cache_key: None,
        refresh: false,
    });
    assert!(
        matches!(&resolved, CredentialResolution::Unavailable { message, .. } if message.ends_with("cannot be read (denied)")),
        "{resolved:?}"
    );
}
