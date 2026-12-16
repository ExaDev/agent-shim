//! Durable move journals (`identity-renames/<pair>.json`), interrupted
//! name-only rename records (`identity-name-renames/<pair>.json`), and
//! unfinished-rename guards shared across identity add, remove, and rename.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config_read::{ConfigRead, read_config_text};
use crate::config_store::{ConfigFs, ConfigStoreError, config_fault_of, format_json_pretty};
use crate::iso_time::parse_iso_ms;
use crate::names::is_stored_name;
use crate::paths::LayoutPaths;
use crate::runtime_shapes::identity_rename_journal_result;
use crate::sha256::{hex, sha256};
use crate::stores::identities::{identity_directory, identity_json_path, identity_records};

use super::IdentityRenameError;

/// Suffix of every durable journal and name-rename record filename.
pub const RENAME_JOURNAL_SUFFIX: &str = ".json";

/// Current schema version stored in move journals and name-rename records.
pub const RENAME_JOURNAL_VERSION: u32 = 1;

/// One planned step recorded in a durable `--move` journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameJournalStep {
    pub description: String,
    pub started: bool,
    pub done: bool,
}

/// Durable journal written ahead of every `--move` step under `identity-renames/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameJournal {
    pub version: u32,
    pub from: String,
    pub to: String,
    pub started_at: String,
    pub pid: u32,
    pub steps: Vec<RenameJournalStep>,
}

/// One unreadable `.json` file discovered under `identity-renames/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableRenameJournal {
    pub file: PathBuf,
    pub detail: String,
}

/// All readable journals and unreadable journal candidates under `identity-renames/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenameJournalListing {
    pub journals: Vec<RenameJournal>,
    pub unreadable: Vec<UnreadableRenameJournal>,
}

/// How an existing journal relates to a requested `(from, to)` move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnfinishedRename {
    Resume(RenameJournal),
    Blocked(RenameJournal),
}

/// Whether an unfinished `--move` journal can be finished or discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameFinishability {
    Finish { discardable: bool },
    Unfinishable { both: bool },
}

/// Marker written under `identity-name-renames/` across an in-place name rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameRenameRecord {
    pub version: u32,
    pub id: String,
    pub from: String,
    pub to: String,
    pub started_at: String,
}

/// Formats UTC epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ` (`IsoUtcDateTime`).
#[must_use]
pub fn format_utc_iso_ms(epoch_ms: u64) -> String {
    let total_seconds = epoch_ms / 1000;
    let ms = epoch_ms % 1000;
    let days = i64::try_from(total_seconds / 86_400).unwrap_or(0);
    let rem_secs = total_seconds % 86_400;
    let hour = rem_secs / 3600;
    let minute = (rem_secs % 3600) / 60;
    let second = rem_secs % 60;

    // Howard Hinnant's civil-from-days algorithm in pure integer arithmetic.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// Deterministic filename `<16hex(sha256(from\0to))><suffix>` for a `(from, to)` pair.
#[must_use]
pub fn rename_pair_file_name(from: &str, to: &str, suffix: &str) -> String {
    let payload = format!("{from}\0{to}");
    let digest = hex(&sha256(payload.as_bytes()));
    format!("{}{suffix}", &digest[..16])
}

/// Path `<directory>/<pair_hash>.json` for a `--move` rename journal.
#[must_use]
pub fn rename_journal_file(directory: &str, from: &str, to: &str) -> PathBuf {
    Path::new(directory).join(rename_pair_file_name(from, to, RENAME_JOURNAL_SUFFIX))
}

fn journal_to_value(journal: &RenameJournal) -> Value {
    let steps: Vec<Value> = journal
        .steps
        .iter()
        .map(|step| {
            json!({
                "description": step.description,
                "started": step.started,
                "done": step.done,
            })
        })
        .collect();
    json!({
        "version": journal.version,
        "from": journal.from,
        "to": journal.to,
        "startedAt": journal.started_at,
        "pid": journal.pid,
        "steps": steps,
    })
}

fn journal_from_value(value: &Value) -> Result<RenameJournal, String> {
    let checked = identity_rename_journal_result(value).map_err(|issues| {
        issues
            .into_iter()
            .map(|issue| {
                let path = if issue.path.is_empty() {
                    "(root)".to_owned()
                } else {
                    issue.path.join(".")
                };
                format!("{path}: {}", issue.message)
            })
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let obj = checked
        .as_object()
        .ok_or_else(|| "(root): expected object".to_owned())?;
    let version = obj
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| "version: invalid".to_owned())?;
    let from = obj
        .get("from")
        .and_then(Value::as_str)
        .ok_or_else(|| "from: expected string".to_owned())?
        .to_owned();
    let to = obj
        .get("to")
        .and_then(Value::as_str)
        .ok_or_else(|| "to: expected string".to_owned())?
        .to_owned();
    let started_at = obj
        .get("startedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| "startedAt: expected string".to_owned())?
        .to_owned();
    let pid = obj
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| "pid: expected integer".to_owned())?;
    let steps_arr = obj
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "steps: expected array".to_owned())?;
    let mut steps = Vec::with_capacity(steps_arr.len());
    for entry in steps_arr {
        let e = entry
            .as_object()
            .ok_or_else(|| "steps: expected object".to_owned())?;
        steps.push(RenameJournalStep {
            description: e
                .get("description")
                .and_then(Value::as_str)
                .ok_or_else(|| "steps.description: expected string".to_owned())?
                .to_owned(),
            started: e
                .get("started")
                .and_then(Value::as_bool)
                .ok_or_else(|| "steps.started: expected boolean".to_owned())?,
            done: e
                .get("done")
                .and_then(Value::as_bool)
                .ok_or_else(|| "steps.done: expected boolean".to_owned())?,
        });
    }
    Ok(RenameJournal {
        version,
        from,
        to,
        started_at,
        pid,
        steps,
    })
}

/// Reads and schema-validates a rename journal, returning `Ok(None)` when missing.
///
/// # Errors
///
/// Returns [`IdentityRenameError::JournalUnreadable`] on read, JSON, or schema error.
pub fn read_rename_journal(
    fs: &dyn ConfigFs,
    file: &Path,
) -> Result<Option<RenameJournal>, IdentityRenameError> {
    let raw = match fs.read_utf8(file) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(err) => {
            let fault = config_fault_of(&ConfigStoreError::Io {
                path: file.to_path_buf(),
                code: fs.fault_code(&err),
                message: err.to_string(),
            });
            return Err(IdentityRenameError::journal_unreadable(
                file.to_path_buf(),
                format!("cannot be read: {fault}"),
            ));
        }
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            return Err(IdentityRenameError::journal_unreadable(
                file.to_path_buf(),
                "not valid JSON".to_owned(),
            ));
        }
    };
    match journal_from_value(&parsed) {
        Ok(j) => Ok(Some(j)),
        Err(detail) => Err(IdentityRenameError::journal_unreadable(
            file.to_path_buf(),
            detail,
        )),
    }
}

/// Reads every `.json` file in `directory` as a journal or unreadable entry, sorted by filename.
#[must_use]
pub fn list_rename_journals(fs: &dyn ConfigFs, directory: &str) -> RenameJournalListing {
    let dir = Path::new(directory);
    let mut entries = fs.list_dir(dir).ok().flatten().unwrap_or_default();
    entries.sort();

    let mut listing = RenameJournalListing::default();
    for name in entries {
        if !name.ends_with(RENAME_JOURNAL_SUFFIX) {
            continue;
        }
        let file = dir.join(name);
        match read_rename_journal(fs, &file) {
            Ok(Some(journal)) => listing.journals.push(journal),
            Ok(None) => {}
            Err(IdentityRenameError::JournalUnreadable { file, detail, .. }) => {
                listing
                    .unreadable
                    .push(UnreadableRenameJournal { file, detail });
            }
            Err(other) => {
                listing.unreadable.push(UnreadableRenameJournal {
                    file,
                    detail: other.to_string(),
                });
            }
        }
    }
    listing
}

/// Reads all valid journals in `directory`, failing on the first unreadable journal.
///
/// # Errors
///
/// Returns [`IdentityRenameError::JournalUnreadable`] when any journal file is unreadable.
pub fn read_rename_journals(
    fs: &dyn ConfigFs,
    directory: &str,
) -> Result<Vec<RenameJournal>, IdentityRenameError> {
    let listing = list_rename_journals(fs, directory);
    if let Some(first) = listing.unreadable.into_iter().next() {
        return Err(IdentityRenameError::journal_unreadable(
            first.file,
            first.detail,
        ));
    }
    Ok(listing.journals)
}

/// Validates and durables-writes `journal` owner-only to `file`.
///
/// # Errors
///
/// Returns a string error description on schema or IO failure.
pub fn write_rename_journal(
    fs: &dyn ConfigFs,
    file: &Path,
    journal: &RenameJournal,
) -> Result<(), String> {
    let raw_val = journal_to_value(journal);
    let checked = identity_rename_journal_result(&raw_val).map_err(|issues| {
        issues
            .into_iter()
            .map(|i| i.message)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs.create_dir_private(parent).map_err(|e| e.to_string())?;
    }
    fs.write_private(file, &format_json_pretty(&checked), true)
        .map_err(|e| e.to_string())
}

/// Removes the journal file if present; ignores missing files.
///
/// # Errors
///
/// Returns a string error description on filesystem failure other than missing file.
pub fn remove_rename_journal(fs: &dyn ConfigFs, file: &Path) -> Result<(), String> {
    match fs.remove_dir_all(file) {
        Ok(()) => Ok(()),
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound
                || fs.fault_code(&err).as_deref() == Some("ENOENT")
            {
                Ok(())
            } else {
                Err(err.to_string())
            }
        }
    }
}

/// Finds an unfinished journal matching `(from, to)` to resume, or another
/// naming `from`/`to` (or a directory twin) that blocks it.
#[must_use]
pub fn unfinished_rename_for(
    journals: &[RenameJournal],
    from: &str,
    to: &str,
    same_name: &dyn Fn(&str, &str) -> bool,
) -> Option<UnfinishedRename> {
    if let Some(exact) = journals.iter().find(|j| j.from == from && j.to == to) {
        return Some(UnfinishedRename::Resume(exact.clone()));
    }
    let blocked = journals.iter().find(|j| {
        [j.from.as_str(), j.to.as_str()]
            .into_iter()
            .any(|held| held == from || held == to || same_name(from, held) || same_name(to, held))
    })?;
    Some(UnfinishedRename::Blocked(blocked.clone()))
}

/// Whether `journal` records no step as begun or done.
#[must_use]
pub fn records_nothing_applied(journal: &RenameJournal) -> bool {
    journal.steps.iter().all(|s| !s.started && !s.done)
}

/// Determines whether `journal` can still be finished (identity exists under
/// exactly one of `from`/`to`) or must be discarded (`both` exist or neither exists).
#[must_use]
pub fn finishability_of(
    journal: &RenameJournal,
    exists: &dyn Fn(&str) -> bool,
) -> RenameFinishability {
    let under_from = exists(&journal.from);
    let under_to = exists(&journal.to);
    if under_from == under_to {
        RenameFinishability::Unfinishable { both: under_from }
    } else {
        let discardable = under_from && records_nothing_applied(journal);
        RenameFinishability::Finish { discardable }
    }
}

/// CLI command that discards the journal for `(from, to)`.
#[must_use]
pub fn discard_journal_command(from: &str, to: &str) -> String {
    format!("agent-shim identity rename {from} {to} --move --discard-journal")
}

/// CLI command that finishes the `--move` rename for `(from, to)`.
#[must_use]
pub fn finish_move_command(from: &str, to: &str) -> String {
    format!("agent-shim identity rename {from} {to} --move")
}

/// Explains why an unfinished rename under both or neither name cannot finish.
#[must_use]
pub fn describe_unfinishable(both: bool) -> &'static str {
    if both {
        "identities exist under both names (neither or both may be complete)"
    } else {
        "neither identity directory exists"
    }
}

/// Human-readable description of an unfinished journal and how to finish or discard it.
#[must_use]
pub fn describe_unfinished_rename(
    journal: &RenameJournal,
    finishability: RenameFinishability,
) -> String {
    let base = format!(
        "an unfinished rename of \"{}\" to \"{}\" (started on {})",
        journal.from, journal.to, journal.started_at
    );
    match finishability {
        RenameFinishability::Finish { discardable } => {
            let finish = finish_move_command(&journal.from, &journal.to);
            if discardable {
                let discard = discard_journal_command(&journal.from, &journal.to);
                format!(
                    "{base}; no step is marked begun or done. Run `{finish}` to carry it out, or `{discard}` to discard its record."
                )
            } else {
                format!("{base}. Run `{finish}` to finish it.")
            }
        }
        RenameFinishability::Unfinishable { both } => {
            let why = describe_unfinishable(both);
            let discard = discard_journal_command(&journal.from, &journal.to);
            format!(
                "{base} that cannot be finished ({why}). Discard its record with `{discard}`; that removes only the record and changes no identity."
            )
        }
    }
}

/// Refuses `action` if any unfinished `--move` journal names `name` (or a directory twin).
///
/// # Errors
///
/// Returns [`IdentityRenameError::JournalUnreadable`] or an unfinished/unfinishable rename error.
pub fn require_name_free_of_unfinished_rename(
    fs: &dyn ConfigFs,
    directory: &str,
    name: &str,
    action: &str,
    same_name: &dyn Fn(&str, &str) -> bool,
    exists: &dyn Fn(&str) -> bool,
) -> Result<(), IdentityRenameError> {
    let journals = read_rename_journals(fs, directory)?;
    let Some(held) = journals.into_iter().find(|journal| {
        [journal.from.as_str(), journal.to.as_str()]
            .into_iter()
            .any(|held_name| held_name == name || same_name(name, held_name))
    }) else {
        return Ok(());
    };
    let fin = finishability_of(&held, exists);
    let desc = describe_unfinished_rename(&held, fin);
    Err(IdentityRenameError::Usage(format!(
        "Cannot {action}: there is {desc}"
    )))
}

// ---------------------------------------------------------------------------
// Interrupted in-place name rename records (`identity-name-renames/<pair>.json`)
// ---------------------------------------------------------------------------

/// Path `<identity_name_renames_dir>/<pair_hash>.json`.
#[must_use]
pub fn name_rename_record_file(paths: &LayoutPaths, from: &str, to: &str) -> PathBuf {
    Path::new(&paths.identity_name_renames_dir).join(rename_pair_file_name(
        from,
        to,
        RENAME_JOURNAL_SUFFIX,
    ))
}

fn name_rename_record_from_value(value: &Value) -> Option<NameRenameRecord> {
    let obj = value.as_object()?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "version" | "id" | "from" | "to" | "startedAt"))
    {
        return None;
    }
    let version = u32::try_from(obj.get("version")?.as_u64()?).ok()?;
    if version != RENAME_JOURNAL_VERSION {
        return None;
    }
    let id = obj.get("id")?.as_str()?;
    let from = obj.get("from")?.as_str()?;
    let to = obj.get("to")?.as_str()?;
    let started_at = obj.get("startedAt")?.as_str()?;
    if !is_stored_name(id)
        || !is_stored_name(from)
        || !is_stored_name(to)
        || from == to
        || !started_at.ends_with('Z')
        || parse_iso_ms(started_at).is_none()
    {
        return None;
    }
    Some(NameRenameRecord {
        version,
        id: id.to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
        started_at: started_at.to_owned(),
    })
}

fn name_rename_record_to_value(record: &NameRenameRecord) -> Value {
    let mut obj = Map::new();
    obj.insert("version".to_owned(), json!(record.version));
    obj.insert("id".to_owned(), Value::String(record.id.clone()));
    obj.insert("from".to_owned(), Value::String(record.from.clone()));
    obj.insert("to".to_owned(), Value::String(record.to.clone()));
    obj.insert(
        "startedAt".to_owned(),
        Value::String(record.started_at.clone()),
    );
    Value::Object(obj)
}

/// Reads every valid in-place name-rename record in `paths.identity_name_renames_dir`.
#[must_use]
pub fn read_name_rename_records(fs: &dyn ConfigFs, paths: &LayoutPaths) -> Vec<NameRenameRecord> {
    let dir = Path::new(&paths.identity_name_renames_dir);
    let mut entries = fs.list_dir(dir).ok().flatten().unwrap_or_default();
    entries.sort();
    let mut out = Vec::new();
    for entry in entries {
        if !entry.ends_with(RENAME_JOURNAL_SUFFIX) {
            continue;
        }
        let file = dir.join(&entry);
        let Ok(Some(raw)) = fs.read_utf8(&file) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(rec) = name_rename_record_from_value(&val)
            && rename_pair_file_name(&rec.from, &rec.to, RENAME_JOURNAL_SUFFIX) == entry
        {
            out.push(rec);
        }
    }
    out
}

/// Returns sorted paths in `paths.identity_name_renames_dir` that do not match any valid `NameRenameRecord`.
#[must_use]
pub fn stray_name_rename_record_files(fs: &dyn ConfigFs, paths: &LayoutPaths) -> Vec<PathBuf> {
    let dir = Path::new(&paths.identity_name_renames_dir);
    let mut entries = fs.list_dir(dir).ok().flatten().unwrap_or_default();
    entries.sort();
    let mut stray = Vec::new();
    for entry in entries {
        let file = dir.join(&entry);
        if !entry.ends_with(RENAME_JOURNAL_SUFFIX) {
            stray.push(file);
            continue;
        }
        let valid = fs
            .read_utf8(&file)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|val| name_rename_record_from_value(&val))
            .is_some_and(|rec| {
                rename_pair_file_name(&rec.from, &rec.to, RENAME_JOURNAL_SUFFIX) == entry
            });
        if !valid {
            stray.push(file);
        }
    }
    stray
}

/// Persists `record` atomically and privately into `paths.identity_name_renames_dir`.
///
/// # Errors
///
/// Returns [`IdentityRenameError::Store`] on directory/write failure.
pub fn write_name_rename_record(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    record: &NameRenameRecord,
) -> Result<(), IdentityRenameError> {
    let dir = Path::new(&paths.identity_name_renames_dir);
    fs.create_dir_private(dir)
        .map_err(|err| ConfigStoreError::Io {
            path: dir.to_path_buf(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?;
    let file = name_rename_record_file(paths, &record.from, &record.to);
    let body = format_json_pretty(&name_rename_record_to_value(record));
    fs.write_private(&file, &body, true)
        .map_err(|err| ConfigStoreError::Io {
            path: file,
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?;
    Ok(())
}

/// Removes any `NameRenameRecord` for `(from, to)`.
pub fn remove_name_rename_record(fs: &dyn ConfigFs, paths: &LayoutPaths, from: &str, to: &str) {
    let file = name_rename_record_file(paths, from, to);
    let _ = fs.remove_file(&file);
}

fn current_stored_name_for_id(fs: &dyn ConfigFs, paths: &LayoutPaths, id: &str) -> Option<String> {
    let json_path = identity_json_path(paths, id).ok()?;
    let raw = fs.read_utf8(&json_path).ok().flatten()?;
    match read_config_text(&raw) {
        ConfigRead::Value { value, .. } => {
            value.get("name").and_then(Value::as_str).map(str::to_owned)
        }
        _ => None,
    }
}

/// Whether `record` no longer holds anything: either the identity directory
/// vanished or `identity.json` already moved away from `record.from` (e.g. finished to `record.to`).
#[must_use]
pub fn is_name_rename_settled(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    record: &NameRenameRecord,
) -> bool {
    let dir = identity_directory(paths, &record.id);
    if fs.stat_kind(&dir).ok().flatten().is_none() {
        return true;
    }
    let Some(json_path) = identity_json_path(paths, &record.id).ok() else {
        return true;
    };
    if fs.stat_kind(&json_path).ok().flatten().is_none() {
        let rec = identity_records(fs, paths)
            .into_iter()
            .find(|r| r.id == record.id);
        return match rec {
            None => true,
            Some(r) => r.name.is_some_and(|n| n != record.from),
        };
    }
    current_stored_name_for_id(fs, paths, &record.id).is_some_and(|current| current != record.from)
}

/// Every interrupted name-only rename record that is still unfinished.
#[must_use]
pub fn unfinished_name_renames(fs: &dyn ConfigFs, paths: &LayoutPaths) -> Vec<NameRenameRecord> {
    read_name_rename_records(fs, paths)
        .into_iter()
        .filter(|rec| !is_name_rename_settled(fs, paths, rec))
        .collect()
}

/// Deletes every settled name-only rename record under `paths.identity_name_renames_dir`.
pub fn remove_settled_name_renames(fs: &dyn ConfigFs, paths: &LayoutPaths) {
    for rec in read_name_rename_records(fs, paths) {
        if is_name_rename_settled(fs, paths, &rec) {
            remove_name_rename_record(fs, paths, &rec.from, &rec.to);
        }
    }
}

/// Explains an interrupted name-only rename and the exact command that finishes it.
#[must_use]
pub fn describe_interrupted_name_rename(record: &NameRenameRecord) -> String {
    format!(
        "an interrupted rename of \"{}\" to \"{}\" (started on {}) left references partly updated while identities/{}/identity.json still names \"{}\". Finish it with `agent-shim identity rename {} {}` (or `--id` on `{}` if another identity also claims \"{}\").",
        record.from,
        record.to,
        record.started_at,
        record.id,
        record.from,
        record.from,
        record.to,
        record.id,
        record.from
    )
}

/// Helpful remediation hint when an identity named `name` is missing because an
/// interrupted name-only rename was targeting it.
#[must_use]
pub fn missing_identity_remedy(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Option<String> {
    unfinished_name_renames(fs, paths)
        .into_iter()
        .find(|rec| rec.to == name)
        .map(|rec| {
            format!(
                "An interrupted rename of \"{}\" to \"{name}\" was found; finish it with `agent-shim identity rename {} {name}`.",
                rec.from, rec.from
            )
        })
}

/// Refuses `action` if an unfinished name-only rename (excluding `except`) holds `name`.
///
/// # Errors
///
/// Returns [`IdentityRenameError::InterruptedNameRename`] when blocked.
pub fn require_no_interrupted_name_rename(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    action: &str,
    except: Option<(&str, &str, &str)>,
) -> Result<(), IdentityRenameError> {
    let held = unfinished_name_renames(fs, paths).into_iter().find(|rec| {
        (rec.from == name || rec.to == name)
            && except.is_none_or(|(eid, ef, et)| !(rec.id == eid && rec.from == ef && rec.to == et))
    });
    if let Some(record) = held {
        return Err(IdentityRenameError::InterruptedNameRename {
            held: name.to_owned(),
            from: record.from.clone(),
            to: record.to.clone(),
            message: format!(
                "Cannot {action}: {} holds \"{name}\".",
                describe_interrupted_name_rename(&record)
            ),
        });
    }
    Ok(())
}
