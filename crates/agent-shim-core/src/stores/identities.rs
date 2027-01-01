//! Identities store (`identities/<id>/identity.json`, grants, tool logins, tokens, and name reader).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::config_parse::parse_identity;
use crate::config_schema::{TimeZoneCheck, is_pool_name};
use crate::config_store::{
    ConfigFs, ConfigStoreError, FsEntryKind, format_json_pretty, in_order_of, io_error_with_code,
    patch_json_fields, read_json_file, remove_file_if_there, write_json_file_atomic,
    write_text_atomic,
};
use crate::identity_records::{
    IdentityRecord, NameRead, RecordsFault, RecordsPort, duplicate_identity_names,
    free_identity_id, identity_id_in, identity_name_in, is_resync_farm_of, name_of_parsed,
    name_read_of_fault, read_identity_records,
};
use crate::identity_rename::journal::missing_identity_remedy;
use crate::names::{is_file_name, is_stored_name, stored_name_rule, unsafe_name_message};
use crate::path_join::join_path;
use crate::paths::LayoutPaths;

use super::pools::{POOL_SELECTOR_PREFIX, require_pool};

pub use crate::identity_records::IDENTITY_FILE;

/// Owner-only permissions for stored identity OAuth token files and directory.
pub const TOKEN_FILE_MODE: u32 = 0o600;
pub const TOKEN_DIR_MODE: u32 = 0o700;

/// Supported login-lending features in canonical storage order.
pub const GRANT_FEATURES: [&str; 4] = ["remote-control", "artifacts", "connectors", "server-tools"];

/// Server-provided first-party tool surfaces that may be borrowed individually.
pub const TOOL_SURFACES: [&str; 6] = [
    "design",
    "claude-test",
    "pages",
    "triggers",
    "web-search",
    "web-fetch",
];

/// Summary of outside state removed by `identity remove`.
pub const REMOVED_STATE: &str = "its stored token, its cached credential (never one recorded for another identity whose id names the same file; one cached before owners were recorded names no owner and is deleted whichever identity whose id names that file cached it) and its usage snapshot";

const DISPLACED_PROBLEM: &str = "its identity.json is in a superseded farm an interrupted resync left; the next launch of it puts it back";
const NOT_JSON_PROBLEM: &str = "is not valid JSON";

/// Unreachable entry under `identities/` recorded so `doctor` can surface it without breaking listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreachableIdentityEntry {
    pub name: String,
    pub code: String,
}

/// Directory listing under `identities/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdentityDirectoryListing {
    pub names: Vec<String>,
    pub unreachable: Vec<UnreachableIdentityEntry>,
}

/// Entry returned by [`list_identities`].
#[derive(Clone, Debug, PartialEq)]
pub struct IdentityListing {
    pub name: String,
    pub id: String,
    pub identity: Option<Value>,
    pub is_active: bool,
    pub problem: Option<String>,
    pub displaced: bool,
}

/// Remote-control grant scope: `"all"` or explicit session IDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantSessions {
    All,
    Sessions(Vec<String>),
}

/// Structured borrower grant entry stored inside `identity.json` `grants`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityGrant {
    pub to: String,
    pub features: Vec<String>,
    pub sessions: Option<GrantSessions>,
}

/// Partial update to an identity's credential block (`false` clears the whole credential block).
#[derive(Clone, Debug, PartialEq)]
pub enum IdentityCredentialChange {
    Clear,
    Update {
        sources: Option<Vec<Value>>,
        target: Option<String>,
        cache: Option<Option<Value>>,
    },
}

/// Adapters connecting [`ConfigFs`] to [`RecordsPort`].
struct ConfigRecordsPort<'a>(&'a dyn ConfigFs);

impl ConfigRecordsPort<'_> {
    fn fault(&self, path: &str, error: &std::io::Error) -> RecordsFault {
        RecordsFault {
            path: path.to_owned(),
            code: self.0.fault_code(error),
            message: error.to_string(),
        }
    }
}

impl From<RecordsFault> for ConfigStoreError {
    fn from(fault: RecordsFault) -> Self {
        Self::Io {
            path: PathBuf::from(fault.path),
            code: fault.code,
            message: fault.message,
        }
    }
}

impl RecordsPort for ConfigRecordsPort<'_> {
    fn readdir(&self, directory: &str) -> Result<Vec<String>, RecordsFault> {
        let listed = self.0.list_dir(Path::new(directory));
        let entries = listed.map_err(|error| self.fault(directory, &error))?;
        Ok(entries.unwrap_or_default())
    }

    fn read_name(&self, identity_json: &str) -> Result<NameRead, RecordsFault> {
        match self.0.read_utf8(Path::new(identity_json)) {
            Ok(Some(text)) => Ok(crate::config_read::read_json_text(&text)
                .map_or(NameRead::Unreadable, |read| name_of_parsed(&read.value))),
            Ok(None) => Ok(NameRead::Absent),
            Err(error) => {
                let fault = self.fault(identity_json, &error);
                name_read_of_fault(fault.code.as_deref()).ok_or(fault)
            }
        }
    }

    fn is_symlink(&self, path: &str) -> bool {
        matches!(
            self.0.lstat_kind(Path::new(path)),
            Ok(Some(FsEntryKind::Symlink))
        )
    }

    fn same_directory(&self, first: &str, second: &str) -> bool {
        self.0.same_directory(Path::new(first), Path::new(second))
    }
}

/// How an identity stored under `id` is labeled when its name is unreadable.
#[must_use]
pub fn unreadable_identity_label(id: &str) -> String {
    format!("identities/{id} (unreadable)")
}

/// How state stored under a removed identity `id` is labeled.
#[must_use]
pub fn gone_identity_label(id: &str) -> String {
    format!("identities/{id} (gone)")
}

/// Directory path `<identities_dir>/<id>`.
#[must_use]
pub fn identity_directory(paths: &LayoutPaths, id: &str) -> PathBuf {
    PathBuf::from(join_path(&paths.identities_dir, id))
}

/// Path `<identities_dir>/<id>/identity.json`, rejecting unsafe `id` strings.
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when `id` is unsafe.
pub fn identity_json_path(paths: &LayoutPaths, id: &str) -> Result<PathBuf, ConfigStoreError> {
    if !is_stored_name(id) {
        return Err(ConfigStoreError::UnsafeName {
            name: id.to_owned(),
            kind: "identity",
            message: unsafe_name_message(id, "identity", &stored_name_rule()),
        });
    }
    Ok(identity_directory(paths, id).join(IDENTITY_FILE))
}

/// Path `<root>/credentials/<identity_id>.token`.
#[must_use]
pub fn identity_token_path(paths: &LayoutPaths, identity_id: &str) -> PathBuf {
    Path::new(&paths.root)
        .join("credentials")
        .join(format!("{identity_id}.token"))
}

/// File-cache owner key for identity `id`.
#[must_use]
pub fn identity_cache_key(id: &str) -> String {
    format!("identity {id}")
}

/// File-cache owner key for provider `name`.
#[must_use]
pub fn provider_cache_key(name: &str) -> String {
    format!("provider {name}")
}

/// File name under `credential-cache/` for owner string (`identity work` -> `identity_work.json`).
#[must_use]
pub fn cache_file_name_for(owner: &str) -> String {
    let mut sanitized = String::with_capacity(owner.len() + 5);
    for ch in owner.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    sanitized.push_str(".json");
    sanitized
}

/// Path to an identity's resync lock file `<dir>/.<identity>.lock`.
#[must_use]
pub fn identity_lock_path(dir: &Path, identity: &str) -> PathBuf {
    dir.join(format!(".{identity}.lock"))
}

/// Whether `name` directly under `identities/` names an identity rather than hidden resync bookkeeping.
#[must_use]
pub fn is_identity_directory_name(name: &str) -> bool {
    !name.starts_with('.')
}

/// Validates a new identity name against `is_file_name`.
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when invalid.
pub fn require_new_identity_name(name: &str) -> Result<(), ConfigStoreError> {
    if !is_file_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "identity",
            message: format!(
                "\"{name}\" is not a valid identity name \u{2014} identity names must start with a letter or number and may then contain letters, numbers, dots, hyphens, underscores, and at signs."
            ),
        });
    }
    Ok(())
}

/// Whether `entry` in `identities/` is identity `id`'s farm dir or scratch/previous farm directory.
#[must_use]
pub fn is_farm_entry(entry: &str, id: &str) -> bool {
    entry == id
        || is_resync_farm_of(entry, id, "scratch")
        || is_resync_farm_of(entry, id, "previous")
}

/// Whether `entry` in `identities/` belongs to `id` (farm, scratch, previous farm, or lockfile).
#[must_use]
pub fn belongs_to_identity(entry: &str, id: &str) -> bool {
    is_farm_entry(entry, id) || entry == format!(".{id}.lock")
}

/// Renames a farm or scratch/previous entry from `from` to `to`.
#[must_use]
pub fn renamed_farm_entry(entry: &str, from: &str, to: &str) -> String {
    if entry == from {
        to.to_owned()
    } else if let Some(rest) = entry.strip_prefix(&format!(".{from}")) {
        format!(".{to}{rest}")
    } else {
        entry.to_owned()
    }
}

/// Sorted list of farm entries in `identities/` belonging to `id` (excluding the lockfile).
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` on directory read errors.
pub fn identity_farm_entries(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    id: &str,
) -> Result<Vec<String>, ConfigStoreError> {
    let dir = Path::new(&paths.identities_dir);
    let entries = fs.list_dir(dir).map_err(|err| ConfigStoreError::Io {
        path: dir.to_path_buf(),
        code: fs.fault_code(&err),
        message: err.to_string(),
    })?;
    let mut matched: Vec<String> = entries
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| is_farm_entry(entry, id))
        .collect();
    matched.sort();
    Ok(matched)
}

/// Reads all identity records over [`ConfigFs`], deduplicating symlinked twins cleanly.
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` when the identities cannot be listed, or a name cannot be read for the moment.
pub fn identity_records(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<IdentityRecord>, ConfigStoreError> {
    Ok(read_identity_records(
        &ConfigRecordsPort(fs),
        &paths.identities_dir,
    )?)
}

/// Resolves the storage id of identity `name`, or `Ok(None)` when undefined.
///
/// # Errors
///
/// Returns `ConfigStoreError::DuplicateIdentityName` if two records claim `name`.
pub fn identity_id_of(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Option<String>, ConfigStoreError> {
    let records = identity_records(fs, paths)?;
    identity_id_in(&records, name).map_err(Into::into)
}

/// Builds a helpful `NotFound` error for identity `name`.
///
/// # Errors
///
/// Returns `NotFound` (`IdentityNotFound`) or `DuplicateIdentityName`.
pub fn identity_not_found(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<ConfigStoreError, ConfigStoreError> {
    let _ = duplicate_identity_names(&identity_records(fs, paths)?);
    let remedy = missing_identity_remedy(fs, paths, name)?
        .unwrap_or_else(|| format!("Run `agent-shim identity add {name}` first."));
    Ok(ConfigStoreError::NotFound {
        kind: "identity",
        name: name.to_owned(),
        detail: format!("No identity named \"{name}\". {remedy}"),
    })
}

/// Resolves `name` to its storage id or fails with `NotFound` / `DuplicateIdentityName`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, or `UnsafeName`.
pub fn require_identity_id(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<String, ConfigStoreError> {
    if !is_stored_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "identity",
            message: unsafe_name_message(name, "identity", &stored_name_rule()),
        });
    }
    match identity_id_of(fs, paths, name)? {
        Some(id) => Ok(id),
        None => Err(identity_not_found(fs, paths, name)?),
    }
}

/// Same as [`require_identity_id`], additionally ensuring the identity's `identity.json` lives in place (not displaced in a superseded farm).
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `UnsafeName`, or `Usage` if displaced.
pub fn require_stored_identity_id(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<String, ConfigStoreError> {
    let id = require_identity_id(fs, paths, name)?;
    if !identity_id_exists(fs, paths, &id)? {
        return Err(ConfigStoreError::Displaced(displaced_identity_message(
            fs, paths, "changed", name, &id,
        )));
    }
    Ok(id)
}

/// What an identity is told whose `identity.json` an interrupted resync left only in a superseded farm: `verb` is what was asked of it ("renamed", "changed", "moved").
#[must_use]
pub fn displaced_identity_message(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    verb: &str,
    name: &str,
    id: &str,
) -> String {
    let present = fs
        .stat_kind(&identity_directory(paths, id))
        .ok()
        .flatten()
        .is_some();
    let (state, carried) = if present {
        (
            "holds no identity.json yet",
            "carries the file back into the directory",
        )
    } else {
        ("is missing", "puts the directory back")
    };
    format!(
        "Identity \"{name}\" cannot be {verb} yet: a resync of it was interrupted and its identity.json is in a superseded farm beside identities/{id}, which {state}. Launch it once (`agent-shim run @{name}`): the launch {carried}, then try again."
    )
}

/// Current name recorded for storage `id`, or `None`.
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` when the identities cannot be read.
pub fn identity_name_of(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    id: &str,
) -> Result<Option<String>, ConfigStoreError> {
    Ok(identity_name_in(&identity_records(fs, paths)?, id))
}

/// Whether any identity record claims `name`.
///
/// # Errors
///
/// Returns `DuplicateIdentityName`.
pub fn identity_exists(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<bool, ConfigStoreError> {
    Ok(identity_id_of(fs, paths, name)?.is_some())
}

/// Exact check (resisting case-folding filesystems) that directory `identities/<id>` exists with `identity.json`.
///
/// # Errors
///
/// Returns `UnsafeName` or `Io`.
pub fn identity_id_exists(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    id: &str,
) -> Result<bool, ConfigStoreError> {
    let json_path = identity_json_path(paths, id)?;
    let dir = Path::new(&paths.identities_dir);
    let Some(entries) = fs.list_dir(dir).map_err(|err| ConfigStoreError::Io {
        path: dir.to_path_buf(),
        code: fs.fault_code(&err),
        message: err.to_string(),
    })?
    else {
        return Ok(false);
    };
    if !entries.iter().any(|e| e == id) {
        return Ok(false);
    }
    Ok(fs
        .stat_kind(&json_path)
        .map_err(|err| ConfigStoreError::Io {
            path: json_path,
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?
        .is_some())
}

/// Lists reachable identity directory names and any unreachable entries under `identities/`.
///
/// # Errors
///
/// Propagates non-file-fault directory errors.
pub fn list_identity_directories(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<IdentityDirectoryListing, ConfigStoreError> {
    let dir = Path::new(&paths.identities_dir);
    let entries = match fs.list_dir(dir) {
        Ok(Some(e)) => e,
        Ok(None) => return Ok(IdentityDirectoryListing::default()),
        Err(err) => {
            return Err(ConfigStoreError::Io {
                path: dir.to_path_buf(),
                code: fs.fault_code(&err),
                message: err.to_string(),
            });
        }
    };
    let mut names = Vec::new();
    let mut unreachable = Vec::new();
    for entry in entries {
        if !is_identity_directory_name(&entry) {
            continue;
        }
        let entry_path = identity_directory(paths, &entry);
        let Ok(kind) = fs.lstat_kind(&entry_path) else {
            continue;
        };
        let is_dir = match kind {
            Some(FsEntryKind::Dir) => Ok(true),
            Some(FsEntryKind::Symlink) => match fs.stat_kind(&entry_path) {
                Ok(Some(FsEntryKind::Dir)) => Ok(true),
                Ok(_) => Ok(false),
                Err(err) => {
                    if let Some(code) = fs.fault_code(&err)
                        && code != "ENOENT"
                    {
                        Err(code)
                    } else {
                        Ok(false)
                    }
                }
            },
            _ => Ok(false),
        };
        match is_dir {
            Ok(false) => continue,
            Ok(true) => match fs.can_enter(&entry_path) {
                Ok(()) => names.push(entry),
                Err(code) => unreachable.push(UnreachableIdentityEntry { name: entry, code }),
            },
            Err(code) => unreachable.push(UnreachableIdentityEntry { name: entry, code }),
        }
    }
    names.sort();
    unreachable.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(IdentityDirectoryListing { names, unreachable })
}

/// Fails if any directory under `identities/` cannot be entered.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` naming all unreachable entries.
pub fn require_no_unreachable_identities(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    cannot: &str,
    because: &str,
) -> Result<(), ConfigStoreError> {
    let listing = list_identity_directories(fs, paths)?;
    if !listing.unreachable.is_empty() {
        let joined: Vec<String> = listing
            .unreachable
            .iter()
            .map(|e| format!("identities/{} ({})", e.name, e.code))
            .collect();
        let pronoun = if listing.unreachable.len() == 1 {
            "it"
        } else {
            "them"
        };
        return Err(ConfigStoreError::Refused(format!(
            "Cannot {cannot}: {} cannot be reached, so {because}. Repair or remove {pronoun} first; nothing was changed.",
            joined.join(", ")
        )));
    }
    Ok(())
}

/// Reads and validates `identities/<id>/identity.json`.
///
/// # Errors
///
/// Returns `UnsafeName`, `NotJson`, `Validation`, or `Io`.
pub fn read_identity_by_id(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    id: &str,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Option<Value>, ConfigStoreError> {
    let path = identity_json_path(paths, id)?;
    Ok(read_json_file(fs, &path, &|v| parse_identity(v, is_time_zone))?.map(|o| o.value))
}

/// Reads and validates the identity named `name`.
///
/// # Errors
///
/// Returns `DuplicateIdentityName`, `UnsafeName`, `NotJson`, `Validation`, or `Io`.
pub fn read_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Option<Value>, ConfigStoreError> {
    let Some(id) = identity_id_of(fs, paths, name)? else {
        return Ok(None);
    };
    read_identity_by_id(fs, paths, &id, is_time_zone)
}

/// Reads active identity selector from `active-identity` file, trimmed.
///
/// # Errors
///
/// Returns `Io` on read failures other than missing file.
pub fn read_active_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Option<String>, ConfigStoreError> {
    let path = Path::new(&paths.active_identity_file);
    let Some(raw) = fs.read_utf8(path).map_err(|err| ConfigStoreError::Io {
        path: path.to_path_buf(),
        code: fs.fault_code(&err),
        message: err.to_string(),
    })?
    else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

/// Persists `name` (or `pool:<name>`) into `active-identity` atomically after validating it exists.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, or `Io`.
pub fn use_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    if let Some(pool_name) = name.strip_prefix(POOL_SELECTOR_PREFIX) {
        if !is_pool_name(pool_name) {
            return Err(ConfigStoreError::NotFound {
                kind: "pool",
                name: pool_name.to_owned(),
                detail: format!(
                    "No pool named \"{pool_name}\". Run `agent-shim pool add {pool_name} --identity <name>...` first."
                ),
            });
        }
        require_pool(fs, paths, pool_name, is_time_zone)?;
    } else if !identity_exists(fs, paths, name)? {
        return Err(identity_not_found(fs, paths, name)?);
    }
    let path = Path::new(&paths.active_identity_file);
    let adapter = ConfigFsWriteAdapter(fs);
    write_text_atomic(&adapter, path, &format!("{name}\n"), pid, token).map_err(|err| {
        ConfigStoreError::Io {
            path: path.to_path_buf(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        }
    })
}

struct ConfigFsWriteAdapter<'a>(&'a dyn ConfigFs);

impl crate::config_store::StoreFs for ConfigFsWriteAdapter<'_> {
    fn write_utf8(&self, path: &Path, contents: &str) -> std::io::Result<()> {
        self.0.write_utf8(path, contents)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.0.rename(from, to)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.0.remove_file(path)
    }
}

/// `text` with every run of white space that holds a line break replaced by one space, which puts a multi-line message on one line.
fn on_one_line(text: &str) -> String {
    fn settle(out: &mut String, run: &mut String) {
        if run.contains('\n') {
            out.push(' ');
        } else {
            out.push_str(run);
        }
        run.clear();
    }
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for character in text.chars() {
        if character.is_whitespace() {
            run.push(character);
        } else {
            settle(&mut out, &mut run);
            out.push(character);
        }
    }
    settle(&mut out, &mut run);
    out
}

/// Lists all identities (valid, unreadable, and displaced) sorted by `(name, id)`.
///
/// # Errors
///
/// Propagates transient IO errors.
pub fn list_identities(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Vec<IdentityListing>, ConfigStoreError> {
    let dir_listing = list_identity_directories(fs, paths)?;
    let records = identity_records(fs, paths)?;
    let active = read_active_identity(fs, paths)?;
    let names_map: BTreeMap<String, Option<String>> = records
        .iter()
        .map(|r| (r.id.clone(), r.name.clone()))
        .collect();
    let unreachable_ids: BTreeSet<String> = dir_listing
        .unreachable
        .iter()
        .map(|u| u.name.clone())
        .collect();

    let mut result = Vec::new();
    for id in &dir_listing.names {
        if !names_map.contains_key(id) {
            continue;
        }
        match read_identity_by_id(fs, paths, id, is_time_zone) {
            Ok(None) => {}
            Ok(Some(identity)) => {
                let name = identity
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_owned();
                let is_active = active.as_deref() == Some(name.as_str());
                result.push(IdentityListing {
                    name,
                    id: id.clone(),
                    identity: Some(identity),
                    is_active,
                    problem: None,
                    displaced: false,
                });
            }
            Err(ConfigStoreError::NotJson { .. }) => {
                let name = names_map
                    .get(id)
                    .and_then(|o| o.as_deref())
                    .unwrap_or(id)
                    .to_owned();
                let is_active = active.as_deref() == Some(name.as_str());
                result.push(IdentityListing {
                    name,
                    id: id.clone(),
                    identity: None,
                    is_active,
                    problem: Some(NOT_JSON_PROBLEM.to_owned()),
                    displaced: false,
                });
            }
            Err(ConfigStoreError::Validation { file, issues }) => {
                let name = names_map
                    .get(id)
                    .and_then(|o| o.as_deref())
                    .unwrap_or(id)
                    .to_owned();
                let is_active = active.as_deref() == Some(name.as_str());
                let message = ConfigStoreError::Validation { file, issues }.to_string();
                result.push(IdentityListing {
                    name,
                    id: id.clone(),
                    identity: None,
                    is_active,
                    problem: Some(on_one_line(&message)),
                    displaced: false,
                });
            }
            Err(err) => return Err(err),
        }
    }

    for record in &records {
        if !unreachable_ids.contains(&record.id) && !identity_id_exists(fs, paths, &record.id)? {
            let name = record.name.clone().unwrap_or_else(|| record.id.clone());
            let is_active = active.as_deref() == Some(name.as_str());
            result.push(IdentityListing {
                name,
                id: record.id.clone(),
                identity: None,
                is_active,
                problem: Some(DISPLACED_PROBLEM.to_owned()),
                displaced: true,
            });
        }
    }

    result.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(result)
}

/// Ensures every non-pool name in `names` refers to an existing identity.
///
/// # Errors
///
/// Returns `NotFound` (`IdentityNotFound`) on the first missing identity.
pub fn require_identity_names(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    names: &[String],
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<(), ConfigStoreError> {
    let existing: BTreeSet<String> = list_identities(fs, paths, is_time_zone)?
        .into_iter()
        .map(|e| e.name)
        .collect();
    for name in names {
        if !name.starts_with(POOL_SELECTOR_PREFIX) && !existing.contains(name) {
            return Err(identity_not_found(fs, paths, name)?);
        }
    }
    Ok(())
}

/// Files outside `identities/<id>` keyed by identity `id` (`token`, `credential-cache`, `usage/snapshots`).
#[must_use]
pub fn id_keyed_files(paths: &LayoutPaths, id: &str) -> [PathBuf; 3] {
    [
        identity_token_path(paths, id),
        Path::new(&paths.root)
            .join("credential-cache")
            .join(cache_file_name_for(&identity_cache_key(id))),
        Path::new(&paths.usage_snapshots_dir).join(format!("{id}.json")),
    ]
}

fn folded_cache_file(id: &str) -> String {
    cache_file_name_for(&identity_cache_key(id)).to_lowercase()
}

/// Checks whether state or files exist under `id` (or differing only in case), returning the human-readable reason.
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` when the identities, or a directory that would hold the state, cannot be read.
pub fn state_filed_under_id(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    id: &str,
    logged_ids: &BTreeSet<String>,
    keychain_has_cache: Option<&dyn Fn(&str) -> bool>,
    moving: Option<(&str, &str)>, // (lock_entry_name, moving_from_id)
) -> Result<Option<String>, ConfigStoreError> {
    let folded = id.to_lowercase();
    let entries_of = |directory: &Path| -> Result<Vec<String>, ConfigStoreError> {
        let listed = fs.list_dir(directory);
        let entries = listed.map_err(|error| io_error_with_code(directory, fs, error))?;
        Ok(entries.unwrap_or_default())
    };
    let dir_entries = entries_of(Path::new(&paths.identities_dir))?;
    if let Some(entry) = dir_entries.iter().find(|candidate| {
        moving.is_none_or(|(lock_entry, _)| candidate.as_str() != lock_entry)
            && belongs_to_identity(&candidate.to_lowercase(), &folded)
    }) {
        let note = if entry.to_lowercase() == folded && entry != id {
            format!(
                ", and an id that differs from \"{id}\" only in case is the same directory on a filesystem that ignores case"
            )
        } else {
            String::new()
        };
        return Ok(Some(format!(
            "{} exists{note}",
            join_path(&paths.identities_dir, entry)
        )));
    }

    let records = identity_records(fs, paths)?;
    let id_folded_cache = folded_cache_file(id);
    if let Some(sharing) = records.iter().find(|other| {
        other.id.to_lowercase() != folded
            && moving.is_none_or(|(_, from_id)| other.id != from_id)
            && folded_cache_file(&other.id) == id_folded_cache
    }) {
        let file = cache_file_name_for(&identity_cache_key(id));
        let sharing_file = cache_file_name_for(&identity_cache_key(&sharing.id));
        let detail = if file == sharing_file {
            format!("the file of identities/{}", sharing.id)
        } else {
            format!(
                "which differs only in case from the file of identities/{}, {sharing_file}",
                sharing.id
            )
        };
        return Ok(Some(format!(
            "the credential cache would file it in {file}, {detail}"
        )));
    }

    let cache_dir = Path::new(&paths.root).join("credential-cache");
    let moving_own_cache_file = moving.and_then(|(_, from_id)| {
        let old_path = cache_dir.join(cache_file_name_for(&identity_cache_key(from_id)));
        fs.read_utf8(&old_path)
            .ok()
            .flatten()
            .map(|_| cache_file_name_for(&identity_cache_key(from_id)))
    });
    for candidate in id_keyed_files(paths, id) {
        let Some(parent) = candidate.parent() else {
            continue;
        };
        let Some(base_os) = candidate.file_name() else {
            continue;
        };
        let base = base_os.to_string_lossy();
        let base_folded = base.to_lowercase();
        let parent_entries = entries_of(parent)?;
        if let Some(spelled) = parent_entries.iter().find(|spelled| {
            spelled.to_lowercase() == base_folded
                && !(parent == cache_dir
                    && moving_own_cache_file.as_deref() == Some(spelled.as_str()))
        }) {
            let note = if spelled.as_str() == base.as_ref() {
                String::new()
            } else {
                format!(
                    ", and a file name that differs from {base} only in case is the same file on a filesystem that ignores case"
                )
            };
            return Ok(Some(format!(
                "{} exists{note}",
                parent.join(spelled).display()
            )));
        }
    }

    if let Some(probe) = keychain_has_cache
        && probe(&identity_cache_key(id))
    {
        return Ok(Some(format!(
            "the Keychain caches a credential under \"{}\"",
            identity_cache_key(id)
        )));
    }

    if let Some(logged) = logged_ids
        .iter()
        .find(|candidate| candidate.to_lowercase() == folded)
    {
        return Ok(Some(format!(
            "the usage log holds requests filed under \"{logged}\""
        )));
    }

    Ok(None)
}

/// Computes the deterministic free storage id (`<name>` or `<name>-<n>`) for adding an identity named `name`.
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` when the identities cannot be read.
pub fn free_identity_id_for_add(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    logged_ids: &BTreeSet<String>,
    keychain_has_cache: Option<&dyn Fn(&str) -> bool>,
) -> Result<String, ConfigStoreError> {
    // A candidate whose use cannot be told ends the search, which then answers with the fault.
    let fault = std::cell::RefCell::new(None);
    let id = free_identity_id(name, &|candidate| match state_filed_under_id(
        fs,
        paths,
        candidate,
        logged_ids,
        keychain_has_cache,
        None,
    ) {
        Ok(taken) => taken.is_some(),
        Err(error) => {
            fault.replace(Some(error));
            false
        }
    });
    fault.into_inner().map_or(Ok(id), Err)
}

/// Validates and writes a `claude setup-token` (`sk-ant-oat<n>-<url_safe>`) at private permissions.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` on invalid token shape or `Io` on write error.
pub fn store_identity_token(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_id: &str,
    raw: &str,
    pid: u32,
    token_uid: &str,
) -> Result<PathBuf, ConfigStoreError> {
    let tok = raw.trim();
    if !is_valid_oauth_token(tok) {
        return Err(ConfigStoreError::Usage(
            "That is not a claude setup-token token (expected it to start with sk-ant-oat). Run `claude setup-token` and pass its token on standard input."
                .to_owned(),
        ));
    }
    let dir = Path::new(&paths.root).join("credentials");
    fs.create_dir_private(&dir)
        .map_err(|err| ConfigStoreError::Io {
            path: dir.clone(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?;
    let target = identity_token_path(paths, identity_id);
    let temp = dir.join(format!(".{identity_id}.{pid}.{token_uid}.tmp"));
    let body = format!("{tok}\n");
    fs.write_private(&temp, &body, false)
        .map_err(|err| ConfigStoreError::Io {
            path: temp.clone(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?;
    if let Err(err) = fs.rename(&temp, &target) {
        let _ = fs.remove_file(&temp);
        return Err(ConfigStoreError::Io {
            path: target,
            code: fs.fault_code(&err),
            message: err.to_string(),
        });
    }
    Ok(target)
}

fn is_valid_oauth_token(tok: &str) -> bool {
    let Some(rest) = tok.strip_prefix("sk-ant-oat") else {
        return false;
    };
    let Some((digits, secret)) = rest.split_once('-') else {
        return false;
    };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !secret.is_empty()
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validates and creates a new identity under a free storage id.
///
/// # Errors
///
/// Returns `UnsafeName`, `AlreadyExists`, `DuplicateIdentityName`, `Usage`, `Validation`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn add_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    agent: Option<&str>,
    checked_id: Option<&str>,
    logged_ids: &BTreeSet<String>,
    keychain_has_cache: Option<&dyn Fn(&str) -> bool>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(String, Value), ConfigStoreError> {
    if identity_exists(fs, paths, name)? {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "identity",
            name: name.to_owned(),
            detail: format!("An identity named \"{name}\" already exists."),
        });
    }
    require_new_identity_name(name)?;
    let chosen_id = match checked_id {
        Some(id) => {
            if state_filed_under_id(fs, paths, id, logged_ids, keychain_has_cache, None)?.is_some()
            {
                return Err(ConfigStoreError::Refused(format!(
                    "Cannot add identity \"{name}\": identities/{id}, the directory it was checked against, was taken while it was being added. Run the command again."
                )));
            }
            id.to_owned()
        }
        None => free_identity_id_for_add(fs, paths, name, logged_ids, keychain_has_cache)?,
    };
    let mut doc = Map::new();
    doc.insert("name".to_owned(), Value::String(name.to_owned()));
    doc.insert("allowAmbientCredential".to_owned(), Value::Bool(false));
    if let Some(ag) = agent {
        doc.insert("agent".to_owned(), Value::String(ag.to_owned()));
    }
    let json_path = identity_json_path(paths, &chosen_id)?;
    let doc = Value::Object(doc);
    let validated =
        parse_identity(&doc, is_time_zone).map_err(|issues| ConfigStoreError::Validation {
            file: json_path.clone(),
            issues,
        })?;
    let validated = in_order_of(&doc, validated);
    write_json_file_atomic(fs, &json_path, &validated, pid, token)?;
    Ok((chosen_id, validated))
}

/// Patches `anchors` on identity `name`, or clears when `anchors` is `None`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, `NotJson`, or `Io`.
pub fn set_identity_anchors(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_name: &str,
    anchors: Option<&[Value]>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let id = require_stored_identity_id(fs, paths, identity_name)?;
    let path = identity_json_path(paths, &id)?;
    let val = anchors.map(|a| Value::Array(a.to_vec()));
    patch_json_fields(
        fs,
        &path,
        &[("anchors", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Sets or clears `defaultConfigProfile` on identity `name`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, `NotJson`, or `Io`.
pub fn set_default_config_profile(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_name: &str,
    profile_name: Option<&str>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let id = require_stored_identity_id(fs, paths, identity_name)?;
    let path = identity_json_path(paths, &id)?;
    let val = profile_name.map(|s| Value::String(s.to_owned()));
    patch_json_fields(
        fs,
        &path,
        &[("defaultConfigProfile", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Sets or clears `provider` on identity `name`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, `NotJson`, or `Io`.
pub fn set_identity_provider(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_name: &str,
    provider_name: Option<&str>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let id = require_stored_identity_id(fs, paths, identity_name)?;
    let path = identity_json_path(paths, &id)?;
    let val = provider_name.map(|s| Value::String(s.to_owned()));
    patch_json_fields(
        fs,
        &path,
        &[("provider", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Sets or clears display `label` on identity `name`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, `NotJson`, or `Io`.
pub fn set_identity_label(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_name: &str,
    label: Option<&str>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let id = require_stored_identity_id(fs, paths, identity_name)?;
    let path = identity_json_path(paths, &id)?;
    let val = label.map(|s| Value::String(s.to_owned()));
    patch_json_fields(
        fs,
        &path,
        &[("label", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Sets `allowAmbientCredential` on identity `name`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, `NotJson`, or `Io`.
pub fn set_allow_ambient_credential(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_name: &str,
    allow: bool,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let id = require_stored_identity_id(fs, paths, identity_name)?;
    let path = identity_json_path(paths, &id)?;
    let val = Value::Bool(allow);
    patch_json_fields(
        fs,
        &path,
        &[("allowAmbientCredential", Some(&val))],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Sets, updates, or clears the `credential` block on identity `name`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Usage`, `Validation`, `NotJson`, or `Io`.
pub fn set_identity_credential(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    identity_name: &str,
    change: &IdentityCredentialChange,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let id = require_stored_identity_id(fs, paths, identity_name)?;
    let path = identity_json_path(paths, &id)?;
    let existing = read_identity_by_id(fs, paths, &id, is_time_zone)?.ok_or_else(|| {
        ConfigStoreError::NotFound {
            kind: "identity",
            name: identity_name.to_owned(),
            detail: format!("No identity named \"{identity_name}\". Run `agent-shim identity add {identity_name}` first."),
        }
    })?;
    let val = match change {
        IdentityCredentialChange::Clear => None,
        IdentityCredentialChange::Update {
            sources,
            target,
            cache,
        } => {
            let ex_cred = existing.get("credential");
            let next_sources = sources.clone().or_else(|| {
                ex_cred
                    .and_then(|c| c.get("sources"))
                    .and_then(Value::as_array)
                    .cloned()
            });
            let Some(srcs) = next_sources else {
                return Err(ConfigStoreError::Usage(format!(
                    "Identity \"{identity_name}\" has no credential yet: pass --credential to give it one before choosing its target."
                )));
            };
            let next_target = target.clone().or_else(|| {
                ex_cred
                    .and_then(|c| c.get("target"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            let next_cache = match cache {
                None => ex_cred.and_then(|c| c.get("cache")).cloned(),
                Some(None) => None,
                Some(Some(c)) => Some(c.clone()),
            };
            let mut obj = Map::new();
            obj.insert("sources".to_owned(), Value::Array(srcs));
            if let Some(t) = next_target {
                obj.insert("target".to_owned(), Value::String(t));
            }
            if let Some(c) = next_cache {
                obj.insert("cache".to_owned(), c);
            }
            Some(Value::Object(obj))
        }
    };
    patch_json_fields(
        fs,
        &path,
        &[("credential", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

// ---------------------------------------------------------------------------
// Grants & Tool Logins
// ---------------------------------------------------------------------------

/// Checks whether a grant's `remote-control` feature and `sessions` scope are consistent.
#[must_use]
pub fn grant_scope_problem(grant: &IdentityGrant) -> Option<&'static str> {
    let holds_rc = grant.features.iter().any(|f| f == "remote-control");
    if holds_rc && grant.sessions.is_none() {
        return Some("missing-scope");
    }
    if !holds_rc && grant.sessions.is_some() {
        return Some("scope-without-feature");
    }
    None
}

/// Whether `grant` covers `remote-control` for `session_id`.
#[must_use]
pub fn grant_covers_session(grant: &IdentityGrant, session_id: &str) -> bool {
    if !grant.features.iter().any(|f| f == "remote-control") {
        return false;
    }
    match &grant.sessions {
        None => false,
        Some(GrantSessions::All) => true,
        Some(GrantSessions::Sessions(ids)) => ids.iter().any(|id| id == session_id),
    }
}

/// Formats grant features and remote-control scope for display.
#[must_use]
pub fn describe_grant_features(grant: &IdentityGrant) -> String {
    grant
        .features
        .iter()
        .map(|feature| {
            if feature != "remote-control" {
                return feature.clone();
            }
            let scope = match &grant.sessions {
                None => "no scope: not usable".to_owned(),
                Some(GrantSessions::All) => "all sessions".to_owned(),
                Some(GrantSessions::Sessions(ids)) => ids.join(", "),
            };
            format!("remote-control ({scope})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn merge_sessions(
    held: Option<&GrantSessions>,
    added: Option<&GrantSessions>,
) -> Option<GrantSessions> {
    match (held, added) {
        (None, None) => None,
        (Some(h), None) => Some(h.clone()),
        (None, Some(a)) => Some(a.clone()),
        (Some(GrantSessions::All), _) | (_, Some(GrantSessions::All)) => Some(GrantSessions::All),
        (Some(GrantSessions::Sessions(a)), Some(GrantSessions::Sessions(b))) => {
            let mut set: BTreeSet<String> = a.iter().cloned().collect();
            set.extend(b.iter().cloned());
            Some(GrantSessions::Sessions(set.into_iter().collect()))
        }
    }
}

fn canonical_features(features: &[String]) -> Vec<String> {
    GRANT_FEATURES
        .iter()
        .filter(|&&canon| features.iter().any(|f| f == canon))
        .map(|&s| s.to_owned())
        .collect()
}

/// Adds `features` and optional `sessions` for `borrower_id` into `grants`, ordered by borrower id.
#[must_use]
pub fn with_grant(
    grants: &[IdentityGrant],
    borrower_id: &str,
    features: &[String],
    sessions: Option<&GrantSessions>,
) -> Vec<IdentityGrant> {
    let existing = grants.iter().find(|g| g.to == borrower_id);
    let merged_sessions = merge_sessions(existing.and_then(|g| g.sessions.as_ref()), sessions);
    let mut combined_features = existing.map(|g| g.features.clone()).unwrap_or_default();
    combined_features.extend(features.iter().cloned());
    let added = IdentityGrant {
        to: borrower_id.to_owned(),
        features: canonical_features(&combined_features),
        sessions: merged_sessions,
    };
    let mut out: Vec<IdentityGrant> = grants
        .iter()
        .filter(|g| g.to != borrower_id)
        .cloned()
        .collect();
    out.push(added);
    out.sort_by(|a, b| a.to.cmp(&b.to));
    out
}

/// Removes `features` (or all features when `None`) for `borrower_id`, dropping empty grants.
#[must_use]
pub fn without_grant(
    grants: &[IdentityGrant],
    borrower_id: &str,
    features: Option<&[String]>,
) -> Vec<IdentityGrant> {
    grants
        .iter()
        .filter_map(|grant| {
            if grant.to != borrower_id {
                return Some(grant.clone());
            }
            let kept: Vec<String> = match features {
                None => Vec::new(),
                Some(drop_list) => grant
                    .features
                    .iter()
                    .filter(|f| !drop_list.contains(f))
                    .cloned()
                    .collect(),
            };
            if kept.is_empty() {
                return None;
            }
            let sessions = if kept.iter().any(|f| f == "remote-control") {
                grant.sessions.clone()
            } else {
                None
            };
            Some(IdentityGrant {
                to: grant.to.clone(),
                features: kept,
                sessions,
            })
        })
        .collect()
}

/// Removes specific `session_ids` from `borrower_id`'s remote-control scope, dropping `remote-control` if none remain.
#[must_use]
pub fn without_grant_sessions(
    grants: &[IdentityGrant],
    borrower_id: &str,
    session_ids: &[String],
) -> Vec<IdentityGrant> {
    grants
        .iter()
        .filter_map(|grant| {
            if grant.to != borrower_id {
                return Some(grant.clone());
            }
            let Some(GrantSessions::Sessions(held_ids)) = &grant.sessions else {
                return Some(grant.clone());
            };
            let remaining: Vec<String> = held_ids
                .iter()
                .filter(|id| !session_ids.contains(id))
                .cloned()
                .collect();
            if !remaining.is_empty() {
                return Some(IdentityGrant {
                    to: grant.to.clone(),
                    features: grant.features.clone(),
                    sessions: Some(GrantSessions::Sessions(remaining)),
                });
            }
            let kept: Vec<String> = grant
                .features
                .iter()
                .filter(|f| f.as_str() != "remote-control")
                .cloned()
                .collect();
            (!kept.is_empty()).then(|| IdentityGrant {
                to: grant.to.clone(),
                features: kept,
                sessions: None,
            })
        })
        .collect()
}

/// Parses grants JSON array from `identity.json`.
#[must_use]
pub fn grants_from_value(value: &Value) -> Vec<IdentityGrant> {
    value
        .get("grants")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|g| {
                    let to = g.get("to")?.as_str()?.to_owned();
                    let features = g
                        .get("features")?
                        .as_array()?
                        .iter()
                        .filter_map(|f| f.as_str().map(str::to_owned))
                        .collect();
                    let sessions = match g.get("sessions") {
                        Some(Value::String(s)) if s == "all" => Some(GrantSessions::All),
                        Some(Value::Array(items)) => Some(GrantSessions::Sessions(
                            items
                                .iter()
                                .filter_map(|s| s.as_str().map(str::to_owned))
                                .collect(),
                        )),
                        _ => None,
                    };
                    Some(IdentityGrant {
                        to,
                        features,
                        sessions,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn grants_to_value(grants: &[IdentityGrant]) -> Option<Value> {
    if grants.is_empty() {
        return None;
    }
    let items: Vec<Value> = grants
        .iter()
        .map(|g| {
            let mut obj = Map::new();
            obj.insert("to".to_owned(), Value::String(g.to.clone()));
            obj.insert(
                "features".to_owned(),
                Value::Array(g.features.iter().cloned().map(Value::String).collect()),
            );
            if let Some(sess) = &g.sessions {
                let s_val = match sess {
                    GrantSessions::All => Value::String("all".to_owned()),
                    GrantSessions::Sessions(ids) => {
                        Value::Array(ids.iter().cloned().map(Value::String).collect())
                    }
                };
                obj.insert("sessions".to_owned(), s_val);
            }
            Value::Object(obj)
        })
        .collect();
    Some(Value::Array(items))
}

fn write_identity_grants(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    id: &str,
    grants: &[IdentityGrant],
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let path = identity_json_path(paths, id)?;
    let val = grants_to_value(grants);
    patch_json_fields(
        fs,
        &path,
        &[("grants", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Grants `borrower` permission to use `lender`'s claude.ai login for `features` (plus `sessions` for `remote-control`).
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Usage`, `Validation`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn grant_identity_login(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    lender: &str,
    borrower: &str,
    features: &[String],
    sessions: Option<&GrantSessions>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let holds_rc = features.iter().any(|f| f == "remote-control");
    if holds_rc && sessions.is_none() {
        return Err(ConfigStoreError::Usage(
            "A remote-control grant must name the sessions it covers: pass --session <id> (repeatable, the ids `agent-shim frontdoor rc list` shows) or --all-sessions."
                .to_owned(),
        ));
    }
    if !holds_rc && sessions.is_some() {
        return Err(ConfigStoreError::Usage(
            "--session and --all-sessions only apply to the remote-control feature.".to_owned(),
        ));
    }
    let lender_id = require_stored_identity_id(fs, paths, lender)?;
    let borrower_id = require_stored_identity_id(fs, paths, borrower)?;
    if lender_id == borrower_id {
        return Err(ConfigStoreError::Usage(format!(
            "Identity \"{lender}\" already uses its own login, so there is nothing to grant to itself."
        )));
    }
    let lender_val =
        read_identity_by_id(fs, paths, &lender_id, is_time_zone)?.ok_or_else(|| {
            ConfigStoreError::NotFound {
                kind: "identity",
                name: lender.to_owned(),
                detail: format!(
                    "No identity named \"{lender}\". Run `agent-shim identity add {lender}` first."
                ),
            }
        })?;
    let borrower_val = read_identity_by_id(fs, paths, &borrower_id, is_time_zone)?;
    for id_val in [Some(&lender_val), borrower_val.as_ref()]
        .into_iter()
        .flatten()
    {
        if id_val.get("agent").and_then(Value::as_str) == Some("codex") {
            let id_name = id_val.get("name").and_then(Value::as_str).unwrap_or("");
            return Err(ConfigStoreError::Usage(format!(
                "Identity \"{id_name}\" runs Codex, which has no claude.ai login to lend or borrow."
            )));
        }
    }
    let current = grants_from_value(&lender_val);
    let updated = with_grant(&current, &borrower_id, features, sessions);
    write_identity_grants(fs, paths, &lender_id, &updated, is_time_zone, pid, token)
}

/// Revokes `features` or `session_ids` from `borrower`'s grant on `lender`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Usage`, `Validation`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn revoke_identity_login(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    lender: &str,
    borrower: &str,
    features: Option<&[String]>,
    session_ids: Option<&[String]>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    if session_ids.is_some()
        && features.is_some_and(|fs_list| fs_list.iter().any(|f| f != "remote-control"))
    {
        return Err(ConfigStoreError::Usage(
            "--session only applies to the remote-control feature.".to_owned(),
        ));
    }
    let lender_id = require_stored_identity_id(fs, paths, lender)?;
    let borrower_id = require_stored_identity_id(fs, paths, borrower)?;
    if lender_id == borrower_id {
        return Err(ConfigStoreError::Usage(format!(
            "Identity \"{lender}\" already uses its own login, so there is nothing to grant to itself."
        )));
    }
    let lender_val =
        read_identity_by_id(fs, paths, &lender_id, is_time_zone)?.ok_or_else(|| {
            ConfigStoreError::NotFound {
                kind: "identity",
                name: lender.to_owned(),
                detail: format!(
                    "No identity named \"{lender}\". Run `agent-shim identity add {lender}` first."
                ),
            }
        })?;
    let borrower_val = read_identity_by_id(fs, paths, &borrower_id, is_time_zone)?;
    for id_val in [Some(&lender_val), borrower_val.as_ref()]
        .into_iter()
        .flatten()
    {
        if id_val.get("agent").and_then(Value::as_str) == Some("codex") {
            let id_name = id_val.get("name").and_then(Value::as_str).unwrap_or("");
            return Err(ConfigStoreError::Usage(format!(
                "Identity \"{id_name}\" runs Codex, which has no claude.ai login to lend or borrow."
            )));
        }
    }
    let current = grants_from_value(&lender_val);
    let updated = match session_ids {
        None => without_grant(&current, &borrower_id, features),
        Some(sids) => {
            if matches!(
                current
                    .iter()
                    .find(|g| g.to == borrower_id)
                    .and_then(|g| g.sessions.as_ref()),
                Some(GrantSessions::All)
            ) {
                return Err(ConfigStoreError::Usage(format!(
                    "Identity \"{borrower}\" holds remote-control for every session of \"{lender}\", so no session can be taken out of it: revoke the feature with --feature remote-control instead."
                )));
            }
            without_grant_sessions(&current, &borrower_id, sids)
        }
    };
    write_identity_grants(fs, paths, &lender_id, &updated, is_time_zone, pid, token)
}

/// Pure helper returning `toolLogins` map with `surface` set to `lender_id`.
#[must_use]
pub fn with_tool_login(
    current: Option<&Map<String, Value>>,
    surface: &str,
    lender_id: &str,
) -> Map<String, Value> {
    let mut out = current.cloned().unwrap_or_default();
    out.insert(surface.to_owned(), Value::String(lender_id.to_owned()));
    out
}

/// Pure helper removing `surface` (or all surfaces if `None`) from `toolLogins`.
#[must_use]
pub fn without_tool_login(
    current: Option<&Map<String, Value>>,
    surface: Option<&str>,
) -> Map<String, Value> {
    let Some(surface) = surface else {
        return Map::new();
    };
    let mut out = current.cloned().unwrap_or_default();
    out.shift_remove(surface);
    out
}

/// Sets or clears which lender serves `surface` for `borrower_name`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Validation`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn set_tool_login(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    borrower_name: &str,
    surface: &str,
    lender: Option<&str>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let borrower_id = require_stored_identity_id(fs, paths, borrower_name)?;
    let borrower =
        read_identity_by_id(fs, paths, &borrower_id, is_time_zone)?.ok_or_else(|| {
            ConfigStoreError::NotFound {
                kind: "identity",
                name: borrower_name.to_owned(),
                detail: format!("No identity named \"{borrower_name}\". Run `agent-shim identity add {borrower_name}` first."),
            }
        })?;
    let current = borrower.get("toolLogins").and_then(Value::as_object);
    let updated = match lender {
        None => without_tool_login(current, Some(surface)),
        Some(lender_name) => {
            let lender_id = require_stored_identity_id(fs, paths, lender_name)?;
            with_tool_login(current, surface, &lender_id)
        }
    };
    let val = (!updated.is_empty()).then_some(Value::Object(updated));
    let path = identity_json_path(paths, &borrower_id)?;
    patch_json_fields(
        fs,
        &path,
        &[("toolLogins", val.as_ref())],
        &|v| parse_identity(v, is_time_zone),
        pid,
        token,
    )
}

/// Removes identity `name` (its directory, symlinks to it, farm entries, id-keyed files, active selection, and borrower grants).
///
/// Returns the removed storage `id`.
///
/// # Errors
///
/// Returns `NotFound`, `DuplicateIdentityName`, `Busy`, `Usage`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn remove_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    live_launch_pids: &[u32],
    lock_file_name: Option<&str>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<String, ConfigStoreError> {
    let id = require_identity_id(fs, paths, name)?;
    if let Some(&live_pid) = live_launch_pids.first() {
        return Err(ConfigStoreError::Busy {
            message: format!(
                "Cannot remove identity \"{name}\": a launch is using it (pid {live_pid}). Let the launch finish before removing the identity; nothing was changed."
            ),
            lock_path: Some(PathBuf::from(&paths.launches_dir)),
            holder_pid: Some(live_pid),
        });
    }
    for file in id_keyed_files(paths, &id) {
        if matches!(fs.stat_kind(&file), Ok(Some(_)))
            && let Some(parent) = file.parent()
        {
            fs.can_write_dir(parent)
                .map_err(|err| ConfigStoreError::Io {
                    path: parent.to_path_buf(),
                    code: fs.fault_code(&err),
                    message: err.to_string(),
                })?;
        }
    }

    let id_dir = identity_directory(paths, &id);
    let id_root = Path::new(&paths.identities_dir);
    let entries = fs
        .list_dir(id_root)
        .map_err(|err| ConfigStoreError::Io {
            path: id_root.to_path_buf(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?
        .unwrap_or_default();
    let symlinks: Vec<String> = entries
        .iter()
        .filter(|entry| {
            !entry.starts_with('.')
                && entry.as_str() != id
                && fs.same_directory(&identity_directory(paths, entry), &id_dir)
        })
        .cloned()
        .collect();
    for entry in &entries {
        if symlinks.contains(entry)
            || (lock_file_name.is_none_or(|lf| lf != entry) && belongs_to_identity(entry, &id))
        {
            let target = id_root.join(entry);
            fs.remove_dir_all(&target)
                .map_err(|err| ConfigStoreError::Io {
                    path: target,
                    code: fs.fault_code(&err),
                    message: err.to_string(),
                })?;
        }
    }

    let cache_file = Path::new(&paths.root)
        .join("credential-cache")
        .join(cache_file_name_for(&identity_cache_key(&id)));
    for file in id_keyed_files(paths, &id) {
        if file != cache_file {
            remove_file_if_there(fs, &file)?;
        }
    }
    let cached = fs
        .read_utf8(&cache_file)
        .map_err(|error| io_error_with_code(&cache_file, fs, error))?;
    if let Some(text) = cached
        && let Ok(val) = serde_json::from_str::<Value>(&text)
    {
        let owner = val.get("owner").and_then(Value::as_str);
        if owner.is_none() || owner == Some(identity_cache_key(&id).as_str()) {
            remove_file_if_there(fs, &cache_file)?;
        }
    }
    if read_active_identity(fs, paths)?.as_deref() == Some(name) {
        let active_path = Path::new(&paths.active_identity_file);
        remove_file_if_there(fs, active_path)?;
    }

    for listing in list_identities(fs, paths, is_time_zone)? {
        if let Some(id_val) = listing.identity {
            let grants = grants_from_value(&id_val);
            if grants.iter().any(|g| g.to == id) {
                let updated = without_grant(&grants, &id, None);
                write_identity_grants(fs, paths, &listing.id, &updated, is_time_zone, pid, token)?;
            }
        }
    }

    Ok(id)
}

/// A directory's revision and entries: a coarse clock can leave the revision as it was, and a directory put in another's place can hold the same entries.
type DirectoryRead = (Option<String>, Vec<String>);

/// Revision-cached reader of an identity's `name` by storage `id` for hot frontdoor usage logging.
pub struct IdentityNameReader {
    cached: BTreeMap<String, (String, String)>, // id -> (revision, name)
    /// For each id with no file of its own, the identities directory it was looked for in and the name found.
    absent: BTreeMap<String, (DirectoryRead, Option<String>)>,
    pub reads: usize,
    pub resolves: usize,
}

impl Default for IdentityNameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl IdentityNameReader {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cached: BTreeMap::new(),
            absent: BTreeMap::new(),
            reads: 0,
            resolves: 0,
        }
    }

    /// Looks up the display name for `id`, returning `None` if missing or unreadable.
    pub fn name_of(&mut self, fs: &dyn ConfigFs, paths: &LayoutPaths, id: &str) -> Option<String> {
        self.require_name_of(fs, paths, id).ok().flatten()
    }

    /// Looks up the display name for `id`, surfacing file/format errors on an existing `identity.json`.
    ///
    /// # Errors
    ///
    /// Returns `ConfigStoreError` when `identity.json` exists but cannot be read or lacks a valid name.
    pub fn require_name_of(
        &mut self,
        fs: &dyn ConfigFs,
        paths: &LayoutPaths,
        id: &str,
    ) -> Result<Option<String>, ConfigStoreError> {
        if !is_stored_name(id) {
            return Ok(None);
        }
        let file = identity_json_path(paths, id)?;
        let rev = fs.file_revision(&file).ok().flatten();
        let exists = matches!(fs.stat_kind(&file), Ok(Some(_)));
        if !exists {
            self.cached.remove(id);
            let directory = Path::new(&paths.identities_dir);
            let entries = fs
                .list_dir(directory)
                .map_err(|error| io_error_with_code(directory, fs, error))?
                .unwrap_or_default();
            let read = (fs.file_revision(directory).ok().flatten(), entries);
            if let Some((kept_read, kept_name)) = self.absent.get(id)
                && *kept_read == read
            {
                return Ok(kept_name.clone());
            }
            self.resolves += 1;
            let name = identity_name_of(fs, paths, id)?;
            self.absent.insert(id.to_owned(), (read, name.clone()));
            return Ok(name);
        }
        self.absent.remove(id);
        if let Some(ref cur_rev) = rev
            && let Some((kept_rev, kept_name)) = self.cached.get(id)
            && kept_rev == cur_rev
        {
            return Ok(Some(kept_name.clone()));
        }
        self.reads += 1;
        let text = match fs.read_utf8(&file) {
            Ok(Some(t)) => t,
            Ok(None) => {
                self.cached.remove(id);
                return Ok(None);
            }
            Err(err) => {
                self.cached.remove(id);
                let code = fs.fault_code(&err);
                return Err(ConfigStoreError::Io {
                    path: file,
                    code: code.clone(),
                    message: format!(
                        "the identity.json of identity id \"{id}\" cannot be read ({})",
                        code.as_deref().unwrap_or("error")
                    ),
                });
            }
        };
        let parsed_name = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
            .filter(|n| is_stored_name(n));
        let Some(name) = parsed_name else {
            self.cached.remove(id);
            return Err(ConfigStoreError::Refused(format!(
                "the identity.json of identity id \"{id}\" names no identity"
            )));
        };
        if let Some(cur_rev) = rev {
            self.cached.insert(id.to_owned(), (cur_rev, name.clone()));
        }
        Ok(Some(name))
    }
}

/// Formats `value` using canonical pretty formatting helper (re-exported for rename convenience).
#[must_use]
pub fn format_identity_json(value: &Value) -> String {
    format_json_pretty(value)
}
