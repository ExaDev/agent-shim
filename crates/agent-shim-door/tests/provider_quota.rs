//! What each provider's own usage endpoint is asked, and what its answer is read as.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use agent_shim_core::usage::windows::ProviderQuota;
use agent_shim_door::keepers::{
    ProviderQuotaError, ProviderQuotaKind, QuotaHttpGet, QuotaHttpResponse, adapter_for,
    quota_freshness_ms,
};
use http::Method;
use serde_json::{Value, json};

const KEY: &str = "made-up-key";
/// 2026-10-02T12:00:00.000Z
const NOW: f64 = 1_790_942_400_000.0;
const NOW_ISO: &str = "2026-10-02T12:00:00.000Z";
const FIVE_HOURS_MS: u64 = 18_000_000;
const DAY_MS: u64 = 86_400_000;

const ZAI: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const ROUTER_KEY: &str = "https://openrouter.ai/api/v1/key";
const ROUTER_CREDITS: &str = "https://openrouter.ai/api/v1/credits";
const SUMMARY: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
const USER: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const TOKEN_INFO: &str = "https://oauth2.googleapis.com/tokeninfo?access_token=made-up-key";

/// One request: its method, address, authorisation and body.
type Asked = (Method, String, Option<String>, Option<String>);

/// Endpoints that answer each address with a status and a text. An address it does not hold cannot be reached.
#[derive(Default)]
struct Endpoints {
    answers: BTreeMap<&'static str, (u16, String)>,
    asked: Mutex<Vec<Asked>>,
}

impl Endpoints {
    fn of(answers: &[(&'static str, u16, Value)]) -> Self {
        let answers = answers.iter();
        Self {
            answers: answers
                .map(|(url, status, body)| (*url, (*status, body.to_string())))
                .collect(),
            asked: Mutex::default(),
        }
    }
}

impl QuotaHttpGet for Endpoints {
    fn request<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        _: Duration,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<QuotaHttpResponse, String>> + Send + 'a>> {
        let authorization = headers.get("authorization").cloned();
        let asked = (method, url.to_owned(), authorization, body);
        self.asked.lock().unwrap().push(asked);
        let answer = self.answers.get(url).cloned();
        Box::pin(async {
            let (status, text) = answer.ok_or("socket hang up")?;
            Ok(QuotaHttpResponse { status, text })
        })
    }
}

async fn read(
    kind: ProviderQuotaKind,
    http: &Endpoints,
) -> Result<ProviderQuota, ProviderQuotaError> {
    let quota = kind.fetch(KEY, http, NOW).await;
    let shown = match &quota {
        Ok(quota) => quota.to_json().to_string(),
        Err(error) => error.to_string(),
    };
    assert!(!shown.contains(KEY), "{shown}");
    quota
}

/// The quota read from those answers, as it is stored.
async fn stored(kind: ProviderQuotaKind, answers: &[(&'static str, u16, Value)]) -> Value {
    let quota = read(kind, &Endpoints::of(answers)).await;
    quota.expect("a quota").to_json()
}

async fn refused(kind: ProviderQuotaKind, answers: &[(&'static str, u16, Value)]) -> String {
    let quota = read(kind, &Endpoints::of(answers)).await;
    quota.expect_err("a refusal").to_string()
}

fn zai(limits: &Value) -> Value {
    json!({ "code": 200, "msg": "Operation successful", "success": true, "data": { "level": "max", "limits": limits } })
}

#[tokio::test]
async fn a_zai_plans_limits_are_read_as_windows() {
    let limits = json!([
        { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 13, "nextResetTime": 1_790_953_200_000_u64 },
        { "type": "TIME_LIMIT", "unit": 5, "number": 1, "usage": 4000, "currentValue": 61, "remaining": 3939, "percentage": 1, "nextResetTime": 1_792_454_400_000_u64, "usageDetails": [] }
    ]);
    let http = Endpoints::of(&[(ZAI, 200, zai(&limits))]);
    let quota = read(ProviderQuotaKind::Zai, &http).await.expect("a quota");
    let windows = json!([
        { "measures": "tokens", "periodMs": FIVE_HOURS_MS, "utilization": 0.13, "resetsAt": "2026-10-02T15:00:00.000Z" },
        { "measures": "tool-calls", "periodMs": 30 * DAY_MS, "utilization": 0.01, "resetsAt": "2026-10-20T00:00:00.000Z", "limit": 4000, "used": 61, "remaining": 3939 }
    ]);
    assert_eq!(quota.to_json()["windows"], windows);
    assert_eq!(quota.observed_at, NOW_ISO);
    assert_eq!(
        (quota.source.as_str(), quota.level.as_deref()),
        ("z.ai", Some("max"))
    );
    // The endpoint takes the key with no scheme before it.
    let asked = (Method::GET, ZAI.to_owned(), Some(KEY.to_owned()), None);
    assert_eq!(*http.asked.lock().unwrap(), [asked]);

    // A unit or type it has no name for is described and never guessed at.
    let unknown = json!({ "success": true, "data": { "limits": [
        { "type": "IMAGE_LIMIT", "unit": 4, "number": 1, "percentage": 13 }
    ] } });
    let quota = stored(ProviderQuotaKind::Zai, &[(ZAI, 200, unknown)]).await;
    let window = json!({ "measures": "image_limit", "period": "unit 4 x 1", "utilization": 0.13 });
    assert_eq!(quota["windows"], json!([window]));
    assert!(quota.get("level").is_none());
}

#[tokio::test]
async fn a_zai_refusal_names_what_the_endpoint_said_and_never_the_key() {
    let failed = json!({ "success": false, "msg": "plan expired", "data": { "limits": [] } });
    for (status, body, said) in [
        (401, json!({ "denied": KEY }), "answered HTTP 401"),
        (500, json!({ "failure": KEY }), "answered HTTP 500"),
        (
            200,
            json!({ "success": true, "data": { "limits": "none", "echoed": KEY } }),
            "answered an unexpected shape: data.limits",
        ),
        (200, failed, "reported failure: plan expired"),
    ] {
        let refusal = refused(ProviderQuotaKind::Zai, &[(ZAI, status, body)]).await;
        let start = format!("z.ai usage endpoint: {said}");
        assert!(refusal.starts_with(&start), "{refusal}");
    }
    let mut page = Endpoints::default();
    page.answers
        .insert(ZAI, (200, format!("<html>{KEY}</html>")));
    let refusal = read(ProviderQuotaKind::Zai, &page)
        .await
        .expect_err("a page");
    assert!(
        refusal
            .to_string()
            .ends_with("answered something that is not JSON")
    );
    let unreachable = refused(ProviderQuotaKind::Zai, &[]).await;
    assert!(unreachable.ends_with("socket hang up"), "{unreachable}");
}

/// An OpenRouter key with the free allowance, and `changes` to it.
fn router_key(changes: &Value) -> Value {
    let mut key = json!({ "limit": null, "limit_remaining": null, "limit_reset": null, "is_free_tier": false, "usage": 0.44, "free_model_daily_requests": { "used": 250, "limit": 1000, "remaining": 750 } });
    for (name, value) in changes.as_object().expect("changes") {
        key[name] = value.clone();
    }
    json!({ "data": key })
}

#[tokio::test]
async fn an_openrouter_keys_cap_credits_and_free_allowance_are_windows() {
    let credits = json!({ "data": { "total_credits": 15, "total_usage": 15.504849611 } });
    let http = Endpoints::of(&[
        (ROUTER_KEY, 200, router_key(&json!({}))),
        (ROUTER_CREDITS, 200, credits.clone()),
    ]);
    let quota = read(ProviderQuotaKind::OpenRouter, &http)
        .await
        .expect("a quota");
    let free = json!({ "measures": "free-model-requests", "periodMs": DAY_MS, "utilization": 0.25, "resetsAt": "2026-10-03T00:00:00.000Z", "limit": 1000, "used": 250, "remaining": 750 });
    let overspent = json!({ "measures": "account-credits", "period": "prepaid", "utilization": 15.504849611 / 15.0, "limit": 15, "used": 15.504849611, "remaining": 0 });
    assert_eq!(quota.to_json()["windows"], json!([overspent, free]));
    assert_eq!((quota.source.as_str(), quota.level), ("OpenRouter", None));
    let bearer = Some(format!("Bearer {KEY}"));
    let asked =
        [ROUTER_KEY, ROUTER_CREDITS].map(|url| (Method::GET, url.to_owned(), bearer.clone(), None));
    assert_eq!(*http.asked.lock().unwrap(), asked);

    let capped = json!({ "limit": 50, "limit_remaining": 20, "limit_reset": "monthly", "is_free_tier": true });
    let quota = stored(
        ProviderQuotaKind::OpenRouter,
        &[
            (ROUTER_KEY, 200, router_key(&capped)),
            // A regular key may not be shown the account's balance.
            (ROUTER_CREDITS, 403, json!({})),
        ],
    )
    .await;
    let cap = json!({ "measures": "key-credits", "period": "monthly", "utilization": 0.6, "limit": 50, "used": 30, "remaining": 20 });
    assert_eq!(quota["windows"], json!([cap, free]));
    assert_eq!(quota["level"], "free");
}

#[tokio::test]
async fn an_openrouter_refusal_never_shows_the_key() {
    let wrong = json!({ "data": { "limit": "lots", "echoed": KEY } });
    for (status, body, said) in [
        (
            403,
            json!({ "error": KEY }),
            "/api/v1/key refused the key (HTTP 403)",
        ),
        (
            500,
            json!({ "error": KEY }),
            "/api/v1/key answered HTTP 500",
        ),
        (
            200,
            wrong,
            "/api/v1/key answered an unexpected shape: data.limit",
        ),
    ] {
        let answers = [(ROUTER_KEY, status, body)];
        let refusal = refused(ProviderQuotaKind::OpenRouter, &answers).await;
        let start = format!("OpenRouter usage endpoint: {said}");
        assert!(refusal.starts_with(&start), "{refusal}");
    }
}

#[tokio::test]
async fn a_cloud_code_summary_is_read_with_its_account_and_plan() {
    let buckets = json!([
        { "bucketId": "gemini-5h", "remainingFraction": 0.75, "resetTime": "2026-10-02T15:00:00.000Z" },
        { "bucketId": "3p-weekly", "remainingFraction": 0.5 },
        { "bucketId": "another" }
    ]);
    let summary = json!({ "groups": [{ "buckets": buckets }] });
    let free = json!({ "id": "free-tier", "name": "Antigravity" });
    let paid = json!({ "currentTier": free, "paidTier": { "id": "g1-pro-tier", "name": "Google AI Pro" } });
    let holder = json!({ "email": "alex@example.com", "sub": "12345" });
    let http = Endpoints::of(&[
        (SUMMARY, 200, summary.clone()),
        (TOKEN_INFO, 200, holder),
        (USER, 200, paid),
    ]);
    let quota = read(ProviderQuotaKind::Antigravity, &http)
        .await
        .expect("a quota")
        .to_json();
    let windows = json!([
        { "measures": "gemini-5h", "periodMs": FIVE_HOURS_MS, "utilization": 0.25, "resetsAt": "2026-10-02T15:00:00.000Z" },
        { "measures": "3p-weekly", "periodMs": 7 * DAY_MS, "utilization": 0.5 },
        { "measures": "another", "utilization": 0 }
    ]);
    assert_eq!(quota["windows"], windows);
    assert_eq!(quota["source"], "Cloud Code");
    assert_eq!(quota["level"], "Google AI Pro");
    assert_eq!(
        quota["account"],
        json!({ "email": "alex@example.com", "accountId": "12345" })
    );
    let first = http.asked.lock().unwrap()[0].clone();
    let body = r#"{"project":"aicode-consumers"}"#.to_owned();
    let bearer = format!("Bearer {KEY}");
    assert_eq!(
        first,
        (Method::POST, SUMMARY.to_owned(), Some(bearer), Some(body))
    );

    // Neither the account nor the plan is needed, and the free plan is named when none is paid for.
    let answers = [
        (SUMMARY, 200, summary.clone()),
        (TOKEN_INFO, 401, json!("")),
        (USER, 200, json!({ "currentTier": free })),
    ];
    let quota = stored(ProviderQuotaKind::Antigravity, &answers).await;
    assert_eq!(quota["level"], "Antigravity");
    assert!(quota.get("account").is_none());
}

/// An endpoint out of reach is a failed read, which keeps the last quota whole. One that answers without an account leaves it out.
#[tokio::test]
async fn a_cloud_code_read_that_cannot_reach_an_endpoint_fails_whole() {
    let summary = json!({ "groups": [] });
    let holder = json!({ "email": "alex@example.com" });
    for answers in [
        vec![(SUMMARY, 200, summary.clone())],
        vec![(SUMMARY, 200, summary), (TOKEN_INFO, 200, holder)],
    ] {
        let refusal = refused(ProviderQuotaKind::Antigravity, &answers).await;
        assert!(refusal.ends_with("socket hang up"), "{refusal}");
    }
    let odd = refused(ProviderQuotaKind::Antigravity, &[(SUMMARY, 200, json!([]))]).await;
    assert!(odd.contains("answered an unexpected shape"), "{odd}");
}

#[test]
fn an_endpoint_is_found_by_the_providers_host_alone() {
    for (base_url, source) in [
        ("https://api.z.ai/api/anthropic", Some("z.ai")),
        ("https://openrouter.ai/api", Some("OpenRouter")),
        (
            "https://daily-cloudcode-pa.googleapis.com",
            Some("Cloud Code"),
        ),
        ("https://api.anthropic.com", None),
        ("https://api.z.ai.example.com/api/anthropic", None),
        ("https://example.com/api.z.ai", None),
        ("https://example.com/openrouter.ai", None),
        ("not a url", None),
        ("", None),
    ] {
        let found = adapter_for(base_url).map(ProviderQuotaKind::source);
        assert_eq!(found, source, "{base_url}");
    }
}

#[test]
fn a_quota_stays_fresh_for_a_hundredth_of_its_shortest_known_window() {
    let of = |periods: &[Option<u64>]| {
        let windows = periods.iter().map(|period| match period {
            Some(ms) => json!({ "measures": "tokens", "utilization": 0, "periodMs": ms }),
            None => json!({ "measures": "tokens", "utilization": 0, "period": "unit 4 x 1" }),
        });
        let windows: Vec<Value> = windows.collect();
        let quota = json!({ "observedAt": NOW_ISO, "source": "z.ai", "windows": windows });
        quota_freshness_ms(&ProviderQuota::from_json(&quota).expect("a quota"))
    };
    let hundredth = |ms: u64| ms as f64 / 100.0;
    let same = |periods: &[Option<u64>], ms: f64| (of(periods) - ms).abs() < 1.0;
    assert!(same(
        &[Some(DAY_MS), Some(FIVE_HOURS_MS)],
        hundredth(FIVE_HOURS_MS)
    ));
    assert!(same(&[None, Some(DAY_MS)], hundredth(DAY_MS)));
    // Only an explicit request refreshes one with no known window.
    assert!(of(&[None]).is_infinite() && of(&[]).is_infinite());
}
