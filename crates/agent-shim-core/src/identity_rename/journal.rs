//! Durable move journals (`identity-renames/<pair>.json`), interrupted
//! name-only rename records (`identity-name-renames/<pair>.json`), and
//! unfinished-rename guards shared across identity add, remove, and rename.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config_store::{
    ConfigFs, ConfigStoreError, config_fault_of, format_json_pretty, io_error_with_code,
};
use crate::iso_time::parse_iso_ms;
use crate::model_refs::rename_account_model_refs;
use crate::paths::LayoutPaths;
use crate::pools::rename_identity_in_pools;
use crate::runtime_shapes::identity_rename_journal_result;
use crate::sha256::{hex, sha256};
use crate::stores::directory_rules::list_directory_rules;
use crate::stores::identities::{identity_records, read_active_identity};
use crate::stores::jobs::rename_identity_in_jobs;
use crate::stores::profiles::{list_profile_names, read_profile};
use crate::stores::read_global_config;
use crate::stores::route_overrides::{read_route_overrides, route_overrides_renamed};
use crate::usage::pool_pick::picks_with_identity_renamed;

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
///
/// # Errors
///
/// The fault of a directory that is there and cannot be listed.
pub fn list_rename_journals(
    fs: &dyn ConfigFs,
    directory: &str,
) -> Result<RenameJournalListing, ConfigStoreError> {
    let dir = Path::new(directory);
    let entries = sorted_entries(fs, dir)?;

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
    Ok(listing)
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
    let listing = list_rename_journals(fs, directory)?;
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

/// Why no run of the rename can finish it: the identity is under neither name, or under both.
#[must_use]
pub fn describe_unfinishable(both: bool) -> &'static str {
    if both {
        "both names are identities"
    } else {
        "there is no identity under either name"
    }
}

/// The journal as a sentence for a refusal or for `doctor`: the pair, how far it got, and what to do about it. A rename that can be finished is told the command that finishes it, and the command that discards its record too when that loses nothing; one that cannot is told why and the command that discards its record, never the command that would fail.
#[must_use]
pub fn describe_unfinished_rename(
    journal: &RenameJournal,
    finishability: RenameFinishability,
) -> String {
    let applied = journal
        .steps
        .iter()
        .filter(|step| step.started || step.done)
        .count();
    let progress = format!(
        "an unfinished rename of identity \"{}\" to \"{}\" ({applied} of {} steps recorded as begun or done)",
        journal.from,
        journal.to,
        journal.steps.len()
    );
    let discard = discard_journal_command(&journal.from, &journal.to);
    match finishability {
        RenameFinishability::Finish { discardable } => {
            let discarded = if discardable {
                format!(
                    " No step is recorded as begun or done and the identity is still under \"{}\", so its record can be discarded with `{discard}`; that removes only the record.",
                    journal.from
                )
            } else {
                String::new()
            };
            format!(
                "{progress}. Finish it with `{}`; to put the name back afterwards, run `{}`.{discarded}",
                finish_move_command(&journal.from, &journal.to),
                finish_move_command(&journal.to, &journal.from)
            )
        }
        RenameFinishability::Unfinishable { both } => format!(
            "{progress} that cannot be finished: {}. If nothing is left of it to keep, discard its record with `{discard}`; that removes only the record and changes no identity.",
            describe_unfinishable(both)
        ),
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
    // A file that is not a journal names no identity and is left to `doctor`, which reports it.
    let journals = list_rename_journals(fs, directory)?.journals;
    let Some(held) = journals.into_iter().find(|journal| {
        [journal.from.as_str(), journal.to.as_str()]
            .into_iter()
            .any(|held_name| held_name == name || same_name(name, held_name))
    }) else {
        return Ok(());
    };
    let fin = finishability_of(&held, exists);
    let desc = describe_unfinished_rename(&held, fin);
    Err(IdentityRenameError::NameHeldByUnfinishedRename(format!(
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
    if id.is_empty()
        || from.is_empty()
        || to.is_empty()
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

/// The entries of `directory`, sorted, none when it is not there.
fn sorted_entries(fs: &dyn ConfigFs, directory: &Path) -> Result<Vec<String>, ConfigStoreError> {
    let listed = fs.list_dir(directory);
    let mut entries = listed
        .map_err(|error| io_error_with_code(directory, fs, error))?
        .unwrap_or_default();
    entries.sort();
    Ok(entries)
}

/// Every file in `paths.identity_name_renames_dir` that holds a record, with the record. A file that holds none names no rename and is left out.
fn name_rename_record_files(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<(PathBuf, NameRenameRecord)>, ConfigStoreError> {
    let dir = Path::new(&paths.identity_name_renames_dir);
    let record_in = |file: &Path| {
        let raw = fs.read_utf8(file).ok().flatten()?;
        name_rename_record_from_value(&serde_json::from_str(&raw).ok()?)
    };
    Ok(sorted_entries(fs, dir)?
        .into_iter()
        .filter(|entry| entry.ends_with(RENAME_JOURNAL_SUFFIX))
        .filter_map(|entry| {
            let file = dir.join(entry);
            let record = record_in(&file)?;
            Some((file, record))
        })
        .collect())
}

/// Whether `record` is in the file a rename of its own pair writes and removes. One that is not was not written by a rename, and no rename would remove it.
fn is_filed_for_its_pair(file: &Path, record: &NameRenameRecord) -> bool {
    let name = rename_pair_file_name(&record.from, &record.to, RENAME_JOURNAL_SUFFIX);
    file.file_name().is_some_and(|filed| filed == name.as_str())
}

/// Every record in `paths.identity_name_renames_dir` that is filed where its rename keeps it.
///
/// # Errors
///
/// The fault of a directory that is there and cannot be listed.
pub fn read_name_rename_records(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<NameRenameRecord>, ConfigStoreError> {
    let records = name_rename_record_files(fs, paths)?;
    Ok(records
        .into_iter()
        .filter(|(file, record)| is_filed_for_its_pair(file, record))
        .map(|(_, record)| record)
        .collect())
}

/// The files in `paths.identity_name_renames_dir` that hold a record but not under the name its rename files it under, so nothing reads or removes them, sorted; `doctor` reports them.
///
/// # Errors
///
/// The fault of a directory that is there and cannot be listed.
pub fn stray_name_rename_record_files(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<PathBuf>, ConfigStoreError> {
    let records = name_rename_record_files(fs, paths)?;
    Ok(records
        .into_iter()
        .filter(|(file, record)| !is_filed_for_its_pair(file, record))
        .map(|(file, _)| file)
        .collect())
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

/// Where the configuration names identity `name`: the pools listing it, the jobs running as it, the directory rules pinning it or holding an `acct:<name>/` model ref, the global configuration and the profiles holding one, the active selection, the route overrides (its scope, or a target naming it), and the directories whose last pool pick it is. A configuration file that cannot be read holds no reference here.
fn references_to_name(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Vec<String>, ConfigStoreError> {
    // Asking for a rename to this name finds what a rename of `name` would change, and nothing is written.
    let probe = format!("{name}_");
    let mut references = Vec::new();
    let config = read_global_config(fs, paths, &|_| true)
        .ok()
        .flatten()
        .map(|outcome| outcome.value);
    if let Some(pools) = config
        .as_ref()
        .and_then(|config| config.get("pools"))
        .and_then(Value::as_object)
    {
        let pairs: Vec<(String, Value)> = pools
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if let Some((_, changed)) = rename_identity_in_pools(&pairs, name, &probe) {
            references.extend(changed.into_iter().map(|pool| format!("pool {pool}")));
        }
    }
    if let Some(jobs) = config
        .as_ref()
        .and_then(|config| config.get("jobs"))
        .and_then(Value::as_object)
        && let Some((_, changed)) = rename_identity_in_jobs(jobs, name, &probe)
    {
        references.extend(changed.into_iter().map(|job| format!("job {job}")));
    }
    if config
        .as_ref()
        .and_then(|config| config.get("models"))
        .is_some_and(|models| rename_account_model_refs(models, name, &probe).is_some())
    {
        references.push("models".to_owned());
    }
    for profile in list_profile_names(fs, paths).unwrap_or_default() {
        if let Ok(Some(stored)) = read_profile(fs, paths, &profile)
            && stored
                .get("models")
                .is_some_and(|models| rename_account_model_refs(models, name, &probe).is_some())
        {
            references.push(format!("profile {profile}"));
        }
    }
    for rule in list_directory_rules(fs, paths).unwrap_or_default() {
        let pinned = rule.get("identity").and_then(Value::as_str) == Some(name);
        let modelled = rule
            .get("models")
            .is_some_and(|models| rename_account_model_refs(models, name, &probe).is_some());
        if pinned || modelled {
            references.push(format!(
                "rule {}",
                rule.get("path").and_then(Value::as_str).unwrap_or_default()
            ));
        }
    }
    if read_active_identity(fs, paths)?.as_deref() == Some(name) {
        references.push("the active selection".to_owned());
    }
    if read_route_overrides(fs, paths)
        .ok()
        .is_some_and(|overrides| {
            route_overrides_renamed(&overrides, "identity", name, &probe).is_some()
        })
    {
        references.push("route overrides".to_owned());
    }
    let picks_file = Path::new(&paths.usage_picks_file);
    if let Some((_, picked)) = fs
        .read_utf8(picks_file)
        .map_err(|error| io_error_with_code(picks_file, fs, error))?
        .and_then(|text| picks_with_identity_renamed(&text, name, name))
    {
        references.push(format!(
            "{picked} recorded pool pick{}",
            if picked == 1 { "" } else { "s" }
        ));
    }
    Ok(references)
}

/// Whether `record` no longer describes a rename left half done: the identity stored under its id already carries the new name, which the rename writes last, and (unless another identity also claims the old name) no reference still names the old name, so the rename finished and only the record's removal was lost; or nothing is stored under that id any more, so there is nothing left to finish.
///
/// # Errors
///
/// The fault of identities that cannot be read.
pub fn is_name_rename_settled(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    record: &NameRenameRecord,
) -> Result<bool, ConfigStoreError> {
    let records = identity_records(fs, paths)?;
    let Some(stored) = records.iter().find(|candidate| candidate.id == record.id) else {
        return Ok(true);
    };
    if stored.name.as_deref() != Some(record.to.as_str()) {
        return Ok(false);
    }
    let shared = records.iter().any(|candidate| {
        candidate.id != record.id && candidate.name.as_deref() == Some(record.from.as_str())
    });
    Ok(shared || references_to_name(fs, paths, &record.from)?.is_empty())
}

/// Every interrupted name-only rename record that is still unfinished.
///
/// # Errors
///
/// The fault of identities that cannot be read.
pub fn unfinished_name_renames(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<NameRenameRecord>, ConfigStoreError> {
    let mut unfinished = Vec::new();
    for record in read_name_rename_records(fs, paths)? {
        if !is_name_rename_settled(fs, paths, &record)? {
            unfinished.push(record);
        }
    }
    Ok(unfinished)
}

/// Deletes every settled name-only rename record under `paths.identity_name_renames_dir`.
///
/// # Errors
///
/// The fault of identities that cannot be read.
pub fn remove_settled_name_renames(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<(), ConfigStoreError> {
    for rec in read_name_rename_records(fs, paths)? {
        if is_name_rename_settled(fs, paths, &rec)? {
            remove_name_rename_record(fs, paths, &rec.from, &rec.to);
        }
    }
    Ok(())
}

/// The sentence `doctor` and a refusal give for an unfinished rename of the name alone: what it is, what it has rewritten, and the command that finishes it.
///
/// # Errors
///
/// The fault of identities that cannot be read.
pub fn describe_interrupted_name_rename(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    record: &NameRenameRecord,
) -> Result<String, ConfigStoreError> {
    let references = references_to_name(fs, paths, &record.to)?;
    let rewritten = if references.is_empty() {
        String::new()
    } else {
        format!(
            " and has already rewritten references to \"{}\" ({})",
            record.to,
            references.join(", ")
        )
    };
    // `--id` is needed when another identity also claims the old name, which then reaches neither; when the id merely differs from the name the old name would still reach the identity, and the `--id` form is given there too because it reaches it whatever the names become.
    let claimants = identity_records(fs, paths)?
        .iter()
        .filter(|candidate| candidate.name.as_deref() == Some(record.from.as_str()))
        .count();
    let finish = if claimants > 1 || record.id != record.from {
        format!(
            "agent-shim identity rename {} {} --id",
            record.id, record.to
        )
    } else {
        format!("agent-shim identity rename {} {}", record.from, record.to)
    };
    Ok(format!(
        "A rename of identity \"{}\" to \"{}\" was interrupted{rewritten}. Finish it with `{finish}`.",
        record.from, record.to
    ))
}

/// What a person told that no identity is named `name` should do: when an interrupted rename of the name alone is giving an identity that name, finish it. Nothing when none is.
///
/// # Errors
///
/// The fault of identities that cannot be read.
pub fn missing_identity_remedy(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Option<String>, ConfigStoreError> {
    unfinished_name_renames(fs, paths)?
        .iter()
        .find(|record| record.to == name)
        .map(|record| describe_interrupted_name_rename(fs, paths, record))
        .transpose()
}

/// Refuses `action` if an unfinished name-only rename (excluding `except`) holds `name`.
///
/// # Errors
///
/// Returns [`IdentityRenameError::InterruptedNameRename`] when blocked, and the fault of identities that cannot be read.
pub fn require_no_interrupted_name_rename(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    action: &str,
    except: Option<(&str, &str, &str)>,
) -> Result<(), IdentityRenameError> {
    let held = unfinished_name_renames(fs, paths)?.into_iter().find(|rec| {
        (rec.from == name || rec.to == name)
            && except.is_none_or(|(eid, ef, et)| !(rec.id == eid && rec.from == ef && rec.to == et))
    });
    if let Some(record) = held {
        return Err(IdentityRenameError::InterruptedNameRename {
            held: name.to_owned(),
            from: record.from.clone(),
            to: record.to.clone(),
            message: {
                let description = describe_interrupted_name_rename(fs, paths, &record)?;
                let mut characters = description.chars();
                let lowered: String = characters
                    .next()
                    .map(|first| first.to_lowercase().chain(characters).collect())
                    .unwrap_or_default();
                format!("Cannot {action}: {lowered}")
            },
        });
    }
    Ok(())
}
