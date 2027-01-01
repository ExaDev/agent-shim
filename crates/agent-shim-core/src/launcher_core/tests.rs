use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::config_parse::split_url;
use crate::config_store::{ConfigFs, MemoryConfigFs};
use crate::credentials::CredentialTarget;
use crate::paths::LayoutPaths;
use crate::resolve::walk::CascadeInput;
use crate::usage::pick::{Candidate, CandidateClass, MovedOff, ScoreWindow};
use crate::usage::rate_limit::{QuotaWindow, UnifiedRateLimit};
use crate::usage::windows::{
    AccountMetadata, PlanClass, ProviderAccount, ProviderQuota, ProviderQuotaWindow,
    ProviderUsageState, RateLimitState, UsageSnapshot,
};

use super::argv::{
    ConflictingIdentityError, ProviderArg, check_native_launch_conflicts, parse_launcher_argv,
    split_extra_flags,
};
use super::catalogue::{
    CandidateFetchAttempt, CatalogueModel, catalogue_headers, catalogue_matches_settings,
    catalogue_settings_fingerprint, catalogue_settings_text, catalogue_urls,
    evaluate_catalogue_responses, filter_catalogue, holds_unsafe_character, parse_catalogue_body,
    parse_catalogue_cache, parse_catalogue_settings, quoted_for_log,
};
use super::claude_session::{
    ClaudeConversation, InitialConversationOutcome, ResumeTarget, SupervisedLaunch,
    combine_caller_settings, context_tokens_of_transcript, has_settings_argument,
    initial_conversation_of, latest_conversation_id, merge_settings, project_dir_name_of,
    resume_target_of, resumed_context_tokens, with_conversation, with_launcher_settings,
    with_supervision,
};
use super::claude_subcommand::is_claude_subcommand;
use super::cli_override::{BuildCliOverrideParams, CliOverrideError, build_cli_override};
use super::farm::{
    CarryOverParams, ClassificationPair, FarmConflictChoice, FarmFs, FarmNodeKind, MemoryFarmFs,
    RecoverFarmParams, ResolveFarmConflictsParams, ResyncFarmError, ResyncFarmParams, carry_over,
    dangling_farm_links, manifest_with_identity, read_farm_manifest, recover_farm,
    resolve_farm_conflicts, resync_farm,
};
use super::flags::{
    BuildEnvParams, FrontDoorUpRef, HeadroomUpRef, HoldKey, HoldOutcome, HoldPort,
    IdentityCredentialRef, LaunchFlagOverrides, LaunchHold, ResolveLaunchFlagsParams,
    ResolvedProviderRef, build_argv, build_env, build_flag_args,
    capability_from_proxy_authorization, checked_proxy_bypass, connect_proxy_url,
    hold_before_launch, is_live_capability, resolve_launch_flags, session_name_from_args,
};
use super::identity::{
    ConfigProfileDecisionSource, DecideConfigProfileParams, DecideIdentityParams,
    IdentityDecisionSource, LoadCascadeSourcesParams, MemberProviderOutcome, MemberProviderParams,
    decide_config_profile, decide_identity, load_cascade_sources, resolve_member_provider,
};
use super::launch_records::{
    LaunchRecordOwner, launch_identities_of, live_launches_on, register_launch, unregister_launch,
};
use super::lock::{AcquireIdentityLockParams, IdentityLockError, acquire_identity_lock};
use super::model_picker::{provider_model_rows, routed_model_rows};
use super::picker::{
    PickerFacts, PickerReason, PickerRowFacts, PickerSelection, PoolPickOutcome, decide_picker,
    is_unattended_launch, picker_label,
};
use super::report::{
    BillingFacts, DecisionFacts, DiagnosticLevel, LastRanAs, LaunchPoolDecision, RoutingFacts,
    ansi_style, decision_rows, diagnostic_lines, farm_row, note_row, pinned_version_row,
    plain_style, render_report, routing_rows, styled_diagnostic,
};

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|x| (*x).to_owned()).collect()
}

fn default_classifications() -> Value {
    crate::classify::shipped_map()
}

fn always_utc(tz: &str) -> bool {
    tz == "UTC" || tz == "Europe/London"
}

#[test]
fn argv_parses_positional_flags_terminator_and_conflicts() {
    let parsed = parse_launcher_argv(&s(&[
        "@work",
        "--config-profile=strict",
        "--provider",
        "zai",
        "--no-headroom",
        "--share",
        "knowledge/skills",
        "--hide=history/debug",
        "--category",
        "history=true",
        "--delay=2s",
        "--",
        "--provider",
        "ignored",
        "@later",
    ]))
    .expect("valid argv");

    assert_eq!(parsed.identity.as_deref(), Some("work"));
    assert_eq!(parsed.config_profile.as_deref(), Some("strict"));
    assert_eq!(parsed.provider, Some(ProviderArg::Named("zai".to_owned())));
    assert_eq!(parsed.headroom, Some(false));
    assert_eq!(parsed.delay.as_deref(), Some("2s"));
    assert_eq!(parsed.share_flags, vec!["knowledge/skills"]);
    assert_eq!(parsed.hide_flags, vec!["history/debug"]);
    assert_eq!(parsed.category_flags, vec!["history=true"]);
    assert_eq!(parsed.rest, vec!["--", "--provider", "ignored", "@later"]);

    let dangling = parse_launcher_argv(&s(&["--provider", "--", "-p"])).expect("dangling flag");
    assert!(dangling.provider.is_none());
    assert_eq!(dangling.rest, vec!["--provider", "--", "-p"]);

    let err = parse_launcher_argv(&s(&["@work", "--identity", "personal"])).unwrap_err();
    assert_eq!(
        err,
        ConflictingIdentityError {
            positional: "work".to_owned(),
            flag: "personal".to_owned(),
        }
    );

    assert_eq!(
        split_extra_flags(Some("  --print   --verbose  ")),
        vec!["--print", "--verbose"]
    );
    assert!(split_extra_flags(Some("   ")).is_empty());

    let native = parse_launcher_argv(&s(&["--native", "--wait"])).expect("native parse");
    let conflict = check_native_launch_conflicts(&native).unwrap_err();
    assert_eq!(conflict.conflicts, vec!["--[no-]wait"]);
}

#[test]
fn cli_override_expands_all_and_validates_entries() {
    let mut env = BTreeMap::new();
    env.insert(
        "AGENT_SHIM_CATEGORY_OVERRIDE".to_owned(),
        "all=true,settings=false".to_owned(),
    );
    env.insert(
        "AGENT_SHIM_ENTRY_OVERRIDE".to_owned(),
        "knowledge/a=false".to_owned(),
    );
    let ov = build_cli_override(&BuildCliOverrideParams {
        env: &env,
        provider_flag: Some("zai"),
        category_flags: &s(&["history=false"]),
        share_flags: &s(&["knowledge/a"]),
        hide_flags: &s(&["runtime/cache"]),
    })
    .expect("valid override")
    .expect("non-empty");

    let cats = ov.categories.as_ref().unwrap();
    assert_eq!(cats["knowledge"], json!(true));
    assert_eq!(cats["history"], json!(false));
    assert_eq!(cats["settings"], json!(false));
    assert!(cats.get("runtime").is_none());

    let ents = ov.entries.as_ref().unwrap();
    assert_eq!(ents["knowledge/a"], json!(true));
    assert_eq!(ents["runtime/cache"], json!(false));
    assert_eq!(ov.launch.unwrap()["provider"], json!("zai"));

    let bad_cat = build_cli_override(&BuildCliOverrideParams {
        env: &BTreeMap::new(),
        provider_flag: None,
        category_flags: &s(&["secret=true"]),
        share_flags: &[],
        hide_flags: &[],
    })
    .unwrap_err();
    assert!(matches!(bad_cat, CliOverrideError::InvalidCategory(c) if c == "secret"));

    let bad_entry = build_cli_override(&BuildCliOverrideParams {
        env: &BTreeMap::new(),
        provider_flag: None,
        category_flags: &[],
        share_flags: &s(&["missing-category"]),
        hide_flags: &[],
    })
    .unwrap_err();
    assert!(matches!(bad_entry, CliOverrideError::InvalidEntryKey(_)));
}

#[test]
fn claude_subcommand_and_session_rewriting() {
    assert!(is_claude_subcommand(&s(&["mcp", "list"])));
    assert!(is_claude_subcommand(&s(&[
        "--dangerously-skip-permissions",
        "daemon"
    ])));
    assert!(is_claude_subcommand(&s(&[
        "--model", "opus", "plugin", "list"
    ])));
    assert!(!is_claude_subcommand(&s(&["--debug", "plugin", "list"])));
    assert!(!is_claude_subcommand(&s(&["--", "mcp"])));

    assert_eq!(project_dir_name_of("/tmp/my repo"), "-tmp-my-repo");
    assert_eq!(
        resume_target_of(&s(&["--resume", "abc-123"])),
        Some(ResumeTarget::Id("abc-123".to_owned()))
    );
    assert_eq!(resume_target_of(&s(&["-c"])), Some(ResumeTarget::Latest));
    assert_eq!(resume_target_of(&s(&["--resume"])), None);

    let transcript = "{\"type\":\"user\"}\n{\"type\":\"assistant\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":5}}}\n";
    assert_eq!(context_tokens_of_transcript(transcript), Some(35.0));

    let farm_fs = MemoryFarmFs::new();
    farm_fs.set_clock_ms(10.0);
    farm_fs
        .write_file_utf8("/chome/projects/-proj/old.jsonl", "")
        .unwrap();
    farm_fs.set_clock_ms(50.0);
    farm_fs
        .write_file_utf8("/chome/projects/-proj/new.jsonl", transcript)
        .unwrap();
    assert_eq!(
        latest_conversation_id(&farm_fs, "/chome", "/proj")
            .unwrap()
            .as_deref(),
        Some("new")
    );
    assert_eq!(
        resumed_context_tokens(&farm_fs, "/chome", "/proj", &s(&["-c"])).unwrap(),
        Some(35.0)
    );

    let conv = with_conversation(
        &s(&["-c", "-p", "--", "--resume"]),
        ClaudeConversation::Start,
        "sid-1",
    );
    assert_eq!(conv, vec!["-p", "--session-id", "sid-1", "--", "--resume"]);

    let sup = with_supervision(
        &s(&["--model", "sonnet", "hello"]),
        &SupervisedLaunch {
            session_id: "sid-2".to_owned(),
            conversation_id: None,
            conversation: Some(ClaudeConversation::Resume),
            model: Some("glm-5".to_owned()),
            ..Default::default()
        },
    );
    assert_eq!(sup, vec!["hello", "--resume", "sid-2", "--model", "glm-5"]);

    assert!(has_settings_argument(&s(&["--settings={\"a\":1}"])));
    let combined = combine_caller_settings(
        &s(&[
            "--settings",
            "{\"hooks\":{\"PreToolUse\":[\"a\"]},\"keep\":1}",
        ]),
        "{\"hooks\":{\"PreToolUse\":[\"b\"],\"Stop\":[\"c\"]}}",
        &|_| Ok(None),
    )
    .expect("combine settings");
    let combined_val: Value = serde_json::from_str(&combined).unwrap();
    assert_eq!(combined_val["keep"], json!(1));
    assert_eq!(combined_val["hooks"]["PreToolUse"], json!(["a", "b"]));

    assert!(merge_settings(&[Some("{\"a\":1}"), Some("{\"a\":2}")]).is_err());
    assert!(matches!(
        initial_conversation_of(&s(&["-p"]), &|| "new".to_owned(), &|| Ok(None)).unwrap(),
        InitialConversationOutcome::Unsupervisable { .. }
    ));

    let wl = with_launcher_settings(&s(&["--settings", "old", "hi"]), Some("{\"a\":1}"));
    assert_eq!(wl, vec!["hi", "--settings", "{\"a\":1}"]);
}

#[test]
fn flags_proxy_bypass_capability_env_and_hold() {
    let mut env = BTreeMap::new();
    env.insert("AGENT_SHIM_SKIP_PERMISSIONS".to_owned(), "0".to_owned());
    env.insert("AGENT_SHIM_DELAY".to_owned(), "1500ms".to_owned());
    let cascade = json!({ "skipPermissions": true, "headroom": true });
    let resolved = resolve_launch_flags(&ResolveLaunchFlagsParams {
        cascade_launch: Some(&cascade),
        flags: Some(&LaunchFlagOverrides {
            remote_control: Some(true),
            ..Default::default()
        }),
        env: &env,
    })
    .expect("flags resolve");
    assert!(!resolved.skip_permissions);
    assert!(resolved.remote_control);
    assert!(resolved.headroom);
    assert!(resolved.track_usage);
    assert_eq!(resolved.delay_ms, 1500);

    assert_eq!(
        session_name_from_args(&s(&["-n", "first", "--name=second", "--", "-n", "x"])).as_deref(),
        Some("second")
    );
    assert_eq!(
        build_flag_args(true, true, Some("demo")),
        vec!["--dangerously-skip-permissions", "--remote-control=demo"]
    );
    assert_eq!(
        build_argv(&s(&["--a"]), &s(&["--extra"]), &s(&["prompt"])),
        vec!["--a", "--extra", "prompt"]
    );

    assert!(checked_proxy_bypass(&s(&["anthropic.com"]), "launch.proxyBypass").is_err());
    assert!(checked_proxy_bypass(&s(&["api.anthropic.com"]), "launch.proxyBypass").is_err());
    let ok_bypass = checked_proxy_bypass(
        &s(&["Custom.Local", "custom.local"]),
        "AGENT_SHIM_PROXY_BYPASS",
    )
    .unwrap();
    assert_eq!(ok_bypass, vec!["custom.local"]);

    let url = connect_proxy_url(8443, "tok+a/b=c");
    assert_eq!(url, "http://agent-shim:tok%2Ba%2Fb%3Dc@127.0.0.1:8443");
    let raw_auth = format!("Basic {}", "YWdlbnQtc2hpbTp0b2srYS9iPWM=");
    assert_eq!(
        capability_from_proxy_authorization(&raw_auth).as_deref(),
        Some("tok+a/b=c")
    );
    assert!(is_live_capability("secret-a", &["other", "secret-a"]));
    assert!(!is_live_capability("wrong", &["other", "secret-a"]));

    let mut base_env = BTreeMap::new();
    base_env.insert("ANTHROPIC_API_KEY".to_owned(), "stale".to_owned());
    base_env.insert("NO_PROXY".to_owned(), "corp.internal".to_owned());
    let prov_def = json!({
        "kind": "http",
        "displayName": "ZAI",
        "baseUrl": "https://api.z.ai",
        "env": { "CUSTOM_VAR": "1" },
        "credential": { "target": "bearer", "sources": [{ "env": "K" }] }
    });
    let mut tiers = BTreeMap::new();
    tiers.insert("opus".to_owned(), "z/glm".to_owned());
    let child_env = build_env(&BuildEnvParams {
        base_env: &base_env,
        config_dir_escape_hatch: false,
        identity_id: Some("work-id"),
        identities_dir: "/home/u/.agent-shim/identities",
        provider: Some(ResolvedProviderRef {
            name: "zai",
            definition: &prov_def,
        }),
        identity_credential: Some(IdentityCredentialRef {
            target: CredentialTarget::Bearer,
            token: "id-tok",
        }),
        frontdoor: Some(FrontDoorUpRef {
            port: 9001,
            connect_port: 9002,
            trust_bundle_path: "/ca.pem",
            session_token: "cap-1",
        }),
        headroom: Some(HeadroomUpRef { project_id: "proj" }),
        session_id: "sess-1",
        remote_control: false,
        tier_models: Some(&tiers),
        proxy_bypass: &ok_bypass,
        statusline: None,
    });
    assert_eq!(
        child_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some("/home/u/.agent-shim/identities/work-id")
    );
    assert!(!child_env.contains_key("ANTHROPIC_API_KEY"));
    assert_eq!(
        child_env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str),
        Some("agent-shim-provider-session")
    );
    assert_eq!(
        child_env
            .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
            .map(String::as_str),
        Some("z/glm")
    );
    assert_eq!(
        child_env.get("NO_PROXY").map(String::as_str),
        Some("corp.internal,127.0.0.1,localhost,::1,custom.local")
    );
    assert!(child_env.contains_key("AGENT_SHIM_INJECTED"));

    struct FakeHold;
    impl HoldPort for FakeHold {
        fn attended(&self) -> bool {
            true
        }
        fn sleep(&self, _ms: u64) {}
        fn wait_for_key(&self) -> HoldKey {
            HoldKey::Interrupt
        }
    }
    let mut infos = Vec::new();
    let outcome = hold_before_launch(
        &LaunchHold {
            delay_ms: 0,
            pause: true,
        },
        Some(&FakeHold),
        &mut |msg| infos.push(msg.to_owned()),
    );
    assert_eq!(outcome, HoldOutcome::Cancelled);
    assert_eq!(infos.len(), 1);
}

#[test]
fn identity_cascade_picker_catalogue_and_model_picker() {
    let mut env = BTreeMap::new();
    env.insert("CLAUDE_CONFIG_DIR".to_owned(), "/custom".to_owned());
    let esc = decide_identity(&DecideIdentityParams {
        env: &env,
        argv0_identity: None,
        directory_pinned_identity: Some("work"),
        read_active_identity_file: &|| Some("persisted".to_owned()),
    })
    .unwrap();
    assert!(esc.config_dir_escape_hatch);
    assert_eq!(
        esc.source,
        Some(IdentityDecisionSource::ConfigDirEscapeHatch)
    );

    let argv_win = decide_identity(&DecideIdentityParams {
        env: &env,
        argv0_identity: Some("pool:main"),
        directory_pinned_identity: None,
        read_active_identity_file: &|| None,
    })
    .unwrap();
    assert_eq!(argv_win.pool.as_deref(), Some("main"));
    assert_eq!(argv_win.superseded_config_dir.as_deref(), Some("/custom"));

    let prof = decide_config_profile(&DecideConfigProfileParams {
        env: &BTreeMap::new(),
        cli_flag_config_profile: None,
        directory_rule_config_profile: Some("team"),
        identity_default_config_profile: Some("personal"),
        global_default_config_profile: None,
    });
    assert_eq!(prof.name.as_deref(), Some("team"));
    assert_eq!(prof.source, ConfigProfileDecisionSource::DirectoryRule);

    let mem_cfg = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/home/u/.agent-shim");
    mem_cfg
        .write_utf8(
            std::path::Path::new("/home/u/.agent-shim/identities/work/identity.json"),
            r#"{"name":"work","provider":"broken"}"#,
        )
        .unwrap();
    mem_cfg
        .write_utf8(
            std::path::Path::new("/home/u/.agent-shim/providers/broken.json"),
            "{not json",
        )
        .unwrap();
    let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &mem_cfg,
        paths: &paths,
        home: "/home/u",
        cwd: "/home/u/repo",
        is_time_zone: &always_utc,
        is_readable: &|_| true,
        base_config_profile: None,
        cli_override: None,
    })
    .unwrap();
    assert!(loaded.levels.is_empty());

    let prov_outcome = resolve_member_provider(&MemberProviderParams {
        fs: &mem_cfg,
        paths: &paths,
        env: &BTreeMap::new(),
        member: "work",
        cli_provider: None,
        cli_flag_config_profile: None,
        directory_rule_config_profile: None,
        global_default_config_profile: None,
        home: "/home/u",
        cwd: "/home/u/repo",
        is_time_zone: &always_utc,
        is_readable: &|_| true,
        parse_url: &split_url,
    })
    .unwrap();
    assert!(
        matches!(prov_outcome, MemberProviderOutcome::Unreadable { named: Some(ref n), .. } if n == "broken")
    );

    assert_eq!(
        decide_picker(&PickerFacts {
            interactive: true,
            unattended: false,
            pick: None,
            config_dir_escape_hatch: false,
            waiting: false,
            selection: PickerSelection::Pool {
                outcome: PoolPickOutcome::ChangesAccount
            },
        }),
        Some(PickerReason::AccountChange)
    );
    assert!(!is_unattended_launch(&s(&["--", "-p"])));
    assert_eq!(
        picker_label(&PickerRowFacts {
            identity: "work".to_owned(),
            rank: Some(1),
            heading: Some("[scored]".to_owned()),
            picked: true,
            detail: None,
            account: Some("a@b.c".to_owned()),
            quota: None,
        }),
        "1. work [scored] (picked) | a@b.c"
    );

    assert!(holds_unsafe_character("bad\x1bline"));
    assert_eq!(quoted_for_log("a\u{2028}b"), "\"a\\u2028b\"");
    assert_eq!(
        crate::base_url::redact_url_in(
            "failed on https://user:secret@api.example.com/v1?k=1",
            "https://user:secret@api.example.com/v1?k=1",
            &split_url
        ),
        "failed on https://api.example.com/v1"
    );
    assert_eq!(
        catalogue_urls("https://api.example.com/prefix?key=1", None, &split_url),
        vec![
            "https://api.example.com/prefix/v1/models?key=1",
            "https://api.example.com/v1/models?key=1",
        ]
    );
    assert_eq!(
        catalogue_headers(CredentialTarget::ApiKey, "secret")[0],
        ("x-api-key".to_owned(), "secret".to_owned())
    );

    let parsed_cat = parse_catalogue_body(&json!({
        "data": [
            "glm-5",
            { "id": "glm-4", "display_name": "GLM 4" },
            { "slug": "hidden-m", "visibility": "hidden" },
            { "slug": "listed-m", "visibility": "list", "display_name": "Listed M" },
            "bad\x07id"
        ]
    }));
    assert_eq!(parsed_cat.len(), 3);
    assert_eq!(
        filter_catalogue(&parsed_cat, Some(&s(&["glm-*"])), Some(&s(&["*-4"]))),
        vec![CatalogueModel {
            id: "glm-5".to_owned(),
            name: None
        }]
    );

    let http_prov = json!({
        "baseUrl": "https://api.z.ai",
        "env": { "ANTHROPIC_DEFAULT_OPUS_MODEL": "glm-5" },
        "catalogue": { "tier": "sonnet" },
        "credential": { "target": "bearer", "sources": [{ "env": "Z_KEY" }] }
    });
    let fp = catalogue_settings_fingerprint(&http_prov);
    let dig = parse_catalogue_settings(Some(&catalogue_settings_text(&fp, 100.0)));
    assert!(catalogue_matches_settings(dig.as_ref(), 100.0, &http_prov));
    let cache = parse_catalogue_cache(Some(
        r#"{"fetchedAt":100,"url":"https://api.z.ai/v1/models","models":[{"id":"glm-5"}]}"#,
    ))
    .unwrap();
    assert_eq!(cache.models[0].id, "glm-5");
    assert!(
        evaluate_catalogue_responses(
            &[(
                "https://u:p@example.com/v1/models",
                CandidateFetchAttempt::Response {
                    status: 302,
                    body: Value::Null,
                    located: Some(true),
                }
            )],
            100.0,
            &split_url
        )
        .unwrap_err()
        .redirected
    );

    let rows = provider_model_rows(&http_prov, Some(&parsed_cat));
    assert_eq!(rows[0].model, "glm-5");
    let routed = routed_model_rows(
        &json!({ "virtual": { "fast": { "mode": "ordered", "members": ["zai/glm-5"] } } }),
        &[("zai", &http_prov, &parsed_cat)],
    );
    assert_eq!(routed[0].model, "fast");
}

#[test]
fn report_lock_launch_records_and_farm_lifecycle() {
    let ansi = ansi_style(&[super::report::TextFormat::Red], "err");
    assert!(ansi.contains("\x1b[31m"));
    assert_eq!(
        styled_diagnostic(
            &plain_style,
            super::report::TextFormat::Yellow,
            "agent-shim: TEST: msg"
        ),
        "agent-shim: TEST: msg"
    );

    let billing = BillingFacts {
        login: Some(&AccountMetadata {
            email_address: Some("a@b.c".to_owned()),
            organization_rate_limit_tier: Some("default_claude_max_5x".to_owned()),
            ..Default::default()
        }),
        snapshot: Some(&UsageSnapshot {
            identity: "work".to_owned(),
            updated_at: "2026-12-16T00:00:00Z".to_owned(),
            account: None,
            providers: BTreeMap::from([(
                "anthropic".to_owned(),
                ProviderUsageState {
                    rate_limit: Some(RateLimitState {
                        observed_at: "2026-12-16T00:00:00Z".to_owned(),
                        headers: BTreeMap::new(),
                        unified: Some(UnifiedRateLimit {
                            five_hour: Some(QuotaWindow {
                                utilization: Some(0.5),
                                resets_at: Some("2026-12-16T01:00:00Z".to_owned()),
                                status: Some("allowed".to_owned()),
                                grace_utilization: None,
                            }),
                            ..Default::default()
                        }),
                        plan_windows_unavailable_at: None,
                    }),
                    ..Default::default()
                },
            )]),
        }),
        provider: None,
        now_ms: 1_797_379_200_000.0, // 2026-12-16T00:00:00Z
    };
    let rows = decision_rows(&DecisionFacts {
        identity: Some("work"),
        identity_label: Some("Primary"),
        identity_source: "argv",
        pool: Some(&LaunchPoolDecision {
            name: "main".to_owned(),
            reasons: vec!["most allowance".to_owned()],
            provider: None,
            moved_off: Some(MovedOff {
                identity: "old".to_owned(),
                reason: "quota".to_owned(),
            }),
        }),
        ranking: Some(&[Candidate {
            identity: "work".to_owned(),
            class: CandidateClass::Scored,
            score: Some(0.5),
            score_window: Some(ScoreWindow::FiveHour),
            feasible: true,
            runs_dry_at_ms: None,
            headroom: None,
            usage_unrecorded: None,
            blocked_until_ms: None,
            plan_returns_at_ms: None,
            plan: PlanClass::Subscription {
                capacity: 5.0,
                recognised: true,
                tier: None,
            },
            provider: None,
            policy_demoted: None,
            reasons: vec!["50% left".to_owned()],
        }]),
        profile: Some(("strict", "directory-rule")),
        provider: Some(("zai", "env")),
        identity_credential: None,
        billing: Some(&billing),
        last_ran_as: Some(&LastRanAs {
            identity: "prev".to_owned(),
            ago_ms: 60_000.0,
        }),
        limit_relaunch_from: None,
    });
    let rendered = render_report(&rows, &plain_style);
    assert_eq!(rendered[0], "agent-shim");
    assert!(
        rendered
            .iter()
            .any(|l| l.contains("moved") && l.contains("old -> work"))
    );
    assert_eq!(pinned_version_row("2.1.100", "config").label, "claude");
    assert_eq!(
        routing_rows(&RoutingFacts {
            front_door: Some((9000, 9001)),
            headroom_project_id: Some("proj".to_owned()),
            provider: false,
        })
        .len(),
        2
    );
    assert_eq!(
        farm_row(1, 2, 1).detail.as_deref(),
        Some("1 link, 2 built directories, 1 adopted")
    );
    assert_eq!(note_row("hi").label, "note");
    assert_eq!(
        diagnostic_lines(&[
            crate::resolve::types::Diagnostic {
                code: "UNCLASSIFIED_ENTRY",
                severity: crate::resolve::types::Severity::Warning,
                message: String::new(),
                subject: Some("foo".to_owned()),
                layer: None,
            },
            crate::resolve::types::Diagnostic {
                code: "UNCLASSIFIED_ENTRY",
                severity: crate::resolve::types::Severity::Warning,
                message: String::new(),
                subject: Some("bar".to_owned()),
                layer: None,
            },
        ])
        .len(),
        1
    );

    let fs = MemoryFarmFs::new();
    let lock = acquire_identity_lock(&AcquireIdentityLockParams {
        identity: "work",
        dir: "/identities",
        fs: &fs,
        now_ms: &|| 1_000.0,
        pid: 42,
        token: "t1",
        is_running: &|_| true,
        sleep: &|_| {},
        stale_after_ms: None,
        retry_delay_ms: None,
        max_attempts: Some(2),
    })
    .expect("acquire lock");
    lock.refresh(&fs, 2_000.0).expect("refresh lock");
    let busy = acquire_identity_lock(&AcquireIdentityLockParams {
        identity: "work",
        dir: "/identities",
        fs: &fs,
        now_ms: &|| 2_500.0,
        pid: 43,
        token: "t2",
        is_running: &|_| true,
        sleep: &|_| {},
        stale_after_ms: None,
        retry_delay_ms: None,
        max_attempts: Some(2),
    })
    .unwrap_err();
    assert!(matches!(
        busy,
        IdentityLockError::Busy {
            holder_pid: Some(42),
            ..
        }
    ));
    lock.release(&fs).unwrap();

    let dead_rec = register_launch(
        &fs,
        "/launches",
        &LaunchRecordOwner {
            pid: 99,
            identity: "work".to_owned(),
            started_at_ms: 1_797_379_200_000.0,
            token: "u1".to_owned(),
        },
        &|pid| pid == 99,
    )
    .unwrap();
    unregister_launch(&fs, &dead_rec).unwrap();
    assert!(fs.read_file_utf8(&dead_rec).unwrap().is_none());

    // Farm resync + no-op + carry_over + resolve_conflicts + recover + dangling link check
    fs.write_file_utf8("/home/.claude/skills/my.md", "hi")
        .unwrap();
    fs.write_file_utf8("/home/.claude/settings.json", "{}")
        .unwrap();
    fs.symlink("/missing-target", "/home/.claude/broken-link")
        .unwrap();
    fs.write_file_utf8("/home/.agent-shim/identities/w-id/.claude.json", "{}")
        .unwrap();
    let cascade_src = CascadeInput {
        global_config: None,
        base_config_profile: None,
        load_profile: &|_| None,
        levels: Vec::new(),
        cli_override: None,
    };
    let cls = default_classifications();
    let res1 = resync_farm(&ResyncFarmParams {
        fs: &fs,
        identities_dir: "/home/.agent-shim/identities",
        identity: "w-id",
        config_profile: None,
        claude_home: "/home/.claude",
        home: "/home",
        cwd: "/home/proj",
        env: &BTreeMap::new(),
        branch: None,
        branch_detached: None,
        cascade: &cascade_src,
        classification: ClassificationPair {
            defaults: &cls,
            overlay: None,
        },
        now: &|| 5_000.0,
        unique_suffix: "1.a",
        identity_exists: Some(&|| true),
        lock: super::farm::FarmLockOptions {
            pid: 100,
            token: "l1",
            is_running: &|_| true,
            sleep: &|_| {},
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(2),
        },
    })
    .expect("first resync");
    assert!(!res1.no_op);
    assert!(
        fs.read_file_utf8("/home/.agent-shim/identities/w-id/.claude.json")
            .unwrap()
            .is_some()
    );
    assert!(
        read_farm_manifest(&fs, "/home/.agent-shim/identities/w-id")
            .unwrap()
            .is_some()
    );

    let res2 = resync_farm(&ResyncFarmParams {
        fs: &fs,
        identities_dir: "/home/.agent-shim/identities",
        identity: "w-id",
        config_profile: None,
        claude_home: "/home/.claude",
        home: "/home",
        cwd: "/home/proj",
        env: &BTreeMap::new(),
        branch: None,
        branch_detached: None,
        cascade: &cascade_src,
        classification: ClassificationPair {
            defaults: &cls,
            overlay: None,
        },
        now: &|| 6_000.0,
        unique_suffix: "1.b",
        identity_exists: Some(&|| true),
        lock: super::farm::FarmLockOptions {
            pid: 100,
            token: "l2",
            is_running: &|_| true,
            sleep: &|_| {},
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(2),
        },
    })
    .expect("second resync");
    assert!(res2.no_op);

    let gone_err = resync_farm(&ResyncFarmParams {
        fs: &fs,
        identities_dir: "/home/.agent-shim/identities",
        identity: "w-id",
        config_profile: None,
        claude_home: "/home/.claude",
        home: "/home",
        cwd: "/home/proj",
        env: &BTreeMap::new(),
        branch: None,
        branch_detached: None,
        cascade: &cascade_src,
        classification: ClassificationPair {
            defaults: &cls,
            overlay: None,
        },
        now: &|| 7_000.0,
        unique_suffix: "1.c",
        identity_exists: Some(&|| false),
        lock: super::farm::FarmLockOptions {
            pid: 100,
            token: "l3",
            is_running: &|_| true,
            sleep: &|_| {},
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(2),
        },
    })
    .err()
    .unwrap();
    assert!(matches!(gone_err, ResyncFarmError::IdentityGone { .. }));

    // Interrupted swap recovery & conflict resolution
    fs.write_file_utf8(
        "/home/.agent-shim/identities/.w-id.previous.99.00000000-0000-4000-8000-000000000001/cache/old.log",
        "x",
    ).unwrap();
    fs.write_file_utf8(
        "/home/.agent-shim/identities/.w-id.previous.99.00000000-0000-4000-8000-000000000001/custom.json",
        "old",
    ).unwrap();
    fs.write_file_utf8("/home/.agent-shim/identities/w-id/cache/new.log", "y")
        .unwrap();
    fs.write_file_utf8("/home/.agent-shim/identities/w-id/custom.json", "new")
        .unwrap();
    let conflict_res = resolve_farm_conflicts(
        &ResolveFarmConflictsParams {
            fs: &fs,
            identities_dir: "/home/.agent-shim/identities",
            identity: "w-id",
            classification: Some(ClassificationPair {
                defaults: &cls,
                overlay: None,
            }),
        },
        &mut |c| {
            assert_eq!(c.name, "custom.json");
            FarmConflictChoice::KeepOld
        },
    )
    .unwrap();
    assert_eq!(conflict_res.auto_resolved, vec!["cache"]);
    assert_eq!(conflict_res.removed.len(), 1);
    assert_eq!(
        fs.read_file_utf8("/home/.agent-shim/identities/w-id/custom.json")
            .unwrap()
            .as_deref(),
        Some("old")
    );

    fs.symlink("/nowhere", "/home/.agent-shim/identities/w-id/dead")
        .unwrap();
    let dangling = dangling_farm_links(&fs, "/home/.agent-shim/identities/w-id").unwrap();
    assert_eq!(dangling.len(), 1);
    assert_eq!(dangling[0].rel, "dead");

    let rec = recover_farm(&RecoverFarmParams {
        fs: &fs,
        identities_dir: "/home/.agent-shim/identities",
        identity: "w-id",
        now: &|| 8_000.0,
        lock: super::farm::FarmLockOptions {
            pid: 100,
            token: "r1",
            is_running: &|_| true,
            sleep: &|_| {},
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(2),
        },
        classification: None,
    })
    .unwrap();
    assert!(!rec.recovered);

    let updated = manifest_with_identity(
        r#"{"version":1,"builtAtMs":1,"identity":"old","cwd":"/","claudeHome":"/.claude","materialised":[],"links":[]}"#,
        "renamed",
    )
    .unwrap();
    assert!(updated.contains("\"renamed\""));
    let _ = carry_over(&CarryOverParams {
        fs: &fs,
        previous_root: "/nonexistent",
        farm_root: "/home/.agent-shim/identities/w-id",
        classification: None,
    })
    .unwrap();
    assert!(matches!(
        fs.lstat("/home/.agent-shim/identities/w-id")
            .unwrap()
            .map(|s| s.kind),
        Some(FarmNodeKind::Dir)
    ));
    let _ = (
        DiagnosticLevel::Error,
        ProviderAccount::default(),
        ProviderQuota {
            observed_at: String::new(),
            source: String::new(),
            level: None,
            account: None,
            windows: Vec::<ProviderQuotaWindow>::new(),
        },
    );
}

#[test]
fn an_unsafe_selector_is_refused_as_an_unsafe_name_with_where_it_came_from() {
    let env = BTreeMap::from([("AGENT_SHIM_IDENTITY".to_owned(), "../x".to_owned())]);
    let refused = decide_identity(&DecideIdentityParams {
        env: &env,
        argv0_identity: None,
        directory_pinned_identity: None,
        read_active_identity_file: &|| None,
    })
    .unwrap_err();
    assert!(refused.to_string().contains(&format!(
        "AGENT_SHIM_IDENTITY: \"../x\" is not a valid identity name: a name {}, or be pool:<name> for a pool.",
        crate::names::file_name_rule()
    )));
}

#[test]
fn launch_records_name_the_running_launches_and_a_fault_is_never_no_launch() {
    let fs = MemoryConfigFs::new();
    for (pid, identity) in [(99, "work"), (98, "work"), (97, "home")] {
        let record = format!(
            r#"{{"pid":{pid},"identity":"{identity}","startedAt":"2026-12-12T00:00:00.000Z"}}"#
        );
        let file = format!("/launches/{pid}.t.json");
        fs.write_utf8(Path::new(&file), &record).unwrap();
    }
    fs.write_utf8(Path::new("/launches/96.t.json"), "{}")
        .unwrap();
    let live = |identity: &str| live_launches_on(&fs, "/launches", identity, &|pid| pid != 98);
    assert_eq!(live("work").unwrap(), [99]);
    assert!(live("nobody").unwrap().is_empty());
    assert_eq!(
        launch_identities_of(&fs, "/launches", 98).unwrap(),
        ["work"]
    );
    let nowhere = live_launches_on(&fs, "/none", "work", &|_| true);
    assert!(nowhere.unwrap().is_empty());

    fs.inject_read_fault("/launches/97.t.json", "EMFILE");
    assert!(live("work").unwrap_err().to_string().contains("EMFILE"));
    assert!(launch_identities_of(&fs, "/launches", 98).is_err());
}
