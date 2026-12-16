//! Pure usage scanning, rate-limit classification, unified 429 refusal
//! synthesis, snapshot/log persistence, reset schedules, and pool ranking.

pub mod pick;
pub mod pool_pick;
pub mod rate_limit;
pub mod resets;
pub mod scan;
pub mod store;
pub mod unified_refusal;
pub mod windows;

#[cfg(test)]
mod tests;

/// Provider identifier used for OAuth launches targeting Anthropic directly.
pub const ANTHROPIC_PROVIDER: &str = "anthropic";

/// Schema version shared by `usage` log records and snapshots.
pub const USAGE_SCHEMA_VERSION: u64 = 1;

/// Anthropic 5-hour subscription window length in milliseconds.
pub const FIVE_HOUR_WINDOW_MS: u64 = 5 * 3_600_000;

/// Anthropic 7-day subscription window length in milliseconds.
pub const SEVEN_DAY_WINDOW_MS: u64 = 7 * 24 * 3_600_000;

/// Usage log retention period in milliseconds (7 days).
pub const USAGE_RETENTION_MS: u64 = 7 * 86_400_000;
