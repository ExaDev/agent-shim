//! Identities as their storage knows them: an id (the directory's name, fixed when the identity is created) and the name its `identity.json` gives, and the rules that find the identity a name refers to.

use serde_json::Value;

use crate::config_store::is_file_fault_code;
use crate::names::{MAX_NAME_BYTES, is_stored_name};
use crate::path_join::join_path;

/// The file under an identity's directory that holds its name.
pub const IDENTITY_FILE: &str = "identity.json";

/// One identity as its storage knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityRecord {
    pub id: String,
    /// Nothing when the record's `identity.json` gives no name that can be read.
    pub name: Option<String>,
}

/// What reading one `identity.json` for its name found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameRead {
    Name(String),
    /// No file there.
    Absent,
    /// A file whose name cannot be read.
    Unreadable,
}

/// Why the records could not be read: a directory that cannot be listed, or a file whose read failed for the moment, which says nothing of whether it holds a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordsFault {
    pub path: String,
    /// The system's name of the error, when it gave one.
    pub code: Option<String>,
    pub message: String,
}

/// What a name whose read failed with the system error `code` is taken for, or nothing when the failure is one of the moment: an entry that is no directory is no identity, and any other fault of the file's own leaves an identity without a name.
#[must_use]
pub fn name_read_of_fault(code: Option<&str>) -> Option<NameRead> {
    match code? {
        "ENOTDIR" => Some(NameRead::Absent),
        code => is_file_fault_code(code).then_some(NameRead::Unreadable),
    }
}

/// What reading the records needs from a filesystem.
pub trait RecordsPort {
    /// The entries of `directory`, none when it is not there.
    ///
    /// # Errors
    ///
    /// The fault of a directory that cannot be listed.
    fn readdir(&self, directory: &str) -> Result<Vec<String>, RecordsFault>;
    /// The name one `identity.json` gives.
    ///
    /// # Errors
    ///
    /// The fault of a read that failed for the moment; [`name_read_of_fault`] tells it from the file's own.
    fn read_name(&self, identity_json: &str) -> Result<NameRead, RecordsFault>;
    /// Whether two entries are one directory on disk.
    fn same_directory(&self, first: &str, second: &str) -> bool;
    /// Whether an entry is itself a symlink.
    fn is_symlink(&self, entry: &str) -> bool;
}

/// A UUID in its usual lower-case text form.
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    [8, 4, 4, 4, 12].as_slice() == groups.iter().map(|group| group.len()).collect::<Vec<_>>()
        && groups.iter().all(|group| {
            group
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Splits `.<id>.<kind>.<pid>.<uuid>` into the id and the kind, or nothing when the entry is not shaped so. The id is read whole, dots included.
fn farm_parts(entry: &str) -> Option<(&str, &str)> {
    let (head, uuid) = entry.rsplit_once('.')?;
    if !is_uuid(uuid) {
        return None;
    }
    let (head, pid) = head.rsplit_once('.')?;
    if !is_digits(pid) {
        return None;
    }
    let (head, kind) = head.rsplit_once('.')?;
    let id = head.strip_prefix('.')?;
    Some((id, kind))
}

/// Whether `entry` is a scratch (`kind` `scratch`) or superseded (`previous`) farm a resync of the identity stored under `id` leaves, matched whole.
pub fn is_resync_farm_of(entry: &str, id: &str, kind: &str) -> bool {
    farm_parts(entry).is_some_and(|(found_id, found_kind)| found_id == id && found_kind == kind)
}

/// The id of the identity a superseded farm belongs to, when the entry is one. An id has no line terminators, which `.` in the pattern does not match.
fn superseded_farm_id(entry: &str) -> Option<&str> {
    let (id, kind) = farm_parts(entry)?;
    (kind == "previous" && !id.is_empty() && !id.contains(['\n', '\r', '\u{2028}', '\u{2029}']))
        .then_some(id)
}

fn utf16_order(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// Every identity record under `identities_dir`, sorted by id. An entry whose name does not start with a dot is an identity when it holds an `identity.json`; an id whose entry holds none takes its record from the first of its superseded farms in name order that holds one. Two entries that are one directory on disk are one record: the entry that is the directory itself rather than a symlink to it, else the first by id.
///
/// # Errors
///
/// The fault of the directory or of a name, as `port` gives it.
pub fn read_identity_records(
    port: &dyn RecordsPort,
    identities_dir: &str,
) -> Result<Vec<IdentityRecord>, RecordsFault> {
    let mut entries = port.readdir(identities_dir)?;
    entries.sort_by(|left, right| utf16_order(left, right));
    entries.dedup();
    let mut records: Vec<(String, Option<String>)> = Vec::new();
    let claim = |id: &str, file: &str, records: &mut Vec<(String, Option<String>)>| {
        let read = port.read_name(&join_path(&join_path(identities_dir, file), IDENTITY_FILE))?;
        if read != NameRead::Absent && !records.iter().any(|(known, _)| known == id) {
            records.push((
                id.to_owned(),
                match read {
                    NameRead::Name(name) => Some(name),
                    _ => None,
                },
            ));
        }
        Ok(())
    };
    for entry in entries.iter().filter(|entry| !entry.starts_with('.')) {
        claim(entry, entry, &mut records)?;
    }
    for entry in &entries {
        if let Some(id) = superseded_farm_id(entry) {
            claim(id, entry, &mut records)?;
        }
    }
    records.sort_by(|left, right| utf16_order(&left.0, &right.0));
    let sorted: Vec<IdentityRecord> = records
        .into_iter()
        .map(|(id, name)| IdentityRecord { id, name })
        .collect();
    Ok(sorted
        .iter()
        .filter(|record| {
            let here = join_path(identities_dir, &record.id);
            let twins: Vec<&IdentityRecord> = sorted
                .iter()
                .filter(|other| {
                    other.name == record.name
                        && port.same_directory(&join_path(identities_dir, &other.id), &here)
                })
                .collect();
            let kept = twins
                .iter()
                .find(|twin| !port.is_symlink(&join_path(identities_dir, &twin.id)))
                .or(twins.first());
            kept.is_none_or(|kept| kept.id == record.id)
        })
        .cloned()
        .collect())
}

/// Raised when two identity records claim one name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateIdentityName {
    pub name: String,
    pub ids: Vec<String>,
}

impl DuplicateIdentityName {
    /// The text a person reads.
    pub fn message(&self) -> String {
        let directories: Vec<String> = self
            .ids
            .iter()
            .map(|id| format!("identities/{id}"))
            .collect();
        format!(
            "Identity name \"{}\" is claimed by more than one identity (the directories {}), so nothing that names it can be resolved. Rename all but one by its id: agent-shim identity rename {} <new name> --id",
            self.name,
            directories.join(", "),
            self.ids.first().map_or("<id>", String::as_str)
        )
    }
}

/// The records that claim a name more than once, grouped by the name, in the order the names first appear.
pub fn duplicate_identity_names(records: &[IdentityRecord]) -> Vec<(String, Vec<String>)> {
    let mut by_name: Vec<(String, Vec<String>)> = Vec::new();
    for record in records {
        let Some(name) = &record.name else {
            continue;
        };
        match by_name.iter_mut().find(|(known, _)| known == name) {
            Some((_, ids)) => ids.push(record.id.clone()),
            None => by_name.push((name.clone(), vec![record.id.clone()])),
        }
    }
    by_name
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .collect()
}

/// The id of the identity named `name`, or nothing when no record claims it. A record whose name cannot be read claims none, and is reached only by its own id, and only when no record claims that as a name.
pub fn identity_id_in(
    records: &[IdentityRecord],
    name: &str,
) -> Result<Option<String>, DuplicateIdentityName> {
    let matches: Vec<&IdentityRecord> = records
        .iter()
        .filter(|record| record.name.as_deref() == Some(name))
        .collect();
    if matches.len() > 1 {
        return Err(DuplicateIdentityName {
            name: name.to_owned(),
            ids: matches.iter().map(|record| record.id.clone()).collect(),
        });
    }
    Ok(matches.first().map(|record| record.id.clone()).or_else(|| {
        records
            .iter()
            .find(|record| record.name.is_none() && record.id == name)
            .map(|record| record.id.clone())
    }))
}

/// The name of the identity whose id is `id`, or nothing when no record has that id or it has no readable name.
pub fn identity_name_in(records: &[IdentityRecord], id: &str) -> Option<String> {
    records
        .iter()
        .find(|record| record.id == id)
        .and_then(|record| record.name.clone())
}

/// The id a new identity named `name` is given: `name` itself when `taken` says nothing is filed under it, otherwise `<name>-<n>` for the smallest `n` from 2 up that is free. The base is shortened when the suffix would take the id past the longest name a file may have.
pub fn free_identity_id(name: &str, taken: &dyn Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_owned();
    }
    let mut n: u64 = 2;
    loop {
        let suffix = format!("-{n}");
        let keep = MAX_NAME_BYTES.saturating_sub(suffix.len());
        let base: String = name.chars().take(keep).collect();
        let candidate = format!("{base}{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Reads a name from the parsed contents of an `identity.json`: the `name`, or unreadable when there is none or it could name no file.
pub fn name_of_parsed(value: &Value) -> NameRead {
    match value.get("name").and_then(Value::as_str) {
        Some(name) if is_stored_name(name) => NameRead::Name(name.to_owned()),
        _ => NameRead::Unreadable,
    }
}
