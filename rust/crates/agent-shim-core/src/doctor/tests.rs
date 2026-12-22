use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use crate::check_report::{CommandRunPort, CommandRunResult, ListenerVerdict};
use crate::claude_shim::{ClaudeShimState, PathShadowStatus, ShimMethod};
use crate::config_parse::ParsedUrl;
use crate::identity_records::IdentityRecord;
use crate::usage::rate_limit::{QuotaWindow, UnifiedRateLimit};
use crate::usage::windows::{AccountMetadata, ProviderUsageState, RateLimitState, UsageSnapshot};
use crate::version_discovery::{DiscoveredClaudeBinary, VersionSource};

use super::*;

fn ok_url(_: &str) -> Option<ParsedUrl> {
    Some(ParsedUrl {
        scheme: "https".to_owned(),
        port: String::new(),
    })
}

fn any_tz(tz: &str) -> bool {
    tz == "UTC" || tz == "Europe/London"
}

fn base_file(path: &str) -> DoctorFileInput {
    DoctorFileInput {
        path: path.to_owned(),
        raw: None,
        unreadable: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn minimal_params<'a>(
    env: &'a BTreeMap<String, String>,
    dir_rules: &'a DoctorFileInput,
    global_cfg: &'a DoctorFileInput,
    cat_local: &'a DoctorFileInput,
    active_id: &'a DoctorFileInput,
    bin: &'a DoctorBinaryDiscovery,
    shim: &'a DoctorClaudeShimInput,
    path_res: &'a DoctorPathResolution,
    headroom_state: &'a DoctorFileInput,
) -> RunDoctorParams<'a> {
    RunDoctorParams {
        env,
        is_time_zone: &any_tz,
        parse_url: &ok_url,
        installed_claude_versions: None,
        credential_cache: None,
        chatgpt_sign_in: None,
        identities: &[],
        farm_links: None,
        usage_snapshots: None,
        config_profiles: &[],
        providers: &[],
        provider_aliases: None,
        probe_base_urls: None,
        catalogue_redirects: None,
        rename_journals: None,
        unreachable_identities: None,
        identity_records: None,
        directory_rules: dir_rules,
        global_config: global_cfg,
        models: None,
        model_targets: None,
        route_overrides: None,
        route_override_target_ports: None,
        categories_local: cat_local,
        active_identity: active_id,
        binary_discovery: bin,
        claude_shim: shim,
        path_resolution: path_res,
        root_path: "/home/alice/.agent-shim",
        run: None,
        platform: "linux",
        headroom: DoctorHeadroomInput {
            state: headroom_state.clone(),
            is_running: &|_| false,
            allowlist: None,
        },
        front_door: None,
    }
}

#[test]
fn parse_allowlist_file_handles_comments_unicode_separators_and_urls() {
    let input = concat!(
        "\u{FEFF}# leading comment\n",
        "http://127.0.0.1:41000, https://api.example.com/v1\t# inline comment\n",
        "http://example.com#frag\r\n",
        "[::1]\n",
        "api.internal\n",
        "bad:8080\n",
        "ftp://ignored.invalid\n",
        "http://bad host\n",
        "ws://[2001:db8::1]:9000/ws\u{2028}wss://stream.example.org\n",
    );
    let parsed = parse_allowlist_file(input);
    assert_eq!(
        parsed,
        vec![
            "http://127.0.0.1:41000",
            "https://api.example.com/v1",
            "http://example.com#frag",
            "[::1]",
            "api.internal",
            "ws://[2001:db8::1]:9000/ws",
            "wss://stream.example.org",
        ]
    );

    let reordered = "https://api.example.com/v1\nhttp://127.0.0.1:41000\n";
    let ordered = "http://127.0.0.1:41000\nhttps://api.example.com/v1\n";
    assert_eq!(hash_allowlist_file(reordered), hash_allowlist_file(ordered));
}

#[test]
fn headroom_daemon_identity_and_drift_diagnostics() {
    let sock = "/home/user/.agent-shim/headroom/123.sock";
    assert_eq!(
        daemon_identity(
            Some(
                "uv tool run headroom proxy --uds /home/user/.agent-shim/headroom/123.sock --allowed-base-urls-file /a"
            ),
            sock
        ),
        DaemonIdentity::ThisRelease
    );
    assert_eq!(
        daemon_identity(Some(&format!("headroom proxy --uds={sock}")), sock),
        DaemonIdentity::EarlierRelease
    );
    assert_eq!(
        daemon_identity(Some("python3 -m http.server"), sock),
        DaemonIdentity::NotHeadroom
    );
    assert_eq!(daemon_identity(None, sock), DaemonIdentity::Unreadable);

    assert!(is_moving_git_source(
        "git+https://github.com/org/repo.git@main"
    ));
    assert!(is_moving_git_source("git+https://github.com/org/repo.git"));
    let sha = "0123456789abcdef0123456789abcdef01234567";
    assert!(!is_moving_git_source(&format!(
        "git+https://github.com/org/repo.git@{sha}"
    )));
    assert_eq!(
        pinned_git_commit(&format!("git+https://github.com/org/repo.git@{sha}")),
        Some(sha.to_owned())
    );
    assert_eq!(
        parse_installed_commit(&format!(r#"{{"vcs_info":{{"commit_id":"{sha}"}}}}"#)),
        Some(sha.to_owned())
    );

    let origins = vec!["http://127.0.0.1:41000".to_owned()];
    let content = "http://127.0.0.1:39999\n";
    let drift = diagnose_allowlist_drift(&origins, Some(content), Some("stalehash"), None)
        .expect("expected drift");
    let described =
        describe_allowlist_drift(&drift, "/tmp/allowlist.txt", None, "/tmp/headroom.log");
    assert!(described.contains("lacks http://127.0.0.1:41000"));
    assert!(described.contains("still lists http://127.0.0.1:39999"));
    assert!(described.contains("not running"));

    let legacy_hash = earlier_release_allowlist_hash(
        &[json!({ "kind": "http", "baseUrl": "https://z.example/api" })],
        Some("http://127.0.0.1:41000"),
    );
    assert!(!legacy_hash.is_empty());
}

#[test]
fn parse_siwc_file_and_models_findings_cover_errors_and_warnings() {
    let valid_raw = json!({
        "registeredClientId": "cid_1",
        "grant": {
            "clientId": "cid_1",
            "sub": "sub_1",
            "email": "u@example.com",
            "idToken": "id_tok",
            "accessToken": "acc_tok",
            "refreshToken": "ref_tok",
            "scopes": [SIWC_PLAN_SCOPE],
            "expiresAt": 1_800_000_000_000.0
        }
    })
    .to_string();
    let parsed = parse_siwc_file(&valid_raw, "/p/siwc.json").expect("valid siwc");
    assert_eq!(parsed.registered_client_id.as_deref(), Some("cid_1"));
    assert!(parse_siwc_file("{bad", "/p/siwc.json").is_err());
    assert!(parse_siwc_file(r#"{"unexpected":1}"#, "/p/siwc.json").is_err());

    let models = json!({
        "virtual": {
            "opus": { "mode": "cheapest", "members": ["missing/m1", "claude-sonnet-4-5", "claude-sonnet-4-20250514", "family:unknown"] },
            "auto": { "members": ["a/claude-haiku-3-5"] },
            "c1": { "members": ["c2"] },
            "c2": { "members": ["c1"] },
            "acctBad": { "members": ["acct:ghost/m1"] }
        },
        "tiers": { "sonnet": "missing-prov/m" },
        "same": [["a/claude-haiku-3-5", "b/gpt-4o"]],
        "distinct": [["a/claude-haiku-3-5", "b/gpt-4o"]],
        "hide": ["z/m1"],
        "show": ["z/m1"]
    });
    let provs = vec!["a".to_owned(), "b".to_owned(), "z".to_owned()];
    let idents = vec!["work".to_owned()];
    let targets = vec!["a/claude-haiku-3-5".to_owned()];
    let mf = models_findings(&models, &provs, &idents, Some(&targets));
    assert!(mf.iter().any(|f| f.message.contains("reserved name")));
    assert!(mf.iter().any(|f| f.message.contains("virtual model cycle")));
    assert!(mf.iter().any(|f| f.message.contains("no prices are set")));
    assert!(mf.iter().any(|f| f.message.contains("Tier sonnet")));
    assert!(
        mf.iter()
            .any(|f| f.message.contains("both hidden and in the show-only list"))
    );
    assert!(mf.iter().any(|f| {
        f.message
            .contains("no target the providers offer belongs to that family")
    }));
}

#[test]
fn pool_shared_logins_and_window_reads_and_frontdoor_ps() {
    let mut accounts = BTreeMap::new();
    accounts.insert(
        "work-1".to_owned(),
        AccountMetadata {
            account_uuid: Some("acct-1".to_owned()),
            organization_uuid: Some("org-1".to_owned()),
            email_address: Some("a@example.com".to_owned()),
            ..Default::default()
        },
    );
    accounts.insert(
        "work-2".to_owned(),
        AccountMetadata {
            account_uuid: Some("acct-1".to_owned()),
            organization_uuid: Some("org-1".to_owned()),
            ..Default::default()
        },
    );
    let shared = shared_login_members(&["work-1".to_owned(), "work-2".to_owned()], |id| {
        accounts.get(id)
    });
    assert_eq!(shared.len(), 1);
    assert!(describe_shared_login_members("main", &shared[0]).contains("a@example.com"));

    let mut snap_providers = BTreeMap::new();
    snap_providers.insert(
        "anthropic".to_owned(),
        ProviderUsageState {
            rate_limit: Some(RateLimitState {
                observed_at: "2026-12-16T10:00:00Z".to_owned(),
                headers: BTreeMap::new(),
                unified: Some(UnifiedRateLimit {
                    five_hour: Some(QuotaWindow {
                        utilization: Some(0.1),
                        resets_at: None,
                        status: None,
                        grace_utilization: None,
                    }),
                    ..Default::default()
                }),
                plan_windows_unavailable_at: None,
            }),
            ..Default::default()
        },
    );
    let snap = UsageSnapshot {
        identity: "work".to_owned(),
        updated_at: "2026-12-16T10:00:00Z".to_owned(),
        account: None,
        providers: snap_providers,
    };
    let windows = received_windows(Some(&snap)).expect("has windows");
    assert!(windows.contains(&QuotaWindowName::FiveHour));
    assert!(!windows.contains(&QuotaWindowName::SevenDay));

    let pids = parse_front_door_supervisor_pids(
        "  10 /usr/bin/node /a __frontdoor-supervisor\n  11 grep __frontdoor-supervisor-ish\n  5 agent-shim __frontdoor-supervisor\n",
    );
    assert_eq!(pids, vec![5, 10]);

    let liveness = front_door_liveness_from_ps(
        &PsRun {
            status: Some(0),
            stdout: "10 S agent-shim __frontdoor-supervisor\n20 Z agent-shim __frontdoor-supervisor\n",
            stderr: "",
            error: None,
        },
        &[10, 20, 30],
    );
    assert_eq!(liveness.doors, BTreeSet::from([10]));
    assert!(liveness.unknown.is_empty());

    let too_large = front_door_liveness_from_ps(
        &PsRun {
            status: Some(1),
            stdout: "",
            stderr: "ps: process id too large: 99999999\n",
            error: None,
        },
        &[99_999_999],
    );
    assert!(too_large.doors.is_empty());
    assert!(too_large.unknown.is_empty());
}

struct MockRunner;

impl CommandRunPort for MockRunner {
    fn run(&self, _file: &str, _args: &[&str]) -> CommandRunResult {
        CommandRunResult {
            status: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

#[test]
fn run_doctor_and_format_report_clean_and_failing_cases() {
    let env = BTreeMap::new();
    let dir_rules = base_file("/h/directory-rules.json");
    let global_cfg = base_file("/h/config.json");
    let cat_local = base_file("/h/categories.local.json");
    let active_id = base_file("/h/active-identity");
    let bin = DoctorBinaryDiscovery::Ok(DiscoveredClaudeBinary {
        path: "/usr/local/bin/claude".to_owned(),
        source: VersionSource::VersionsDir,
        version: Some("2.1.335".to_owned()),
    });
    let shim = DoctorClaudeShimInput {
        state: None,
        target_exists: false,
        problem: None,
    };
    let path_res = DoctorPathResolution {
        own_executable_path: "/usr/local/bin/agent-shim".to_owned(),
        agent_shim: PathShadowStatus::Ok,
        claude: None,
    };
    let hr_state = base_file("/h/headroom/state.json");

    let clean_report = run_doctor(&minimal_params(
        &env,
        &dir_rules,
        &global_cfg,
        &cat_local,
        &active_id,
        &bin,
        &shim,
        &path_res,
        &hr_state,
    ));
    assert!(clean_report.ok);
    let formatted = format_doctor_report(&clean_report);
    assert_eq!(
        formatted.last().map(String::as_str),
        Some("All checks passed.")
    );
    assert!(!formatted.iter().any(|l| l == "Front door:"));

    // Shadowed binary + duplicate identities + duplicate front door supervisors
    let bad_path = DoctorPathResolution {
        own_executable_path: "/usr/local/bin/agent-shim".to_owned(),
        agent_shim: PathShadowStatus::Shadowed {
            by: "/opt/old/agent-shim".to_owned(),
        },
        claude: Some(PathShadowStatus::NotOnPath),
    };
    let bad_shim = DoctorClaudeShimInput {
        state: Some(ClaudeShimState {
            target_path: "/usr/local/bin/claude".to_owned(),
            method: ShimMethod::Hardlink,
            installed_at_ms: 1.0,
        }),
        target_exists: false,
        problem: None,
    };
    let mut bad_env = BTreeMap::new();
    bad_env.insert("CLAUDE_USE_FOO".to_owned(), "bar".to_owned());

    let dup_records = DoctorIdentityRecordsInput {
        all: vec![
            IdentityRecord {
                id: "id-1".to_owned(),
                name: Some("dup".to_owned()),
            },
            IdentityRecord {
                id: "id-2".to_owned(),
                name: Some("dup".to_owned()),
            },
        ],
        displaced: vec![],
        name_renames: vec![],
        stray_name_rename_files: vec![],
    };

    let codex_ident = DoctorIdentityInput {
        name: "cx".to_owned(),
        id: "cx".to_owned(),
        path: "/h/identities/cx/identity.json".to_owned(),
        raw: Some(r#"{"name":"cx","agent":"codex"}"#.to_owned()),
        unreadable: None,
        farm_root: "/h/identities/cx".to_owned(),
        credentials_file_present: false,
        account: None,
    };
    let idents = [codex_ident];
    let provs = [DoctorProviderInput {
        name: "legacy".to_owned(),
        path: "/h/providers/legacy.json".to_owned(),
        raw: Some(r#"{"baseUrl":"https://api.z.ai","tokenEnv":"Z_KEY"}"#.to_owned()),
        unreadable: None,
    }];
    let bad_active = DoctorFileInput {
        path: "/h/active-identity".to_owned(),
        raw: Some("missing-id\n".to_owned()),
        unreadable: None,
    };
    let tcp_hr = DoctorFileInput {
        path: "/h/headroom/state.json".to_owned(),
        raw: Some(r#"{"port":1234}"#.to_owned()),
        unreadable: None,
    };

    let runner = MockRunner;
    let probe = |targets: &[(&str, u64)]| vec![ListenerVerdict::Ok; targets.len()];

    let mut params = minimal_params(
        &bad_env,
        &dir_rules,
        &global_cfg,
        &cat_local,
        &bad_active,
        &bin,
        &bad_shim,
        &bad_path,
        &tcp_hr,
    );
    params.identities = &idents;
    params.providers = &provs;
    params.identity_records = Some(&dup_records);
    params.root_path = "/home/alice/.claude-use";
    params.platform = "darwin";
    params.run = Some(&runner);
    params.probe_base_urls = Some(&probe);
    params.front_door = Some(DoctorFrontDoorInput {
        state: DoctorFileInput {
            path: "/h/frontdoor/state.json".to_owned(),
            raw: Some(r#"{"protocol":12,"supervisorPid":101}"#.to_owned()),
            unreadable: None,
        },
        supervisors: FrontDoorSupervisorListing::Ok {
            pids: vec![101, 202],
        },
        live_sessions: vec![],
        draining: vec![],
        listeners: Some(vec![FrontDoorListenerReading {
            listener: FrontDoorListenerKind::Provider,
            port: 8080,
            ok: true,
            reason: None,
            elapsed_ms: 4.2,
        }]),
        rc_self_host_mint: Some(RcSelfHostMintFacts {
            attributable: false,
            holders: Some(0),
        }),
    });

    let report = run_doctor(&params);
    assert!(!report.ok);
    let json = doctor_report_to_json(&report);
    assert_eq!(json["ok"], json!(false));
    let lines = format_doctor_report(&report);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("`agent-shim` on PATH resolves to /opt/old/agent-shim"))
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("Identity name \"dup\" is claimed by more than one identity"))
    );
    assert!(lines.iter().any(|l| l.contains("valid Codex identity")));
    assert!(
        lines
            .iter()
            .any(|l| l.contains("uses tokenEnv, which a credential block replaced"))
    );
    assert!(lines.iter().any(|l| l.contains("TCP-port state record")));
    assert!(
        lines
            .iter()
            .any(|l| l.contains("Kill") || l.contains("kill 202"))
    );
    assert!(lines.iter().any(|l| l.contains("check(s) failed.")));
}

#[test]
fn a_finding_writes_its_keys_in_the_order_the_typescript_does() {
    let finding = |subject_precedes_message| DoctorFinding {
        section: DoctorSection::Identity,
        subject: Some("work".to_owned()),
        severity: DoctorSeverity::Warn,
        message: "m".to_owned(),
        subject_precedes_message,
    };
    assert_eq!(
        finding(false).to_json().to_string(),
        r#"{"section":"identity","severity":"warn","message":"m","subject":"work"}"#
    );
    assert_eq!(
        finding(true).to_json().to_string(),
        r#"{"section":"identity","severity":"warn","subject":"work","message":"m"}"#
    );
    let without = DoctorFinding {
        subject: None,
        ..finding(false)
    };
    assert_eq!(
        without.to_json().to_string(),
        r#"{"section":"identity","severity":"warn","message":"m"}"#
    );
}
