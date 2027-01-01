use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;

use crate::config_store::{ConfigFs, MemoryConfigFs};
use crate::iso_time::iso_of;
use crate::paths::LayoutPaths;

use super::pick::{
    CandidateClass, PoolMember, RankPoolInput, RankPreference, ScoreWindow, StickyPick,
    candidate_heading, percent, rank_pool,
};
use super::pool_pick::{
    PoolDefinition, PoolGraphError, ProviderResolution, collapse_shared_logins,
    picks_with_identity_renamed, pool_graph_identities, rank_pool_graph, read_sticky_pick,
    record_sticky_pick,
};
use super::rate_limit::{
    ErrorInfo, LimitKind, QuotaWindow, UnifiedRateLimit, classify_limit, is_rate_limit_header,
    overage_facts_of, parse_http_date_ms, parse_unified_rate_limit, rate_limit_headers_of,
    sole_overage_window,
};
use super::resets::{
    collect_resets, format_period, format_reset_row, read_handled_stamps, stamps_with_key_renamed,
    write_handled_stamps,
};
use super::scan::{JsonScanner, SseScanner, TokenUsage};
use super::store::{
    AccountFault, UsageStore, fold_provider_state, list_usage_snapshots, prune_usage_log,
    read_account_metadata_strict, read_recent_usage_records, read_usage_log, read_usage_snapshot,
    segment_day, segment_name, summarise_usage,
};
use super::unified_refusal::{RefusedWindow, exhaustion_headers, quota_refusal_headers};
use super::windows::{
    AccountMetadata, PlanClass, ProviderQuota, ProviderQuotaWindow, ProviderUsageState,
    RateLimitState, RequestOutcome, UsageRecord, UsageSnapshot, describe_identity_account,
    effective_window, format_usage_age_ms, group_by_login, join_names, plan_of,
    plan_of_provider_quota, quota_facts_of, quota_warnings, ranking_windows_of,
    summarise_identity_account,
};
use super::{FIVE_HOUR_WINDOW_MS, SEVEN_DAY_WINDOW_MS};

const T0_MS: f64 = 1_793_354_400_000.0; // 2026-10-30T10:00:00.000Z

fn header_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn ok_record(at: &str, identity: Option<&str>, provider: &str, status: i64) -> UsageRecord {
    UsageRecord {
        at: at.to_owned(),
        identity: identity.map(ToOwned::to_owned),
        provider: provider.to_owned(),
        session_id: None,
        client_session_id: None,
        project: None,
        via_headroom: None,
        route: "/v1/messages".to_owned(),
        method: "POST".to_owned(),
        endpoint: "/v1/messages".to_owned(),
        model: Some("claude-sonnet-4-5".to_owned()),
        requested_model: None,
        request_class: Some("main".to_owned()),
        candidate_providers: None,
        status,
        latency_ms: 120,
        duration_ms: 450,
        outcome: RequestOutcome::Completed,
        usage: Some(TokenUsage {
            input_tokens: Some(1_000),
            output_tokens: Some(250),
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        }),
        rate_limit_headers: None,
        limit: None,
        request_id: None,
    }
}

#[test]
fn sse_and_json_scanners_extract_metadata_across_chunk_splits_and_skip_content() {
    // 1. SseScanner handles arbitrary chunk boundaries, skips content deltas, folds cumulative delta usage,
    //    and parses error objects even when stream omits trailing blank line.
    let stream = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"giant payload ignored\"}}\n\n",
        "data: {  \"type\" : \"content_block_start\" , \"index\": 0 }\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":45,\"cache_read_input_tokens\":300}}\r\n\r\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"code\":1308,\"message\":\"limit\"}}"
    );
    let mut sse = SseScanner::new();
    let bytes = stream.as_bytes();
    for chunk in bytes.chunks(7) {
        sse.push(std::str::from_utf8(chunk).expect("ascii test"));
    }
    let res = sse.finish();
    assert_eq!(res.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(
        res.usage,
        Some(TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(45),
            cache_creation_input_tokens: Some(20),
            cache_read_input_tokens: Some(300),
        })
    );
    assert_eq!(
        res.error,
        Some(ErrorInfo {
            error_type: Some("rate_limit_error".to_owned()),
            code: Some("1308".to_owned()),
            message: Some("limit".to_owned()),
        })
    );

    // 2. JsonScanner extracts top-level keys only and ignores nested keys inside content.
    let json_body = r#"{
        "id":"msg_1",
        "content":[{"type":"text","text":"fake \"usage\":{\"input_tokens\":999999}"}],
        "model":"claude-haiku-4-5",
        "usage":{"input_tokens":50,"output_tokens":12},
        "error":{"code":1316,"message":"Weekly limit reached"}
    }"#;
    let mut jscan = JsonScanner::new();
    for part in json_body.as_bytes().chunks(11) {
        jscan.push(std::str::from_utf8(part).expect("ascii"));
    }
    let jres = jscan.finish();
    assert_eq!(jres.model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(
        jres.usage,
        Some(TokenUsage {
            input_tokens: Some(50),
            output_tokens: Some(12),
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        })
    );
    assert_eq!(
        jres.error,
        Some(ErrorInfo {
            error_type: None,
            code: Some("1316".to_owned()),
            message: Some("Weekly limit reached".to_owned()),
        })
    );
}

#[test]
fn rate_limit_classification_unified_headers_and_refusal_synthesis() {
    assert!(is_rate_limit_header("Retry-After"));
    assert!(is_rate_limit_header(
        "anthropic-ratelimit-unified-5h-utilization"
    ));
    assert!(is_rate_limit_header("x-codex-primary-used-percent"));
    assert!(!is_rate_limit_header("authorization"));

    let raw_hdrs = header_map(&[
        ("Authorization", "Bearer secret"),
        ("Anthropic-Ratelimit-Unified-Status", "rejected"),
        (
            "anthropic-ratelimit-unified-representative-claim",
            "five_hour",
        ),
        ("anthropic-ratelimit-unified-reset", "1793358000"),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-utilization", "1"),
        ("anthropic-ratelimit-unified-5h-reset", "1793358000"),
        ("anthropic-ratelimit-unified-grace-status", "active"),
        ("anthropic-ratelimit-unified-grace-5h-utilization", "0.2"),
        ("anthropic-ratelimit-unified-overage-status", "allowed"),
        ("anthropic-ratelimit-unified-fallback", "available"),
        ("Retry-After", "Wed, 30 Oct 2026 11:00:00 GMT"),
    ]);
    let kept = rate_limit_headers_of(&raw_hdrs).expect("kept");
    assert!(!kept.contains_key("authorization"));
    let parsed_unified = parse_unified_rate_limit(&kept).expect("unified");
    assert_eq!(parsed_unified.status.as_deref(), Some("rejected"));
    assert_eq!(
        parsed_unified
            .five_hour
            .as_ref()
            .and_then(|w| w.grace_utilization),
        Some(0.2)
    );
    assert_eq!(parsed_unified.fallback_available, Some(true));
    assert!(sole_overage_window(&parsed_unified).is_none());
    assert!(parse_http_date_ms("Fri, 30 Oct 2026 11:00:00 GMT").is_some());

    // Unified status=rejected with overageStatus=allowed -> short rate-limited, NOT exhausted.
    let cl_overage = classify_limit(429, &kept, None, T0_MS).expect("classified");
    assert_eq!(cl_overage.kind, LimitKind::RateLimited);
    assert_eq!(cl_overage.retry_after_seconds, Some(3600.0));
    assert_eq!(cl_overage.window.as_deref(), Some("five_hour"));

    // 402 payment required (OpenRouter), Codex usage_limit_reached, OpenAI insufficient_quota, z.ai 1308.
    let cl_402 = classify_limit(402, &BTreeMap::new(), None, T0_MS).expect("402");
    assert_eq!(cl_402.kind, LimitKind::QuotaExhausted);
    let cl_zai = classify_limit(
        429,
        &BTreeMap::new(),
        Some(&ErrorInfo {
            error_type: None,
            code: Some("1308".to_owned()),
            message: Some(
                "5-hour usage limit reached. Your limit will reset at 2026-10-30 19:00:00"
                    .to_owned(),
            ),
        }),
        T0_MS,
    )
    .expect("zai");
    assert_eq!(cl_zai.kind, LimitKind::QuotaExhausted);

    // Non-exhausted z.ai 1302 is short rate-limited and produces no synthesized quota refusal headers.
    let short_body = r#"{"error":{"code":"1302","message":"Rate limit reached"}}"#;
    assert!(quota_refusal_headers(429, &BTreeMap::new(), short_body, T0_MS).is_none());

    // z.ai UTC+8 wall clock reset translation: 2026-10-30 19:00:00+08:00 == 2026-10-30T11:00:00Z (T0 + 3600s)
    let zai_body = r#"{"error":{"code":"1308","message":"5-hour limit exhausted; will reset at 2026-10-30 19:00:00"}}"#;
    let synth = quota_refusal_headers(429, &BTreeMap::new(), zai_body, T0_MS).expect("synth");
    assert_eq!(
        synth
            .get("anthropic-ratelimit-unified-representative-claim")
            .map(String::as_str),
        Some("five_hour")
    );
    assert_eq!(synth.get("retry-after").map(String::as_str), Some("3600"));
    assert_eq!(
        synth.get("x-should-retry").map(String::as_str),
        Some("false")
    );

    // Weekly refusal with retry-after precedence
    let weekly_hdrs = header_map(&[("retry-after", "120")]);
    let weekly_body =
        r#"{"error":{"type":"usage_limit_reached","message":"Weekly limit reached"}}"#;
    let weekly_synth =
        quota_refusal_headers(429, &weekly_hdrs, weekly_body, T0_MS).expect("weekly");
    assert_eq!(
        weekly_synth
            .get("anthropic-ratelimit-unified-representative-claim")
            .map(String::as_str),
        Some("seven_day")
    );
    assert_eq!(
        exhaustion_headers(RefusedWindow::SevenDay, 100, 200)
            .get("retry-after")
            .map(String::as_str),
        Some("1")
    );
}

#[test]
fn windows_warnings_plan_tiers_and_account_helpers() {
    assert_eq!(format_usage_age_ms(-50.0), "0m");
    assert_eq!(format_usage_age_ms(45.0 * 60_000.0), "45m");
    assert_eq!(format_usage_age_ms(3.0 * 3_600_000.0), "3h");
    assert_eq!(format_usage_age_ms(2.0 * 86_400_000.0), "2d");

    // plan_of rules
    assert_eq!(
        plan_of(Some(&AccountMetadata {
            organization_rate_limit_tier: Some("default_claude_max_20x".to_owned()),
            user_rate_limit_tier: Some("default_claude_zero".to_owned()),
            ..Default::default()
        })),
        PlanClass::PayPerUse {
            tier: Some("default_claude_zero".to_owned())
        }
    );
    assert_eq!(
        plan_of(Some(&AccountMetadata {
            organization_rate_limit_tier: Some("default_claude_max_5x".to_owned()),
            ..Default::default()
        })),
        PlanClass::Subscription {
            capacity: 5.0,
            recognised: true,
            tier: Some("default_claude_max_5x".to_owned()),
        }
    );
    assert_eq!(
        plan_of(Some(&AccountMetadata {
            organization_rate_limit_tier: Some("claude_pro".to_owned()),
            ..Default::default()
        })),
        PlanClass::Subscription {
            capacity: 1.0,
            recognised: true,
            tier: Some("claude_pro".to_owned()),
        }
    );
    assert_eq!(
        plan_of_provider_quota(Some(&ProviderQuota {
            observed_at: "2026-10-30T10:00:00.000Z".to_owned(),
            source: "z.ai".to_owned(),
            level: Some("pro".to_owned()),
            account: None,
            windows: vec![],
        })),
        PlanClass::Subscription {
            capacity: 1.0,
            recognised: true,
            tier: Some("pro".to_owned()),
        }
    );

    // effective_window & quota_warnings
    let past = iso_of(T0_MS - 1_000.0).expect("iso");
    let future = iso_of(T0_MS + 3_600_000.0).expect("iso");
    assert!(
        effective_window(
            &QuotaWindow {
                utilization: Some(0.95),
                resets_at: Some(past),
                status: Some("rejected".to_owned()),
                grace_utilization: None,
            },
            T0_MS
        )
        .reset
    );

    let snap = UsageSnapshot {
        identity: "work".to_owned(),
        updated_at: iso_of(T0_MS).expect("iso"),
        account: None,
        providers: BTreeMap::from([(
            "anthropic".to_owned(),
            ProviderUsageState {
                rate_limit: Some(RateLimitState {
                    observed_at: iso_of(T0_MS - 120_000.0).expect("iso"),
                    headers: BTreeMap::new(),
                    unified: Some(UnifiedRateLimit {
                        five_hour: Some(QuotaWindow {
                            utilization: Some(0.9),
                            resets_at: Some(future.clone()),
                            status: Some("allowed_warning".to_owned()),
                            grace_utilization: None,
                        }),
                        ..Default::default()
                    }),
                    plan_windows_unavailable_at: None,
                }),
                ..Default::default()
            },
        )]),
    };
    let warns = quota_warnings(Some(&snap), "anthropic", T0_MS);
    assert_eq!(warns.len(), 1);
    assert!(warns[0].contains("the five-hour quota is nearly used"));
    assert!(warns[0].contains("last seen 2m ago"));

    // ranking_windows_of picks tightest provider quota window of matching length
    #[allow(clippy::cast_possible_truncation)]
    let rw = ranking_windows_of(
        Some("z"),
        Some(&ProviderUsageState {
            quota: Some(ProviderQuota {
                observed_at: iso_of(T0_MS).expect("iso"),
                source: "z.ai".to_owned(),
                level: None,
                account: None,
                windows: vec![
                    ProviderQuotaWindow {
                        measures: "tokens".to_owned(),
                        period_ms: Some(FIVE_HOUR_WINDOW_MS),
                        period: None,
                        utilization: 0.3,
                        resets_at: Some(future.clone()),
                        limit: None,
                        used: None,
                        remaining: None,
                    },
                    ProviderQuotaWindow {
                        measures: "calls".to_owned(),
                        period_ms: Some(FIVE_HOUR_WINDOW_MS),
                        period: None,
                        utilization: 0.85,
                        resets_at: Some(future.clone()),
                        limit: None,
                        used: None,
                        remaining: None,
                    },
                ],
            }),
            ..Default::default()
        }),
    )
    .expect("rw");
    assert_eq!(
        rw.unified.five_hour.as_ref().and_then(|w| w.utilization),
        Some(0.85)
    );
    let facts = quota_facts_of(Some(&rw.unified), T0_MS);
    assert!(facts.five_hour.is_some());

    // Account summary & login helpers
    let acct = AccountMetadata {
        account_uuid: Some("acct-1".to_owned()),
        organization_uuid: Some("org-1".to_owned()),
        email_address: Some("a@b.c".to_owned()),
        organization_name: Some("Acme".to_owned()),
        organization_type: Some("team".to_owned()),
        organization_role: Some("admin".to_owned()),
        billing_type: Some("stripe".to_owned()),
        seat_tier: Some("tier_5x".to_owned()),
        ..Default::default()
    };
    let summary = summarise_identity_account(&acct).expect("summary");
    assert_eq!(
        describe_identity_account(&summary),
        "a@b.c (Acme, team); role admin; billing stripe, seat tier tier_5x"
    );
    assert_eq!(
        join_names(&["a".into(), "b".into(), "c".into()]),
        "a, b and c"
    );
    assert_eq!(group_by_login(&[1, 2], |_| None), vec![0, 1]);
}

#[test]
fn rank_pool_scoring_feasibility_sticky_policy_and_graph_picking() {
    let reset_5h = iso_of(T0_MS + 2.0 * 3_600_000.0).expect("iso");
    let reset_7d = iso_of(T0_MS + 24.0 * 3_600_000.0).expect("iso");
    let obs = iso_of(T0_MS - 60_000.0).expect("iso");

    let snap_for = |id: &str, u_5h: f64, u_7d: f64, blocked: bool| UsageSnapshot {
        identity: id.to_owned(),
        updated_at: obs.clone(),
        account: None,
        providers: BTreeMap::from([(
            "anthropic".to_owned(),
            ProviderUsageState {
                rate_limit: Some(RateLimitState {
                    observed_at: obs.clone(),
                    headers: BTreeMap::new(),
                    unified: Some(UnifiedRateLimit {
                        status: Some(if blocked { "rejected" } else { "allowed" }.to_owned()),
                        five_hour: Some(QuotaWindow {
                            utilization: Some(u_5h),
                            resets_at: Some(reset_5h.clone()),
                            status: Some(if blocked { "rejected" } else { "allowed" }.to_owned()),
                            grace_utilization: None,
                        }),
                        seven_day: Some(QuotaWindow {
                            utilization: Some(u_7d),
                            resets_at: Some(reset_7d.clone()),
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
    };

    let acct_5x = AccountMetadata {
        account_uuid: Some("acct-1".to_owned()),
        organization_rate_limit_tier: Some("default_claude_max_5x".to_owned()),
        ..Default::default()
    };
    let acct_20x = AccountMetadata {
        account_uuid: Some("acct-2".to_owned()),
        organization_rate_limit_tier: Some("default_claude_max_20x".to_owned()),
        ..Default::default()
    };

    // Member a is 5x, mostly full 7d remaining (less urgent than 20x with tons of expiring quota).
    // Also attach a policy that passes on b and fails on c.
    let members = vec![
        PoolMember {
            identity: "a".to_owned(),
            snapshot: Some(snap_for("a", 0.2, 0.2, false)),
            account: Some(acct_5x),
            ..PoolMember::default()
        },
        PoolMember {
            identity: "b".to_owned(),
            snapshot: Some(snap_for("b", 0.1, 0.1, false)),
            account: Some(acct_20x),
            policy: Some(json!({
                "kind": "compare",
                "op": "gte",
                "left": { "kind": "reference", "key": "quota.sevenDay.remaining" },
                "right": { "kind": "numberLiteral", "value": 0.5 }
            })),
            ..PoolMember::default()
        },
        PoolMember {
            identity: "blocked".to_owned(),
            snapshot: Some(snap_for("blocked", 1.0, 0.5, true)),
            ..PoolMember::default()
        },
        PoolMember {
            identity: "skipped".to_owned(),
            snapshot: Some(snap_for("skipped", 0.1, 0.1, false)),
            policy: Some(json!({
                "kind": "compare",
                "op": "eq",
                "left": { "kind": "reference", "key": "session.resuming" },
                "right": { "kind": "booleanLiteral", "value": true }
            })),
            ..PoolMember::default()
        },
        PoolMember {
            identity: "undecided".to_owned(),
            snapshot: None,
            policy: Some(json!({
                "kind": "compare",
                "op": "gte",
                "left": { "kind": "reference", "key": "quota.fiveHour.remaining" },
                "right": { "kind": "numberLiteral", "value": 0.2 }
            })),
            ..PoolMember::default()
        },
    ];

    let ranked = rank_pool(&RankPoolInput {
        members: &members,
        now_ms: T0_MS,
        sticky: None,
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        preference: RankPreference::Score,
    });
    assert_eq!(ranked.pick.as_ref().map(|p| p.identity.as_str()), Some("b"));
    assert_eq!(
        ranked
            .candidates
            .iter()
            .find(|c| c.identity == "skipped")
            .map(|c| c.class),
        Some(CandidateClass::Ineligible)
    );
    let undecided_cand = ranked
        .candidates
        .iter()
        .find(|c| c.identity == "undecided")
        .expect("undecided candidate");
    assert_eq!(undecided_cand.class, CandidateClass::Unknown);
    assert_eq!(undecided_cand.policy_demoted, Some(true));
    assert!(
        undecided_cand
            .reasons
            .iter()
            .any(|r| r.contains("policy undecided"))
    );
    let b_cand = ranked.pick.as_ref().expect("pick");
    assert_eq!(b_cand.score_window, Some(ScoreWindow::SevenDay));
    assert!(candidate_heading(b_cand).starts_with("[scored score "));
    assert_eq!(percent(0.25), "25%");

    // Sticky warm cache promotes "a" even when "b" has higher raw score.
    let warm_sticky = StickyPick {
        identity: "a".to_owned(),
        at: iso_of(T0_MS - 10.0 * 60_000.0).expect("iso"),
    };
    let with_sticky = rank_pool(&RankPoolInput {
        members: &members,
        now_ms: T0_MS,
        sticky: Some(&warm_sticky),
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        preference: RankPreference::Score,
    });
    assert_eq!(
        with_sticky.pick.as_ref().map(|p| p.identity.as_str()),
        Some("a")
    );

    // Listed preference preserves member order.
    let listed = rank_pool(&RankPoolInput {
        members: &members[..2],
        now_ms: T0_MS,
        sticky: None,
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        preference: RankPreference::Listed,
    });
    assert_eq!(listed.pick.as_ref().map(|p| p.identity.as_str()), Some("a"));

    // Collapse shared logins keeps freshest snapshot member.
    let shared = collapse_shared_logins(&[
        PoolMember {
            identity: "older".to_owned(),
            snapshot: Some(UsageSnapshot {
                identity: "older".to_owned(),
                updated_at: iso_of(T0_MS - 300_000.0).expect("iso"),
                account: None,
                providers: BTreeMap::new(),
            }),
            account: Some(AccountMetadata {
                account_uuid: Some("same".to_owned()),
                ..Default::default()
            }),
            ..PoolMember::default()
        },
        PoolMember {
            identity: "newer".to_owned(),
            snapshot: Some(UsageSnapshot {
                identity: "newer".to_owned(),
                updated_at: iso_of(T0_MS).expect("iso"),
                account: None,
                providers: BTreeMap::new(),
            }),
            account: Some(AccountMetadata {
                account_uuid: Some("same".to_owned()),
                ..Default::default()
            }),
            ..PoolMember::default()
        },
    ]);
    assert_eq!(shared[0].same_login_as.as_deref(), Some("newer"));
    assert_eq!(shared[1].same_login_as, None);

    // Cycle & undefined pool detection on graph
    let mut pools = BTreeMap::from([
        (
            "outer".to_owned(),
            PoolDefinition {
                identities: vec![json!("pool:inner")],
                preference: RankPreference::Score,
            },
        ),
        (
            "inner".to_owned(),
            PoolDefinition {
                identities: vec![json!("pool:outer")],
                preference: RankPreference::Score,
            },
        ),
    ]);
    let fs = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/tmp/pool-test");
    let id_of = |s: &str| Ok(Some(s.to_owned()));
    let prov_none = |_: &str| ProviderResolution::ClaudeAccount;
    let err = rank_pool_graph(&super::pool_pick::RankPoolGraphInput {
        fs: &fs,
        paths: &paths,
        pools: &pools,
        pool_name: "outer",
        now_ms: T0_MS,
        sticky: None,
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &id_of,
        provider_of: Some(&prov_none),
    })
    .expect_err("cycle");
    assert!(matches!(err, PoolGraphError::Cycle { .. }));
    assert!(err.to_string().contains("outer -> inner -> outer"));

    pools.insert(
        "inner".to_owned(),
        PoolDefinition {
            identities: vec![json!("work"), json!("ghost")],
            preference: RankPreference::Score,
        },
    );
    let flat_ids = pool_graph_identities(&pools, "outer").expect("ids");
    assert_eq!(flat_ids, vec!["work".to_owned(), "ghost".to_owned()]);

    // Sticky picks persistence + identity rename
    let picks_path = Path::new(&paths.usage_picks_file);
    record_sticky_pick(&fs, picks_path, "/repo", "work", T0_MS).expect("write");
    let (loaded_pick, prob) = read_sticky_pick(&fs, picks_path, "/repo");
    assert!(prob.is_none());
    assert_eq!(loaded_pick.expect("pick").identity, "work");
    let raw_picks = fs.read_utf8(picks_path).expect("ok").expect("text");
    let (rewritten, count) =
        picks_with_identity_renamed(&raw_picks, "work", "office").expect("rename");
    assert_eq!(count, 1);
    assert!(rewritten.contains("\"office\""));
}

#[test]
fn resets_handled_stamps_and_usage_store_log_and_snapshots() {
    // Resets sorting + handled stamps
    let future = iso_of(T0_MS + 2.0 * 3_600_000.0).expect("iso");
    let past = iso_of(T0_MS - 3_600_000.0).expect("iso");
    let snap = UsageSnapshot {
        identity: "work".to_owned(),
        updated_at: iso_of(T0_MS).expect("iso"),
        account: None,
        providers: BTreeMap::from([(
            "z".to_owned(),
            ProviderUsageState {
                quota: Some(ProviderQuota {
                    observed_at: iso_of(T0_MS).expect("iso"),
                    source: "z.ai".to_owned(),
                    level: None,
                    account: None,
                    windows: vec![
                        ProviderQuotaWindow {
                            measures: "tokens".to_owned(),
                            period_ms: Some(SEVEN_DAY_WINDOW_MS),
                            period: None,
                            utilization: 0.5,
                            resets_at: None,
                            limit: None,
                            used: None,
                            remaining: None,
                        },
                        ProviderQuotaWindow {
                            measures: "tokens".to_owned(),
                            period_ms: Some(FIVE_HOUR_WINDOW_MS),
                            period: None,
                            utilization: 0.4,
                            resets_at: Some(future),
                            limit: None,
                            used: None,
                            remaining: None,
                        },
                        ProviderQuotaWindow {
                            measures: "old".to_owned(),
                            period_ms: None,
                            period: Some("10m".to_owned()),
                            utilization: 0.8,
                            resets_at: Some(past),
                            limit: None,
                            used: None,
                            remaining: None,
                        },
                    ],
                }),
                ..Default::default()
            },
        )]),
    };
    assert_eq!(
        format_period(&snap.providers["z"].quota.as_ref().expect("q").windows[0]),
        "7d"
    );
    let sched = collect_resets(&[snap], T0_MS);
    assert_eq!(sched.resets.len(), 3);
    assert!(!sched.resets[0].reset);
    assert!(sched.resets[1].reset);
    assert!(sched.resets[2].resets_at.is_none());
    assert!(format_reset_row(&sched.resets[0], T0_MS).contains("40% used"));

    let fs = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/tmp/usage-store-test");
    let stamps_path = Path::new(&paths.usage_anchors_file);
    write_handled_stamps(
        &fs,
        stamps_path,
        &BTreeMap::from([("id-a".to_owned(), T0_MS)]),
    )
    .expect("write stamps");
    assert_eq!(
        read_handled_stamps(&fs, stamps_path).get("id-a").copied(),
        Some(T0_MS)
    );
    let stamps_raw = fs.read_utf8(stamps_path).expect("ok").expect("text");
    let renamed_stamps = stamps_with_key_renamed(&stamps_raw, "id-a", "id-b").expect("renamed");
    assert!(renamed_stamps.contains("\"id-b\""));
    assert!(!renamed_stamps.contains("\"id-a\""));

    // UsageStore log append, snapshot refresh, out-of-order folding, quota & rateLimit merging, pruning
    fs.create_dir_private(&Path::new(&paths.identities_dir).join("work"))
        .expect("mkdir");
    fs.write_private(
        &Path::new(&paths.identities_dir).join("work/.claude.json"),
        r#"{"oauthAccount":{"accountUuid":"u1","organizationRateLimitTier":"default_claude_max_5x"}}"#,
        false,
    )
    .expect("claude json");
    assert_eq!(
        read_account_metadata_strict(&fs, Path::new(&paths.identities_dir), "work")
            .expect("acct")
            .expect("some")
            .account_uuid
            .as_deref(),
        Some("u1")
    );
    fs.write_private(
        &Path::new(&paths.identities_dir).join("bad/.claude.json"),
        "{bad json",
        false,
    )
    .expect("bad");
    let bad = read_account_metadata_strict(&fs, Path::new(&paths.identities_dir), "bad")
        .expect_err("not JSON");
    assert_eq!(bad.fault, AccountFault::Content);
    assert_eq!(
        bad.to_string(),
        format!(
            "{}/bad/.claude.json: not valid JSON, so its account metadata cannot be read.",
            paths.identities_dir
        )
    );
    fs.write_private(
        &Path::new(&paths.identities_dir).join("typed/.claude.json"),
        "{\"oauthAccount\":{\"emailAddress\":5,\"hasExtraUsageEnabled\":\"yes\"}}",
        false,
    )
    .expect("typed");
    let typed = read_account_metadata_strict(&fs, Path::new(&paths.identities_dir), "typed")
        .expect_err("wrong types");
    assert_eq!(
        typed.detail,
        "emailAddress: Invalid input: expected string, received number; hasExtraUsageEnabled: Invalid input: expected boolean, received string"
    );

    let now = Cell::new(T0_MS);
    let logs: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let recorded = Cell::new(0usize);
    let published = Cell::new(0usize);
    let now_fn = || now.get();
    let read_acct =
        |id: &str| read_account_metadata_strict(&fs, Path::new(&paths.identities_dir), id);
    let log_fn = |msg: &str| logs.borrow_mut().push(msg.to_owned());
    let on_rec = |_: &UsageRecord| recorded.set(recorded.get() + 1);
    let on_pub = |_: &UsageSnapshot| published.set(published.get() + 1);

    let mut store = UsageStore::new(&fs, &paths, 101, &now_fn, &read_acct, &log_fn)
        .with_on_record(&on_rec)
        .with_publish(&on_pub);

    let mut r1 = ok_record(&iso_of(T0_MS).expect("t0"), Some("work"), "anthropic", 200);
    r1.rate_limit_headers = Some(header_map(&[
        ("anthropic-ratelimit-unified-status", "allowed"),
        ("anthropic-ratelimit-unified-overage-status", "allowed"),
        ("anthropic-ratelimit-unified-5h-utilization", "0.4"),
    ]));
    store.record(&r1).expect("record r1");
    assert_eq!(recorded.get(), 1);
    assert_eq!(published.get(), 1);

    // Older record folded out of order does not overwrite newer rate_limit
    let mut r_old = ok_record(
        &iso_of(T0_MS - 30_000.0).expect("old"),
        Some("work"),
        "anthropic",
        429,
    );
    r_old.rate_limit_headers = Some(header_map(&[(
        "anthropic-ratelimit-unified-status",
        "rejected",
    )]));
    let snap_after_r1 = read_usage_snapshot(&fs, Path::new(&paths.usage_snapshots_dir), "work")
        .expect("ok")
        .expect("snap");
    let folded = fold_provider_state(snap_after_r1.providers.get("anthropic"), &r_old);
    assert_eq!(
        folded
            .rate_limit
            .as_ref()
            .and_then(|r| r.unified.as_ref())
            .and_then(|u| u.status.as_deref()),
        Some("allowed")
    );

    // record_quota only attaches to existing provider slice
    assert!(
        !store
            .record_quota(
                "work",
                "missing-provider",
                ProviderQuota {
                    observed_at: iso_of(T0_MS).expect("iso"),
                    source: "z.ai".to_owned(),
                    level: None,
                    account: None,
                    windows: vec![],
                }
            )
            .expect("ok")
    );
    assert!(
        store
            .record_quota(
                "work",
                "anthropic",
                ProviderQuota {
                    observed_at: iso_of(T0_MS).expect("iso"),
                    source: "test".to_owned(),
                    level: None,
                    account: None,
                    windows: vec![],
                }
            )
            .expect("ok")
    );

    // record_rate_limit preserves overage_facts_of from earlier response headers
    assert!(
        store
            .record_rate_limit(
                "work",
                "anthropic",
                RateLimitState {
                    observed_at: iso_of(T0_MS + 5_000.0).expect("iso"),
                    headers: BTreeMap::new(),
                    unified: Some(UnifiedRateLimit {
                        status: Some("allowed".to_owned()),
                        ..Default::default()
                    }),
                    plan_windows_unavailable_at: None,
                }
            )
            .expect("ok")
    );
    let latest_snap = read_usage_snapshot(&fs, Path::new(&paths.usage_snapshots_dir), "work")
        .expect("ok")
        .expect("snap");
    let rl_unified = latest_snap.providers["anthropic"]
        .rate_limit
        .as_ref()
        .and_then(|r| r.unified.as_ref())
        .expect("unified");
    assert_eq!(
        overage_facts_of(rl_unified).overage_status.as_deref(),
        Some("allowed")
    );
    assert_eq!(
        list_usage_snapshots(&fs, Path::new(&paths.usage_snapshots_dir))
            .expect("ok")
            .len(),
        1
    );

    // A directory that cannot be listed is not one with no snapshots in it.
    let sealed = MemoryConfigFs::new();
    sealed.inject_read_fault(&paths.usage_snapshots_dir, "EACCES");
    let refused = list_usage_snapshots(&sealed, Path::new(&paths.usage_snapshots_dir));
    assert_eq!(refused.expect_err("sealed").code.as_deref(), Some("EACCES"));

    // Incomplete trailing line is ignored; invalid lines counted; recent optimization works; old segment pruned.
    let seg_path = Path::new(&paths.usage_log_dir).join(segment_name(&segment_day(T0_MS), 101));
    fs.append_private(&seg_path, "{corrupt\n{\"partial\":true")
        .expect("append");
    let log_read = read_usage_log(&fs, Path::new(&paths.usage_log_dir), None).unwrap();
    assert_eq!(log_read.records.len(), 1);
    assert_eq!(log_read.invalid_lines, 1);
    assert_eq!(
        read_recent_usage_records(&fs, Path::new(&paths.usage_log_dir), 1)
            .unwrap()
            .len(),
        1
    );
    let summary = summarise_usage(&log_read.records);
    assert_eq!(summary[0].requests, 1);
    assert_eq!(summary[0].tokens.input_tokens, 1_000);

    let old_seg = Path::new(&paths.usage_log_dir).join("2026-10-01.55.jsonl");
    fs.write_private(&old_seg, "{}\n", false).expect("old seg");
    prune_usage_log(&fs, Path::new(&paths.usage_log_dir), T0_MS).expect("prune");
    assert!(fs.read_utf8(&old_seg).expect("ok").is_none());
}
