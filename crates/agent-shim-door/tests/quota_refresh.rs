//! When an identity's quota is asked for again, how many questions are open at once, and what a failed one holds back.
#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_claude_print::usage::{ANTHROPIC_USAGE_FRESHNESS_MS, NO_PLAN_WINDOWS_FRESHNESS_MS};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::usage::pick::PoolMember;
use agent_shim_core::usage::rate_limit::UnifiedRateLimit;
use agent_shim_core::usage::windows::{ProviderQuota, RateLimitState, UsageRecord, UsageSnapshot};
use agent_shim_door::keepers::{
    AnthropicRefreshOutcome, AnthropicUsageProbeFn, AnthropicUsageRefresher,
    AnthropicUsageRefresherDeps, QUOTA_REQUEST_TIMEOUT_MS, QuotaHttpGet, QuotaHttpResponse,
    QuotaProviderLookup, QuotaRefreshOutcome, QuotaRefresher, QuotaRefresherDeps,
    create_provider_lookup, is_anthropic_usage_probeable, is_anthropic_usage_stale,
    pool_identity_names, with_quota_refresh,
};
use agent_shim_door::provider_route::{RealAsyncCredentialPort, SharedCredentialResolver};
use agent_shim_door::state::RealDoorFs;
use http::Method;
use serde_json::json;
use tokio::time::sleep;

/// 2026-10-08T10:00:00.000Z
const NOW: u64 = 1_791_453_600_000;
const NOW_ISO: &str = "2026-10-08T10:00:00.000Z";
const KEY: &str = "made-up-key";
/// One percent of the quota's only window, of five hours.
const FRESH_MS: u64 = 180_000;
const ZAI: &str = "https://api.z.ai/api/anthropic";
const CLOUD_CODE: &str = "https://daily-cloudcode-pa.googleapis.com";

/// An endpoint that answers after `delay` with the status it holds.
struct Endpoint {
    status: AtomicU64,
    delay: Duration,
    asked: AtomicUsize,
}

impl QuotaHttpGet for Endpoint {
    fn request<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        _: Duration,
        _: Method,
        _: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<QuotaHttpResponse, String>> + Send + 'a>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let status = self.status.load(Ordering::SeqCst);
        let text = if url.contains("z.ai") {
            assert_eq!(headers["authorization"], KEY);
            json!({ "success": true, "data": { "limits": [{ "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 13 }] } })
        } else {
            json!({ "groups": [] })
        };
        Box::pin(async move {
            sleep(self.delay).await;
            Ok(QuotaHttpResponse {
                status: u16::try_from(status).expect("a status"),
                text: text.to_string(),
            })
        })
    }
}

type Stored = BTreeMap<(String, String), ProviderQuota>;

struct World {
    endpoint: Arc<Endpoint>,
    clock: Arc<AtomicU64>,
    /// How often the key was resolved.
    keys: Arc<AtomicUsize>,
    stored: Arc<Mutex<Stored>>,
    /// Whether the identity has a state to attach a quota to.
    attached: Arc<Mutex<bool>>,
    log: Arc<Mutex<Vec<String>>>,
    refresher: QuotaRefresher,
}

impl World {
    /// A refresher for providers `glm` at `base_url` and `plain`, which has no usage endpoint.
    fn of(base_url: &'static str, delay: Duration) -> Self {
        let endpoint = Arc::new(Endpoint {
            status: AtomicU64::new(200),
            delay,
            asked: AtomicUsize::new(0),
        });
        let clock = Arc::new(AtomicU64::new(NOW));
        let keys = Arc::new(AtomicUsize::new(0));
        let stored: Arc<Mutex<Stored>> = Arc::default();
        let attached = Arc::new(Mutex::new(true));
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let (resolved, now) = (Arc::clone(&keys), Arc::clone(&clock));
        let (read, write) = (Arc::clone(&stored), Arc::clone(&stored));
        let (takes, lines) = (Arc::clone(&attached), Arc::clone(&log));
        let refresher = QuotaRefresher::new(QuotaRefresherDeps {
            lookup: Arc::new(move |name| {
                let base_url = match name {
                    "glm" => base_url,
                    "plain" => "https://api.example.com",
                    _ => return Ok(None),
                };
                let resolved = Arc::clone(&resolved);
                Ok(Some(QuotaProviderLookup {
                    base_url: base_url.to_owned(),
                    api_key: Arc::new(move || {
                        resolved.fetch_add(1, Ordering::SeqCst);
                        Box::pin(async { Ok(KEY.to_owned()) })
                    }),
                }))
            }),
            http: endpoint.clone(),
            read_quota: Arc::new(move |identity, provider| {
                let key = (identity.to_owned(), provider.to_owned());
                Ok(read.lock().unwrap().get(&key).cloned())
            }),
            record: Arc::new(move |identity, provider, quota| {
                let takes = *takes.lock().unwrap();
                if takes {
                    let key = (identity.to_owned(), provider.to_owned());
                    write.lock().unwrap().insert(key, quota);
                }
                Ok(takes)
            }),
            now_ms: Arc::new(move || now.load(Ordering::SeqCst) as f64),
            log: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
        });
        Self {
            endpoint,
            clock,
            keys,
            stored,
            attached,
            log,
            refresher,
        }
    }

    fn new() -> Self {
        Self::of(ZAI, Duration::from_millis(1))
    }

    fn answer(&self, status: u64) {
        self.endpoint.status.store(status, Ordering::SeqCst);
    }

    fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn asked(&self) -> usize {
        self.endpoint.asked.load(Ordering::SeqCst)
    }

    async fn automatic(&self, identity: &str) -> QuotaRefreshOutcome {
        self.refresher.refresh(identity, "glm", false).await
    }

    async fn forced(&self, identity: &str) -> QuotaRefreshOutcome {
        self.refresher.refresh(identity, "glm", true).await
    }
}

fn refreshed(outcome: &QuotaRefreshOutcome) -> bool {
    matches!(outcome, QuotaRefreshOutcome::Refreshed(_))
}

#[tokio::test(start_paused = true)]
async fn a_quota_is_asked_for_once_it_is_no_longer_fresh_or_when_forced() {
    let world = World::new();
    assert!(refreshed(&world.automatic("work").await));
    let key = ("work".to_owned(), "glm".to_owned());
    assert_eq!(world.stored.lock().unwrap()[&key].observed_at, NOW_ISO);
    world.advance(FRESH_MS - 1);
    assert_eq!(world.automatic("work").await, QuotaRefreshOutcome::Fresh);
    // The key is resolved for a fetch alone, and another identity's quota is its own.
    assert_eq!((world.asked(), world.keys.load(Ordering::SeqCst)), (1, 1));
    assert!(refreshed(&world.automatic("other").await));
    assert!(refreshed(&world.forced("work").await));
    world.advance(FRESH_MS);
    assert!(refreshed(&world.automatic("work").await));
    assert_eq!(world.asked(), 4);
}

#[tokio::test(start_paused = true)]
async fn requests_that_meet_share_one_question() {
    let world = World::new();
    let (first, second) = tokio::join!(world.automatic("work"), world.forced("work"));
    assert!(refreshed(&first));
    assert_eq!(first, second);
    assert_eq!(world.asked(), 1);
    assert!(refreshed(&world.forced("work").await));
    assert_eq!(world.asked(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_failure_holds_back_only_the_automatic_questions_of_that_identity() {
    let world = World::new();
    world.answer(401);
    let QuotaRefreshOutcome::Failed(reason) = world.automatic("work").await else {
        panic!("a refused key is a failure");
    };
    assert!(reason.contains("HTTP 401") && !reason.contains(KEY));
    let line = format!("usage: quota refresh for work via glm failed: {reason}");
    assert_eq!(*world.log.lock().unwrap(), [line]);
    world.advance(QUOTA_REQUEST_TIMEOUT_MS - 1);
    assert_eq!(world.automatic("work").await, QuotaRefreshOutcome::Fresh);
    assert_eq!(world.asked(), 1);
    assert!(!refreshed(&world.automatic("other").await));
    assert!(!refreshed(&world.forced("work").await));
    assert_eq!(world.asked(), 3);

    // An answer that no state takes ends no hold.
    world.answer(200);
    *world.attached.lock().unwrap() = false;
    assert_eq!(world.forced("work").await, QuotaRefreshOutcome::NoUsage);
    *world.attached.lock().unwrap() = true;
    assert_eq!(world.automatic("work").await, QuotaRefreshOutcome::Fresh);
    world.advance(QUOTA_REQUEST_TIMEOUT_MS);
    assert!(refreshed(&world.automatic("work").await));

    // One that is taken does.
    world.answer(500);
    assert!(!refreshed(&world.forced("work").await));
    world.answer(200);
    assert!(refreshed(&world.forced("work").await));
    world.stored.lock().unwrap().clear();
    assert!(refreshed(&world.automatic("work").await));
}

#[tokio::test]
async fn a_provider_with_no_usage_endpoint_is_never_asked() {
    let world = World::new();
    for provider in ["plain", "missing"] {
        let outcome = world.refresher.refresh("work", provider, true).await;
        assert_eq!(outcome, QuotaRefreshOutcome::Unsupported);
    }
    assert_eq!((world.asked(), world.keys.load(Ordering::SeqCst)), (0, 0));
}

/// The three requests of one read share its time limit, so a slow endpoint holds the next question back no longer than a silent one.
#[tokio::test(start_paused = true)]
async fn one_read_has_one_time_limit_however_many_requests_it_makes() {
    let world = World::of(CLOUD_CODE, Duration::from_secs(4));
    let started = tokio::time::Instant::now();
    let outcome = world.forced("work").await;
    assert!(
        matches!(outcome, QuotaRefreshOutcome::Failed(_)),
        "{outcome:?}"
    );
    let limit = Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS);
    assert_eq!(started.elapsed(), limit);
}

#[tokio::test(start_paused = true)]
async fn a_request_is_recorded_and_then_refreshes_its_providers_quota() {
    let world = World::new();
    let asked_at_record: Arc<Mutex<Vec<usize>>> = Arc::default();
    let (seen, endpoint) = (Arc::clone(&asked_at_record), Arc::clone(&world.endpoint));
    let record = with_quota_refresh(
        Arc::new(move |_| {
            let asked = endpoint.asked.load(Ordering::SeqCst);
            seen.lock().unwrap().push(asked);
        }),
        Arc::new(world.refresher.clone()),
    );
    let request = |identity: Option<&str>, provider: &str| {
        let mut request = json!({ "schemaVersion": 1, "at": NOW_ISO, "provider": provider, "route": "frontdoor", "method": "POST", "endpoint": "/v1/messages", "status": 200, "latencyMs": 0, "durationMs": 0, "outcome": "completed" });
        if let Some(identity) = identity {
            request["identity"] = json!(identity);
        }
        UsageRecord::from_json(&request).expect("a record")
    };
    // Anthropic's quota comes with its answers, and a request of no identity has no state to attach one to.
    for (identity, provider) in [(Some("work"), "anthropic"), (None, "glm")] {
        record(&request(identity, provider));
        sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(world.asked(), 0);
    record(&request(Some("work"), "glm"));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(world.asked(), 1);
    assert_eq!(*asked_at_record.lock().unwrap(), [0, 0, 0]);
}

#[tokio::test]
async fn a_provider_is_looked_up_from_its_file_and_its_key_resolved_on_demand() {
    let root = std::env::temp_dir().join(format!("as-quota-lookup-{}", std::process::id()));
    let paths = LayoutPaths::build(&root.to_string_lossy());
    std::fs::create_dir_all(&paths.providers_dir).expect("a directory");
    let ran = root.join("ran");
    let command = json!(["touch", ran.to_string_lossy()]);
    for (name, provider) in [
        (
            "glm",
            json!({ "displayName": "GLM", "baseUrl": ZAI, "credential": { "sources": [{ "env": "GLM_KEY" }] } }),
        ),
        (
            "unset",
            json!({ "displayName": "GLM", "baseUrl": ZAI, "credential": { "sources": [{ "env": "OTHER_KEY" }] } }),
        ),
        (
            "asks",
            json!({ "displayName": "GLM", "baseUrl": ZAI, "credential": { "sources": [{ "command": command }] } }),
        ),
        (
            "codex",
            json!({ "kind": "codex", "displayName": "Codex", "credential": { "sources": [{ "literal": "codex" }] } }),
        ),
        (
            "agy",
            json!({ "kind": "antigravity", "displayName": "Agy", "credential": { "sources": [{ "env": "GLM_KEY" }] } }),
        ),
    ] {
        let file = Path::new(&paths.providers_dir).join(format!("{name}.json"));
        std::fs::write(file, provider.to_string()).expect("a provider");
    }
    let env = BTreeMap::from([("GLM_KEY".to_owned(), KEY.to_owned())]);
    let lookup = create_provider_lookup(
        Arc::new(RealDoorFs),
        paths.clone(),
        env,
        Arc::new(RealAsyncCredentialPort::without_cache(
            root.to_string_lossy(),
        )),
        Arc::new(SharedCredentialResolver::new()),
    );
    let found = |name: &str| lookup(name).expect("read");
    let glm = found("glm").expect("a provider");
    assert_eq!(glm.base_url, ZAI);
    assert_eq!((glm.api_key)().await.as_deref(), Ok(KEY));
    assert_eq!(found("agy").expect("a provider").base_url, CLOUD_CODE);
    assert!(found("asks").is_some() && !ran.exists());
    let refusal = (found("unset").expect("a provider").api_key)().await;
    let refusal = refusal.expect_err("no key");
    assert!(
        refusal.contains("provider unset has no usable credential")
            && refusal.contains("OTHER_KEY"),
        "{refusal}"
    );
    assert!(found("codex").is_none() && found("missing").is_none());
    std::fs::remove_dir_all(&root).expect("removed");
}

/// A subscription's usage observed `age` milliseconds ago, if it ever was, and answered with plan windows or without.
fn usage(age: Option<u64>, windows: bool, tier: &str) -> UsageSnapshot {
    let mut anthropic = json!({ "lastRequestAt": NOW_ISO, "lastStatus": 200 });
    if let Some(age) = age {
        anthropic["rateLimit"] = json!({ "observedAt": instant(NOW - age), "headers": {} });
        if windows {
            anthropic["rateLimit"]["unified"] = json!({ "fiveHour": { "utilization": 0.24 } });
        }
    }
    let usage = json!({ "schemaVersion": 1, "identity": "work", "updatedAt": NOW_ISO, "account": { "organizationRateLimitTier": tier }, "providers": { "anthropic": anthropic } });
    UsageSnapshot::from_json(&usage).expect("a snapshot")
}

fn instant(ms: u64) -> String {
    iso_of(ms as f64).expect("an instant")
}

const SUBSCRIPTION: &str = "default_claude_max_5x";
const PAY_PER_USE: &str = "zero";

fn member(identity: &str, usage: UsageSnapshot) -> PoolMember {
    PoolMember {
        identity: identity.to_owned(),
        account: usage.account.clone(),
        snapshot: Some(usage),
        ..PoolMember::default()
    }
}

#[test]
fn usage_is_stale_by_its_age_its_answer_and_the_accounts_plan() {
    let stale = |usage: &UsageSnapshot| is_anthropic_usage_stale(Some(usage), None, NOW as f64);
    let freshness = ANTHROPIC_USAGE_FRESHNESS_MS;
    assert!(!stale(&usage(Some(freshness - 1), true, SUBSCRIPTION)));
    assert!(stale(&usage(Some(freshness), true, SUBSCRIPTION)));
    assert!(stale(&usage(None, true, SUBSCRIPTION)));
    // Whether an account has plan windows changes far less often than what is used of them.
    let freshness = NO_PLAN_WINDOWS_FRESHNESS_MS;
    assert!(!stale(&usage(Some(freshness - 1), false, SUBSCRIPTION)));
    assert!(stale(&usage(Some(freshness), false, SUBSCRIPTION)));
    let mut answered = usage(Some(2 * freshness), true, SUBSCRIPTION);
    let mut asked_again = |age: u64| {
        let state = answered.providers.get_mut("anthropic").expect("a state");
        let limits = state.rate_limit.as_mut().expect("limits");
        limits.plan_windows_unavailable_at = Some(instant(NOW - age));
        stale(&answered)
    };
    assert!(!asked_again(freshness - 1) && asked_again(freshness));

    let metered = usage(None, true, PAY_PER_USE);
    assert!(!stale(&metered) && !is_anthropic_usage_probeable(Some(&metered), None));
    // The member's own account outranks the one its usage was recorded with, and needs no usage.
    let subscribed = usage(None, true, SUBSCRIPTION).account;
    assert!(is_anthropic_usage_probeable(
        Some(&metered),
        subscribed.as_ref()
    ));
    assert!(is_anthropic_usage_stale(
        None,
        subscribed.as_ref(),
        NOW as f64
    ));
}

#[test]
fn a_pools_identities_are_each_named_once_across_the_pools_it_nests() {
    let pools = json!({
        "subs": { "identities": ["a", { "identity": "b", "when": { "branch": "main" } }, "pool:fleet"] },
        "fleet": { "identities": ["b", "c", "pool:subs", "pool:undefined"] }
    });
    let pools = pools.as_object().expect("pools");
    assert_eq!(pool_identity_names(pools, "subs"), ["a", "b", "c"]);
    assert!(pool_identity_names(pools, "missing").is_empty());
}

struct Members {
    refresher: AnthropicUsageRefresher,
    clock: Arc<AtomicU64>,
    probed: Arc<Mutex<Vec<String>>>,
    /// The most questions that were open at once.
    peak: Arc<AtomicUsize>,
    recorded: Arc<Mutex<Vec<(String, RateLimitState)>>>,
    log: Arc<Mutex<Vec<String>>>,
}

/// A refresher whose probe takes a moment and gives `answer` for its turn, counted from nought.
fn members(
    concurrency: usize,
    answer: fn(usize) -> Result<Option<UnifiedRateLimit>, String>,
) -> Members {
    let clock = Arc::new(AtomicU64::new(NOW));
    let probed: Arc<Mutex<Vec<String>>> = Arc::default();
    let (open, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let recorded: Arc<Mutex<Vec<(String, RateLimitState)>>> = Arc::default();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let probe: AnthropicUsageProbeFn = {
        let (probed, open, peak) = (Arc::clone(&probed), open, Arc::clone(&peak));
        Arc::new(move |identity| {
            let turn = {
                let mut probed = probed.lock().unwrap();
                probed.push(identity);
                probed.len() - 1
            };
            let (open, peak) = (Arc::clone(&open), Arc::clone(&peak));
            Box::pin(async move {
                peak.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                sleep(Duration::from_millis(1)).await;
                open.fetch_sub(1, Ordering::SeqCst);
                answer(turn)
            })
        })
    };
    let (now, kept, lines) = (Arc::clone(&clock), Arc::clone(&recorded), Arc::clone(&log));
    let refresher = AnthropicUsageRefresher::new(AnthropicUsageRefresherDeps {
        probe,
        record: Arc::new(move |identity, state| {
            kept.lock().unwrap().push((identity.to_owned(), state));
            Ok(())
        }),
        now_ms: Arc::new(move || now.load(Ordering::SeqCst) as f64),
        log: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
        concurrency,
    });
    Members {
        refresher,
        clock,
        probed,
        peak,
        recorded,
        log,
    }
}

fn windows() -> UnifiedRateLimit {
    let usage = usage(Some(0), true, SUBSCRIPTION);
    let limits = usage.providers["anthropic"].rate_limit.clone();
    limits.and_then(|limits| limits.unified).expect("windows")
}

#[tokio::test(start_paused = true)]
async fn a_pools_stale_members_are_asked_about_together_up_to_the_limit() {
    let world = members(8, |_| Ok(Some(windows())));
    let stale = usage(None, true, SUBSCRIPTION);
    world
        .refresher
        .refresh_stale(&[
            member("stale-a", stale.clone()),
            member("fresh", usage(Some(0), true, SUBSCRIPTION)),
            member(
                "stale-b",
                usage(Some(ANTHROPIC_USAGE_FRESHNESS_MS), true, SUBSCRIPTION),
            ),
            member("pay", usage(None, true, PAY_PER_USE)),
        ])
        .await;
    assert_eq!(*world.probed.lock().unwrap(), ["stale-a", "stale-b"]);
    assert_eq!(world.peak.load(Ordering::SeqCst), 2);

    let world = members(2, |_| Ok(Some(windows())));
    let pool: Vec<PoolMember> = (0..5)
        .map(|n| member(&format!("m{n}"), stale.clone()))
        .collect();
    world.refresher.refresh_stale(&pool).await;
    assert_eq!(world.probed.lock().unwrap().len(), 5);
    assert_eq!(world.peak.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_recorded_with_its_instant_and_asked_for_once() {
    let world = members(8, |turn| Ok((turn == 0).then(windows)));
    let (first, second) = tokio::join!(
        world.refresher.refresh("work"),
        world.refresher.refresh("work")
    );
    assert_eq!(
        (&first, &second),
        (&AnthropicRefreshOutcome::Refreshed, &first)
    );
    let third = world.refresher.refresh("work").await;
    assert_eq!(third, AnthropicRefreshOutcome::Unavailable);
    // An account without plan windows is recorded as asked.
    let state = |unified: Option<UnifiedRateLimit>| RateLimitState {
        observed_at: NOW_ISO.to_owned(),
        headers: BTreeMap::new(),
        unified,
        plan_windows_unavailable_at: None,
    };
    let recorded = [Some(windows()), None].map(|unified| ("work".to_owned(), state(unified)));
    assert_eq!(*world.recorded.lock().unwrap(), recorded);
}

#[tokio::test(start_paused = true)]
async fn a_member_that_failed_is_left_alone_for_one_freshness_period() {
    let world = members(8, |turn| match turn {
        0 => Err("the launch was refused".to_owned()),
        _ => Ok(Some(windows())),
    });
    let pool = [member("work", usage(None, true, SUBSCRIPTION))];
    world.refresher.refresh_stale(&pool).await;
    let line = "usage: refreshing the Anthropic usage of work failed: the launch was refused";
    assert_eq!(*world.log.lock().unwrap(), [line]);
    assert!(world.recorded.lock().unwrap().is_empty());
    for (ms, probes) in [(ANTHROPIC_USAGE_FRESHNESS_MS - 1, 1), (1, 2)] {
        world.clock.fetch_add(ms, Ordering::SeqCst);
        world.refresher.refresh_stale(&pool).await;
        assert_eq!(world.probed.lock().unwrap().len(), probes);
    }
}
