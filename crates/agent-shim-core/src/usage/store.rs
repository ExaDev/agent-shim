//! PID-sharded JSONL usage log and atomic per-identity usage snapshot store,
//! plus read helpers and per-identity/provider summaries.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::config_store::{ConfigFs, ConfigStoreError, io_error_with_code, is_file_fault_code};
use crate::iso_time::{iso_of, parse_iso_ms};
use crate::names::is_stored_name;
use crate::paths::LayoutPaths;
use crate::shape;
use crate::stores::identities::is_identity_directory_name;
use crate::usage_schema::{ACCOUNT_FIELDS, ACCOUNT_METADATA, USAGE_RECORD, USAGE_SNAPSHOT};

use super::USAGE_RETENTION_MS;
use super::rate_limit::{LimitKind, UnifiedRateLimit, overage_facts_of, parse_unified_rate_limit};
use super::windows::{
    AccountMetadata, LimitEvent, ProviderQuota, ProviderUsageState, RateLimitState, UsageRecord,
    UsageSnapshot,
};

const DAY_MS: f64 = 86_400_000.0;
const FIRST_ERROR_STATUS: i64 = 400;

/// Error reading a snapshot file that exists on disk but fails parsing or schema validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageSnapshotError {
    pub file: PathBuf,
    pub detail: String,
    /// The system's code when the file could not be read at all, as against one that was read and is no snapshot.
    pub code: Option<String>,
}

impl fmt::Display for UsageSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is not a usage snapshot this agent-shim can read (schema version {}): {}",
            self.file.display(),
            super::USAGE_SCHEMA_VERSION,
            self.detail
        )
    }
}

/// Error reading an identity's `.claude.json` account metadata when present but invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountMetadataError {
    pub file: PathBuf,
    pub detail: String,
    pub fault: AccountFault,
}

/// Why an identity's `.claude.json` gave no account metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountFault {
    /// The file was read and its content is refused: `detail` says what is wrong with it.
    Content,
    /// The file cannot be read for a reason of its own (no permission, a directory in its place): `detail` is the system's code.
    Unreadable,
    /// The read failed for a reason of the moment, which says nothing of the file: `detail` is the system's message.
    Transient,
}

impl fmt::Display for AccountMetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}, so its account metadata cannot be read.",
            self.file.display(),
            self.detail
        )
    }
}

/// UTC calendar day (`YYYY-MM-DD`) of `epoch_ms` for log segment filenames.
#[must_use]
pub fn segment_day(epoch_ms: f64) -> String {
    iso_of(epoch_ms)
        .as_deref()
        .and_then(|s| s.get(..10))
        .unwrap_or("1970-01-01")
        .to_owned()
}

/// Segment filename `<YYYY-MM-DD>.<pid>.jsonl`.
#[must_use]
pub fn segment_name(day: &str, pid: u32) -> String {
    format!("{day}.{pid}.jsonl")
}

/// One PID-sharded daily segment file found under `usage/log/`.
#[derive(Clone, Debug, PartialEq)]
pub struct LogSegment {
    pub name: String,
    pub day: String,
    pub ends_at: f64,
}

fn parse_segment_day(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    let (day, pid) = stem.split_once('.')?;
    let day_ok = day.len() == 10
        && day.bytes().enumerate().all(|(idx, b)| {
            if idx == 4 || idx == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    let pid_ok = !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit());
    (day_ok && pid_ok).then_some(day)
}

/// Lists valid log segments under `log_dir`, sorted oldest day first and by name within a day.
///
/// # Errors
///
/// Returns the store error of a log that cannot be listed.
pub fn list_log_segments(
    fs: &dyn ConfigFs,
    log_dir: &Path,
) -> Result<Vec<LogSegment>, ConfigStoreError> {
    let names = fs
        .list_dir(log_dir)
        .map_err(|error| io_error_with_code(log_dir, fs, error))?
        .unwrap_or_default();
    let mut segments = Vec::new();
    for name in names {
        let Some(day) = parse_segment_day(&name) else {
            continue;
        };
        let Some(start) = parse_iso_ms(&format!("{day}T00:00:00.000Z")) else {
            continue;
        };
        segments.push(LogSegment {
            day: day.to_owned(),
            name,
            ends_at: start + DAY_MS,
        });
    }
    segments.sort_by(|l, r| l.day.cmp(&r.day).then_with(|| l.name.cmp(&r.name)));
    Ok(segments)
}

/// Result of reading the usage log.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageLogRead {
    pub records: Vec<UsageRecord>,
    pub invalid_lines: usize,
}

/// One segment's records, or none for a segment pruned between the listing and the read.
fn read_segment(
    fs: &dyn ConfigFs,
    log_dir: &Path,
    segment: &LogSegment,
) -> Result<Option<UsageLogRead>, ConfigStoreError> {
    let file = log_dir.join(&segment.name);
    let Some(contents) = fs
        .read_utf8(&file)
        .map_err(|error| io_error_with_code(&file, fs, error))?
    else {
        return Ok(None);
    };
    let mut lines: Vec<&str> = contents.split('\n').collect();
    // Everything after the last newline is an in-progress append (or empty trailing string).
    lines.pop();
    let mut records = Vec::new();
    let mut invalid_lines = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            invalid_lines += 1;
            continue;
        };
        if !shape::holds(&raw, &USAGE_RECORD) {
            invalid_lines += 1;
            continue;
        }
        if let Some(rec) = UsageRecord::from_json(&raw) {
            records.push(rec);
        } else {
            invalid_lines += 1;
        }
    }
    Ok(Some(UsageLogRead {
        records,
        invalid_lines,
    }))
}

/// Reads all valid usage log records (optionally from `since_ms` inclusive), sorted oldest first.
///
/// # Errors
///
/// Returns the store error of a log that cannot be listed or a segment that cannot be read; one pruned meanwhile is skipped.
pub fn read_usage_log(
    fs: &dyn ConfigFs,
    log_dir: &Path,
    since_ms: Option<f64>,
) -> Result<UsageLogRead, ConfigStoreError> {
    let mut records = Vec::new();
    let mut invalid_lines = 0usize;
    for segment in list_log_segments(fs, log_dir)? {
        if let Some(cutoff) = since_ms
            && segment.ends_at <= cutoff
        {
            continue;
        }
        let Some(read) = read_segment(fs, log_dir, &segment)? else {
            continue;
        };
        invalid_lines += read.invalid_lines;
        for record in read.records {
            if let Some(cutoff) = since_ms {
                let Some(at_ms) = parse_iso_ms(&record.at) else {
                    continue;
                };
                if at_ms < cutoff {
                    continue;
                }
            }
            records.push(record);
        }
    }
    records.sort_by(|l, r| l.at.cmp(&r.at));
    Ok(UsageLogRead {
        records,
        invalid_lines,
    })
}

/// Reads the newest `count` valid records (oldest first), stopping as soon as earlier UTC days
/// cannot hold any of them (`readRecentUsageRecords`).
///
/// # Errors
///
/// Returns the store error of a log that cannot be listed or a segment that cannot be read; one pruned meanwhile is skipped.
pub fn read_recent_usage_records(
    fs: &dyn ConfigFs,
    log_dir: &Path,
    count: usize,
) -> Result<Vec<UsageRecord>, ConfigStoreError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut days: Vec<(f64, Vec<LogSegment>)> = Vec::new();
    for segment in list_log_segments(fs, log_dir)? {
        if let Some((last_end, list)) = days.last_mut()
            && *last_end == segment.ends_at
        {
            list.push(segment);
        } else {
            days.push((segment.ends_at, vec![segment]));
        }
    }
    let mut records: Vec<UsageRecord> = Vec::new();
    for idx in (0..days.len()).rev() {
        let mut day_records = Vec::new();
        for seg in &days[idx].1 {
            if let Some(read) = read_segment(fs, log_dir, seg)? {
                day_records.extend(read.records);
            }
        }
        day_records.extend(records);
        records = day_records;
        records.sort_by(|l, r| l.at.cmp(&r.at));
        if idx == 0 {
            break;
        }
        let older_ends_at = days[idx - 1].0;
        if records.len() >= count {
            let newest_held = &records[records.len() - count];
            if parse_iso_ms(&newest_held.at).is_some_and(|at| at >= older_ends_at) {
                break;
            }
        }
    }
    let skip = records.len().saturating_sub(count);
    Ok(records.split_off(skip))
}

/// Validates and constructs `<snapshots_dir>/<identity>.json`.
///
/// # Errors
///
/// Returns an error if `identity` is not a valid directory id (`is_identity_directory_name`).
pub fn snapshot_path(snapshots_dir: &Path, identity: &str) -> Result<PathBuf, String> {
    if !is_identity_directory_name(identity) {
        return Err(format!(
            "\"identity\" id {identity:?} cannot name a snapshot file"
        ));
    }
    Ok(snapshots_dir.join(format!("{identity}.json")))
}

/// Reads and validates an identity's snapshot file (`Ok(None)` when absent).
///
/// # Errors
///
/// Returns [`UsageSnapshotError`] when the snapshot file exists but is invalid JSON or fails schema validation.
pub fn read_usage_snapshot(
    fs: &dyn ConfigFs,
    snapshots_dir: &Path,
    identity: &str,
) -> Result<Option<UsageSnapshot>, UsageSnapshotError> {
    let file = snapshot_path(snapshots_dir, identity).map_err(|detail| UsageSnapshotError {
        file: snapshots_dir.join(format!("{identity}.json")),
        detail,
        code: None,
    })?;
    let raw = match fs.read_utf8(&file) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(err) => {
            return Err(UsageSnapshotError {
                file,
                detail: err.to_string(),
                code: fs.fault_code(&err),
            });
        }
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| UsageSnapshotError {
        file: file.clone(),
        detail: "not valid JSON".to_owned(),
        code: None,
    })?;
    if !shape::holds(&parsed, &USAGE_SNAPSHOT) {
        return Err(UsageSnapshotError {
            file,
            detail: "does not match the UsageSnapshot schema".to_owned(),
            code: None,
        });
    }
    UsageSnapshot::from_json(&parsed)
        .map(Some)
        .ok_or(UsageSnapshotError {
            file,
            detail: "does not match the UsageSnapshot schema".to_owned(),
            code: None,
        })
}

/// Lists and parses every valid identity snapshot in `snapshots_dir`, sorted by `identity`.
///
/// # Errors
///
/// Propagates [`UsageSnapshotError`] if a stored snapshot file is corrupt or fails schema validation.
pub fn list_usage_snapshots(
    fs: &dyn ConfigFs,
    snapshots_dir: &Path,
) -> Result<Vec<UsageSnapshot>, UsageSnapshotError> {
    let entries = match fs.list_dir(snapshots_dir) {
        Ok(entries) => entries.unwrap_or_default(),
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => Vec::new(),
        Err(err) => {
            return Err(UsageSnapshotError {
                file: snapshots_dir.to_path_buf(),
                detail: err.to_string(),
                code: fs.fault_code(&err),
            });
        }
    };
    let mut snapshots = Vec::new();
    for entry in entries {
        let Some(identity) = entry.strip_suffix(".json") else {
            continue;
        };
        if !is_stored_name(identity) || identity.starts_with('.') {
            continue;
        }
        if let Some(snap) = read_usage_snapshot(fs, snapshots_dir, identity)? {
            snapshots.push(snap);
        }
    }
    snapshots.sort_by(|l, r| l.identity.cmp(&r.identity));
    Ok(snapshots)
}

/// Strictly reads `.claude.json`'s `oauthAccount` block for `identity`, distinguishing absent vs corrupt.
///
/// # Errors
///
/// Returns [`AccountMetadataError`] when `.claude.json` exists but is malformed JSON or has invalid field types.
pub fn read_account_metadata_strict(
    fs: &dyn ConfigFs,
    identities_dir: &Path,
    identity: &str,
) -> Result<Option<AccountMetadata>, AccountMetadataError> {
    if !is_identity_directory_name(identity) {
        return Err(AccountMetadataError {
            file: identities_dir.join(identity).join(".claude.json"),
            detail: format!("invalid identity directory id {identity:?}"),
            fault: AccountFault::Content,
        });
    }
    let file = identities_dir.join(identity).join(".claude.json");
    let raw = match fs.read_utf8(&file) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(err) => {
            return Err(
                match fs.fault_code(&err).filter(|code| is_file_fault_code(code)) {
                    Some(code) => AccountMetadataError {
                        file,
                        detail: code,
                        fault: AccountFault::Unreadable,
                    },
                    None => AccountMetadataError {
                        file,
                        detail: err.to_string(),
                        fault: AccountFault::Transient,
                    },
                },
            );
        }
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| AccountMetadataError {
        file: file.clone(),
        detail: "not valid JSON".to_owned(),
        fault: AccountFault::Content,
    })?;
    let Some(root) = parsed.as_object() else {
        return Err(AccountMetadataError {
            file,
            detail: "not a JSON object".to_owned(),
            fault: AccountFault::Content,
        });
    };
    let Some(oauth) = root.get("oauthAccount").and_then(Value::as_object) else {
        return Ok(None);
    };
    let picked: Map<String, Value> = ACCOUNT_FIELDS
        .iter()
        .filter_map(|field| {
            oauth
                .get(field.name)
                .filter(|v| !v.is_null())
                .map(|v| (field.name.to_owned(), v.clone()))
        })
        .collect();
    let val = Value::Object(picked);
    if !shape::holds(&val, &ACCOUNT_METADATA) {
        let issues: Vec<String> = ACCOUNT_FIELDS
            .iter()
            .filter_map(|field| {
                let found = val.get(field.name)?;
                (!shape::holds(found, field.shape)).then(|| {
                    let expected = if shape::holds(&Value::Bool(true), field.shape) {
                        "boolean"
                    } else {
                        "string"
                    };
                    let received = match found {
                        Value::Null => "null",
                        Value::Bool(_) => "boolean",
                        Value::Number(_) => "number",
                        Value::String(_) => "string",
                        Value::Array(_) => "array",
                        Value::Object(_) => "object",
                    };
                    format!(
                        "{}: Invalid input: expected {expected}, received {received}",
                        field.name
                    )
                })
            })
            .collect();
        return Err(AccountMetadataError {
            file,
            detail: issues.join("; "),
            fault: AccountFault::Content,
        });
    }
    Ok(AccountMetadata::from_json(&val))
}

/// Token totals accumulated across a group of records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

/// Limit counts across a group of records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitCounts {
    pub rate_limited: usize,
    pub quota_exhausted: usize,
}

/// Rolled-up summary for one `(identity, provider)` pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageSummary {
    pub identity: Option<String>,
    pub provider: String,
    pub requests: usize,
    pub failed: usize,
    pub limits: LimitCounts,
    pub tokens: TokenTotals,
    pub first_at: String,
    pub last_at: String,
    pub models: Vec<String>,
}

/// Summarises `records` grouped by `(identity, provider)`, sorted by `identity` then `provider`.
#[must_use]
pub fn summarise_usage(records: &[UsageRecord]) -> Vec<UsageSummary> {
    let mut groups: BTreeMap<(Option<String>, String), Vec<&UsageRecord>> = BTreeMap::new();
    for record in records {
        groups
            .entry((record.identity.clone(), record.provider.clone()))
            .or_default()
            .push(record);
    }
    let mut summaries = Vec::with_capacity(groups.len());
    for ((identity, provider), group) in groups {
        let Some(first) = group.first() else {
            continue;
        };
        let Some(last) = group.last() else {
            continue;
        };
        let mut model_counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut failed = 0usize;
        let mut limits = LimitCounts::default();
        let mut tokens = TokenTotals::default();
        for rec in &group {
            if rec.status >= FIRST_ERROR_STATUS {
                failed += 1;
            }
            if let Some(ref lim) = rec.limit {
                match lim.kind {
                    LimitKind::RateLimited => limits.rate_limited += 1,
                    LimitKind::QuotaExhausted => limits.quota_exhausted += 1,
                }
            }
            if let Some(ref u) = rec.usage {
                tokens.input_tokens += u.input_tokens.unwrap_or(0);
                tokens.output_tokens += u.output_tokens.unwrap_or(0);
                tokens.cache_creation_input_tokens += u.cache_creation_input_tokens.unwrap_or(0);
                tokens.cache_read_input_tokens += u.cache_read_input_tokens.unwrap_or(0);
            }
            if let Some(ref model) = rec.model {
                *model_counts.entry(model.as_str()).or_insert(0) += 1;
            }
        }
        let mut ranked_models: Vec<(&str, usize)> = model_counts.into_iter().collect();
        ranked_models.sort_by(|l, r| r.1.cmp(&l.1).then_with(|| l.0.cmp(r.0)));
        summaries.push(UsageSummary {
            identity,
            provider,
            requests: group.len(),
            failed,
            limits,
            tokens,
            first_at: first.at.clone(),
            last_at: last.at.clone(),
            models: ranked_models
                .into_iter()
                .map(|(m, _)| m.to_owned())
                .collect(),
        });
    }
    summaries
}

/// Removes log segments whose UTC day ended at or before `now_ms - USAGE_RETENTION_MS`.
///
/// # Errors
///
/// Returns an I/O error string if removing an expired segment fails (ignoring missing files).
pub fn prune_usage_log(fs: &dyn ConfigFs, log_dir: &Path, now_ms: f64) -> Result<(), String> {
    #[allow(clippy::cast_precision_loss)]
    let cutoff = now_ms - (USAGE_RETENTION_MS as f64);
    for segment in list_log_segments(fs, log_dir).map_err(|error| error.to_string())? {
        if segment.ends_at <= cutoff {
            let target = log_dir.join(&segment.name);
            if let Err(err) = fs.remove_dir_all(&target)
                && fs.fault_code(&err).as_deref() != Some("ENOENT")
            {
                return Err(err.to_string());
            }
        }
    }
    Ok(())
}

fn observed_at_of(record: &UsageRecord) -> String {
    #[allow(clippy::cast_precision_loss)]
    let latency = record.latency_ms as f64;
    parse_iso_ms(&record.at)
        .and_then(|ms| iso_of(ms + latency))
        .unwrap_or_else(|| record.at.clone())
}

/// Folds `record` into `current` keeping whichever observation has the newer timestamp.
#[must_use]
pub fn fold_provider_state(
    current: Option<&ProviderUsageState>,
    record: &UsageRecord,
) -> ProviderUsageState {
    let seen = observed_at_of(record);
    let newest = current
        .and_then(|c| c.last_request_at.as_deref())
        .is_none_or(|prev| record.at.as_str() >= prev);

    let rate_limit = match &record.rate_limit_headers {
        None => current.and_then(|c| c.rate_limit.clone()),
        Some(hdrs)
            if current
                .and_then(|c| c.rate_limit.as_ref())
                .is_some_and(|rl| rl.observed_at.as_str() > seen.as_str()) =>
        {
            current.and_then(|c| c.rate_limit.clone())
        }
        Some(hdrs) => Some(RateLimitState {
            observed_at: seen.clone(),
            headers: hdrs.clone(),
            unified: parse_unified_rate_limit(hdrs),
            plan_windows_unavailable_at: None,
        }),
    };

    let last_limit = match &record.limit {
        None => current.and_then(|c| c.last_limit.clone()),
        Some(_)
            if current
                .and_then(|c| c.last_limit.as_ref())
                .is_some_and(|ll| ll.observed_at.as_str() > seen.as_str()) =>
        {
            current.and_then(|c| c.last_limit.clone())
        }
        Some(lim) => Some(LimitEvent {
            classification: lim.clone(),
            observed_at: seen,
            status: record.status,
        }),
    };

    let last_model = if newest {
        record
            .model
            .clone()
            .or_else(|| current.and_then(|c| c.last_model.clone()))
    } else {
        current
            .and_then(|c| c.last_model.clone())
            .or_else(|| record.model.clone())
    };

    let last_request_at = match current.and_then(|c| c.last_request_at.as_deref()) {
        None => Some(record.at.clone()),
        Some(prev) => Some(
            if prev.cmp(&record.at) == Ordering::Greater {
                prev
            } else {
                record.at.as_str()
            }
            .to_owned(),
        ),
    };

    let last_status = if newest {
        Some(record.status)
    } else {
        current.and_then(|c| c.last_status)
    };

    ProviderUsageState {
        last_request_at,
        last_status,
        last_model,
        rate_limit,
        last_limit,
        quota: current.and_then(|c| c.quota.clone()),
    }
}

/// Writer for the PID-sharded usage log and per-identity snapshots.
pub struct UsageStore<'a> {
    fs: &'a dyn ConfigFs,
    paths: &'a LayoutPaths,
    pid: u32,
    now_ms: &'a dyn Fn() -> f64,
    read_account: &'a dyn Fn(&str) -> Result<Option<AccountMetadata>, AccountMetadataError>,
    log: &'a dyn Fn(&str),
    publish: Option<&'a dyn Fn(&UsageSnapshot)>,
    on_record: Option<&'a dyn Fn(&UsageRecord)>,
    pruned_day: Option<String>,
}

impl<'a> UsageStore<'a> {
    /// Creates a [`UsageStore`] writing under `paths.usage_dir`, `usage_log_dir`, and `usage_snapshots_dir`.
    #[must_use]
    pub fn new(
        fs: &'a dyn ConfigFs,
        paths: &'a LayoutPaths,
        pid: u32,
        now_ms: &'a dyn Fn() -> f64,
        read_account: &'a dyn Fn(&str) -> Result<Option<AccountMetadata>, AccountMetadataError>,
        log: &'a dyn Fn(&str),
    ) -> Self {
        Self {
            fs,
            paths,
            pid,
            now_ms,
            read_account,
            log,
            publish: None,
            on_record: None,
            pruned_day: None,
        }
    }

    /// Attaches a post-write snapshot observer (used by the frontdoor event hub).
    #[must_use]
    pub fn with_publish(mut self, publish: &'a dyn Fn(&UsageSnapshot)) -> Self {
        self.publish = Some(publish);
        self
    }

    /// Attaches a post-append record observer (used by the live model selection store).
    #[must_use]
    pub fn with_on_record(mut self, on_record: &'a dyn Fn(&UsageRecord)) -> Self {
        self.on_record = Some(on_record);
        self
    }

    fn rewrite_snapshot(
        &self,
        identity: &str,
        fold: impl FnOnce(Option<&UsageSnapshot>) -> Option<BTreeMap<String, ProviderUsageState>>,
    ) -> Result<bool, String> {
        if !is_identity_directory_name(identity) {
            (self.log)(&format!(
                "usage: no snapshot for identity id {identity:?}, which is not a valid identity id"
            ));
            return Ok(false);
        }
        let snapshots_dir = Path::new(&self.paths.usage_snapshots_dir);
        let current = match read_usage_snapshot(self.fs, snapshots_dir, identity) {
            Ok(snap) => snap,
            Err(err) => {
                (self.log)(&format!("usage: replacing an unreadable snapshot: {err}"));
                None
            }
        };
        let Some(providers) = fold(current.as_ref()) else {
            return Ok(false);
        };
        let account = match (self.read_account)(identity) {
            Ok(acct) => acct,
            Err(err) => {
                (self.log)(&format!(
                    "usage: snapshot for {identity} written without account metadata: {err}"
                ));
                None
            }
        };
        let now = (self.now_ms)();
        let updated_at = iso_of(now).ok_or_else(|| format!("invalid clock timestamp {now}"))?;
        let snapshot = UsageSnapshot {
            identity: identity.to_owned(),
            updated_at,
            account,
            providers,
        };
        let snap_val = snapshot.to_json();
        if !shape::holds(&snap_val, &USAGE_SNAPSHOT) {
            return Err(
                "internal error: generated snapshot failed UsageSnapshot schema".to_owned(),
            );
        }
        self.fs
            .create_dir_private(snapshots_dir)
            .map_err(|e| e.to_string())?;
        let target = snapshot_path(snapshots_dir, identity)?;
        let pretty = format!("{}\n", crate::config_store::json_pretty(&snap_val));
        self.fs
            .write_private(&target, &pretty, false)
            .map_err(|e| e.to_string())?;
        if let Some(cb) = self.publish {
            cb(&snapshot);
        }
        Ok(true)
    }

    /// Validates `record`, prunes expired segments once per UTC day, appends to `<day>.<pid>.jsonl`,
    /// notifies `on_record`, and refreshes the identity's snapshot when `record.identity` is `Some`.
    ///
    /// # Errors
    ///
    /// Returns an error if `record` fails `USAGE_RECORD` schema validation or a write fails.
    pub fn record(&mut self, record: &UsageRecord) -> Result<(), String> {
        let rec_val = record.to_json();
        if !shape::holds(&rec_val, &USAGE_RECORD) {
            return Err("usage record failed UsageRecord schema validation".to_owned());
        }
        let now = (self.now_ms)();
        let usage_dir = Path::new(&self.paths.usage_dir);
        let log_dir = Path::new(&self.paths.usage_log_dir);
        self.fs
            .create_dir_private(usage_dir)
            .map_err(|e| e.to_string())?;
        self.fs
            .create_dir_private(log_dir)
            .map_err(|e| e.to_string())?;
        let day = segment_day(now);
        if self.pruned_day.as_deref() != Some(day.as_str()) {
            prune_usage_log(self.fs, log_dir, now)?;
            self.pruned_day = Some(day.clone());
        }
        let line = format!(
            "{}\n",
            serde_json::to_string(&rec_val).map_err(|e| e.to_string())?
        );
        self.fs
            .append_private(&log_dir.join(segment_name(&day, self.pid)), &line)
            .map_err(|e| e.to_string())?;
        if let Some(cb) = self.on_record {
            cb(record);
        }
        if let Some(ref identity) = record.identity {
            self.rewrite_snapshot(identity, |current| {
                let mut providers = current.map(|c| c.providers.clone()).unwrap_or_default();
                let next_state = fold_provider_state(providers.get(&record.provider), record);
                providers.insert(record.provider.clone(), next_state);
                Some(providers)
            })?;
        }
        Ok(())
    }

    /// Attaches a provider's pulled quota to an existing provider slice, preserving newer observations.
    /// Returns `Ok(false)` when the identity has no existing state for `provider`.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the updated snapshot fails.
    pub fn record_quota(
        &self,
        identity: &str,
        provider: &str,
        quota: ProviderQuota,
    ) -> Result<bool, String> {
        self.rewrite_snapshot(identity, |current| {
            let snap = current?;
            let state = snap.providers.get(provider)?;
            let keep = state
                .quota
                .as_ref()
                .is_some_and(|existing| existing.observed_at > quota.observed_at);
            let mut providers = snap.providers.clone();
            let mut next = state.clone();
            if !keep {
                next.quota = Some(quota);
            }
            providers.insert(provider.to_owned(), next);
            Some(providers)
        })
    }

    /// Records a rate-limit state fetched from a provider's usage endpoint (creating the provider
    /// slice if absent), carrying over earlier extra-usage facts when `unified` is present or
    /// setting `plan_windows_unavailable_at` when `unified` is absent.
    ///
    /// # Errors
    ///
    /// Returns an error if writing the updated snapshot fails.
    pub fn record_rate_limit(
        &self,
        identity: &str,
        provider: &str,
        rate_limit: RateLimitState,
    ) -> Result<bool, String> {
        self.rewrite_snapshot(identity, |current| {
            let mut providers = current.map(|c| c.providers.clone()).unwrap_or_default();
            let mut state = providers.get(provider).cloned().unwrap_or_default();
            let keep = state
                .rate_limit
                .as_ref()
                .is_some_and(|existing| existing.observed_at > rate_limit.observed_at);
            if !keep {
                let merged = match rate_limit.unified {
                    None => {
                        let mut base = state
                            .rate_limit
                            .clone()
                            .unwrap_or_else(|| rate_limit.clone());
                        base.plan_windows_unavailable_at = Some(rate_limit.observed_at.clone());
                        base
                    }
                    Some(u) => {
                        let earlier = state
                            .rate_limit
                            .as_ref()
                            .and_then(|e| e.unified.as_ref())
                            .map(overage_facts_of);
                        let merged_unified = match earlier {
                            None => u,
                            Some(facts) => UnifiedRateLimit {
                                overage_status: u.overage_status.or(facts.overage_status),
                                overage_utilization: u
                                    .overage_utilization
                                    .or(facts.overage_utilization),
                                overage_resets_at: u.overage_resets_at.or(facts.overage_resets_at),
                                overage_disabled_reason: u
                                    .overage_disabled_reason
                                    .or(facts.overage_disabled_reason),
                                overage_in_use: u.overage_in_use.or(facts.overage_in_use),
                                ..u
                            },
                        };
                        RateLimitState {
                            unified: Some(merged_unified),
                            ..rate_limit
                        }
                    }
                };
                state.rate_limit = Some(merged);
            }
            providers.insert(provider.to_owned(), state);
            Some(providers)
        })
    }
}
