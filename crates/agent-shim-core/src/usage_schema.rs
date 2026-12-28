//! The shapes of what the usage store writes: a record of one request, the snapshot of an identity's latest state, and the account metadata read from its login.

use crate::shape::{Bound, Field, Shape, opt, req};

const TEXT: Shape = Shape::Text;
const BOOLEAN: Shape = Shape::Boolean;
const INSTANT: Shape = Shape::Instant;
const NON_NEGATIVE: Shape = Shape::Number {
    whole: false,
    bound: Bound::NonNegative,
};
const WHOLE: Shape = Shape::Number {
    whole: true,
    bound: Bound::None,
};
const NON_NEGATIVE_WHOLE: Shape = Shape::Number {
    whole: true,
    bound: Bound::NonNegative,
};
const POSITIVE_WHOLE: Shape = Shape::Number {
    whole: true,
    bound: Bound::Positive,
};
const VERSION: Shape = Shape::Literal(1.0);
const TEXT_LIST: Shape = Shape::List(&TEXT);
const TEXT_RECORD: Shape = Shape::Record(&TEXT);

/// What a client's own session id may look like: letters, digits, dots, underscores and hyphens, starting with a letter or digit, up to 128 characters.
fn is_client_session_id(value: &str) -> bool {
    let mut characters = value.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && value.chars().count() <= 128
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

const CLIENT_SESSION_ID: Shape = Shape::TextWhere(is_client_session_id);
const REQUEST_CLASS: Shape = Shape::OneOf(&[
    "main",
    "subagent",
    "workflow",
    "compaction",
    "auxiliary",
    "side_reply",
    "unknown",
]);
const OUTCOME: Shape = Shape::OneOf(&["completed", "aborted"]);
const LIMIT_KIND: Shape = Shape::OneOf(&["rate-limited", "quota-exhausted"]);

const TOKEN_USAGE: Shape = Shape::Strict(&[
    opt("inputTokens", &NON_NEGATIVE_WHOLE),
    opt("outputTokens", &NON_NEGATIVE_WHOLE),
    opt("cacheCreationInputTokens", &NON_NEGATIVE_WHOLE),
    opt("cacheReadInputTokens", &NON_NEGATIVE_WHOLE),
]);

const LIMIT_FIELDS: [Field; 5] = [
    req("kind", &LIMIT_KIND),
    opt("retryAfterSeconds", &NON_NEGATIVE),
    opt("resetAt", &INSTANT),
    opt("window", &TEXT),
    req("evidence", &TEXT_LIST),
];
const LIMIT_CLASSIFICATION: Shape = Shape::Strict(&LIMIT_FIELDS);

/// The record of one request the door served.
pub static USAGE_RECORD: Shape = Shape::Strict(&[
    req("schemaVersion", &VERSION),
    req("at", &INSTANT),
    opt("identity", &TEXT),
    req("provider", &TEXT),
    opt("sessionId", &TEXT),
    opt("clientSessionId", &CLIENT_SESSION_ID),
    opt("project", &TEXT),
    opt("viaHeadroom", &BOOLEAN),
    req("route", &TEXT),
    req("method", &TEXT),
    req("endpoint", &TEXT),
    opt("model", &TEXT),
    opt("requestedModel", &TEXT),
    opt("requestClass", &REQUEST_CLASS),
    opt("candidateProviders", &TEXT_LIST),
    req("status", &WHOLE),
    req("latencyMs", &NON_NEGATIVE_WHOLE),
    req("durationMs", &NON_NEGATIVE_WHOLE),
    req("outcome", &OUTCOME),
    opt("usage", &TOKEN_USAGE),
    opt("rateLimitHeaders", &TEXT_RECORD),
    opt("limit", &LIMIT_CLASSIFICATION),
    opt("requestId", &TEXT),
]);

const QUOTA_WINDOW: Shape = Shape::Strict(&[
    opt("utilization", &NON_NEGATIVE),
    opt("resetsAt", &INSTANT),
    opt("status", &TEXT),
    opt("graceUtilization", &NON_NEGATIVE),
]);
const EXTRA_USAGE_SPEND: Shape = Shape::Strict(&[
    req("usedMinor", &NON_NEGATIVE),
    opt("limitMinor", &NON_NEGATIVE),
    req("currency", &TEXT),
]);
const UNIFIED_RATE_LIMIT: Shape = Shape::Strict(&[
    opt("status", &TEXT),
    opt("fiveHour", &QUOTA_WINDOW),
    opt("sevenDay", &QUOTA_WINDOW),
    opt("sevenDayOverageIncluded", &QUOTA_WINDOW),
    opt("representativeClaim", &TEXT),
    opt("resetAt", &INSTANT),
    opt("overageStatus", &TEXT),
    opt("overageUtilization", &NON_NEGATIVE),
    opt("overageResetsAt", &INSTANT),
    opt("overageDisabledReason", &TEXT),
    opt("overageInUse", &BOOLEAN),
    opt("extraUsageSpend", &EXTRA_USAGE_SPEND),
    opt("fallbackAvailable", &BOOLEAN),
]);
const RATE_LIMIT_STATE: Shape = Shape::Strict(&[
    req("observedAt", &INSTANT),
    req("headers", &TEXT_RECORD),
    opt("unified", &UNIFIED_RATE_LIMIT),
    opt("planWindowsUnavailableAt", &INSTANT),
]);
const LIMIT_EVENT: Shape = Shape::Strict(&[
    req("kind", &LIMIT_KIND),
    opt("retryAfterSeconds", &NON_NEGATIVE),
    opt("resetAt", &INSTANT),
    opt("window", &TEXT),
    req("evidence", &TEXT_LIST),
    req("observedAt", &INSTANT),
    req("status", &WHOLE),
]);
const PROVIDER_QUOTA_WINDOW: Shape = Shape::Strict(&[
    req("measures", &TEXT),
    opt("periodMs", &POSITIVE_WHOLE),
    opt("period", &TEXT),
    req("utilization", &NON_NEGATIVE),
    opt("resetsAt", &INSTANT),
    opt("limit", &NON_NEGATIVE),
    opt("used", &NON_NEGATIVE),
    opt("remaining", &NON_NEGATIVE),
]);
const PROVIDER_ACCOUNT: Shape = Shape::Strict(&[opt("email", &TEXT), opt("accountId", &TEXT)]);
const PROVIDER_QUOTA_WINDOWS: Shape = Shape::List(&PROVIDER_QUOTA_WINDOW);
const PROVIDER_QUOTA: Shape = Shape::Strict(&[
    req("observedAt", &INSTANT),
    req("source", &TEXT),
    opt("level", &TEXT),
    opt("account", &PROVIDER_ACCOUNT),
    req("windows", &PROVIDER_QUOTA_WINDOWS),
]);
const PROVIDER_USAGE_STATE: Shape = Shape::Strict(&[
    opt("lastRequestAt", &INSTANT),
    opt("lastStatus", &WHOLE),
    opt("lastModel", &TEXT),
    opt("rateLimit", &RATE_LIMIT_STATE),
    opt("lastLimit", &LIMIT_EVENT),
    opt("quota", &PROVIDER_QUOTA),
]);
const PROVIDERS: Shape = Shape::Record(&PROVIDER_USAGE_STATE);

/// The fields of the account metadata copied from a stored Claude login, with the shape each takes.
pub static ACCOUNT_FIELDS: [Field; 15] = [
    opt("accountUuid", &TEXT),
    opt("emailAddress", &TEXT),
    opt("displayName", &TEXT),
    opt("organizationUuid", &TEXT),
    opt("organizationName", &TEXT),
    opt("organizationType", &TEXT),
    opt("organizationRole", &TEXT),
    opt("workspaceRole", &TEXT),
    opt("billingType", &TEXT),
    opt("seatTier", &TEXT),
    opt("organizationRateLimitTier", &TEXT),
    opt("userRateLimitTier", &TEXT),
    opt("hasExtraUsageEnabled", &BOOLEAN),
    opt("subscriptionCreatedAt", &TEXT),
    opt("accountCreatedAt", &TEXT),
];
pub static ACCOUNT_METADATA: Shape = Shape::Strict(&ACCOUNT_FIELDS);

/// An identity's latest state, as the snapshot file holds it.
pub static USAGE_SNAPSHOT: Shape = Shape::Strict(&[
    req("schemaVersion", &VERSION),
    req("identity", &TEXT),
    req("updatedAt", &INSTANT),
    opt("account", &ACCOUNT_METADATA),
    req("providers", &PROVIDERS),
]);
