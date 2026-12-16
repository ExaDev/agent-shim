//! Typed usage snapshot/record structs, effective quota windows, launch quota
//! warnings, plan tier classification, and shared-login account helpers.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::iso_time::parse_iso_ms;
use crate::numbers::js_number_string;

use super::rate_limit::{
    LimitClassification, QuotaWindow, UnifiedRateLimit, parse_unified_rate_limit,
    sole_overage_window,
};
use super::scan::TokenUsage;
use super::{FIVE_HOUR_WINDOW_MS, SEVEN_DAY_WINDOW_MS, USAGE_SCHEMA_VERSION};

const WARNING_STATUSES: [&str; 2] = ["allowed_warning", "rejected"];
const MS_PER_HOUR: f64 = 3_600_000.0;
const MS_PER_MINUTE: f64 = 60_000.0;

fn json_f64(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

fn json_num_value(n: f64) -> Value {
    serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
}

fn json_positive_u64(value: &Value) -> Option<u64> {
    let num = value.as_number()?;
    if let Some(u) = num.as_u64() {
        return (u >= 1).then_some(u);
    }
    let f = num.as_f64()?;
    if f.is_finite() && f >= 1.0 && f.fract() == 0.0 {
        return js_number_string(f).parse::<u64>().ok();
    }
    None
}

fn json_i64(value: &Value) -> Option<i64> {
    let num = value.as_number()?;
    if let Some(i) = num.as_i64() {
        return Some(i);
    }
    if let Some(u) = num.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = num.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 {
        return js_number_string(f).parse::<i64>().ok();
    }
    None
}

fn json_nonneg_u64(value: &Value) -> Option<u64> {
    let num = value.as_number()?;
    if let Some(u) = num.as_u64() {
        return Some(u);
    }
    let f = num.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
        return js_number_string(f).parse::<u64>().ok();
    }
    None
}

/// Formats millisecond delta in largest whole unit (`<m>m`, `<h>h`, `<d>d`), matching `src/usage/preflight.ts`.
#[must_use]
pub fn format_usage_age_ms(ms: f64) -> String {
    let minutes = if ms.is_finite() && ms > 0.0 {
        (ms / MS_PER_MINUTE).floor()
    } else {
        0.0
    };
    if minutes < 60.0 {
        return format!("{}m", js_number_string(minutes));
    }
    let hours = (minutes / 60.0).floor();
    if hours < 24.0 {
        return format!("{}h", js_number_string(hours));
    }
    let days = (hours / 24.0).floor();
    format!("{}d", js_number_string(days))
}

/// Request outcome recorded on a [`UsageRecord`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestOutcome {
    Completed,
    Aborted,
}

impl RequestOutcome {
    /// Wire string (`"completed"` or `"aborted"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Aborted => "aborted",
        }
    }

    /// Parses [`RequestOutcome`] from wire string.
    #[must_use]
    pub fn from_str_wire(raw: &str) -> Option<Self> {
        match raw {
            "completed" => Some(Self::Completed),
            "aborted" => Some(Self::Aborted),
            _ => None,
        }
    }
}

/// One routed request record written to PID-sharded `usage/log/*.jsonl`.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRecord {
    pub at: String,
    pub identity: Option<String>,
    pub provider: String,
    pub session_id: Option<String>,
    pub client_session_id: Option<String>,
    pub project: Option<String>,
    pub via_headroom: Option<bool>,
    pub route: String,
    pub method: String,
    pub endpoint: String,
    pub model: Option<String>,
    pub requested_model: Option<String>,
    pub request_class: Option<String>,
    pub candidate_providers: Option<Vec<String>>,
    pub status: i64,
    pub latency_ms: u64,
    pub duration_ms: u64,
    pub outcome: RequestOutcome,
    pub usage: Option<TokenUsage>,
    pub rate_limit_headers: Option<BTreeMap<String, String>>,
    pub limit: Option<LimitClassification>,
    pub request_id: Option<String>,
}

impl UsageRecord {
    /// Parses a [`UsageRecord`] from a JSON object (without assuming external schema check).
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let at = obj.get("at")?.as_str()?.to_owned();
        let identity = obj
            .get("identity")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let provider = obj.get("provider")?.as_str()?.to_owned();
        let session_id = obj
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let client_session_id = obj
            .get("clientSessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let project = obj
            .get("project")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let via_headroom = obj.get("viaHeadroom").and_then(Value::as_bool);
        let route = obj.get("route")?.as_str()?.to_owned();
        let method = obj.get("method")?.as_str()?.to_owned();
        let endpoint = obj.get("endpoint")?.as_str()?.to_owned();
        let model = obj
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let requested_model = obj
            .get("requestedModel")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let request_class = obj
            .get("requestClass")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let candidate_providers = obj.get("candidateProviders").and_then(|v| {
            v.as_array()?
                .iter()
                .map(|s| s.as_str().map(ToOwned::to_owned))
                .collect::<Option<Vec<String>>>()
        });
        let status = json_i64(obj.get("status")?)?;
        let latency_ms = json_nonneg_u64(obj.get("latencyMs")?)?;
        let duration_ms = json_nonneg_u64(obj.get("durationMs")?)?;
        let outcome = RequestOutcome::from_str_wire(obj.get("outcome")?.as_str()?)?;
        let usage = obj.get("usage").and_then(TokenUsage::from_camel_json);
        let rate_limit_headers = obj.get("rateLimitHeaders").and_then(|v| {
            let map = v.as_object()?;
            let mut out = BTreeMap::new();
            for (k, val) in map {
                out.insert(k.clone(), val.as_str()?.to_owned());
            }
            Some(out)
        });
        let limit = obj.get("limit").and_then(LimitClassification::from_json);
        let request_id = obj
            .get("requestId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Some(Self {
            at,
            identity,
            provider,
            session_id,
            client_session_id,
            project,
            via_headroom,
            route,
            method,
            endpoint,
            model,
            requested_model,
            request_class,
            candidate_providers,
            status,
            latency_ms,
            duration_ms,
            outcome,
            usage,
            rate_limit_headers,
            limit,
            request_id,
        })
    }

    /// Serializes this record into a `usage_schema::USAGE_RECORD` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "schemaVersion".to_owned(),
            Value::Number(USAGE_SCHEMA_VERSION.into()),
        );
        obj.insert("at".to_owned(), Value::String(self.at.clone()));
        if let Some(ref id) = self.identity {
            obj.insert("identity".to_owned(), Value::String(id.clone()));
        }
        obj.insert("provider".to_owned(), Value::String(self.provider.clone()));
        if let Some(ref s) = self.session_id {
            obj.insert("sessionId".to_owned(), Value::String(s.clone()));
        }
        if let Some(ref s) = self.client_session_id {
            obj.insert("clientSessionId".to_owned(), Value::String(s.clone()));
        }
        if let Some(ref p) = self.project {
            obj.insert("project".to_owned(), Value::String(p.clone()));
        }
        if let Some(b) = self.via_headroom {
            obj.insert("viaHeadroom".to_owned(), Value::Bool(b));
        }
        obj.insert("route".to_owned(), Value::String(self.route.clone()));
        obj.insert("method".to_owned(), Value::String(self.method.clone()));
        obj.insert("endpoint".to_owned(), Value::String(self.endpoint.clone()));
        if let Some(ref m) = self.model {
            obj.insert("model".to_owned(), Value::String(m.clone()));
        }
        if let Some(ref m) = self.requested_model {
            obj.insert("requestedModel".to_owned(), Value::String(m.clone()));
        }
        if let Some(ref rc) = self.request_class {
            obj.insert("requestClass".to_owned(), Value::String(rc.clone()));
        }
        if let Some(ref cps) = self.candidate_providers {
            obj.insert(
                "candidateProviders".to_owned(),
                Value::Array(cps.iter().cloned().map(Value::String).collect()),
            );
        }
        obj.insert("status".to_owned(), Value::Number(self.status.into()));
        obj.insert(
            "latencyMs".to_owned(),
            Value::Number(self.latency_ms.into()),
        );
        obj.insert(
            "durationMs".to_owned(),
            Value::Number(self.duration_ms.into()),
        );
        obj.insert(
            "outcome".to_owned(),
            Value::String(self.outcome.as_str().to_owned()),
        );
        if let Some(ref u) = self.usage {
            obj.insert("usage".to_owned(), u.to_json());
        }
        if let Some(ref hdrs) = self.rate_limit_headers {
            let map: Map<String, Value> = hdrs
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            obj.insert("rateLimitHeaders".to_owned(), Value::Object(map));
        }
        if let Some(ref lim) = self.limit {
            obj.insert("limit".to_owned(), lim.to_json());
        }
        if let Some(ref req_id) = self.request_id {
            obj.insert("requestId".to_owned(), Value::String(req_id.clone()));
        }
        Value::Object(obj)
    }
}

/// Quota window pulled from a provider's usage endpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderQuotaWindow {
    pub measures: String,
    pub period_ms: Option<u64>,
    pub period: Option<String>,
    pub utilization: f64,
    pub resets_at: Option<String>,
    pub limit: Option<f64>,
    pub used: Option<f64>,
    pub remaining: Option<f64>,
}

impl ProviderQuotaWindow {
    /// Parses [`ProviderQuotaWindow`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let measures = obj.get("measures")?.as_str()?.to_owned();
        let period_ms = obj.get("periodMs").and_then(json_positive_u64);
        let period = obj
            .get("period")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let utilization = obj
            .get("utilization")
            .and_then(json_f64)
            .filter(|n| *n >= 0.0)?;
        let resets_at = obj
            .get("resetsAt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let limit = obj.get("limit").and_then(json_f64).filter(|n| *n >= 0.0);
        let used = obj.get("used").and_then(json_f64).filter(|n| *n >= 0.0);
        let remaining = obj
            .get("remaining")
            .and_then(json_f64)
            .filter(|n| *n >= 0.0);
        Some(Self {
            measures,
            period_ms,
            period,
            utilization,
            resets_at,
            limit,
            used,
            remaining,
        })
    }

    /// Serializes [`ProviderQuotaWindow`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("measures".to_owned(), Value::String(self.measures.clone()));
        if let Some(ms) = self.period_ms {
            obj.insert("periodMs".to_owned(), Value::Number(ms.into()));
        }
        if let Some(ref p) = self.period {
            obj.insert("period".to_owned(), Value::String(p.clone()));
        }
        obj.insert("utilization".to_owned(), json_num_value(self.utilization));
        if let Some(ref r) = self.resets_at {
            obj.insert("resetsAt".to_owned(), Value::String(r.clone()));
        }
        if let Some(l) = self.limit {
            obj.insert("limit".to_owned(), json_num_value(l));
        }
        if let Some(u) = self.used {
            obj.insert("used".to_owned(), json_num_value(u));
        }
        if let Some(rem) = self.remaining {
            obj.insert("remaining".to_owned(), json_num_value(rem));
        }
        Value::Object(obj)
    }
}

/// Optional account identifier returned by a provider's quota endpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAccount {
    pub email: Option<String>,
    pub account_id: Option<String>,
}

impl ProviderAccount {
    /// Parses [`ProviderAccount`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            email: obj
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            account_id: obj
                .get("accountId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        })
    }

    /// Serializes [`ProviderAccount`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(ref e) = self.email {
            obj.insert("email".to_owned(), Value::String(e.clone()));
        }
        if let Some(ref id) = self.account_id {
            obj.insert("accountId".to_owned(), Value::String(id.clone()));
        }
        Value::Object(obj)
    }
}

/// Quota fetched from a provider's own usage endpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderQuota {
    pub observed_at: String,
    pub source: String,
    pub level: Option<String>,
    pub account: Option<ProviderAccount>,
    pub windows: Vec<ProviderQuotaWindow>,
}

impl ProviderQuota {
    /// Parses [`ProviderQuota`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let observed_at = obj.get("observedAt")?.as_str()?.to_owned();
        let source = obj.get("source")?.as_str()?.to_owned();
        let level = obj
            .get("level")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let account = obj.get("account").and_then(ProviderAccount::from_json);
        let windows = obj
            .get("windows")?
            .as_array()?
            .iter()
            .map(ProviderQuotaWindow::from_json)
            .collect::<Option<Vec<ProviderQuotaWindow>>>()?;
        Some(Self {
            observed_at,
            source,
            level,
            account,
            windows,
        })
    }

    /// Serializes [`ProviderQuota`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "observedAt".to_owned(),
            Value::String(self.observed_at.clone()),
        );
        obj.insert("source".to_owned(), Value::String(self.source.clone()));
        if let Some(ref lvl) = self.level {
            obj.insert("level".to_owned(), Value::String(lvl.clone()));
        }
        if let Some(ref acct) = self.account {
            obj.insert("account".to_owned(), acct.to_json());
        }
        obj.insert(
            "windows".to_owned(),
            Value::Array(
                self.windows
                    .iter()
                    .map(ProviderQuotaWindow::to_json)
                    .collect(),
            ),
        );
        Value::Object(obj)
    }
}

/// Latest rate-limit headers & unified interpretation observed for a provider.
#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitState {
    pub observed_at: String,
    pub headers: BTreeMap<String, String>,
    pub unified: Option<UnifiedRateLimit>,
    pub plan_windows_unavailable_at: Option<String>,
}

impl RateLimitState {
    /// Parses [`RateLimitState`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let observed_at = obj.get("observedAt")?.as_str()?.to_owned();
        let hdr_obj = obj.get("headers")?.as_object()?;
        let mut headers = BTreeMap::new();
        for (k, v) in hdr_obj {
            headers.insert(k.clone(), v.as_str()?.to_owned());
        }
        let unified = obj.get("unified").and_then(UnifiedRateLimit::from_json);
        let plan_windows_unavailable_at = obj
            .get("planWindowsUnavailableAt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Some(Self {
            observed_at,
            headers,
            unified,
            plan_windows_unavailable_at,
        })
    }

    /// Serializes [`RateLimitState`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "observedAt".to_owned(),
            Value::String(self.observed_at.clone()),
        );
        let hdr_map: Map<String, Value> = self
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        obj.insert("headers".to_owned(), Value::Object(hdr_map));
        if let Some(ref u) = self.unified {
            obj.insert("unified".to_owned(), u.to_json());
        }
        if let Some(ref p) = self.plan_windows_unavailable_at {
            obj.insert(
                "planWindowsUnavailableAt".to_owned(),
                Value::String(p.clone()),
            );
        }
        Value::Object(obj)
    }
}

/// Latest refusal event stored in a provider's snapshot slice.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitEvent {
    pub classification: LimitClassification,
    pub observed_at: String,
    pub status: i64,
}

impl LimitEvent {
    /// Parses [`LimitEvent`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let classification = LimitClassification::from_json(value)?;
        let observed_at = obj.get("observedAt")?.as_str()?.to_owned();
        let status = json_i64(obj.get("status")?)?;
        Some(Self {
            classification,
            observed_at,
            status,
        })
    }

    /// Serializes [`LimitEvent`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = match self.classification.to_json() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        obj.insert(
            "observedAt".to_owned(),
            Value::String(self.observed_at.clone()),
        );
        obj.insert("status".to_owned(), Value::Number(self.status.into()));
        Value::Object(obj)
    }
}

/// Latest usage state for one provider under one identity.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderUsageState {
    pub last_request_at: Option<String>,
    pub last_status: Option<i64>,
    pub last_model: Option<String>,
    pub rate_limit: Option<RateLimitState>,
    pub last_limit: Option<LimitEvent>,
    pub quota: Option<ProviderQuota>,
}

impl ProviderUsageState {
    /// Parses [`ProviderUsageState`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            last_request_at: obj
                .get("lastRequestAt")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            last_status: obj.get("lastStatus").and_then(json_i64),
            last_model: obj
                .get("lastModel")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            rate_limit: obj.get("rateLimit").and_then(RateLimitState::from_json),
            last_limit: obj.get("lastLimit").and_then(LimitEvent::from_json),
            quota: obj.get("quota").and_then(ProviderQuota::from_json),
        })
    }

    /// Serializes [`ProviderUsageState`] to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(ref r) = self.last_request_at {
            obj.insert("lastRequestAt".to_owned(), Value::String(r.clone()));
        }
        if let Some(s) = self.last_status {
            obj.insert("lastStatus".to_owned(), Value::Number(s.into()));
        }
        if let Some(ref m) = self.last_model {
            obj.insert("lastModel".to_owned(), Value::String(m.clone()));
        }
        if let Some(ref rl) = self.rate_limit {
            obj.insert("rateLimit".to_owned(), rl.to_json());
        }
        if let Some(ref ll) = self.last_limit {
            obj.insert("lastLimit".to_owned(), ll.to_json());
        }
        if let Some(ref q) = self.quota {
            obj.insert("quota".to_owned(), q.to_json());
        }
        Value::Object(obj)
    }
}

/// Account metadata copied from `.claude.json`'s `oauthAccount` block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountMetadata {
    pub account_uuid: Option<String>,
    pub email_address: Option<String>,
    pub display_name: Option<String>,
    pub organization_uuid: Option<String>,
    pub organization_name: Option<String>,
    pub organization_type: Option<String>,
    pub organization_role: Option<String>,
    pub workspace_role: Option<String>,
    pub billing_type: Option<String>,
    pub seat_tier: Option<String>,
    pub organization_rate_limit_tier: Option<String>,
    pub user_rate_limit_tier: Option<String>,
    pub has_extra_usage_enabled: Option<bool>,
    pub subscription_created_at: Option<String>,
    pub account_created_at: Option<String>,
}

impl AccountMetadata {
    /// Parses [`AccountMetadata`] from a JSON object (ignoring absent fields).
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let str_field = |k: &str| obj.get(k).and_then(Value::as_str).map(ToOwned::to_owned);
        Some(Self {
            account_uuid: str_field("accountUuid"),
            email_address: str_field("emailAddress"),
            display_name: str_field("displayName"),
            organization_uuid: str_field("organizationUuid"),
            organization_name: str_field("organizationName"),
            organization_type: str_field("organizationType"),
            organization_role: str_field("organizationRole"),
            workspace_role: str_field("workspaceRole"),
            billing_type: str_field("billingType"),
            seat_tier: str_field("seatTier"),
            organization_rate_limit_tier: str_field("organizationRateLimitTier"),
            user_rate_limit_tier: str_field("userRateLimitTier"),
            has_extra_usage_enabled: obj.get("hasExtraUsageEnabled").and_then(Value::as_bool),
            subscription_created_at: str_field("subscriptionCreatedAt"),
            account_created_at: str_field("accountCreatedAt"),
        })
    }

    /// Serializes populated fields into a `usage_schema::ACCOUNT_METADATA` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        for (key, val) in [
            ("accountUuid", &self.account_uuid),
            ("emailAddress", &self.email_address),
            ("displayName", &self.display_name),
            ("organizationUuid", &self.organization_uuid),
            ("organizationName", &self.organization_name),
            ("organizationType", &self.organization_type),
            ("organizationRole", &self.organization_role),
            ("workspaceRole", &self.workspace_role),
            ("billingType", &self.billing_type),
            ("seatTier", &self.seat_tier),
            (
                "organizationRateLimitTier",
                &self.organization_rate_limit_tier,
            ),
            ("userRateLimitTier", &self.user_rate_limit_tier),
            ("subscriptionCreatedAt", &self.subscription_created_at),
            ("accountCreatedAt", &self.account_created_at),
        ] {
            if let Some(s) = val {
                obj.insert(key.to_owned(), Value::String(s.clone()));
            }
        }
        if let Some(b) = self.has_extra_usage_enabled {
            obj.insert("hasExtraUsageEnabled".to_owned(), Value::Bool(b));
        }
        Value::Object(obj)
    }
}

/// Snapshot file stored under `usage/snapshots/<id>.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageSnapshot {
    pub identity: String,
    pub updated_at: String,
    pub account: Option<AccountMetadata>,
    pub providers: BTreeMap<String, ProviderUsageState>,
}

impl UsageSnapshot {
    /// Parses [`UsageSnapshot`] from JSON.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let identity = obj.get("identity")?.as_str()?.to_owned();
        let updated_at = obj.get("updatedAt")?.as_str()?.to_owned();
        let account = obj.get("account").and_then(AccountMetadata::from_json);
        let prov_obj = obj.get("providers")?.as_object()?;
        let mut providers = BTreeMap::new();
        for (name, state_val) in prov_obj {
            providers.insert(name.clone(), ProviderUsageState::from_json(state_val)?);
        }
        Some(Self {
            identity,
            updated_at,
            account,
            providers,
        })
    }

    /// Serializes [`UsageSnapshot`] to a `usage_schema::USAGE_SNAPSHOT` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "schemaVersion".to_owned(),
            Value::Number(USAGE_SCHEMA_VERSION.into()),
        );
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        obj.insert(
            "updatedAt".to_owned(),
            Value::String(self.updated_at.clone()),
        );
        if let Some(ref acct) = self.account {
            obj.insert("account".to_owned(), acct.to_json());
        }
        let prov_map: Map<String, Value> = self
            .providers
            .iter()
            .map(|(k, v)| (k.clone(), v.to_json()))
            .collect();
        obj.insert("providers".to_owned(), Value::Object(prov_map));
        Value::Object(obj)
    }
}

/// Windows read by pool ranking alongside their observation timestamp.
#[derive(Clone, Debug, PartialEq)]
pub struct RankingWindows {
    pub unified: UnifiedRateLimit,
    pub observed_at: String,
}

fn binding_window(quota: &ProviderQuota, period_ms: u64) -> Option<QuotaWindow> {
    let mut tightest: Option<&ProviderQuotaWindow> = None;
    for window in &quota.windows {
        if window.period_ms == Some(period_ms)
            && tightest.is_none_or(|b| window.utilization > b.utilization)
        {
            tightest = Some(window);
        }
    }
    let w = tightest?;
    Some(QuotaWindow {
        utilization: Some(w.utilization),
        resets_at: w.resets_at.clone(),
        status: Some(
            if w.utilization >= 1.0 {
                "rejected"
            } else {
                "allowed"
            }
            .to_owned(),
        ),
        grace_utilization: None,
    })
}

fn unified_from_quota(quota: &ProviderQuota) -> Option<UnifiedRateLimit> {
    let five_hour = binding_window(quota, FIVE_HOUR_WINDOW_MS);
    let seven_day = binding_window(quota, SEVEN_DAY_WINDOW_MS);
    if five_hour.is_none() && seven_day.is_none() {
        return None;
    }
    Some(UnifiedRateLimit {
        five_hour,
        seven_day,
        ..Default::default()
    })
}

/// Resolves the [`RankingWindows`] for one provider slice of a usage snapshot.
#[must_use]
pub fn ranking_windows_of(
    provider: Option<&str>,
    state: Option<&ProviderUsageState>,
) -> Option<RankingWindows> {
    let state = state?;
    let recorded = state.rate_limit.as_ref();
    if provider.is_none() {
        let rl = recorded?;
        let unified = rl.unified.as_ref()?;
        return Some(RankingWindows {
            unified: unified.clone(),
            observed_at: rl.observed_at.clone(),
        });
    }
    if let Some(rl) = recorded
        && let Some(ref unified) = rl.unified
        && (unified.five_hour.is_some() || unified.seven_day.is_some())
    {
        return Some(RankingWindows {
            unified: unified.clone(),
            observed_at: rl.observed_at.clone(),
        });
    }
    let quota = state.quota.as_ref()?;
    let pulled = unified_from_quota(quota)?;
    Some(RankingWindows {
        unified: pulled,
        observed_at: quota.observed_at.clone(),
    })
}

/// Facts exposed to pool `when` predicates for a single quota window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoolWindowFacts {
    pub remaining: f64,
    pub utilization: f64,
    pub hours_until_reset: f64,
}

/// All window facts derived from a [`UnifiedRateLimit`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuotaFacts {
    pub five_hour: Option<PoolWindowFacts>,
    pub seven_day: Option<PoolWindowFacts>,
    pub extra_usage: Option<PoolWindowFacts>,
}

/// Converts a single [`QuotaWindow`] into [`PoolWindowFacts`] at `now_ms`.
#[must_use]
pub fn window_facts(window: Option<&QuotaWindow>, now_ms: f64) -> Option<PoolWindowFacts> {
    let w = window?;
    let utilization = w.utilization?;
    let resets_ms = w.resets_at.as_deref().and_then(parse_iso_ms)?;
    Some(PoolWindowFacts {
        remaining: (1.0 - utilization).max(0.0),
        utilization,
        hours_until_reset: ((resets_ms - now_ms) / MS_PER_HOUR).max(0.0),
    })
}

/// Extracts `five_hour`, `seven_day`, and (if sole budget) `extra_usage` facts from `unified`.
#[must_use]
pub fn quota_facts_of(unified: Option<&UnifiedRateLimit>, now_ms: f64) -> QuotaFacts {
    let Some(u) = unified else {
        return QuotaFacts::default();
    };
    let sole = sole_overage_window(u);
    QuotaFacts {
        five_hour: window_facts(u.five_hour.as_ref(), now_ms),
        seven_day: window_facts(u.seven_day.as_ref(), now_ms),
        extra_usage: window_facts(sole.as_ref(), now_ms),
    }
}

/// Quota window interpreted against the current clock `now_ms`.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectiveWindow {
    pub reset: bool,
    pub utilization: Option<f64>,
    pub resets_at_ms: Option<f64>,
    pub status: Option<String>,
}

/// Evaluates `window` at `now_ms`: a past or equal `resetsAt` yields an empty reset window.
#[must_use]
pub fn effective_window(window: &QuotaWindow, now_ms: f64) -> EffectiveWindow {
    let resets_at_ms = window.resets_at.as_deref().and_then(parse_iso_ms);
    if let Some(at) = resets_at_ms
        && at <= now_ms
    {
        return EffectiveWindow {
            reset: true,
            utilization: Some(0.0),
            resets_at_ms: None,
            status: None,
        };
    }
    EffectiveWindow {
        reset: false,
        utilization: window.utilization,
        resets_at_ms,
        status: window.status.clone(),
    }
}

/// Non-blocking launch warnings for windows marked `allowed_warning` or `rejected` (while unreset).
#[must_use]
pub fn quota_warnings(
    snapshot: Option<&UsageSnapshot>,
    provider: &str,
    now_ms: f64,
) -> Vec<String> {
    let Some(snap) = snapshot else {
        return Vec::new();
    };
    let Some(rate_limit) = snap
        .providers
        .get(provider)
        .and_then(|p| p.rate_limit.as_ref())
    else {
        return Vec::new();
    };
    let Some(ref unified) = rate_limit.unified else {
        return Vec::new();
    };
    let obs_ms = parse_iso_ms(&rate_limit.observed_at).unwrap_or(now_ms);
    let age = format_usage_age_ms(now_ms - obs_ms);
    let extra = sole_overage_window(unified);
    let mut warnings = Vec::new();
    for (name, win) in [
        ("five-hour", unified.five_hour.as_ref()),
        ("seven-day", unified.seven_day.as_ref()),
        ("extra-usage", extra.as_ref()),
    ] {
        let Some(window) = win else {
            continue;
        };
        let eff = effective_window(window, now_ms);
        let Some(ref st) = eff.status else {
            continue;
        };
        if !WARNING_STATUSES.contains(&st.as_str()) {
            continue;
        }
        let reset = window
            .resets_at
            .as_deref()
            .map_or_else(String::new, |r| format!(", resets {r}"));
        let verdict = if st == "rejected" {
            "exhausted"
        } else {
            "nearly used"
        };
        warnings.push(format!(
            "agent-shim: identity {}: the {name} quota is {verdict}{reset} (last seen {age} ago)",
            snap.identity
        ));
    }
    warnings
}

/// Subscription capacity classification for an account or provider quota level.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanClass {
    Subscription {
        capacity: f64,
        recognised: bool,
        tier: Option<String>,
    },
    PayPerUse {
        tier: Option<String>,
    },
}

fn tier_has_suffix(tier: &str, suffix: &str) -> bool {
    tier.strip_suffix(suffix)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('_'))
}

fn trailing_multiplier(tier: &str) -> Option<f64> {
    let before_x = tier.strip_suffix('x')?;
    let segment = before_x.rsplit_once('_').map_or(before_x, |(_, seg)| seg);
    if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: f64 = segment.parse().ok()?;
    (val.is_finite() && val > 0.0).then_some(val)
}

/// Classifies an account's plan from its `AccountMetadata` tiers (`src/usage/plan.ts::planOf`).
#[must_use]
pub fn plan_of(account: Option<&AccountMetadata>) -> PlanClass {
    if let Some(user_tier) = account.and_then(|a| a.user_rate_limit_tier.as_deref())
        && tier_has_suffix(user_tier, "zero")
    {
        return PlanClass::PayPerUse {
            tier: Some(user_tier.to_owned()),
        };
    }
    let tier = account.and_then(|a| {
        a.organization_rate_limit_tier
            .as_deref()
            .or(a.user_rate_limit_tier.as_deref())
    });
    let Some(tier_str) = tier else {
        return PlanClass::Subscription {
            capacity: 1.0,
            recognised: false,
            tier: None,
        };
    };
    if tier_has_suffix(tier_str, "zero") {
        return PlanClass::PayPerUse {
            tier: Some(tier_str.to_owned()),
        };
    }
    if let Some(capacity) = trailing_multiplier(tier_str) {
        return PlanClass::Subscription {
            capacity,
            recognised: true,
            tier: Some(tier_str.to_owned()),
        };
    }
    let base = tier_has_suffix(tier_str, "pro") || tier_has_suffix(tier_str, "free");
    PlanClass::Subscription {
        capacity: 1.0,
        recognised: base,
        tier: Some(tier_str.to_owned()),
    }
}

/// Classifies a provider launch's plan strictly from `quota.level`.
#[must_use]
pub fn plan_of_provider_quota(quota: Option<&ProviderQuota>) -> PlanClass {
    let level = quota.and_then(|q| q.level.clone());
    match level {
        None => plan_of(None),
        Some(lvl) => {
            let synthetic = AccountMetadata {
                organization_rate_limit_tier: Some(lvl),
                ..Default::default()
            };
            plan_of(Some(&synthetic))
        }
    }
}

/// Public summary fields of an identity's login account (`identity list` / `identity show`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdentityAccountSummary {
    pub email_address: Option<String>,
    pub organization_name: Option<String>,
    pub organization_type: Option<String>,
    pub organization_role: Option<String>,
    pub billing_type: Option<String>,
    pub seat_tier: Option<String>,
}

impl IdentityAccountSummary {
    /// Serializes populated summary fields into a JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        for (k, v) in [
            ("emailAddress", &self.email_address),
            ("organizationName", &self.organization_name),
            ("organizationType", &self.organization_type),
            ("organizationRole", &self.organization_role),
            ("billingType", &self.billing_type),
            ("seatTier", &self.seat_tier),
        ] {
            if let Some(s) = v {
                obj.insert(k.to_owned(), Value::String(s.clone()));
            }
        }
        Value::Object(obj)
    }
}

/// Returns populated display-summary fields of `account`, or `None` when empty.
#[must_use]
pub fn summarise_identity_account(account: &AccountMetadata) -> Option<IdentityAccountSummary> {
    let summary = IdentityAccountSummary {
        email_address: account.email_address.clone(),
        organization_name: account.organization_name.clone(),
        organization_type: account.organization_type.clone(),
        organization_role: account.organization_role.clone(),
        billing_type: account.billing_type.clone(),
        seat_tier: account.seat_tier.clone(),
    };
    if summary.email_address.is_none()
        && summary.organization_name.is_none()
        && summary.organization_type.is_none()
        && summary.organization_role.is_none()
        && summary.billing_type.is_none()
        && summary.seat_tier.is_none()
    {
        None
    } else {
        Some(summary)
    }
}

/// Organisation string as `account show` / `identity list` formats it (`name, type`).
#[must_use]
pub fn describe_account_organisation(
    org_name: Option<&str>,
    org_type: Option<&str>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(name) = org_name {
        parts.push(name);
    }
    if let Some(kind) = org_type {
        parts.push(kind);
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Billing + seat tier line as `identity list` / `identity show` formats it.
#[must_use]
pub fn describe_account_plan(
    billing_type: Option<&str>,
    seat_tier: Option<&str>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(billing) = billing_type {
        parts.push(format!("billing {billing}"));
    }
    if let Some(seat) = seat_tier {
        parts.push(format!("seat tier {seat}"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// `email (organisation)`, `email`, or `organisation`.
#[must_use]
pub fn describe_account_holder(summary: &IdentityAccountSummary) -> Option<String> {
    let org = describe_account_organisation(
        summary.organization_name.as_deref(),
        summary.organization_type.as_deref(),
    );
    match (summary.email_address.as_deref(), org) {
        (None, o) => o,
        (Some(email), None) => Some(email.to_owned()),
        (Some(email), Some(o)) => Some(format!("{email} ({o})")),
    }
}

/// Single-line description of an [`IdentityAccountSummary`].
#[must_use]
pub fn describe_identity_account(summary: &IdentityAccountSummary) -> String {
    let mut parts = Vec::new();
    if let Some(holder) = describe_account_holder(summary) {
        parts.push(holder);
    }
    if let Some(ref role) = summary.organization_role {
        parts.push(format!("role {role}"));
    }
    if let Some(plan) = describe_account_plan(
        summary.billing_type.as_deref(),
        summary.seat_tier.as_deref(),
    ) {
        parts.push(plan);
    }
    parts.join("; ")
}

/// Shared-login equality key (`JSON.stringify([accountUuid, organizationUuid ?? null])`), or `None`
/// when `account_uuid` is absent.
#[must_use]
pub fn login_key_of(account: &AccountMetadata) -> Option<String> {
    let acct = account.account_uuid.as_deref()?;
    let arr = serde_json::json!([acct, account.organization_uuid.as_deref()]);
    serde_json::to_string(&arr).ok()
}

/// Groups indices into `items` that share the same `Some(key)` (`len > 1`), preserving first-seen order.
#[must_use]
pub fn group_shared_logins<T>(
    items: &[T],
    key_of: impl Fn(&T) -> Option<String>,
) -> Vec<Vec<usize>> {
    let mut by_key: BTreeMap<String, usize> = BTreeMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if let Some(key) = key_of(item) {
            if let Some(&pos) = by_key.get(&key) {
                groups[pos].push(idx);
            } else {
                by_key.insert(key, groups.len());
                groups.push(vec![idx]);
            }
        }
    }
    groups.into_iter().filter(|g| g.len() > 1).collect()
}

/// Reorders indices into `items` so items sharing a `Some(key)` sit together at the first member's position.
#[must_use]
pub fn group_by_login<T>(items: &[T], key_of: impl Fn(&T) -> Option<String>) -> Vec<usize> {
    let mut by_key: BTreeMap<String, usize> = BTreeMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if let Some(key) = key_of(item) {
            if let Some(&pos) = by_key.get(&key) {
                groups[pos].push(idx);
            } else {
                by_key.insert(key, groups.len());
                groups.push(vec![idx]);
            }
        } else {
            groups.push(vec![idx]);
        }
    }
    groups.into_iter().flatten().collect()
}

/// Formats `["a", "b", "c"]` as `"a, b and c"`, `["a", "b"]` as `"a and b"`, `["a"]` as `"a"`.
#[must_use]
pub fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

#[allow(dead_code)]
fn _keep_parse_unified_used() {
    let _ = parse_unified_rate_limit(&BTreeMap::new());
}
