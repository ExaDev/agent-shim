//! Reading what the usage store wrote: an identity's latest snapshot, the account metadata of its login, and the request records of the log.

use serde_json::{Map, Value};

use crate::iso_time::parse_iso_ms;
use crate::names::is_stored_name;
use crate::path_join::join_path;
use crate::ports::Ports;
use crate::shape;
use crate::usage_schema::{ACCOUNT_FIELDS, USAGE_RECORD, USAGE_SNAPSHOT};

const DAY_MS: f64 = 86_400_000.0;

/// Whether an identity id may name a directory: a stored name that does not start with a dot, which the identities directory's reader skips.
pub fn is_identity_directory_id(id: &str) -> bool {
    is_stored_name(id) && !id.starts_with('.')
}

/// The snapshot of an identity's latest state, or None when there is none, it is not JSON, or it is not a snapshot of the schema this tool reads.
pub fn read_usage_snapshot(
    ports: &dyn Ports,
    snapshots_dir: &str,
    identity: &str,
) -> Option<Value> {
    if !is_identity_directory_id(identity) {
        return None;
    }
    let raw = ports.read_text(&join_path(snapshots_dir, &format!("{identity}.json")))?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    shape::holds(&parsed, &USAGE_SNAPSHOT).then_some(parsed)
}

/// The account metadata of a stored Claude login: the `oauthAccount` object's known fields that hold a value (a field written as null is one Claude Code found empty and counts as absent), or None when the file is missing, is not a JSON object, names no account, or holds a field of the wrong type.
pub fn read_account_metadata_file(ports: &dyn Ports, file: &str) -> Option<Value> {
    let raw = ports.read_text(file)?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let account = parsed.as_object()?.get("oauthAccount")?.as_object()?;
    let picked: Map<String, Value> = ACCOUNT_FIELDS
        .iter()
        .filter_map(|field| {
            account
                .get(field.name)
                .filter(|value| !value.is_null())
                .map(|value| (field.name.to_owned(), value.clone()))
        })
        .collect();
    let picked = Value::Object(picked);
    shape::holds(&picked, &crate::usage_schema::ACCOUNT_METADATA).then_some(picked)
}

/// The account metadata of the identity stored under `identity`.
pub fn read_account_metadata(
    ports: &dyn Ports,
    identities_dir: &str,
    identity: &str,
) -> Option<Value> {
    if !is_identity_directory_id(identity) {
        return None;
    }
    read_account_metadata_file(
        ports,
        &join_path(&join_path(identities_dir, identity), ".claude.json"),
    )
}

/// A log segment: a file of one day's records written by one process.
struct Segment {
    name: String,
    day: String,
    ends_at: f64,
}

/// The segments of the log, oldest day first and by name within a day.
fn log_segments(ports: &dyn Ports, log_dir: &str) -> Vec<Segment> {
    let Some(names) = ports.list_directory(log_dir) else {
        return Vec::new();
    };
    let mut segments: Vec<Segment> = names
        .into_iter()
        .filter_map(|name| {
            let stem = name.strip_suffix(".jsonl")?;
            let (day, process) = stem.split_once('.')?;
            let ok = day.len() == 10
                && day.bytes().enumerate().all(|(at, byte)| {
                    if at == 4 || at == 7 {
                        byte == b'-'
                    } else {
                        byte.is_ascii_digit()
                    }
                })
                && !process.is_empty()
                && process.bytes().all(|byte| byte.is_ascii_digit());
            let ends_at = parse_iso_ms(&format!("{day}T00:00:00.000Z"))
                .map_or(f64::NAN, |start| start + DAY_MS);
            let day = day.to_owned();
            ok.then_some(Segment { day, name, ends_at })
        })
        .collect();
    segments.sort_by(|left, right| {
        left.day
            .cmp(&right.day)
            .then_with(|| left.name.cmp(&right.name))
    });
    segments
}

/// The records of the log from `since_ms` on whose session id is `session_id`, in the order of their instants, each only if it is a record of the schema this tool reads. A line that is not one is skipped, as is everything after the last newline, which is a write still in progress. Only lines that mention the session id are parsed: a record of the session holds its id verbatim, so the rest cannot be one.
pub fn session_records_since(
    ports: &dyn Ports,
    log_dir: &str,
    since_ms: f64,
    session_id: &str,
) -> Vec<Value> {
    let finder = memchr::memmem::Finder::new(session_id.as_bytes());
    let mut records: Vec<Value> = Vec::new();
    for segment in log_segments(ports, log_dir) {
        if segment.ends_at <= since_ms {
            continue;
        }
        let Some(contents) = ports.read_text(&join_path(log_dir, &segment.name)) else {
            continue;
        };
        let bytes = contents.as_bytes();
        let mut from = 0;
        while let Some(found) = finder.find(&bytes[from..]) {
            let at = from + found;
            let start = memchr::memrchr(b'\n', &bytes[..at]).map_or(0, |newline| newline + 1);
            let Some(length) = memchr::memchr(b'\n', &bytes[at..]) else {
                break;
            };
            let end = at + length;
            from = end + 1;
            let Ok(record) = serde_json::from_slice::<Value>(&bytes[start..end]) else {
                continue;
            };
            if !shape::holds(&record, &USAGE_RECORD)
                || record["sessionId"].as_str() != Some(session_id)
            {
                continue;
            }
            if record["at"]
                .as_str()
                .and_then(parse_iso_ms)
                .is_some_and(|instant| instant >= since_ms)
            {
                records.push(record);
            }
        }
    }
    records.sort_by(|left, right| left["at"].as_str().cmp(&right["at"].as_str()));
    records
}

/// The record of `session_id`'s latest main-loop request: the one that says where the session's own loop is. A helper's record (a hook judge, a title, a compaction, a subagent) is passed over.
pub fn last_main_loop_record(
    ports: &dyn Ports,
    log_dir: &str,
    since_ms: f64,
    session_id: &str,
) -> Option<Value> {
    session_records_since(ports, log_dir, since_ms, session_id)
        .into_iter()
        .rev()
        .find(|record| {
            record
                .get("requestClass")
                .is_none_or(|class| class.as_str() == Some("main"))
        })
}

/// Usage records matching `client_session_id` (optionally from `since_ms` inclusive), oldest first.
pub(crate) fn client_session_records_since(
    ports: &dyn Ports,
    log_dir: &str,
    since_ms: Option<f64>,
    conversation_id: &str,
) -> Vec<Value> {
    let finder = memchr::memmem::Finder::new(conversation_id.as_bytes());
    let mut records: Vec<Value> = Vec::new();
    for segment in log_segments(ports, log_dir) {
        if let Some(cutoff) = since_ms
            && segment.ends_at <= cutoff
        {
            continue;
        }
        let Some(contents) = ports.read_text(&join_path(log_dir, &segment.name)) else {
            continue;
        };
        let bytes = contents.as_bytes();
        let mut from = 0;
        while let Some(found) = finder.find(&bytes[from..]) {
            let at = from + found;
            let start = memchr::memrchr(b'\n', &bytes[..at]).map_or(0, |newline| newline + 1);
            let Some(length) = memchr::memchr(b'\n', &bytes[at..]) else {
                break;
            };
            let end = at + length;
            from = end + 1;
            let Ok(record) = serde_json::from_slice::<Value>(&bytes[start..end]) else {
                continue;
            };
            if !shape::holds(&record, &USAGE_RECORD)
                || record["clientSessionId"].as_str() != Some(conversation_id)
            {
                continue;
            }
            if let Some(cutoff) = since_ms
                && !record["at"]
                    .as_str()
                    .and_then(parse_iso_ms)
                    .is_some_and(|instant| instant >= cutoff)
            {
                continue;
            }
            records.push(record);
        }
    }
    records.sort_by(|left, right| left["at"].as_str().cmp(&right["at"].as_str()));
    records
}
