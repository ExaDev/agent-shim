use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::config_parse::ParsedUrl;
use crate::config_store::{ConfigFs, ConfigStoreError, MemoryConfigFs};
use crate::paths::LayoutPaths;

use super::directory_rules::{
    AddDirectoryRuleOptions, UpdateDirectoryRuleOptions, add_directory_rule, list_directory_rules,
    remove_directory_rule, require_rule_selector, update_directory_rule,
};
use super::identities::{
    GrantSessions, IdentityCredentialChange, IdentityNameReader, add_identity, cache_file_name_for,
    free_identity_id_for_add, grant_identity_login, identity_cache_key, identity_id_of,
    identity_token_path, list_identities, provider_cache_key, read_active_identity, read_identity,
    remove_identity, revoke_identity_login, set_allow_ambient_credential,
    set_default_config_profile, set_identity_credential, set_identity_label, set_identity_provider,
    set_tool_login, store_identity_token, use_identity,
};
use super::jobs::{add_job, list_jobs, remove_job, rename_identity_in_jobs, require_job};
use super::models::{
    add_distinct_pair, add_same_group, read_models, remove_assertions_naming, set_family,
    set_model_prices, set_tier_model, set_virtual_model, strip_empty_models,
};
use super::pools::{PoolChange, PoolPolicy, add_pool, change_pool, pool_identities, remove_pool};
use super::profiles::{
    ProfileChange, StatuslineChange, add_profile, apply_profile_change, apply_statusline_change,
    list_profiles, parse_statusline_assignment, read_profile, remove_profile,
    set_profile_categories, set_profile_entries, set_profile_launch_flags, set_profile_metadata,
};
use super::providers::{
    add_provider, alias_findings, aliases_after_rename, describe_provider_endpoint, list_providers,
    provider_json_path, read_provider, read_provider_aliases, read_provider_with_ignored,
    remove_provider, remove_provider_alias, rename_provider, update_provider,
};
use super::route_overrides::{
    OverrideFindingSeverity, OverrideScopeIds, RouteOverrideScope, RouteOverridesCache,
    RouteOverridesRead, applying_overrides, canonical_overrides, no_route_overrides,
    override_matches, override_target_shape_problem, read_canonical_route_overrides,
    read_route_overrides, read_route_overrides_for_repair, route_override_doctor_findings,
    route_overrides_fault, route_overrides_renamed, with_route_override, write_route_overrides,
};

fn test_tz(zone: &str) -> bool {
    matches!(zone, "UTC" | "Europe/London" | "America/New_York")
}

fn test_url(raw: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = raw.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() || rest.chars().any(char::is_whitespace) {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let port = authority
        .rsplit_once(':')
        .and_then(|(_, p)| p.chars().all(|c| c.is_ascii_digit()).then_some(p))
        .unwrap_or("");
    Some(ParsedUrl {
        scheme: scheme.to_lowercase(),
        port: port.to_owned(),
    })
}

fn test_paths() -> LayoutPaths {
    LayoutPaths::build("/tmp/test-home")
}

#[test]
fn identities_crud_tokens_grants_tool_logins_and_removal() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    let logged = BTreeSet::new();

    let (id1, _) = add_identity(
        &fs, &paths, "work", None, None, &logged, None, &test_tz, 1, "t1",
    )
    .expect("add work");
    assert_eq!(id1, "work");
    assert_eq!(
        identity_id_of(&fs, &paths, "work").expect("id"),
        Some("work".to_owned())
    );
    assert_eq!(identity_cache_key("work"), "identity work");

    fs.write_utf8(
        &identity_token_path(&paths, "personal"),
        concat!("sk-", "ant-oat01-existing\n"),
    )
    .expect("write token");
    let (id2, _) = add_identity(
        &fs, &paths, "personal", None, None, &logged, None, &test_tz, 1, "t2",
    )
    .expect("add personal");
    assert_eq!(id2, "personal-2");
    assert_eq!(
        free_identity_id_for_add(&fs, &paths, "work", &logged, None),
        "work-2"
    );

    let err = store_identity_token(&fs, &paths, &id1, "sk-bad-secret-value", 1, "u1")
        .expect_err("reject bad token");
    assert!(!err.to_string().contains("sk-bad-secret-value"));
    let tok_path = store_identity_token(
        &fs,
        &paths,
        &id1,
        concat!("  sk-", "ant-oat01-AbCdEf_123 \n"),
        1,
        "u2",
    )
    .expect("store token");
    assert_eq!(
        fs.read_raw(&tok_path).as_deref(),
        Some(concat!("sk-", "ant-oat01-AbCdEf_123\n"))
    );

    use_identity(&fs, &paths, "work", &test_tz, 1, "u3").expect("use work");
    assert_eq!(
        read_active_identity(&fs, &paths)
            .expect("read active")
            .as_deref(),
        Some("work")
    );

    set_identity_label(&fs, &paths, "work", Some("Work Acct"), &test_tz, 1, "u4").expect("label");
    set_default_config_profile(&fs, &paths, "work", Some("dev"), &test_tz, 1, "u5").expect("prof");
    set_allow_ambient_credential(&fs, &paths, "work", true, &test_tz, 1, "u6").expect("ambient");
    set_identity_provider(&fs, &paths, "work", Some("zai"), &test_tz, 1, "u7").expect("prov");

    // Credential set & clear
    set_identity_credential(
        &fs,
        &paths,
        "work",
        &IdentityCredentialChange::Update {
            sources: Some(vec![json!({ "env": "WORK_KEY" })]),
            target: Some("bearer".to_owned()),
            cache: None,
        },
        &test_tz,
        1,
        "u7b",
    )
    .expect("set cred");
    set_identity_credential(
        &fs,
        &paths,
        "work",
        &IdentityCredentialChange::Clear,
        &test_tz,
        1,
        "u7c",
    )
    .expect("clear cred");

    let mut reader = IdentityNameReader::new();
    assert_eq!(reader.name_of(&fs, &paths, "work").as_deref(), Some("work"));
    assert_eq!(reader.reads, 1);
    assert_eq!(reader.name_of(&fs, &paths, "work").as_deref(), Some("work"));
    assert_eq!(reader.reads, 1);

    assert!(
        grant_identity_login(
            &fs,
            &paths,
            "work",
            "personal",
            &["remote-control".to_owned()],
            None,
            &test_tz,
            1,
            "u8",
        )
        .is_err()
    );
    grant_identity_login(
        &fs,
        &paths,
        "work",
        "personal",
        &["remote-control".to_owned(), "artifacts".to_owned()],
        Some(&GrantSessions::Sessions(vec![
            "s1".to_owned(),
            "s2".to_owned(),
        ])),
        &test_tz,
        1,
        "u9",
    )
    .expect("grant");
    revoke_identity_login(
        &fs,
        &paths,
        "work",
        "personal",
        Some(&["remote-control".to_owned()]),
        Some(&["s1".to_owned(), "s2".to_owned()]),
        &test_tz,
        1,
        "u10",
    )
    .expect("revoke sessions empties remote-control");
    let work_val = read_identity(&fs, &paths, "work", &test_tz)
        .expect("read work")
        .expect("present");
    let grants = work_val["grants"].as_array().expect("grants array");
    assert_eq!(grants[0]["to"], "personal-2");
    assert_eq!(grants[0]["features"], json!(["artifacts"]));

    set_tool_login(
        &fs,
        &paths,
        "personal",
        "web-search",
        Some("work"),
        &test_tz,
        1,
        "u11",
    )
    .expect("tool login");
    let p_val = read_identity(&fs, &paths, "personal", &test_tz)
        .expect("read personal")
        .expect("present");
    assert_eq!(p_val["toolLogins"]["web-search"], "work");

    let removed =
        remove_identity(&fs, &paths, "personal", &[], None, &test_tz, 1, "u12").expect("remove");
    assert_eq!(removed, "personal-2");
    let work_after = read_identity(&fs, &paths, "work", &test_tz)
        .expect("read work")
        .expect("present");
    assert!(work_after.get("grants").is_none());
    let listed = list_identities(&fs, &paths, &test_tz).expect("list");
    assert_eq!(listed.len(), 1);
    assert!(listed[0].is_active);

    remove_identity(&fs, &paths, "work", &[], None, &test_tz, 1, "u13").expect("remove work");
    assert!(read_active_identity(&fs, &paths).expect("read").is_none());
    assert!(fs.read_raw(&tok_path).is_none());
}

#[test]
fn profiles_and_statusline_changes() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();

    add_profile(&fs, &paths, "dev", &[], None, 1, "t1").expect("add profile");
    let mut cat = Map::new();
    cat.insert("all".to_owned(), Value::Bool(true));
    set_profile_categories(&fs, &paths, "dev", &cat, 1, "t2").expect("categories");
    let prof = read_profile(&fs, &paths, "dev")
        .expect("read")
        .expect("some");
    assert_eq!(prof["categories"]["history"], Value::Bool(true));
    assert!(prof["categories"].get("runtime").is_none());

    let (sl_k, sl_v) = parse_statusline_assignment("context.warnAt=none").expect("parse none");
    assert_eq!(sl_k, "context.warnAt");
    assert_eq!(sl_v, Value::Null);
    let mut sl_set = BTreeMap::new();
    sl_set.insert(sl_k, sl_v);
    let change = ProfileChange {
        description: Some(Some("Dev profile".to_owned())),
        launch_pause: Some(true),
        launch_statusline: Some(StatuslineChange {
            set: sl_set,
            unset: Vec::new(),
        }),
        ..Default::default()
    };
    assert!(apply_profile_change(&fs, &paths, "dev", &change, 1, "t3").expect("apply"));
    let updated = read_profile(&fs, &paths, "dev")
        .expect("read")
        .expect("some");
    assert_eq!(updated["description"], "Dev profile");
    assert_eq!(updated["launch"]["pause"], Value::Bool(true));
    assert_eq!(
        updated["launch"]["statusline"]["context"]["warnAt"],
        Value::Null
    );

    let broken_path = Path::new(&paths.config_profiles_dir).join("broken.json");
    fs.write_utf8(&broken_path, "not json")
        .expect("write broken");
    let mut skipped = Vec::new();
    let list = list_profiles(&fs, &paths, &mut |name, msg| {
        skipped.push((name.to_owned(), msg.to_owned()));
    })
    .expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(
        skipped,
        vec![("broken".to_owned(), "not valid JSON".to_owned())]
    );

    // Transient IO fault propagates instead of skipping
    let transient_path = Path::new(&paths.config_profiles_dir).join("busy.json");
    fs.write_utf8(&transient_path, "{}").expect("seed");
    fs.inject_read_fault(&transient_path, "EAGAIN");
    let transient_err = list_profiles(&fs, &paths, &mut |_, _| {}).expect_err("propagates EAGAIN");
    assert!(ConfigStoreError::is_transient_io_code(
        transient_err.io_code()
    ));

    let sl = apply_statusline_change(
        None,
        &StatuslineChange {
            set: BTreeMap::new(),
            unset: Vec::new(),
        },
    )
    .expect("empty statusline");
    assert!(sl.is_none());

    let mut ent = Map::new();
    ent.insert("history/projects".to_owned(), Value::Bool(false));
    set_profile_entries(&fs, &paths, "dev", &ent, 1, "t4").expect("entries");
    set_profile_launch_flags(
        &fs,
        &paths,
        "dev",
        &Map::from_iter([("pause".to_owned(), Value::Null)]),
        1,
        "t5",
    )
    .expect("clear launch flag");
    set_profile_metadata(&fs, &paths, "dev", Some(&[]), Some(None), 1, "t6").expect("clear meta");
    remove_profile(&fs, &paths, "dev").expect("remove");
    assert!(read_profile(&fs, &paths, "dev").expect("read").is_none());
}

#[test]
fn pools_models_jobs_and_rules_stores() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();

    add_pool(
        &fs,
        &paths,
        "leaf",
        &[json!("work"), json!("personal")],
        &PoolPolicy::default(),
        &test_tz,
        1,
        "t1",
    )
    .expect("add leaf");
    add_pool(
        &fs,
        &paths,
        "outer",
        &[json!("pool:leaf"), json!("backup")],
        &PoolPolicy {
            preference: Some("listed".to_owned()),
            resume_on_limit: Some(true),
            compact_before_limit: Some(true),
            compact_at_utilisation: Some(85),
        },
        &test_tz,
        1,
        "t2",
    )
    .expect("add outer");

    assert!(
        change_pool(
            &fs,
            &paths,
            "leaf",
            &PoolChange {
                identities: Some(vec![json!("pool:outer")]),
                ..Default::default()
            },
            &test_tz,
            1,
            "t3",
        )
        .is_err()
    );

    let pools_map = super::pools::read_pools(&fs, &paths, &test_tz).expect("read pools");
    assert_eq!(
        pool_identities(&pools_map, "outer").expect("flatten"),
        vec!["work", "personal", "backup"]
    );

    assert!(
        set_virtual_model(
            &fs,
            &paths,
            "auto/fast",
            Some(&json!({ "mode": "ordered", "members": ["z/glm"] })),
            &test_tz,
            1,
            "t4",
        )
        .is_err()
    );
    set_tier_model(&fs, &paths, "opus", Some("z/glm-5"), &test_tz, 1, "t5").expect("tier");
    set_model_prices(
        &fs,
        &paths,
        "z/glm-5",
        Some(&json!({ "input": 1.0, "output": 2.0 })),
        &test_tz,
        1,
        "t6",
    )
    .expect("price");
    add_same_group(
        &fs,
        &paths,
        &["z/a".to_owned(), "or/a".to_owned()],
        &test_tz,
        1,
        "t7",
    )
    .expect("same1");
    add_same_group(
        &fs,
        &paths,
        &["or/a".to_owned(), "custom/a".to_owned()],
        &test_tz,
        1,
        "t8",
    )
    .expect("same merge");
    add_distinct_pair(&fs, &paths, "z/x", "z/y", &test_tz, 1, "t9").expect("distinct");
    set_family(
        &fs,
        &paths,
        "glm-5",
        Some(&json!({ "mode": "cheapest", "context": 128000 })),
        &test_tz,
        1,
        "t10",
    )
    .expect("family");
    let models = read_models(&fs, &paths, &test_tz)
        .expect("read models")
        .expect("models");
    assert_eq!(models["same"][0].as_array().expect("arr").len(), 3);
    assert_eq!(
        remove_assertions_naming(&fs, &paths, "or/a", &test_tz, 1, "t11").expect("rm assertions"),
        1
    );
    assert!(strip_empty_models(&json!({ "tiers": {} })).is_none());

    add_job(
        &fs,
        &paths,
        "warm-work",
        &json!({
            "target": { "identity": "work" },
            "trigger": { "at": [{ "days": ["mon"], "time": "09:00", "timeZone": "Europe/London" }] },
            "prompt": "hi",
            "cwd": "/repo",
            "timeout": "1m"
        }),
        &test_tz,
        1,
        "t12",
    )
    .expect("add job");
    assert_eq!(list_jobs(&fs, &paths, &test_tz).expect("jobs").len(), 1);
    let jobs_map = super::jobs::read_jobs(&fs, &paths, &test_tz).expect("read");
    let (renamed_jobs, changed) =
        rename_identity_in_jobs(&jobs_map, "work", "office").expect("rename");
    assert_eq!(changed, vec!["warm-work"]);
    assert_eq!(renamed_jobs["warm-work"]["target"]["identity"], "office");
    remove_job(&fs, &paths, "warm-work", &test_tz, 1, "t13").expect("rm job");
    assert!(require_job(&fs, &paths, "warm-work", &test_tz).is_err());

    add_directory_rule(
        &fs,
        &paths,
        "/repo",
        &AddDirectoryRuleOptions {
            identity: Some("pool:outer".to_owned()),
            config_profile: None,
        },
        1,
        "t14",
    )
    .expect("add rule");
    require_rule_selector(&fs, &paths, "pool:outer", &test_tz).expect("selector ok");
    update_directory_rule(
        &fs,
        &paths,
        "/repo",
        &UpdateDirectoryRuleOptions {
            config_profile: Some(Some("dev".to_owned())),
            identity: Some(None),
        },
        1,
        "t15",
    )
    .expect("update rule");
    assert_eq!(list_directory_rules(&fs, &paths).expect("list").len(), 1);
    remove_directory_rule(&fs, &paths, "/repo", 1, "t16").expect("rm rule");
    remove_pool(&fs, &paths, "outer", &test_tz, 1, "t17").expect("rm outer");
    remove_pool(&fs, &paths, "leaf", &test_tz, 1, "t18").expect("rm leaf");
}

#[test]
fn providers_aliases_and_full_rename() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();

    assert!(
        add_provider(
            &fs,
            &paths,
            "opus",
            &json!({ "displayName": "Bad", "baseUrl": "https://example.com", "sources": [{ "env": "K" }] }),
            &test_url,
            1,
            "t1",
        )
        .is_err()
    );
    assert!(
        add_provider(
            &fs,
            &paths,
            "cx",
            &json!({ "kind": "codex", "displayName": "Codex", "baseUrl": "https://example.com", "sources": [] }),
            &test_url,
            1,
            "t2",
        )
        .is_err()
    );

    let prov = add_provider(
        &fs,
        &paths,
        "z",
        &json!({
            "displayName": "Z.ai",
            "baseUrl": "https://api.z.ai/v1",
            "sources": [{ "env": "Z_KEY" }],
            "env": { "FOO": "bar" }
        }),
        &test_url,
        1,
        "t3",
    )
    .expect("add z");
    assert_eq!(describe_provider_endpoint(&prov), "https://api.z.ai/v1");
    update_provider(
        &fs,
        &paths,
        "z",
        &json!({ "displayName": "Z updated", "unsetEnv": ["FOO"] }),
        &test_url,
        1,
        "t4",
    )
    .expect("update z");
    assert_eq!(
        list_providers(&fs, &paths, &test_url, &mut |_, _| {})
            .expect("list")
            .len(),
        1
    );

    add_provider(
        &fs,
        &paths,
        "r",
        &json!({ "kind": "router", "displayName": "Router" }),
        &test_url,
        1,
        "t5",
    )
    .expect("add r");
    add_profile(&fs, &paths, "p1", &[], None, 1, "t6").expect("p1");
    set_profile_launch_flags(
        &fs,
        &paths,
        "p1",
        &Map::from_iter([("provider".to_owned(), Value::String("z".to_owned()))]),
        1,
        "t7",
    )
    .expect("p1 launch");
    add_identity(
        &fs,
        &paths,
        "work",
        None,
        None,
        &BTreeSet::new(),
        None,
        &test_tz,
        1,
        "t8",
    )
    .expect("work");
    set_identity_provider(&fs, &paths, "work", Some("z"), &test_tz, 1, "t9").expect("id prov");
    add_directory_rule(
        &fs,
        &paths,
        "/app",
        &AddDirectoryRuleOptions {
            identity: Some("work".to_owned()),
            config_profile: None,
        },
        1,
        "t10",
    )
    .expect("rule");
    set_tier_model(&fs, &paths, "opus", Some("z/glm"), &test_tz, 1, "t11").expect("tier");
    let ov = with_route_override(
        &no_route_overrides(),
        &RouteOverrideScope::Provider("z".to_owned()),
        "sonnet",
        Some("z/glm"),
    )
    .expect("ov");
    write_route_overrides(&fs, &paths, &ov, 1, "t12").expect("write ov");
    let old_cache = Path::new(&paths.root)
        .join("credential-cache")
        .join(cache_file_name_for(&provider_cache_key("z")));
    fs.write_utf8(
        &old_cache,
        &json!({ "token": "tok", "fetchedAt": 1000, "source": { "env": "Z_KEY" }, "owner": "provider z" }).to_string(),
    )
    .expect("cache");

    let report =
        rename_provider(&fs, &paths, "z", "zai", &test_tz, &test_url, 1, "t13").expect("rename");
    assert!(report.rewritten.contains(&"config.json".to_owned()));
    assert!(report.rewritten.contains(&"profile p1".to_owned()));
    assert!(report.rewritten.contains(&"identity work".to_owned()));
    assert!(report.rewritten.contains(&"route overrides".to_owned()));
    // The credential cached under the old name is moved by the caller, through the cache's own port.
    assert!(fs.read_raw(&old_cache).is_some());

    let aliases = read_provider_aliases(&fs, &paths).expect("aliases");
    assert_eq!(aliases.get("z").map(String::as_str), Some("zai"));
    let recorded = [
        ("z".to_owned(), "zai".to_owned()),
        ("a".to_owned(), "b".to_owned()),
    ];
    let next_aliases = aliases_after_rename(&recorded, "zai", "zai2");
    let expected = [("z", "zai2"), ("a", "b"), ("zai", "zai2")];
    assert_eq!(
        next_aliases,
        expected.map(|(k, v)| (k.to_owned(), v.to_owned()))
    );
    let recorded_aliases: Vec<(String, String)> = aliases.into_iter().collect();
    let findings = alias_findings(&recorded_aliases, &BTreeSet::from(["zai".to_owned()]));
    assert_eq!(findings[0].level, "pass");

    remove_provider_alias(&fs, &paths, "z", 1, "t14").expect("unalias");
    remove_provider(&fs, &paths, "zai").expect("rm zai");
    assert!(
        read_provider(&fs, &paths, "zai", &test_url)
            .expect("read")
            .is_none()
    );
}

#[test]
fn removing_the_last_pool_leaves_an_empty_pools_object() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    add_pool(
        &fs,
        &paths,
        "subs",
        &[json!("work")],
        &PoolPolicy::default(),
        &test_tz,
        1,
        "t1",
    )
    .expect("add");
    remove_pool(&fs, &paths, "subs", &test_tz, 1, "t2").expect("remove");
    let written = fs
        .read_raw(Path::new(&paths.global_config_file))
        .expect("config");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&written).expect("json"),
        json!({ "pools": {} })
    );
}

#[test]
fn route_overrides_matching_cache_and_doctor_checks() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();

    assert!(
        with_route_override(
            &no_route_overrides(),
            &RouteOverrideScope::Global,
            "opus[1m]",
            Some("z/glm"),
        )
        .is_err()
    );
    let mut ov = no_route_overrides();
    ov = with_route_override(
        &ov,
        &RouteOverrideScope::Global,
        "opus",
        Some("claude-sonnet-4-5"),
    )
    .expect("g");
    ov = with_route_override(
        &ov,
        &RouteOverrideScope::Identity("work".to_owned()),
        "claude-opus-4-6",
        Some("sonnet"),
    )
    .expect("id");
    write_route_overrides(&fs, &paths, &ov, 1, "t1").expect("write");

    let (renamed_ov, ov_changes) =
        route_overrides_renamed(&ov, "identity", "work", "office").expect("rename");
    assert!(!ov_changes.is_empty());
    assert!(renamed_ov["identities"].get("office").is_some());

    let read = read_route_overrides(&fs, &paths).expect("read");
    let matches = override_matches(
        &read,
        &OverrideScopeIds {
            session_id: None,
            identity: Some("work"),
            provider: None,
        },
        "claude-opus-4-6[1m]",
    );
    assert_eq!(matches[0].key, "claude-opus-4-6");
    assert_eq!(matches[0].target, "sonnet");
    assert_eq!(matches[1].scope, RouteOverrideScope::Global);

    let applying = applying_overrides(
        &read,
        &OverrideScopeIds {
            session_id: None,
            identity: Some("work"),
            provider: None,
        },
    );
    assert_eq!(applying.len(), 2);

    let mut loop_ov = with_route_override(
        &no_route_overrides(),
        &RouteOverrideScope::Global,
        "opus",
        Some("sonnet"),
    )
    .expect("o1");
    loop_ov = with_route_override(
        &loop_ov,
        &RouteOverrideScope::Global,
        "sonnet",
        Some("opus"),
    )
    .expect("o2");
    let doctor = route_override_doctor_findings(
        &paths.route_overrides_file,
        Some(&Ok(loop_ov)),
        &[],
        &[],
        &[],
        &[],
        None,
        &[],
    );
    assert!(
        doctor
            .iter()
            .any(|f| f.severity == OverrideFindingSeverity::Fail
                && f.message.contains("come back round"))
    );

    assert!(
        canonical_overrides(&json!({ "schemaVersion": 1, "global": { "Opus": "a", "opus": "b" } }))
            .is_err()
    );

    fs.write_utf8(
        Path::new(&paths.route_overrides_file),
        &json!({ "schemaVersion": 1, "identities": { "": { "opus": "z/a" } } }).to_string(),
    )
    .expect("write broken");
    assert!(read_route_overrides_for_repair(&fs, &paths).is_ok());

    let mut cache = RouteOverridesCache::new();
    let mut logs = Vec::new();
    let _ = cache.read(&fs, Path::new(&paths.route_overrides_file), &mut |line| {
        logs.push(line.to_owned());
    });
    let _ = cache.read(&fs, Path::new(&paths.route_overrides_file), &mut |line| {
        logs.push(line.to_owned());
    });
    assert_eq!(logs.len(), 1);
    write_route_overrides(&fs, &paths, &ov, 1, "t2").expect("fix");
    assert!(matches!(
        cache.read(&fs, Path::new(&paths.route_overrides_file), &mut |_| {}),
        Ok(RouteOverridesRead::Table(_))
    ));
}

#[test]
fn a_route_overrides_file_that_cannot_be_used_is_reported_without_its_path_or_contents() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    let file = Path::new(&paths.route_overrides_file);
    let fault = |text: &str| {
        fs.write_utf8(file, text).expect("write");
        route_overrides_fault(&read_canonical_route_overrides(&fs, &paths).expect_err("unusable"))
    };
    assert_eq!(fault("{nope"), "the route overrides file is not JSON");
    let shape = fault(r#"{"schemaVersion": 1, "global": 3}"#);
    assert!(
        shape.starts_with(
            "the route overrides file cannot be used: it is not the overrides file this release writes (global: "
        ) && shape.ends_with(')'),
        "{shape}"
    );
    let clash = fault(r#"{"schemaVersion": 1, "global": {"Opus": "a", "opus": "b"}}"#);
    assert!(
        clash.starts_with("the route overrides file cannot be used: ")
            && clash.contains("differing only in case"),
        "{clash}"
    );
    assert!(!clash.contains(&paths.route_overrides_file));
}

fn keys_of(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .map(|members| members.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

#[test]
fn the_models_block_is_written_in_the_order_the_typescript_writes_it() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    fs.write_utf8(
        Path::new(&paths.global_config_file),
        r#"{"models":{"hide":["x/y"],"tiers":{"opus":"z/one","haiku":"z/two"},"show":["z/one"]}}"#,
    )
    .expect("write config");

    // A new virtual model is added to the block as it stands.
    set_virtual_model(
        &fs,
        &paths,
        "fast",
        Some(&json!({ "mode": "ordered", "members": ["z/one"] })),
        &test_tz,
        1,
        "t1",
    )
    .expect("define");
    let models = read_models(&fs, &paths, &test_tz)
        .expect("read")
        .expect("block");
    assert_eq!(keys_of(&models), ["hide", "tiers", "show", "virtual"]);

    // Every other write puts the kept keys in a fixed order and keeps `hide` and `show`.
    set_tier_model(&fs, &paths, "sonnet", Some("fast"), &test_tz, 1, "t2").expect("tier");
    let models = read_models(&fs, &paths, &test_tz)
        .expect("read")
        .expect("block");
    assert_eq!(keys_of(&models), ["virtual", "tiers", "hide", "show"]);
    assert_eq!(models["hide"], json!(["x/y"]));

    // Clearing a tier leaves the others where they were.
    set_tier_model(&fs, &paths, "opus", None, &test_tz, 1, "t3").expect("clear");
    let models = read_models(&fs, &paths, &test_tz)
        .expect("read")
        .expect("block");
    assert_eq!(keys_of(&models["tiers"]), ["haiku", "sonnet"]);

    // A price or a family set again moves to the end of its table.
    let price = json!({ "input": 1, "output": 2 });
    for (name, at) in [("a/x", "t4"), ("b/y", "t5"), ("a/x", "t6")] {
        set_model_prices(&fs, &paths, name, Some(&price), &test_tz, 1, at).expect("price");
    }
    let models = read_models(&fs, &paths, &test_tz)
        .expect("read")
        .expect("block");
    assert_eq!(keys_of(&models["prices"]), ["b/y", "a/x"]);
    for (key, at) in [("glm-5-1", "t7"), ("qwen-3", "t8"), ("glm-5-1", "t9")] {
        set_family(
            &fs,
            &paths,
            key,
            Some(&json!({ "vision": true })),
            &test_tz,
            1,
            at,
        )
        .expect("family");
    }
    let models = read_models(&fs, &paths, &test_tz)
        .expect("read")
        .expect("block");
    assert_eq!(keys_of(&models["families"]), ["qwen-3", "glm-5-1"]);
}

#[test]
fn a_reserved_virtual_model_name_is_refused_only_for_a_new_model() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    let definition = json!({ "mode": "ordered", "members": ["z/one"] });
    let refused = set_virtual_model(&fs, &paths, "auto/x", Some(&definition), &test_tz, 1, "t1")
        .expect_err("a new reserved name");
    assert!(
        refused.to_string().ends_with("Choose another name."),
        "{refused}"
    );
    assert!(
        refused
            .to_string()
            .starts_with("A virtual model cannot be called \"auto/x\": ")
    );

    fs.write_utf8(
        Path::new(&paths.global_config_file),
        r#"{"models":{"virtual":{"auto/x":{"mode":"ordered","members":["z/one"]}}}}"#,
    )
    .expect("write config");
    set_virtual_model(&fs, &paths, "auto/x", Some(&definition), &test_tz, 1, "t2")
        .expect("one already defined can be changed");
}

#[test]
fn route_overrides_are_read_as_written_and_matched_by_class() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    fs.write_utf8(
        Path::new(&paths.route_overrides_file),
        r#"{"schemaVersion":1,"global":{"OPUS":"z/a","opus":"z/b"}}"#,
    )
    .expect("write overrides");
    let raw = read_route_overrides(&fs, &paths).expect("read as written");
    assert_eq!(keys_of(&raw["global"]), ["OPUS", "opus"]);
    assert!(read_canonical_route_overrides(&fs, &paths).is_err());

    let table =
        json!({ "schemaVersion": 1, "global": { "opus": "z/a", "claude-opus-5-5": "z/b" } });
    let ids = OverrideScopeIds::default();
    let by_class = override_matches(&table, &ids, "opus");
    assert_eq!(by_class.len(), 1);
    assert!(!by_class[0].exact);
    let by_name = override_matches(&table, &ids, "claude-opus-5-5[1m]");
    assert_eq!(
        by_name
            .iter()
            .map(|m| (m.key.as_str(), m.exact))
            .collect::<Vec<_>>(),
        [("claude-opus-5-5", true), ("opus", false)]
    );
    assert!(override_matches(&table, &ids, "z/opus").is_empty());
}

#[test]
fn an_override_target_is_refused_for_its_shape_only_when_it_is_empty_or_the_bare_auto() {
    assert_eq!(
        override_target_shape_problem(" \t").as_deref(),
        Some("a target names a model")
    );
    assert!(
        override_target_shape_problem("auto[1m]")
            .is_some_and(|problem| problem.contains("alone names no provider"))
    );
    assert_eq!(override_target_shape_problem("z/"), None);
    assert_eq!(override_target_shape_problem("acct:a"), None);
}

#[test]
fn a_route_overrides_file_that_would_not_be_readable_is_refused_in_the_typescripts_words() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    for (overrides, found) in [
        (
            json!({ "schemaVersion": 1, "sessions": { "": { "opus": "z/one" } } }),
            "sessions.: Invalid key in record",
        ),
        (
            json!({ "schemaVersion": 1, "global": { "opus": "" } }),
            "global.opus: Too small: expected string to have >=1 characters",
        ),
    ] {
        let refused = write_route_overrides(&fs, &paths, &overrides, 1, "t1").expect_err("refused");
        assert!(matches!(refused, ConfigStoreError::Usage(_)));
        assert_eq!(
            refused.to_string(),
            format!(
                "The route overrides would not be readable after this change: it is not the overrides file this release writes ({found}). Nothing was written; `agent-shim doctor` names what is wrong with the file."
            )
        );
    }
    assert!(fs.read_raw(&paths.route_overrides_file).is_none());
}

#[test]
fn an_update_keeps_each_key_where_it_stood_and_writes_back_what_this_release_ignores() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    let file = provider_json_path(&paths, "z").expect("path");
    fs.write_utf8(
        &file,
        r#"{"displayName":"Z","baseUrl":"https://z.example","credential":{"sources":[{"env":"Z"}]},"surprise":1}"#,
    )
    .expect("write provider");
    let (_, ignored) = read_provider_with_ignored(&fs, &paths, "z", &test_url)
        .expect("read")
        .expect("provider");
    assert_eq!(ignored.len(), 1);
    assert_eq!(ignored[0].keys, ["surprise"]);

    update_provider(
        &fs,
        &paths,
        "z",
        &json!({ "env": { "A": "1" }, "connectTimeoutMs": 5000 }),
        &test_url,
        1,
        "t1",
    )
    .expect("first update");
    update_provider(
        &fs,
        &paths,
        "z",
        &json!({
            "pickerModels": [{ "model": "big", "tier": "opus" }],
            "catalogue": { "tier": "sonnet" },
            "serverTools": "drop"
        }),
        &test_url,
        1,
        "t2",
    )
    .expect("second update");
    let written: Value = serde_json::from_str(&fs.read_raw(&file).expect("file")).expect("json");
    assert_eq!(
        keys_of(&written),
        [
            "displayName",
            "baseUrl",
            "credential",
            "env",
            "connectTimeoutMs",
            "pickerModels",
            "catalogue",
            "serverTools",
            "surprise"
        ]
    );
}

#[test]
fn a_rename_that_cannot_record_the_alias_leaves_the_provider_where_it_is() {
    let fs = MemoryConfigFs::new();
    let paths = test_paths();
    let file = provider_json_path(&paths, "z").expect("path");
    fs.write_utf8(
        &file,
        r#"{"displayName":"Z","baseUrl":"https://z.example","credential":{"sources":[{"env":"Z"}]}}"#,
    )
    .expect("write provider");
    fs.write_utf8(Path::new(&paths.provider_aliases_file), "{not json")
        .expect("write aliases");
    rename_provider(&fs, &paths, "z", "y", &test_tz, &test_url, 1, "t1").expect_err("refused");
    assert!(fs.read_raw(&file).is_some());
}
