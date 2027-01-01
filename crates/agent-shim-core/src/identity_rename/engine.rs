//! Transactional identity rename (`rename_identity`, `describe_identity_rename`),
//! physical identity move (`move_identity`, `describe_identity_move`), journal
//! discard (`discard_rename_journal`), and pure state-rewrite helpers.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{Map, Value};

use crate::config_parse::{
    UrlParser, parse_directory_rules, parse_global_config, parse_identity, parse_provider,
};
use crate::config_schema::TimeZoneCheck;
use crate::config_store::{
    ConfigFs, ConfigStoreError, format_json_pretty, in_order_of, io_error_with_code,
    write_text_file_atomic,
};
use crate::directory_rules::rename_identity_in_rules;
use crate::legacy::LEGACY_FARM_MANIFEST_FILENAME;
use crate::model_refs::rename_account_model_refs;
use crate::names::{is_stored_name, stored_name_rule, unsafe_name_message};
use crate::path_join::normalise;
use crate::paths::LayoutPaths;
use crate::pools::rename_identity_in_pools;
use crate::runtime_shapes::{farm_manifest_result, usage_snapshot_result};
use crate::sha256::{hex, sha256};
use crate::shell_quote::shell_quoted;
use crate::stores::identities::{
    displaced_identity_message, identity_cache_key, identity_directory, identity_farm_entries,
    identity_id_exists, identity_id_of, identity_json_path, identity_not_found, identity_records,
    identity_token_path, list_identities, read_active_identity, read_identity_by_id,
    renamed_farm_entry, require_identity_id, require_new_identity_name,
    require_no_unreachable_identities, state_filed_under_id,
};
use crate::stores::jobs::rename_identity_in_jobs;
use crate::stores::profiles::{list_profile_names, profile_json_path, read_profile};
use crate::stores::providers::{list_providers, provider_json_path};
use crate::stores::route_overrides::route_overrides_renamed;
use crate::stores::{patch_global_config, read_global_config};
use crate::usage::USAGE_SCHEMA_VERSION;
use crate::usage::pool_pick::picks_with_identity_renamed;
use crate::usage::resets::stamps_with_key_renamed;

use super::IdentityRenameError;
use super::credential_sources::{
    MovedPaths, MovedPlace, names_moved_path, places_through_real_parent, repointed_sources,
};
use super::journal::{
    NameRenameRecord, RENAME_JOURNAL_VERSION, RenameJournal, RenameJournalStep, UnfinishedRename,
    describe_unfinished_rename, discard_journal_command, finishability_of, format_utc_iso_ms,
    read_rename_journal, read_rename_journals, records_nothing_applied, remove_name_rename_record,
    remove_rename_journal, remove_settled_name_renames, rename_journal_file,
    require_name_free_of_unfinished_rename, require_no_interrupted_name_rename,
    unfinished_name_renames, unfinished_rename_for, write_name_rename_record, write_rename_journal,
};
use super::locks::{LockOptions, LockPorts, hold_locks};

/// Filename of a materialized `~/.claude` farm manifest.
pub const FARM_MANIFEST_FILENAME: &str = ".agent-shim-farm.json";

/// Prefix for Claude Code per-config-directory macOS Keychain login services.
const KEYCHAIN_SERVICE_PREFIX: &str = "Claude Code-credentials";
const KEYCHAIN_SERVICE_HASH_DIGITS: usize = 8;
const ANTHROPIC_PROVIDER: &str = "anthropic";
const FIVE_HOUR_WINDOW_MS: u64 = 5 * 60 * 60 * 1000;

/// Options accepted by [`rename_identity`] and [`describe_identity_rename`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenameOptions {
    /// Address the identity by storage directory id rather than display name
    /// (used to disambiguate duplicate display names).
    pub by_id: bool,
}

/// Resolved target of an identity rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRenameTarget {
    pub id: String,
    pub name: String,
    pub shared: bool,
}

/// Summary report produced by dry-run and real identity rename / move commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityRenameReport {
    pub from: String,
    pub to: String,
    pub dry_run: bool,
    pub shared: bool,
    pub steps: Vec<String>,
    pub warnings: Vec<String>,
}

/// Result returned by [`discard_rename_journal`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscardedRenameJournal {
    pub from: String,
    pub to: String,
}

/// Plan describing a macOS Keychain login migration between directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeychainLoginPlan {
    pub from_service: String,
    pub to_service: String,
    pub account: String,
    pub already_copied: bool,
}

/// Abstraction over macOS Keychain login migration and cache lookup.
pub trait KeychainRenamePort {
    /// Plans copying a Claude Code login between `from_dir` and `to_dir`, or `Ok(None)` when absent.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::Keychain`] on Keychain failure or conflict.
    fn plan_login(
        &self,
        from_dir: &str,
        to_dir: &str,
        resuming: bool,
    ) -> Result<Option<KeychainLoginPlan>, IdentityRenameError>;

    /// Reads raw password bytes from the login named by `plan`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::Keychain`] on failure.
    fn read_login(&self, plan: &KeychainLoginPlan) -> Result<Vec<u8>, IdentityRenameError>;

    /// Writes `bytes` into `plan.to_service`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::Keychain`] on failure.
    fn write_login(
        &self,
        plan: &KeychainLoginPlan,
        bytes: &[u8],
    ) -> Result<(), IdentityRenameError>;

    /// Checks whether a Claude Code login item exists for `config_dir` without prompting.
    fn has_item(&self, config_dir: &str) -> bool;

    /// Deletes a login item filed under `(service, account)`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::Keychain`] on failure.
    fn delete_login(&self, service: &str, account: &str) -> Result<(), IdentityRenameError>;

    /// Whether a cached credential exists in the Keychain for `owner` (`"identity <id>"`).
    ///
    /// # Errors
    ///
    /// Returns [`IdentityRenameError::Keychain`] with `lookup_only` when the Keychain cannot be asked, which says nothing about whether an entry is there.
    fn has_cache_entry(&self, owner: &str) -> Result<bool, IdentityRenameError>;
}

/// No-op Keychain implementation for non-macOS platforms and tests without Keychain state.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopKeychainPort;

impl KeychainRenamePort for NoopKeychainPort {
    fn plan_login(
        &self,
        _from_dir: &str,
        _to_dir: &str,
        _resuming: bool,
    ) -> Result<Option<KeychainLoginPlan>, IdentityRenameError> {
        Ok(None)
    }

    fn read_login(&self, _plan: &KeychainLoginPlan) -> Result<Vec<u8>, IdentityRenameError> {
        Ok(Vec::new())
    }

    fn write_login(
        &self,
        _plan: &KeychainLoginPlan,
        _bytes: &[u8],
    ) -> Result<(), IdentityRenameError> {
        Ok(())
    }

    fn has_item(&self, _config_dir: &str) -> bool {
        false
    }

    fn delete_login(&self, _service: &str, _account: &str) -> Result<(), IdentityRenameError> {
        Ok(())
    }

    fn has_cache_entry(&self, _owner: &str) -> Result<bool, IdentityRenameError> {
        Ok(false)
    }
}

/// Backing store for a cached credential entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialCacheStore {
    File,
    Keychain,
}

impl CredentialCacheStore {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Keychain => "Keychain",
        }
    }
}

/// Raw cached credential payload plus optional recorded owner string (`"identity <id>"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedCredentialEntry {
    pub raw_json: String,
    pub owner: Option<String>,
}

/// Port for reading, writing, and deleting cached credentials during `--move`.
pub trait CredentialCacheRenamePort {
    /// Reads cached credential for `(store, owner)`, returning `Ok(None)` when absent.
    ///
    /// # Errors
    ///
    /// Returns an error string on failure.
    fn read(
        &self,
        store: CredentialCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredentialEntry>, String>;

    /// Writes `entry` into `store` under `owner`.
    ///
    /// # Errors
    ///
    /// Returns an error string on failure.
    fn write(
        &self,
        store: CredentialCacheStore,
        owner: &str,
        entry: &CachedCredentialEntry,
    ) -> Result<(), String>;

    /// Deletes any cached credential for `(store, owner)`.
    ///
    /// # Errors
    ///
    /// Returns an error string on failure.
    fn delete(&self, store: CredentialCacheStore, owner: &str) -> Result<(), String>;
}

/// No-op credential cache implementation for environments with no cache entries.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopCredentialCachePort;

impl CredentialCacheRenamePort for NoopCredentialCachePort {
    fn read(
        &self,
        _store: CredentialCacheStore,
        _owner: &str,
    ) -> Result<Option<CachedCredentialEntry>, String> {
        Ok(None)
    }

    fn write(
        &self,
        _store: CredentialCacheStore,
        _owner: &str,
        _entry: &CachedCredentialEntry,
    ) -> Result<(), String> {
        Ok(())
    }

    fn delete(&self, _store: CredentialCacheStore, _owner: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Live session or in-progress launch blocking `--move`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProcess {
    pub pid: u32,
    pub program: String,
}

/// Probe reporting active Claude Code sessions or starting launches for an identity.
pub trait SessionProbePort {
    /// The processes running against `directory`.
    ///
    /// # Errors
    ///
    /// Gives why it cannot tell, which refuses the move: "none found" would then be a guess.
    fn sessions_on(&self, directory: &str) -> Result<Vec<SessionProcess>, String>;
    /// The launches of `identity` that are running.
    ///
    /// # Errors
    ///
    /// Gives why it cannot tell, which refuses the move.
    fn live_launches_on(&self, identity: &str) -> Result<Vec<SessionProcess>, String>;
}

/// No-op session probe returning no running sessions or launches.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSessionProbe;

impl SessionProbePort for NoopSessionProbe {
    fn sessions_on(&self, _directory: &str) -> Result<Vec<SessionProcess>, String> {
        Ok(Vec::new())
    }

    fn live_launches_on(&self, _identity: &str) -> Result<Vec<SessionProcess>, String> {
        Ok(Vec::new())
    }
}

/// Read-only usage log queries needed by `--move` target collision checks and notes.
pub trait UsageLogPort {
    fn logged_identity_ids(&self) -> Result<BTreeSet<String>, ConfigStoreError>;
    fn has_recent_anthropic_usage(
        &self,
        identity_id: &str,
        since_ms: u64,
    ) -> Result<bool, ConfigStoreError>;
}

/// No-op usage log query port reporting empty history.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopUsageLogPort;

impl UsageLogPort for NoopUsageLogPort {
    fn logged_identity_ids(&self) -> Result<BTreeSet<String>, ConfigStoreError> {
        Ok(BTreeSet::new())
    }

    fn has_recent_anthropic_usage(&self, _: &str, _: u64) -> Result<bool, ConfigStoreError> {
        Ok(false)
    }
}

/// Pollable interruption source checked ahead of each transactional rename step.
pub trait InterruptPort {
    /// Returns `Some((signal_name, signal_number))` when interrupted (e.g. `("SIGINT", 2)`).
    fn poll_interrupted(&self) -> Option<(&'static str, i32)>;
}

/// No-op interrupt source that never reports an interrupt signal.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopInterruptPort;

impl InterruptPort for NoopInterruptPort {
    fn poll_interrupted(&self) -> Option<(&'static str, i32)> {
        None
    }
}

/// Complete injected runtime ports needed by identity rename / move / journal discard.
pub struct IdentityRenamePorts<'a> {
    pub fs: &'a dyn ConfigFs,
    pub lock: &'a dyn LockPorts,
    pub lock_options: LockOptions,
    pub keychain: &'a dyn KeychainRenamePort,
    pub credential_cache: &'a dyn CredentialCacheRenamePort,
    pub cache_platform_default: CredentialCacheStore,
    pub is_macos: bool,
    pub home: &'a str,
    pub realpath: &'a dyn Fn(&str) -> String,
    pub sessions: &'a dyn SessionProbePort,
    pub usage_log: &'a dyn UsageLogPort,
    pub interrupt: &'a dyn InterruptPort,
    pub is_time_zone: TimeZoneCheck<'a>,
    pub parse_url: UrlParser<'a>,
    pub token_seed: &'a str,
}

/// Computes `Claude Code-credentials-<8 hex chars of sha256(config_dir)>`.
#[must_use]
pub fn claude_code_keychain_service(config_dir: &str) -> String {
    let digest = hex(&sha256(config_dir.as_bytes()));
    format!(
        "{KEYCHAIN_SERVICE_PREFIX}-{}",
        &digest[..KEYCHAIN_SERVICE_HASH_DIGITS]
    )
}

/// Formats `security delete-generic-password` shell command for diagnostics.
#[must_use]
pub fn keychain_delete_command(service: &str, account: Option<&str>) -> String {
    match account {
        Some(acct) => format!(
            "security delete-generic-password -s {} -a {}",
            shell_quoted(service),
            shell_quoted(acct)
        ),
        None => format!(
            "security delete-generic-password -s {}",
            shell_quoted(service)
        ),
    }
}

/// Updates `.identity` inside `.agent-shim-farm.json` or `.claude-use-farm.json`.
#[must_use]
pub fn manifest_with_identity(raw: &str, identity: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let checked = farm_manifest_result(&parsed).ok()?;
    let current = checked.get("identity").and_then(Value::as_str)?;
    if current == identity {
        return None;
    }
    let mut next = checked.as_object()?.clone();
    next.insert("identity".to_owned(), Value::String(identity.to_owned()));
    let next_val = Value::Object(next);
    let validated = farm_manifest_result(&next_val).ok()?;
    Some(format_json_pretty(&validated))
}

/// Whether `first` and `second` resolve to the same directory under `identities_dir`.
#[must_use]
pub fn same_identity_name(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    first: &str,
    second: &str,
) -> bool {
    if !is_stored_name(first) || !is_stored_name(second) {
        return false;
    }
    fs.same_directory(
        &identity_directory(paths, first),
        &identity_directory(paths, second),
    )
}

/// Refuses `identity add <name>` when any unfinished `--move` journal or interrupted
/// name-only rename holds `name`.
///
/// # Errors
///
/// Returns [`IdentityRenameError`] blocking addition of `name`.
pub fn guard_identity_add_name(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<(), IdentityRenameError> {
    let action = format!("add identity \"{name}\"");
    require_name_free_of_unfinished_rename(
        fs,
        &paths.identity_renames_dir,
        name,
        &action,
        &|a, b| same_identity_name(fs, paths, a, b),
        &|candidate| identity_id_exists(fs, paths, candidate).unwrap_or(false),
    )?;
    require_no_interrupted_name_rename(fs, paths, name, &action, None)
}

/// Refuses `action` when an unfinished `--move` journal holds `name`, as its old or new name or another spelling of either that reaches the same directory. `action` completes "Cannot ...".
///
/// # Errors
///
/// Returns [`IdentityRenameError`] naming the unfinished rename.
pub fn guard_identity_unfinished(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    action: &str,
) -> Result<(), IdentityRenameError> {
    require_name_free_of_unfinished_rename(
        fs,
        &paths.identity_renames_dir,
        name,
        action,
        &|a, b| same_identity_name(fs, paths, a, b),
        &|candidate| identity_id_exists(fs, paths, candidate).unwrap_or(false),
    )
}

/// Refuses `identity remove <name>` when any unfinished `--move` journal or interrupted
/// name-only rename holds `name`.
///
/// # Errors
///
/// Returns [`IdentityRenameError`] blocking removal of `name`.
pub fn guard_identity_remove_name(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<(), IdentityRenameError> {
    guard_identity_unfinished(fs, paths, name, &format!("remove identity \"{name}\""))?;
    require_no_interrupted_name_rename(
        fs,
        paths,
        name,
        &format!("remove identity \"{name}\""),
        None,
    )
}

/// Resolves the target identity of `from` (`by_id` or by display name).
///
/// # Errors
///
/// Returns [`IdentityRenameError::NotFound`], [`IdentityRenameError::UnknownIdentityId`],
/// [`IdentityRenameError::NamelessIdentity`], [`IdentityRenameError::DisplacedIdentity`], or
/// [`IdentityRenameError::DuplicateIdentityName`].
pub fn renamed_identity(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    from: &str,
    options: RenameOptions,
) -> Result<ResolvedRenameTarget, IdentityRenameError> {
    let records = identity_records(fs, paths)?;
    let record = if options.by_id {
        records.iter().find(|candidate| candidate.id == from)
    } else {
        // The name is looked up once for each record there is, and only then: with no record, nothing looks it up and no id can be found for it.
        let mut found = None;
        for candidate in &records {
            if candidate.id == require_identity_id(fs, paths, from)? {
                found = Some(candidate);
                break;
            }
        }
        found
    };
    // Only an id can miss here: a name that reaches no record is refused by `require_identity_id`.
    let Some(record) = record else {
        return Err(IdentityRenameError::UnknownIdentityId {
            id: from.to_owned(),
            message: format!(
                "No identity is stored under identities/{from}. `agent-shim identity list` shows each identity's id."
            ),
        });
    };
    let Some(name) = record.name.clone() else {
        return Err(IdentityRenameError::NamelessIdentity {
            id: record.id.clone(),
            problem: String::new(),
            message: format!(
                "The identity stored under identities/{} has an identity.json whose name cannot be read, so it has no name to rename. Repair the file first.",
                record.id
            ),
        });
    };
    // The name is written last into the identity's own identity.json; a record read from a superseded farm has none in place to write.
    if !identity_id_exists(fs, paths, &record.id)? {
        return Err(displaced_error(fs, paths, "renamed", &name, &record.id));
    }
    let shared = records
        .iter()
        .any(|other| other.id != record.id && other.name.as_deref() == Some(name.as_str()));
    Ok(ResolvedRenameTarget {
        id: record.id.clone(),
        name,
        shared,
    })
}

fn displaced_error(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    verb: &'static str,
    name: &str,
    id: &str,
) -> IdentityRenameError {
    IdentityRenameError::DisplacedIdentity {
        action: verb,
        name: name.to_owned(),
        id: id.to_owned(),
        message: displaced_identity_message(fs, paths, verb, name, id),
    }
}

// ---------------------------------------------------------------------------
// Internal transactional step machinery
// ---------------------------------------------------------------------------

type StepFn<'a> = Box<dyn FnMut() -> Result<(), IdentityRenameError> + 'a>;

struct Step<'a> {
    description: String,
    apply: StepFn<'a>,
    undo: StepFn<'a>,
}

struct Finisher<'a> {
    description: String,
    finish: Box<dyn FnOnce() -> Option<String> + 'a>,
}

struct RenamePlan<'a> {
    steps: Vec<Step<'a>>,
    finishers: Vec<Finisher<'a>>,
    notes: Vec<String>,
}

/// `count` and `noun`, pluralised.
fn counted(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

fn rel_path(paths: &LayoutPaths, target: &Path) -> String {
    let root = normalise(&paths.root);
    let target_str = normalise(&target.to_string_lossy());
    if root == "/" {
        return target_str.trim_start_matches('/').to_owned();
    }
    if let Some(rest) = target_str.strip_prefix(&format!("{root}/")) {
        rest.to_owned()
    } else {
        target_str
    }
}

/// How a rewritten file is written back, as agent-shim 18 writes each kind of file.
#[derive(Clone, Copy)]
enum Writer {
    /// A temporary sibling renamed over the file, with the permissions a new file is given.
    Atomic,
    /// Owner-only, through a temporary sibling.
    Private,
    /// In place.
    Plain,
}

fn write_file(
    ports: &IdentityRenamePorts<'_>,
    path: &Path,
    contents: &str,
    writer: Writer,
) -> Result<(), IdentityRenameError> {
    let fs = ports.fs;
    match writer {
        Writer::Atomic => {
            write_text_file_atomic(fs, path, contents, ports.lock.pid(), ports.token_seed)
                .map_err(IdentityRenameError::from)
        }
        Writer::Private => fs.write_file_private(path, contents, false).map_err(|err| {
            IdentityRenameError::StepFailed(format!("Failed to write {}: {err}", path.display()))
        }),
        Writer::Plain => fs.write_utf8(path, contents).map_err(|err| {
            IdentityRenameError::StepFailed(format!("Failed to write {}: {err}", path.display()))
        }),
    }
}

/// Whether the directory a rewritten file sits in is still there: a file that moved with its directory has no place to be put back, and writing here would make a stray directory under the old name.
fn parent_exists(fs: &dyn ConfigFs, file: &Path) -> bool {
    file.parent()
        .is_some_and(|parent| fs.lstat_kind(parent).ok().flatten().is_some())
}

fn json_rewrite_step<'a, V, F>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    file: PathBuf,
    validate: V,
    transform: F,
) -> Result<Option<Step<'a>>, IdentityRenameError>
where
    V: FnOnce(&Value) -> Result<Value, String>,
    F: Fn(&Value) -> Result<Option<(Value, Vec<String>)>, IdentityRenameError> + 'a,
{
    let Some(raw_text) = ports
        .fs
        .read_utf8(&file)
        .map_err(|err| IdentityRenameError::StepFailed(format!("{}: {err}", file.display())))?
    else {
        return Ok(None);
    };
    let raw_val: Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(_) => {
            return Err(IdentityRenameError::Store(ConfigStoreError::NotJson {
                file,
            }));
        }
    };
    let Some((next_val, changes)) = transform(&raw_val)? else {
        return Ok(None);
    };
    let checked = validate(&next_val).map_err(IdentityRenameError::StepFailed)?;
    // A file keeps the order it was written in, whatever order the reader lists a type's fields in.
    let next_text = format_json_pretty(&in_order_of(&next_val, checked));
    let desc = format!("rewrite {}: {}", rel_path(paths, &file), changes.join(", "));
    let saved_original: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let fs = ports.fs;

    let orig_apply = Rc::clone(&saved_original);
    let file_apply = file.clone();
    let apply_fn: StepFn<'a> = Box::new(move || {
        let current = fs.read_utf8(&file_apply).map_err(|err| {
            IdentityRenameError::StepFailed(format!("{}: {err}", file_apply.display()))
        })?;
        *orig_apply.borrow_mut() = current;
        write_file(ports, &file_apply, &next_text, Writer::Atomic)
    });

    let orig_undo = saved_original;
    let file_undo = file;
    let undo_fn: StepFn<'a> = Box::new(move || {
        if let Some(orig) = orig_undo.borrow().as_ref()
            && parent_exists(fs, &file_undo)
        {
            write_file(ports, &file_undo, orig, Writer::Atomic)?;
        }
        Ok(())
    });

    Ok(Some(Step {
        description: desc,
        apply: apply_fn,
        undo: undo_fn,
    }))
}

/// A step that rewrites one text file through `transform`, which gives the new text and a summary for the description, or nothing when the file holds nothing to change.
fn text_rewrite_step<'a, F>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    file: PathBuf,
    writer: Writer,
    transform: F,
) -> Result<Option<Step<'a>>, IdentityRenameError>
where
    F: Fn(&str) -> Option<(String, Option<String>)> + 'a,
{
    let Some(raw_text) = ports
        .fs
        .read_utf8(&file)
        .map_err(|err| IdentityRenameError::StepFailed(format!("{}: {err}", file.display())))?
    else {
        return Ok(None);
    };
    let Some((_, summary)) = transform(&raw_text) else {
        return Ok(None);
    };
    let desc = match summary {
        Some(summary) => format!("rewrite {}: {summary}", rel_path(paths, &file)),
        None => format!("rewrite {}", rel_path(paths, &file)),
    };
    let saved_original: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let fs = ports.fs;

    let orig_apply = Rc::clone(&saved_original);
    let file_apply = file.clone();
    let apply_fn: StepFn<'a> = Box::new(move || {
        let current = fs.read_utf8(&file_apply).map_err(|err| {
            IdentityRenameError::StepFailed(format!("{}: {err}", file_apply.display()))
        })?;
        // The rewrite runs again on what is on disk by now.
        let latest = current.as_deref().and_then(&transform);
        *orig_apply.borrow_mut() = current;
        if let Some((text, _)) = latest {
            write_file(ports, &file_apply, &text, writer)?;
        }
        Ok(())
    });

    let orig_undo = saved_original;
    let file_undo = file;
    let undo_fn: StepFn<'a> = Box::new(move || {
        if let Some(orig) = orig_undo.borrow().as_ref()
            && parent_exists(fs, &file_undo)
        {
            write_file(ports, &file_undo, orig, writer)?;
        }
        Ok(())
    });

    Ok(Some(Step {
        description: desc,
        apply: apply_fn,
        undo: undo_fn,
    }))
}

fn move_step<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    source: PathBuf,
    target: PathBuf,
) -> Step<'a> {
    let desc = format!(
        "move {} to {}",
        rel_path(paths, &source),
        rel_path(paths, &target)
    );
    let fs = ports.fs;
    let src_apply = source.clone();
    let dst_apply = target.clone();
    let apply_fn: StepFn<'a> = Box::new(move || {
        fs.rename(&src_apply, &dst_apply).map_err(|err| {
            IdentityRenameError::StepFailed(format!(
                "Failed to move {} to {}: {err}",
                src_apply.display(),
                dst_apply.display()
            ))
        })
    });

    let src_undo = source;
    let dst_undo = target;
    let undo_fn: StepFn<'a> = Box::new(move || {
        let dst_exists = fs
            .lstat_kind(&dst_undo)
            .map_err(|e| IdentityRenameError::StepFailed(e.to_string()))?
            .is_some();
        let src_exists = fs
            .lstat_kind(&src_undo)
            .map_err(|e| IdentityRenameError::StepFailed(e.to_string()))?
            .is_some();
        if dst_exists && !src_exists {
            fs.rename(&dst_undo, &src_undo).map_err(|err| {
                IdentityRenameError::StepFailed(format!(
                    "Failed to move {} back to {}: {err}",
                    dst_undo.display(),
                    src_undo.display()
                ))
            })?;
        }
        Ok(())
    });

    Step {
        description: desc,
        apply: apply_fn,
        undo: undo_fn,
    }
}

fn validation_err_string(issues: &[crate::config_parse::Issue]) -> String {
    issues
        .iter()
        .map(|i| {
            let p = if i.path.is_empty() {
                "(root)".to_owned()
            } else {
                i.path.join(".")
            };
            format!("{p}: {}", i.message)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn config_reference_steps<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
) -> Result<Vec<Step<'a>>, IdentityRenameError> {
    let mut steps = Vec::new();
    let is_tz = ports.is_time_zone;

    if let Some(outcome) = read_global_config(ports.fs, paths, is_tz)? {
        let global_path = PathBuf::from(&paths.global_config_file);
        let mut next_global = outcome.value.as_object().cloned().unwrap_or_default();
        let mut changes = Vec::new();

        if let Some(pools_map) = outcome.value.get("pools").and_then(Value::as_object) {
            let pairs: Vec<(String, Value)> = pools_map
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if let Some((next_pools_vec, changed_pools)) =
                rename_identity_in_pools(&pairs, from, to)
            {
                let next_pools: Map<String, Value> = next_pools_vec.into_iter().collect();
                next_global.insert("pools".to_owned(), Value::Object(next_pools));
                changes.extend(changed_pools.into_iter().map(|p| format!("pool {p}")));
            }
        }
        if let Some(jobs_map) = outcome.value.get("jobs").and_then(Value::as_object)
            && let Some((next_jobs, changed_jobs)) = rename_identity_in_jobs(jobs_map, from, to)
        {
            next_global.insert("jobs".to_owned(), Value::Object(next_jobs));
            changes.extend(changed_jobs.into_iter().map(|j| format!("job {j}")));
        }
        if let Some(models_val) = outcome.value.get("models")
            && let Some(next_models) = rename_account_model_refs(models_val, from, to)
        {
            next_global.insert("models".to_owned(), next_models);
            changes.push("models".to_owned());
        }

        if !changes.is_empty() {
            let target_doc = Value::Object(next_global);
            let validated = parse_global_config(&target_doc, is_tz).map_err(|issues| {
                IdentityRenameError::StepFailed(validation_err_string(&issues))
            })?;
            let next_text = format_json_pretty(&validated);
            let desc = format!(
                "rewrite {}: {}",
                rel_path(paths, &global_path),
                changes.join(", ")
            );
            let saved_original: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
            let fs = ports.fs;
            let orig_a = Rc::clone(&saved_original);
            let path_a = global_path.clone();
            let from_c = from.to_owned();
            let to_c = to.to_owned();
            let apply_fn: StepFn<'a> = Box::new(move || {
                *orig_a.borrow_mut() = fs.read_utf8(&path_a).map_err(|e| {
                    IdentityRenameError::StepFailed(format!("{}: {e}", path_a.display()))
                })?;
                if let Some(cur) = read_global_config(fs, paths, is_tz)? {
                    let mut fields = Vec::new();
                    let next_pools_val = cur
                        .value
                        .get("pools")
                        .and_then(Value::as_object)
                        .and_then(|m| {
                            let pairs: Vec<(String, Value)> =
                                m.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                            rename_identity_in_pools(&pairs, &from_c, &to_c)
                        })
                        .map(|(vec_m, _)| Value::Object(vec_m.into_iter().collect()));
                    let next_jobs_val = cur
                        .value
                        .get("jobs")
                        .and_then(Value::as_object)
                        .and_then(|m| rename_identity_in_jobs(m, &from_c, &to_c))
                        .map(|(m, _)| Value::Object(m));
                    let next_models_val = cur
                        .value
                        .get("models")
                        .and_then(|m| rename_account_model_refs(m, &from_c, &to_c));
                    let _ = next_text;
                    if let Some(ref v) = next_pools_val {
                        fields.push(("pools", Some(v)));
                    }
                    if let Some(ref v) = next_jobs_val {
                        fields.push(("jobs", Some(v)));
                    }
                    if let Some(ref v) = next_models_val {
                        fields.push(("models", Some(v)));
                    }
                    if !fields.is_empty() {
                        patch_global_config(
                            fs,
                            paths,
                            &fields,
                            is_tz,
                            ports.lock.pid(),
                            ports.token_seed,
                        )?;
                    }
                }
                Ok(())
            });
            let orig_u = saved_original;
            let path_u = global_path;
            let undo_fn: StepFn<'a> = Box::new(move || {
                if let Some(orig) = orig_u.borrow().as_ref()
                    && parent_exists(fs, &path_u)
                {
                    write_file(ports, &path_u, orig, Writer::Atomic)?;
                }
                Ok(())
            });
            steps.push(Step {
                description: desc,
                apply: apply_fn,
                undo: undo_fn,
            });
        }
    }

    let overrides_path = PathBuf::from(&paths.route_overrides_file);
    let from_ov = from.to_owned();
    let to_ov = to.to_owned();
    if let Some(step) = json_rewrite_step(
        paths,
        ports,
        overrides_path,
        |v| crate::runtime_shapes::route_overrides_result(v).map_err(|i| validation_err_string(&i)),
        move |raw| Ok(route_overrides_renamed(raw, "identity", &from_ov, &to_ov)),
    )? {
        steps.push(step);
    }

    for profile_name in list_profile_names(ports.fs, paths)? {
        if let Some(profile) = read_profile(ports.fs, paths, &profile_name)?
            && let Some(models_val) = profile.get("models")
            && let Some(next_models) = rename_account_model_refs(models_val, from, to)
        {
            let p_path = profile_json_path(paths, &profile_name)?;
            let next_profile = {
                let mut obj = profile.as_object().cloned().unwrap_or_default();
                obj.insert("models".to_owned(), next_models);
                Value::Object(obj)
            };
            let next_text = format_json_pretty(&next_profile);
            let desc = format!("rewrite {}: models", rel_path(paths, &p_path));
            let saved_original: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
            let fs = ports.fs;
            let orig_a = Rc::clone(&saved_original);
            let p_a = p_path.clone();
            let apply_fn: StepFn<'a> = Box::new(move || {
                *orig_a.borrow_mut() = fs.read_utf8(&p_a).map_err(|e| {
                    IdentityRenameError::StepFailed(format!("{}: {e}", p_a.display()))
                })?;
                write_file(ports, &p_a, &next_text, Writer::Atomic)
            });
            let orig_u = saved_original;
            let p_u = p_path;
            let undo_fn: StepFn<'a> = Box::new(move || {
                if let Some(orig) = orig_u.borrow().as_ref()
                    && parent_exists(fs, &p_u)
                {
                    write_file(ports, &p_u, orig, Writer::Atomic)?;
                }
                Ok(())
            });
            steps.push(Step {
                description: desc,
                apply: apply_fn,
                undo: undo_fn,
            });
        }
    }

    Ok(steps)
}

fn selection_reference_steps<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
) -> Result<Vec<Step<'a>>, IdentityRenameError> {
    let mut steps = Vec::new();
    let rules_path = PathBuf::from(&paths.directory_rules_file);
    let from_r = from.to_owned();
    let to_r = to.to_owned();
    if let Some(step) = json_rewrite_step(
        paths,
        ports,
        rules_path,
        |v| parse_directory_rules(v).map_err(|i| validation_err_string(&i)),
        move |raw| {
            Ok(
                rename_identity_in_rules(raw, &from_r, &to_r).map(|(doc, changed)| {
                    (
                        doc,
                        changed
                            .into_iter()
                            .map(|rule_path| format!("rule {rule_path}"))
                            .collect(),
                    )
                }),
            )
        },
    )? {
        steps.push(step);
    }

    let active_path = PathBuf::from(&paths.active_identity_file);
    let from_a = from.to_owned();
    let to_a = to.to_owned();
    if read_active_identity(ports.fs, paths)?.as_deref() == Some(from)
        && let Some(step) =
            text_rewrite_step(paths, ports, active_path, Writer::Atomic, move |raw| {
                (raw.trim() == from_a).then(|| (format!("{to_a}\n"), None))
            })?
    {
        steps.push(step);
    }

    Ok(steps)
}

fn usage_reference_steps<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
) -> Result<Vec<Step<'a>>, IdentityRenameError> {
    let picks_path = PathBuf::from(&paths.usage_picks_file);
    let from_p = from.to_owned();
    let to_p = to.to_owned();
    let step = text_rewrite_step(paths, ports, picks_path, Writer::Private, move |raw| {
        picks_with_identity_renamed(raw, &from_p, &to_p)
            .map(|(text, renamed)| (text, Some(counted(renamed, "pick"))))
    })?;
    Ok(step.into_iter().collect())
}

fn anchor_stamp_step<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
) -> Result<Option<Step<'a>>, IdentityRenameError> {
    let anchors_path = PathBuf::from(&paths.usage_anchors_file);
    let from_a = from.to_owned();
    let to_a = to.to_owned();
    text_rewrite_step(paths, ports, anchors_path, Writer::Private, move |raw| {
        stamps_with_key_renamed(raw, &from_a, &to_a).map(|text| (text, Some(counted(1, "stamp"))))
    })
}

fn snapshot_step<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
) -> Result<Option<Step<'a>>, IdentityRenameError> {
    let source = Path::new(&paths.usage_snapshots_dir).join(format!("{from}.json"));
    let target = Path::new(&paths.usage_snapshots_dir).join(format!("{to}.json"));
    let Some(raw) = ports
        .fs
        .read_utf8(&source)
        .map_err(|err| IdentityRenameError::StepFailed(format!("{}: {err}", source.display())))?
    else {
        return Ok(None);
    };
    // Parsed here, not only when applied: a snapshot the step cannot read would pass a dry run and fail a real one after the Keychain copy.
    let unreadable = |inner: &str| {
        let rel = rel_path(paths, &source);
        let detail = format!(
            "{} is not a usage snapshot this agent-shim can read (schema version {USAGE_SCHEMA_VERSION}): {inner}",
            source.display()
        );
        IdentityRenameError::SnapshotUnreadable {
            file: rel.clone(),
            detail: detail.clone(),
            message: format!(
                "Cannot rename: {rel} is not a usage snapshot this agent-shim can read ({detail}). Fix it or remove it, then run the command again; nothing was changed."
            ),
        }
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| unreadable("not valid JSON"))?;
    let validated = usage_snapshot_result(&parsed).map_err(|issues| {
        unreadable(
            &issues
                .iter()
                .map(|issue| format!("{}: {}", issue.path.join("."), issue.message))
                .collect::<Vec<_>>()
                .join("; "),
        )
    })?;

    let mut next_obj = validated.as_object().cloned().unwrap_or_default();
    next_obj.insert("identity".to_owned(), Value::String(to.to_owned()));
    let next_val = usage_snapshot_result(&Value::Object(next_obj))
        .map_err(|issues| IdentityRenameError::StepFailed(validation_err_string(&issues)))?;
    let next_text = format_json_pretty(&next_val);

    let desc = format!(
        "move {} to {}",
        rel_path(paths, &source),
        rel_path(paths, &target)
    );
    let saved_orig_source: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let saved_orig_target: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let fs = ports.fs;

    let src_a = source.clone();
    let dst_a = target.clone();
    let s_cell_a = Rc::clone(&saved_orig_source);
    let t_cell_a = Rc::clone(&saved_orig_target);
    let apply_fn: StepFn<'a> = Box::new(move || {
        *s_cell_a.borrow_mut() = fs
            .read_utf8(&src_a)
            .map_err(|e| IdentityRenameError::StepFailed(e.to_string()))?;
        *t_cell_a.borrow_mut() = fs
            .read_utf8(&dst_a)
            .map_err(|e| IdentityRenameError::StepFailed(e.to_string()))?;
        if s_cell_a.borrow().is_some() {
            write_file(ports, &dst_a, &next_text, Writer::Private)?;
            let _ = fs.remove_dir_all(&src_a);
        }
        Ok(())
    });

    let src_u = source;
    let dst_u = target;
    let s_cell_u = saved_orig_source;
    let t_cell_u = saved_orig_target;
    let undo_fn: StepFn<'a> = Box::new(move || {
        if let Some(orig_src) = s_cell_u.borrow().as_ref() {
            write_file(ports, &src_u, orig_src, Writer::Private)?;
            match t_cell_u.borrow().as_ref() {
                Some(orig_dst) => write_file(ports, &dst_u, orig_dst, Writer::Private)?,
                None => {
                    let _ = fs.remove_dir_all(&dst_u);
                }
            }
        }
        Ok(())
    });

    Ok(Some(Step {
        description: desc,
        apply: apply_fn,
        undo: undo_fn,
    }))
}

struct GatheredMoveData {
    login: Option<(KeychainLoginPlan, Option<Vec<u8>>)>,
    cached: Option<CachedCredentialEntry>,
    orphaned_file_entry: Option<CachedCredentialEntry>,
}

fn credential_cache_step<'a>(
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
    entries: Vec<(CredentialCacheStore, Option<CachedCredentialEntry>)>,
) -> Option<Step<'a>> {
    if entries.is_empty() {
        return None;
    }
    let desc =
        format!("move the cached credential of identity {from} to identity {to}, if one is stored");
    let from_owner = identity_cache_key(from);
    let to_owner = identity_cache_key(to);
    let cache = ports.credential_cache;
    type CacheBackup = (
        CredentialCacheStore,
        Option<CachedCredentialEntry>,
        Option<CachedCredentialEntry>,
    );
    let backups: Rc<RefCell<Vec<CacheBackup>>> = Rc::new(RefCell::new(Vec::new()));

    let backups_apply = Rc::clone(&backups);
    let from_apply = from_owner.clone();
    let to_apply = to_owner.clone();
    let apply_fn: StepFn<'a> = Box::new(move || {
        let mut guard = backups_apply.borrow_mut();
        guard.clear();
        for (store, prefetched) in &entries {
            let existing_from = match prefetched {
                Some(c) => Some(c.clone()),
                None => cache
                    .read(*store, &from_apply)
                    .map_err(IdentityRenameError::StepFailed)?,
            };
            let existing_to = cache
                .read(*store, &to_apply)
                .map_err(IdentityRenameError::StepFailed)?;
            let Some(entry) = existing_from else {
                continue;
            };
            // Never claim a cache file owned by another identity (same sanitized filename case fold).
            if entry
                .owner
                .as_deref()
                .is_some_and(|o| o != from_apply.as_str())
            {
                continue;
            }
            guard.push((*store, Some(entry.clone()), existing_to));
            let moved_entry = rewrite_cache_entry_owner(&entry, &from_apply, &to_apply);
            cache
                .write(*store, &to_apply, &moved_entry)
                .map_err(IdentityRenameError::StepFailed)?;
            cache
                .delete(*store, &from_apply)
                .map_err(IdentityRenameError::StepFailed)?;
        }
        Ok(())
    });

    let backups_undo = backups;
    let from_undo = from_owner;
    let to_undo = to_owner;
    let undo_fn: StepFn<'a> = Box::new(move || {
        for (store, orig_from, orig_to) in backups_undo.borrow().iter().rev() {
            if let Some(entry) = orig_from {
                cache
                    .write(*store, &from_undo, entry)
                    .map_err(IdentityRenameError::StepFailed)?;
            }
            match orig_to {
                Some(entry) => cache
                    .write(*store, &to_undo, entry)
                    .map_err(IdentityRenameError::StepFailed)?,
                None => cache
                    .delete(*store, &to_undo)
                    .map_err(IdentityRenameError::StepFailed)?,
            }
        }
        Ok(())
    });

    Some(Step {
        description: desc,
        apply: apply_fn,
        undo: undo_fn,
    })
}

fn rewrite_cache_entry_owner(
    entry: &CachedCredentialEntry,
    from_owner: &str,
    to_owner: &str,
) -> CachedCredentialEntry {
    if entry.owner.as_deref() != Some(from_owner) {
        return entry.clone();
    }
    let next_raw = serde_json::from_str::<Value>(&entry.raw_json)
        .ok()
        .and_then(|mut val| {
            val.as_object_mut()?
                .insert("owner".to_owned(), Value::String(to_owner.to_owned()));
            Some(format_json_pretty(&val))
        })
        .unwrap_or_else(|| entry.raw_json.clone());
    CachedCredentialEntry {
        raw_json: next_raw,
        owner: Some(to_owner.to_owned()),
    }
}

fn keychain_plan<'a>(
    ports: &'a IdentityRenamePorts<'a>,
    login: Option<(KeychainLoginPlan, Option<Vec<u8>>)>,
    to_dir: String,
    from: String,
) -> Option<(Option<Step<'a>>, Finisher<'a>)> {
    let (plan, bytes) = login?;
    let step = if plan.already_copied {
        None
    } else {
        let kc = ports.keychain;
        let plan_a = plan.clone();
        let plan_u = plan.clone();
        let desc = format!(
            "copy the Keychain login \"{}\" to \"{}\"",
            plan.from_service, plan.to_service
        );
        Some(Step {
            description: desc,
            apply: Box::new(move || {
                let Some(secret) = bytes.as_deref() else {
                    return Err(IdentityRenameError::Keychain {
                        lookup_only: false,
                        message:
                            "a plan made for a dry run reads no login, so it cannot be applied"
                                .to_owned(),
                    });
                };
                kc.write_login(&plan_a, secret)
            }),
            undo: Box::new(move || kc.delete_login(&plan_u.to_service, &plan_u.account)),
        })
    };

    let kc_fin = ports.keychain;
    let plan_fin = plan.clone();
    let finisher = Finisher {
        description: format!("delete the former Keychain login \"{}\"", plan.from_service),
        finish: Box::new(move || {
            let remove = keychain_delete_command(&plan_fin.from_service, Some(&plan_fin.account));
            if !kc_fin.has_item(&to_dir) {
                return Some(format!(
                    "The new Keychain login \"{}\" could not be found after the rename, so the former one \"{}\" was kept. Look at the new one before deleting the old with `{remove}`.",
                    plan_fin.to_service, plan_fin.from_service
                ));
            }
            if let Err(err) = kc_fin.delete_login(&plan_fin.from_service, &plan_fin.account) {
                return Some(format!(
                    "The former Keychain login \"{}\" could not be deleted ({err}). The renamed identity does not use it, but a new identity created under the name \"{from}\" would start signed in as that account, so `identity add {from}` refuses until it is deleted: delete it with `{remove}`.",
                    plan_fin.from_service
                ));
            }
            None
        }),
    };

    Some((step, finisher))
}

fn require_names(from: &str, to: &str) -> Result<(), IdentityRenameError> {
    if from == to {
        return Err(IdentityRenameError::Usage(format!(
            "\"{from}\" is already the identity's name."
        )));
    }
    if !is_stored_name(from) {
        return Err(IdentityRenameError::UnsafeName {
            kind: "identity",
            name: from.to_owned(),
            message: unsafe_name_message(from, "identity", &stored_name_rule()),
        });
    }
    Ok(require_new_identity_name(to)?)
}

fn require_no_sessions(
    paths: &LayoutPaths,
    id: &str,
    ports: &IdentityRenamePorts<'_>,
) -> Result<(), IdentityRenameError> {
    let dir = identity_directory(paths, id);
    let dir_str = dir.to_string_lossy().into_owned();
    let mut using = ports
        .sessions
        .sessions_on(&dir_str)
        .map_err(IdentityRenameError::StepFailed)?;
    let launches = ports.sessions.live_launches_on(id);
    using.extend(launches.map_err(IdentityRenameError::StepFailed)?);
    if !using.is_empty() {
        let formatted: Vec<String> = using
            .iter()
            .map(|s| format!("pid {} ({})", s.pid, s.program))
            .collect();
        let verb = if using.len() == 1 { "is" } else { "are" };
        let pronoun = if using.len() == 1 { "it" } else { "them" };
        let msg = format!(
            "Identity \"{id}\" is in use: {} {verb} using {dir_str}. End {pronoun}, then run the command again.",
            formatted.join(", ")
        );
        return Err(IdentityRenameError::IdentityInUse {
            identity: id.to_owned(),
            directory: dir_str,
            sessions: using.into_iter().map(|s| (s.pid, s.program)).collect(),
            message: msg,
        });
    }
    Ok(())
}

fn current_move_dir_id(fs: &dyn ConfigFs, paths: &LayoutPaths, from: &str, to: &str) -> String {
    if identity_id_exists(fs, paths, from).unwrap_or(false) {
        from.to_owned()
    } else {
        to.to_owned()
    }
}

fn unfinished_move(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
) -> Result<Option<RenameJournal>, IdentityRenameError> {
    let journals = read_rename_journals(ports.fs, &paths.identity_renames_dir)?;
    let found = unfinished_rename_for(&journals, from, to, &|a, b| {
        same_identity_name(ports.fs, paths, a, b)
    });
    match found {
        Some(UnfinishedRename::Blocked(journal)) => {
            let fin = finishability_of(&journal, &|name| {
                identity_id_exists(ports.fs, paths, name).unwrap_or(false)
            });
            let desc = describe_unfinished_rename(&journal, fin);
            Err(IdentityRenameError::UnfinishedRename {
                from: from.to_owned(),
                to: to.to_owned(),
                journal: Box::new(journal),
                message: format!("Cannot rename \"{from}\" to \"{to}\": there is {desc}"),
            })
        }
        Some(UnfinishedRename::Resume(journal)) => Ok(Some(journal)),
        None => Ok(None),
    }
}

fn require_movable(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
    resuming: bool,
) -> Result<(), IdentityRenameError> {
    if resuming {
        let under_from = identity_id_exists(ports.fs, paths, from)?;
        let under_to = identity_id_exists(ports.fs, paths, to)?;
        if under_from == under_to {
            let why = super::journal::describe_unfinishable(under_from);
            let cmd = discard_journal_command(from, to);
            return Err(IdentityRenameError::UnfinishableRename {
                from: from.to_owned(),
                to: to.to_owned(),
                both: under_from,
                message: format!(
                    "The unfinished rename of \"{from}\" to \"{to}\" cannot be finished: {why}. If nothing is left of it to keep, discard its record with `{cmd}`; that removes only the record of the rename and changes no identity."
                ),
            });
        }
        return Ok(());
    }

    let id = match identity_id_of(ports.fs, paths, from)? {
        Some(id) => id,
        None => return Err(identity_not_found(ports.fs, paths, from)?.into()),
    };
    if id != from {
        return Err(IdentityRenameError::DirectoryNotNamedAfterIdentity {
            name: from.to_owned(),
            id: id.clone(),
            message: format!(
                "Identity \"{from}\" is stored in identities/{id}, not identities/{from}, so --move has no directory of its name to move. Rename it without --move, which changes the name alone."
            ),
        });
    }
    if !identity_id_exists(ports.fs, paths, &id)? {
        return Err(displaced_error(ports.fs, paths, "moved", from, &id));
    }
    if from.eq_ignore_ascii_case(to) {
        return Err(IdentityRenameError::CaseOnlyMove {
            from: from.to_owned(),
            to: to.to_owned(),
            message: format!(
                "\"{from}\" and \"{to}\" differ only in case, which a filesystem that ignores case makes one directory, so --move cannot change the case. Rename without --move, which changes the name, case included, and leaves the directory: agent-shim identity rename {from} {to}"
            ),
        });
    }
    let from_dir = identity_directory(paths, from);
    let to_dir = identity_directory(paths, to);
    if ports.fs.same_directory(&from_dir, &to_dir) {
        return Err(IdentityRenameError::LinkToDirectory {
            from: from.to_owned(),
            to: to.to_owned(),
            message: format!(
                "\"{to}\" is a link to the directory of \"{from}\" (identities/{to}), so --move cannot move onto it; remove the link or choose another name."
            ),
        });
    }
    if identity_exists_check(ports.fs, paths, to)? {
        return Err(IdentityRenameError::AlreadyExists {
            name: to.to_owned(),
            message: format!("An identity named \"{to}\" already exists."),
        });
    }

    let logged_ids = ports.usage_log.logged_identity_ids()?;
    let unasked: RefCell<Option<IdentityRenameError>> = RefCell::new(None);
    let kc_cache_probe = |owner: &str| {
        ports
            .keychain
            .has_cache_entry(owner)
            .unwrap_or_else(|error| {
                unasked.borrow_mut().get_or_insert(error);
                false
            })
    };
    let lock_entry = format!(".{to}.lock");
    let taken = state_filed_under_id(
        ports.fs,
        paths,
        to,
        &logged_ids,
        ports
            .is_macos
            .then_some(&kc_cache_probe as &dyn Fn(&str) -> bool),
        Some((&lock_entry, from)),
    )?;
    if let Some(error) = unasked.into_inner() {
        return Err(error);
    }
    if let Some(taken) = taken {
        return Err(IdentityRenameError::RenameTargetTaken(format!(
            "\"{to}\" is already in use: {taken}."
        )));
    }
    Ok(())
}

fn identity_exists_check(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<bool, ConfigStoreError> {
    Ok(identity_id_of(fs, paths, name)?.is_some())
}

fn gather_move_data(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
    resuming: bool,
) -> Result<GatheredMoveData, IdentityRenameError> {
    let from_dir = identity_directory(paths, from);
    let to_dir = identity_directory(paths, to);
    let login = if ports.is_macos {
        match ports.keychain.plan_login(
            &from_dir.to_string_lossy(),
            &to_dir.to_string_lossy(),
            resuming,
        )? {
            Some(plan) => {
                let bytes = if plan.already_copied {
                    None
                } else {
                    Some(ports.keychain.read_login(&plan)?)
                };
                Some((plan, bytes))
            }
            None => None,
        }
    } else {
        None
    };

    let current_id = current_move_dir_id(ports.fs, paths, from, to);
    let identity = read_identity_by_id(ports.fs, paths, &current_id, ports.is_time_zone)?;
    let cache_cfg = identity.as_ref().and_then(|id| {
        id.get("credential")
            .and_then(|c| c.get("cache"))
            .and_then(Value::as_object)
    });
    let cache_store = cache_cfg.map(|cfg| match cfg.get("store").and_then(Value::as_str) {
        Some("file") => CredentialCacheStore::File,
        Some("keychain") => CredentialCacheStore::Keychain,
        _ => ports.cache_platform_default,
    });
    let from_owner = identity_cache_key(from);
    let cached = match cache_store {
        Some(store) => ports
            .credential_cache
            .read(store, &from_owner)
            .map_err(IdentityRenameError::StepFailed)?,
        None => None,
    };
    let orphaned_file_entry = if cache_store == Some(CredentialCacheStore::File) {
        None
    } else {
        ports
            .credential_cache
            .read(CredentialCacheStore::File, &from_owner)
            .map_err(IdentityRenameError::StepFailed)?
    };
    Ok(GatheredMoveData {
        login,
        cached,
        orphaned_file_entry,
    })
}

fn credential_holder_steps<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    from: &str,
    to: &str,
    moved: &MovedPaths,
) -> Result<Vec<Step<'a>>, IdentityRenameError> {
    require_no_unreachable_identities(
        ports.fs,
        paths,
        &format!("rename \"{from}\" to \"{to}\""),
        "a credential source in it that names what the rename moves could be neither updated nor warned about",
    )?;

    let refuse_if_named = |file: &Path, detail: &str| -> Result<(), IdentityRenameError> {
        let text = ports
            .fs
            .read_utf8(file)
            .map_err(|error| io_error_with_code(file, ports.fs, error))?;
        if let Some(text) = text
            && names_moved_path(&text, moved)
        {
            let rel = rel_path(paths, file);
            return Err(IdentityRenameError::UnreadableCredentialFile {
                file: rel.clone(),
                detail: detail.to_owned(),
                message: format!(
                    "Cannot rename: {rel} cannot be read ({detail}) and names a path or the Keychain login this rename moves, so it could not be updated. Fix or remove it, then run the command again; nothing was changed."
                ),
            });
        }
        Ok(())
    };

    let mut steps = Vec::new();
    let is_tz = ports.is_time_zone;

    for entry in list_identities(ports.fs, paths, is_tz)? {
        if entry.id == from || entry.id == to {
            continue;
        }
        let file = identity_json_path(paths, &entry.id)?;
        if entry.identity.is_none() {
            refuse_if_named(&file, entry.problem.as_deref().unwrap_or("unreadable"))?;
            continue;
        }
        let moved_c = moved.clone();
        if let Some(step) = json_rewrite_step(
            paths,
            ports,
            file,
            move |v| parse_identity(v, is_tz).map_err(|i| validation_err_string(&i)),
            move |stored| {
                let Some(cred) = stored.get("credential").and_then(Value::as_object) else {
                    return Ok(None);
                };
                let Some(sources) = cred.get("sources").and_then(Value::as_array) else {
                    return Ok(None);
                };
                let Some(next_sources) = repointed_sources(sources, &moved_c) else {
                    return Ok(None);
                };
                let mut next_cred = cred.clone();
                next_cred.insert("sources".to_owned(), Value::Array(next_sources));
                let mut next_doc = stored.as_object().cloned().unwrap_or_default();
                next_doc.insert("credential".to_owned(), Value::Object(next_cred));
                Ok(Some((
                    Value::Object(next_doc),
                    vec!["credential source".to_owned()],
                )))
            },
        )? {
            steps.push(step);
        }
    }

    let parse_url = ports.parse_url;
    let mut invalid_providers = Vec::new();
    let providers = list_providers(ports.fs, paths, parse_url, &mut |name, msg| {
        invalid_providers.push((name.to_owned(), msg.to_owned()));
    })?;
    for (name, msg) in invalid_providers {
        if let Ok(path) = provider_json_path(paths, &name) {
            let line = msg.lines().next().unwrap_or(&msg);
            refuse_if_named(&path, line)?;
        }
    }
    for entry in providers {
        if entry.provider.get("kind").and_then(Value::as_str) == Some("router") {
            continue;
        }
        let p_path = provider_json_path(paths, &entry.name)?;
        let moved_p = moved.clone();
        if let Some(step) = json_rewrite_step(
            paths,
            ports,
            p_path,
            move |v| parse_provider(v, parse_url).map_err(|i| validation_err_string(&i)),
            move |stored| {
                let Some(cred) = stored.get("credential").and_then(Value::as_object) else {
                    return Ok(None);
                };
                let Some(sources) = cred.get("sources").and_then(Value::as_array) else {
                    return Ok(None);
                };
                let Some(next_sources) = repointed_sources(sources, &moved_p) else {
                    return Ok(None);
                };
                let mut next_cred = cred.clone();
                next_cred.insert("sources".to_owned(), Value::Array(next_sources));
                let mut next_doc = stored.as_object().cloned().unwrap_or_default();
                next_doc.insert("credential".to_owned(), Value::Object(next_cred));
                Ok(Some((
                    Value::Object(next_doc),
                    vec!["credential source".to_owned()],
                )))
            },
        )? {
            steps.push(step);
        }
    }

    Ok(steps)
}

fn unrewritable_source_notes(
    paths: &LayoutPaths,
    ports: &IdentityRenamePorts<'_>,
    from: &str,
    to: &str,
    moved: &MovedPaths,
) -> Vec<String> {
    let mut notes = Vec::new();
    let note_for = |holder: &str, source: &Value, notes: &mut Vec<String>| {
        if let Some(cmd) = source.get("command").and_then(Value::as_array) {
            let joined: Vec<&str> = cmd.iter().filter_map(Value::as_str).collect();
            if names_moved_path(&joined.join("\n"), moved) {
                notes.push(format!(
                    "{holder} has a command credential source that names a path or the Keychain login this rename moves, which it cannot update. Change it by hand once the rename is done."
                ));
            }
        } else if let Some(op) = source.get("op").and_then(Value::as_str)
            && names_moved_path(op, moved)
        {
            notes.push(format!(
                "{holder} has an op credential source that names a path or the Keychain login this rename moves, which it cannot update. Change it by hand once the rename is done."
            ));
        }
    };

    if let Ok(identities) = list_identities(ports.fs, paths, ports.is_time_zone) {
        for entry in identities {
            if let Some(id_val) = entry.identity
                && let Some(sources) = id_val
                    .get("credential")
                    .and_then(|c| c.get("sources"))
                    .and_then(Value::as_array)
            {
                let label = if entry.id == from {
                    format!("Identity \"{to}\"")
                } else {
                    format!("Identity \"{}\"", entry.name)
                };
                for source in sources {
                    note_for(&label, source, &mut notes);
                }
            }
        }
    }
    if let Ok(providers) = list_providers(ports.fs, paths, ports.parse_url, &mut |_, _| {}) {
        for entry in providers {
            if let Some(sources) = entry
                .provider
                .get("credential")
                .and_then(|c| c.get("sources"))
                .and_then(Value::as_array)
            {
                let label = format!("Provider \"{}\"", entry.name);
                for source in sources {
                    note_for(&label, source, &mut notes);
                }
            }
        }
    }
    notes
}

fn plan_move<'a>(
    paths: &'a LayoutPaths,
    from: &str,
    to: &str,
    ports: &'a IdentityRenamePorts<'a>,
    gathered: Option<&GatheredMoveData>,
    resuming: bool,
) -> Result<RenamePlan<'a>, IdentityRenameError> {
    for held in [from, to].into_iter().collect::<BTreeSet<_>>() {
        require_no_interrupted_name_rename(
            ports.fs,
            paths,
            held,
            &format!("rename \"{from}\" to \"{to}\" with --move"),
            None,
        )?;
    }
    require_movable(paths, from, to, ports, resuming)?;
    require_no_sessions(paths, from, ports)?;
    if resuming {
        require_no_sessions(paths, to, ports)?;
    }

    let from_token = identity_token_path(paths, from);
    let to_token = identity_token_path(paths, to);
    let token_exists = ports.fs.lstat_kind(&from_token).ok().flatten().is_some();
    if token_exists && ports.fs.lstat_kind(&to_token).ok().flatten().is_some() {
        return Err(IdentityRenameError::RenameTargetTaken(format!(
            "A token file for \"{to}\" already exists at {}, so the one for \"{from}\" cannot move there.",
            to_token.display()
        )));
    }

    let current_id = current_move_dir_id(ports.fs, paths, from, to);
    let identity_dir = identity_directory(paths, &current_id);
    let Some(identity) = read_identity_by_id(ports.fs, paths, &current_id, ports.is_time_zone)?
    else {
        return Err(identity_not_found(ports.fs, paths, from)?.into());
    };

    let from_dir = identity_directory(paths, from);
    let to_dir = identity_directory(paths, to);
    let moved = MovedPaths {
        tokens: places_through_real_parent(
            &MovedPlace {
                from: from_token.to_string_lossy().into_owned(),
                to: to_token.to_string_lossy().into_owned(),
            },
            ports.realpath,
        ),
        directories: places_through_real_parent(
            &MovedPlace {
                from: from_dir.to_string_lossy().into_owned(),
                to: to_dir.to_string_lossy().into_owned(),
            },
            ports.realpath,
        ),
        from_service: claude_code_keychain_service(&from_dir.to_string_lossy()),
        to_service: claude_code_keychain_service(&to_dir.to_string_lossy()),
        home: ports.home.to_owned(),
    };

    let dry_or_live_login: Option<(KeychainLoginPlan, Option<Vec<u8>>)> = match gathered {
        None => {
            if ports.is_macos {
                ports
                    .keychain
                    .plan_login(
                        &from_dir.to_string_lossy(),
                        &to_dir.to_string_lossy(),
                        resuming,
                    )?
                    .map(|p| (p, None))
            } else {
                None
            }
        }
        Some(g) => g.login.clone(),
    };
    let kc_planned = keychain_plan(
        ports,
        dry_or_live_login,
        to_dir.to_string_lossy().into_owned(),
        from.to_owned(),
    );

    let mut steps: Vec<Step<'a>> = Vec::new();
    let mut finishers: Vec<Finisher<'a>> = Vec::new();
    if let Some((kc_step, kc_fin)) = kc_planned {
        if let Some(s) = kc_step {
            steps.push(s);
        }
        finishers.push(kc_fin);
    }

    let is_tz = ports.is_time_zone;
    let to_id_owned = to.to_owned();
    let moved_self = moved.clone();
    if let Some(s) = json_rewrite_step(
        paths,
        ports,
        identity_dir.join("identity.json"),
        move |v| parse_identity(v, is_tz).map_err(|i| validation_err_string(&i)),
        move |stored| {
            let cur_name = stored.get("name").and_then(Value::as_str);
            let sources_upd = stored
                .get("credential")
                .and_then(|c| c.get("sources"))
                .and_then(Value::as_array)
                .and_then(|s| repointed_sources(s, &moved_self));
            if cur_name == Some(to_id_owned.as_str()) && sources_upd.is_none() {
                return Ok(None);
            }
            let mut next_doc = stored.as_object().cloned().unwrap_or_default();
            next_doc.insert("name".to_owned(), Value::String(to_id_owned.clone()));
            let mut changes = vec!["name".to_owned()];
            if let Some(next_sources) = sources_upd
                && let Some(mut cred_obj) = next_doc
                    .get("credential")
                    .and_then(Value::as_object)
                    .cloned()
            {
                cred_obj.insert("sources".to_owned(), Value::Array(next_sources));
                next_doc.insert("credential".to_owned(), Value::Object(cred_obj));
                changes.push("credential source".to_owned());
            }
            Ok(Some((Value::Object(next_doc), changes)))
        },
    )? {
        steps.push(s);
    }

    for manifest_name in [FARM_MANIFEST_FILENAME, LEGACY_FARM_MANIFEST_FILENAME] {
        let to_m = to.to_owned();
        if let Some(s) = text_rewrite_step(
            paths,
            ports,
            identity_dir.join(manifest_name),
            Writer::Plain,
            move |raw| manifest_with_identity(raw, &to_m).map(|t| (t, Some("identity".to_owned()))),
        )? {
            steps.push(s);
        }
    }

    for entry in identity_farm_entries(ports.fs, paths, from)? {
        let src = Path::new(&paths.identities_dir).join(&entry);
        let dst = Path::new(&paths.identities_dir).join(renamed_farm_entry(&entry, from, to));
        steps.push(move_step(paths, ports, src, dst));
    }

    if token_exists {
        steps.push(move_step(paths, ports, from_token, to_token));
    }

    let cache_store = identity
        .get("credential")
        .and_then(|c| c.get("cache"))
        .and_then(Value::as_object)
        .map(|cfg| match cfg.get("store").and_then(Value::as_str) {
            Some("file") => CredentialCacheStore::File,
            Some("keychain") => CredentialCacheStore::Keychain,
            _ => ports.cache_platform_default,
        });
    let from_owner = identity_cache_key(from);
    let orphaned_file_entry = if cache_store == Some(CredentialCacheStore::File) {
        None
    } else if let Some(g) = gathered {
        g.orphaned_file_entry.clone()
    } else {
        ports
            .credential_cache
            .read(CredentialCacheStore::File, &from_owner)
            .map_err(IdentityRenameError::StepFailed)?
    };
    let mut cache_entries = Vec::new();
    if let Some(store) = cache_store {
        cache_entries.push((store, gathered.and_then(|g| g.cached.clone())));
    }
    if orphaned_file_entry.is_some() {
        cache_entries.push((CredentialCacheStore::File, orphaned_file_entry));
    }
    if let Some(c_step) = credential_cache_step(ports, from, to, cache_entries) {
        steps.push(c_step);
    }

    steps.extend(config_reference_steps(paths, ports, from, to)?);
    steps.extend(credential_holder_steps(paths, ports, from, to, &moved)?);
    steps.extend(selection_reference_steps(paths, ports, from, to)?);
    if let Some(snap) = snapshot_step(paths, ports, from, to)? {
        steps.push(snap);
    }
    steps.extend(usage_reference_steps(paths, ports, from, to)?);
    if let Some(anchor) = anchor_stamp_step(paths, ports, from, to)? {
        steps.push(anchor);
    }

    let mut notes = unrewritable_source_notes(paths, ports, from, to, &moved);
    let window_start = ports.lock.now_ms().saturating_sub(FIVE_HOUR_WINDOW_MS);
    if ports
        .usage_log
        .has_recent_anthropic_usage(from, window_start)?
    {
        notes.push(format!(
            "Usage already logged for \"{from}\" in the last five hours stays filed under that id: the usage log is appended to by the running front door, so it is not rewritten. Until those hours pass, pool ranking has no burn rate or five-hour to seven-day ratio for \"{to}\" from them. Its quota windows come from its snapshot, which moved, and are unaffected."
        ));
    }
    let _ = ANTHROPIC_PROVIDER;

    Ok(RenamePlan {
        steps,
        finishers,
        notes,
    })
}

#[allow(clippy::needless_pass_by_value)]
fn rolled_back_outcome(resuming: bool) -> &'static str {
    if resuming {
        "the steps this run applied were rolled back; the rename it was finishing is still unfinished, and running the same command again finishes it"
    } else {
        "the rename was rolled back and nothing was changed"
    }
}

fn unrecorded_sentence(unrecorded: &[String]) -> String {
    format!(
        "The journal under identity-renames/ could not be updated for {}, so it may still show steps as begun or done that were undone; a run of the same rename plans from what is on disk and is not misled by it.",
        unrecorded.join("; ")
    )
}

struct ApplyHooks<'a> {
    resuming: bool,
    interrupted: &'a dyn Fn() -> Option<(&'static str, i32)>,
    before_step: &'a mut dyn FnMut(usize) -> Result<(), IdentityRenameError>,
    after_step: &'a mut dyn FnMut(usize) -> Result<(), IdentityRenameError>,
    after_undo: &'a mut dyn FnMut(usize) -> Result<(), String>,
}

fn apply_all(
    steps: &mut [Step<'_>],
    hooks: &mut ApplyHooks<'_>,
) -> Result<(), IdentityRenameError> {
    let mut started: Vec<usize> = Vec::new();
    let mut failure: Option<IdentityRenameError> = None;

    for (idx, step) in steps.iter_mut().enumerate() {
        if let Some((sig, signum)) = (hooks.interrupted)() {
            let exit_code = 128 + signum;
            let outcome = rolled_back_outcome(hooks.resuming);
            failure = Some(IdentityRenameError::Interrupted {
                signal: sig,
                exit_code,
                resuming: hooks.resuming,
                message: format!("Interrupted by {sig}: {outcome}."),
            });
            break;
        }
        if let Err(err) = (hooks.before_step)(idx) {
            failure = Some(err);
            break;
        }
        started.push(idx);
        if let Err(err) = (step.apply)() {
            failure = Some(err);
            break;
        }
        if let Err(err) = (hooks.after_step)(idx) {
            failure = Some(err);
            break;
        }
    }

    let Some(error) = failure else {
        return Ok(());
    };

    let mut leftovers = Vec::new();
    let mut unrecorded = Vec::new();
    for idx in started.into_iter().rev() {
        if let Err(undo_err) = (steps[idx].undo)() {
            leftovers.push(format!("{} ({undo_err})", steps[idx].description));
            continue;
        }
        if let Err(journal_err) = (hooks.after_undo)(idx) {
            unrecorded.push(format!("{} ({journal_err})", steps[idx].description));
        }
    }

    if !leftovers.is_empty() {
        let extra = if unrecorded.is_empty() {
            String::new()
        } else {
            format!("\n{}", unrecorded_sentence(&unrecorded))
        };
        return Err(IdentityRenameError::RollbackFailed {
            cause: error.to_string(),
            leftovers: leftovers.clone(),
            unrecorded,
            message: format!(
                "{error}\nRolling back also failed, so the rename is partly done: {}. Look at the steps named before running anything else.{extra}",
                leftovers.join("; ")
            ),
        });
    }

    if !unrecorded.is_empty() {
        let outcome_line = if matches!(error, IdentityRenameError::Interrupted { .. }) {
            String::new()
        } else {
            format!(
                "\nThis run's rollback is complete: {}.",
                rolled_back_outcome(hooks.resuming)
            )
        };
        let exit_code = error.exit_code();
        return Err(IdentityRenameError::RollbackNotRecorded {
            cause: error.to_string(),
            unrecorded: unrecorded.clone(),
            resuming: hooks.resuming,
            exit_code,
            message: format!(
                "{error}{outcome_line}\n{}",
                unrecorded_sentence(&unrecorded)
            ),
        });
    }

    Err(error.with_journal_outcome(rolled_back_outcome(hooks.resuming).to_owned()))
}

fn records_nothing_applied_on(fs: &dyn ConfigFs, file: &Path) -> bool {
    match read_rename_journal(fs, file) {
        Ok(Some(j)) => records_nothing_applied(&j),
        _ => false,
    }
}

/// Dry-run report for `--move`: validates every lock-free/secret-free precondition and lists steps.
///
/// # Errors
///
/// Returns every validation error [`move_identity`] reports prior to lock/Keychain prompts.
pub fn describe_identity_move(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
) -> Result<IdentityRenameReport, IdentityRenameError> {
    require_names(from, to)?;
    let unfinished = unfinished_move(paths, from, to, ports)?;
    let plan = plan_move(paths, from, to, ports, None, unfinished.is_some())?;
    let mut warnings = Vec::new();
    if let Some(ref journal) = unfinished {
        warnings.push(format!(
            "This finishes the rename of \"{}\" to \"{}\" that was left unfinished on {}: the steps listed are what was left to do.",
            journal.from, journal.to, journal.started_at
        ));
    }
    warnings.extend(plan.notes);
    let mut steps: Vec<String> = plan.steps.into_iter().map(|s| s.description).collect();
    steps.extend(plan.finishers.into_iter().map(|f| f.description));
    Ok(IdentityRenameReport {
        from: from.to_owned(),
        to: to.to_owned(),
        dry_run: true,
        shared: false,
        steps,
        warnings,
    })
}

/// Atomically moves identity `from` to `to` (directory, token, snapshot, cache, Keychain, refs).
///
/// # Errors
///
/// Rolls back all applied steps on failure or interrupt, preserving the durable journal only on
/// failure during resume or rollback failure.
pub fn move_identity(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
) -> Result<IdentityRenameReport, IdentityRenameError> {
    require_names(from, to)?;
    let pre_resuming = unfinished_move(paths, from, to, ports)?.is_some();
    plan_move(paths, from, to, ports, None, pre_resuming)?;

    let gathered = match gather_move_data(paths, from, to, ports, pre_resuming) {
        Ok(data) => data,
        Err(err) => {
            if let Some((sig, signum)) = ports.interrupt.poll_interrupted() {
                return Err(IdentityRenameError::Interrupted {
                    signal: sig,
                    exit_code: 128 + signum,
                    resuming: pre_resuming,
                    message: format!(
                        "Interrupted by {sig}: {}.",
                        rolled_back_outcome(pre_resuming)
                    ),
                });
            }
            return Err(err);
        }
    };
    if let Some((sig, signum)) = ports.interrupt.poll_interrupted() {
        return Err(IdentityRenameError::Interrupted {
            signal: sig,
            exit_code: 128 + signum,
            resuming: pre_resuming,
            message: format!(
                "Interrupted by {sig}: {}.",
                rolled_back_outcome(pre_resuming)
            ),
        });
    }

    let held = hold_locks(
        ports.fs,
        paths,
        ports.lock,
        ports.lock_options,
        ports.token_seed,
        || {
            remove_settled_name_renames(ports.fs, paths)?;
            Ok((vec![from.to_owned(), to.to_owned()], ()))
        },
    )?;

    struct MoveSuccess<'a> {
        steps: Vec<String>,
        warnings: Vec<String>,
        finishers: Vec<Finisher<'a>>,
    }

    let result = (|| -> Result<MoveSuccess<'_>, IdentityRenameError> {
        let resumed = unfinished_move(paths, from, to, ports)?;
        let resuming = resumed.is_some();
        let mut plan = plan_move(paths, from, to, ports, Some(&gathered), resuming)?;
        let journal_file = rename_journal_file(&paths.identity_renames_dir, from, to);

        let planned_set: BTreeSet<&str> =
            plan.steps.iter().map(|s| s.description.as_str()).collect();
        let carried: Vec<&RenameJournalStep> = resumed
            .as_ref()
            .map(|j| {
                j.steps
                    .iter()
                    .filter(|s| {
                        s.done || (s.started && !planned_set.contains(s.description.as_str()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let offset = carried.len();
        let mut marks: Vec<(bool, bool)> = carried.iter().map(|s| (true, s.done)).collect();
        marks.extend(plan.steps.iter().map(|_| (false, false)));
        let descriptions: Vec<String> = carried
            .iter()
            .map(|s| s.description.clone())
            .chain(plan.steps.iter().map(|s| s.description.clone()))
            .collect();
        let started_at = resumed.as_ref().map_or_else(
            || format_utc_iso_ms(ports.lock.now_ms()),
            |j| j.started_at.clone(),
        );

        let build_journal = |marks: &[(bool, bool)]| RenameJournal {
            version: RENAME_JOURNAL_VERSION,
            from: from.to_owned(),
            to: to.to_owned(),
            started_at: started_at.clone(),
            pid: ports.lock.pid(),
            steps: descriptions
                .iter()
                .zip(marks.iter())
                .map(|(description, &(started, done))| RenameJournalStep {
                    description: description.clone(),
                    started,
                    done,
                })
                .collect(),
        };

        let marks_cell = RefCell::new(marks);
        if let Err(failure) = write_rename_journal(
            ports.fs,
            &journal_file,
            &build_journal(&marks_cell.borrow()),
        ) {
            let err = IdentityRenameError::JournalWrite {
                where_label: "before the first step".to_owned(),
                failure,
                outcome: Some(rolled_back_outcome(resuming).to_owned()),
            };
            if !resuming && let Err(removal) = remove_rename_journal(ports.fs, &journal_file) {
                let discard = records_nothing_applied_on(ports.fs, &journal_file)
                    .then(|| discard_journal_command(from, to));
                return Err(journal_not_removed_error(
                    &err,
                    &journal_file,
                    &removal,
                    discard,
                ));
            }
            return Err(err);
        }

        let interrupt_fn = || ports.interrupt.poll_interrupted();
        let mut before_fn = |idx: usize| -> Result<(), IdentityRenameError> {
            let pos = offset + idx;
            marks_cell.borrow_mut()[pos].0 = true;
            if let Err(failure) = write_rename_journal(
                ports.fs,
                &journal_file,
                &build_journal(&marks_cell.borrow()),
            ) {
                marks_cell.borrow_mut()[pos].0 = false;
                return Err(IdentityRenameError::JournalWrite {
                    where_label: format!("ahead of \"{}\"", descriptions[pos]),
                    failure,
                    outcome: None,
                });
            }
            Ok(())
        };
        let mut after_fn = |idx: usize| -> Result<(), IdentityRenameError> {
            held.refresh(ports.fs, ports.lock.now_ms())?;
            let pos = offset + idx;
            marks_cell.borrow_mut()[pos].1 = true;
            if let Err(failure) = write_rename_journal(
                ports.fs,
                &journal_file,
                &build_journal(&marks_cell.borrow()),
            ) {
                return Err(IdentityRenameError::JournalWrite {
                    where_label: format!("after \"{}\"", descriptions[pos]),
                    failure,
                    outcome: None,
                });
            }
            Ok(())
        };
        let mut undo_fn = |idx: usize| -> Result<(), String> {
            let pos = offset + idx;
            marks_cell.borrow_mut()[pos] = (false, false);
            write_rename_journal(
                ports.fs,
                &journal_file,
                &build_journal(&marks_cell.borrow()),
            )
        };

        let mut hooks = ApplyHooks {
            resuming,
            interrupted: &interrupt_fn,
            before_step: &mut before_fn,
            after_step: &mut after_fn,
            after_undo: &mut undo_fn,
        };

        if let Err(err) = apply_all(&mut plan.steps, &mut hooks) {
            if !resuming
                && !matches!(err, IdentityRenameError::RollbackFailed { .. })
                && let Err(removal) = remove_rename_journal(ports.fs, &journal_file)
            {
                let discard = records_nothing_applied_on(ports.fs, &journal_file)
                    .then(|| discard_journal_command(from, to));
                return Err(journal_not_removed_error(
                    &err,
                    &journal_file,
                    &removal,
                    discard,
                ));
            }
            return Err(err);
        }

        remove_rename_journal(ports.fs, &journal_file).map_err(IdentityRenameError::StepFailed)?;

        let mut step_descs: Vec<String> = plan.steps.into_iter().map(|s| s.description).collect();
        step_descs.extend(plan.finishers.iter().map(|f| f.description.clone()));

        let mut warnings = Vec::new();
        if let Some(ref journal) = resumed {
            warnings.push(format!(
                "This finishes the rename of \"{}\" to \"{}\" that was left unfinished on {}: the steps listed are what was left to do.",
                journal.from, journal.to, journal.started_at
            ));
        }
        warnings.extend(plan.notes);

        Ok(MoveSuccess {
            steps: step_descs,
            warnings,
            finishers: plan.finishers,
        })
    })();

    held.release(ports.fs);

    let MoveSuccess {
        steps: step_descs,
        mut warnings,
        finishers,
    } = result?;
    for fin in finishers {
        if let Some(warn) = (fin.finish)() {
            warnings.push(warn);
        }
    }

    Ok(IdentityRenameReport {
        from: from.to_owned(),
        to: to.to_owned(),
        dry_run: false,
        shared: false,
        steps: step_descs,
        warnings,
    })
}

fn journal_not_removed_error(
    cause: &IdentityRenameError,
    file: &Path,
    removal: &str,
    discard_command: Option<String>,
) -> IdentityRenameError {
    let fname = file
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let way = match &discard_command {
        Some(cmd) => format!(
            "the rename was rolled back and the journal records no step as begun or done, so discard the record with `{cmd}`; running the rename again would perform it"
        ),
        None => "running the same command again finishes it".to_owned(),
    };
    let exit_code = cause.exit_code();
    let msg = format!(
        "{cause}\nThe journal identity-renames/{fname} could not be removed ({removal}), so it still describes this rename as unfinished and stops any other rename of either name; {way}."
    );
    IdentityRenameError::JournalNotRemoved {
        cause: cause.to_string(),
        file: Box::from(file),
        removal: removal.to_owned(),
        discard_command,
        exit_code,
        message: msg,
    }
}

/// Discards an unfinishable or unapplied `--move` journal under `identity-renames/`.
///
/// # Errors
///
/// Returns [`IdentityRenameError::NoRenameToDiscard`] or [`IdentityRenameError::FinishableRename`]
/// when removal is refused, or lock/journal read failures.
pub fn discard_rename_journal(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
) -> Result<DiscardedRenameJournal, IdentityRenameError> {
    require_names(from, to)?;
    let held = hold_locks(
        ports.fs,
        paths,
        ports.lock,
        ports.lock_options,
        ports.token_seed,
        || Ok((vec![from.to_owned(), to.to_owned()], ())),
    )?;

    let res = (|| -> Result<DiscardedRenameJournal, IdentityRenameError> {
        let file = rename_journal_file(&paths.identity_renames_dir, from, to);
        let Some(journal) = read_rename_journal(ports.fs, &file)? else {
            return Err(IdentityRenameError::NoRenameToDiscard {
                from: from.to_owned(),
                to: to.to_owned(),
                message: format!(
                    "There is no unfinished rename of \"{from}\" to \"{to}\" to discard."
                ),
            });
        };
        let fin = finishability_of(&journal, &|name| {
            identity_id_exists(ports.fs, paths, name).unwrap_or(false)
        });
        if matches!(
            fin,
            super::journal::RenameFinishability::Finish { discardable: false }
        ) {
            let under_new = identity_id_exists(ports.fs, paths, to).unwrap_or(false);
            let why = if under_new {
                format!("the identity is already under \"{to}\"")
            } else {
                "a step is recorded as begun or done".to_owned()
            };
            return Err(IdentityRenameError::FinishableRename {
                from: from.to_owned(),
                to: to.to_owned(),
                under_new,
                message: format!(
                    "The unfinished rename of \"{from}\" to \"{to}\" can be finished, so its record is kept: {why}. Run `agent-shim identity rename {from} {to} --move` to finish it."
                ),
            });
        }
        remove_rename_journal(ports.fs, &file).map_err(IdentityRenameError::StepFailed)?;
        Ok(DiscardedRenameJournal {
            from: from.to_owned(),
            to: to.to_owned(),
        })
    })();

    held.release(ports.fs);
    res
}

// ---------------------------------------------------------------------------
// In-place rename (name only; keeps directory id, token, snapshot, Keychain)
// ---------------------------------------------------------------------------

struct NameChangePlan<'a> {
    name: String,
    shared: bool,
    steps: Vec<Step<'a>>,
}

fn name_step<'a>(
    paths: &'a LayoutPaths,
    ports: &'a IdentityRenamePorts<'a>,
    id: &str,
    from: &str,
    to: &str,
) -> Result<Option<Step<'a>>, IdentityRenameError> {
    let json_path = identity_json_path(paths, id)?;
    let is_tz = ports.is_time_zone;
    let to_owned = to.to_owned();
    let Some(mut step) = json_rewrite_step(
        paths,
        ports,
        json_path,
        move |v| parse_identity(v, is_tz).map_err(|i| validation_err_string(&i)),
        move |stored| {
            if stored.get("name").and_then(Value::as_str) == Some(to_owned.as_str()) {
                return Ok(None);
            }
            let mut obj = stored.as_object().cloned().unwrap_or_default();
            obj.insert("name".to_owned(), Value::String(to_owned.clone()));
            Ok(Some((Value::Object(obj), vec!["name".to_owned()])))
        },
    )?
    else {
        return Ok(None);
    };

    let id_c = id.to_owned();
    let from_c = from.to_owned();
    let mut inner_apply = step.apply;
    step.apply = Box::new(move || {
        if !identity_id_exists(ports.fs, paths, &id_c)? {
            return Err(identity_not_found(ports.fs, paths, &from_c)?.into());
        }
        (inner_apply)()
    });
    Ok(Some(step))
}

fn plan_name_change<'a>(
    paths: &'a LayoutPaths,
    from: &str,
    to: &str,
    ports: &'a IdentityRenamePorts<'a>,
    options: RenameOptions,
) -> Result<NameChangePlan<'a>, IdentityRenameError> {
    require_names(from, to)?;
    let resolved = renamed_identity(ports.fs, paths, from, options)?;
    for held in [resolved.name.as_str(), resolved.id.as_str()]
        .into_iter()
        .collect::<BTreeSet<_>>()
    {
        if let Some(found) = unfinished_rename_for(
            &read_rename_journals(ports.fs, &paths.identity_renames_dir)?,
            held,
            to,
            &|a, b| same_identity_name(ports.fs, paths, a, b),
        ) {
            let journal = match found {
                UnfinishedRename::Resume(j) | UnfinishedRename::Blocked(j) => j,
            };
            let fin = finishability_of(&journal, &|c| {
                identity_id_exists(ports.fs, paths, c).unwrap_or(false)
            });
            let desc = describe_unfinished_rename(&journal, fin);
            return Err(IdentityRenameError::UnfinishedRename {
                from: held.to_owned(),
                to: to.to_owned(),
                journal: Box::new(journal),
                message: format!("Cannot rename \"{held}\" to \"{to}\": there is {desc}"),
            });
        }
    }
    if identity_exists_check(ports.fs, paths, to)? {
        return Err(IdentityRenameError::AlreadyExists {
            name: to.to_owned(),
            message: format!("An identity named \"{to}\" already exists."),
        });
    }
    for held in [resolved.name.as_str(), to]
        .into_iter()
        .collect::<BTreeSet<_>>()
    {
        require_no_interrupted_name_rename(
            ports.fs,
            paths,
            held,
            &format!("rename \"{}\" to \"{to}\"", resolved.name),
            Some((&resolved.id, &resolved.name, to)),
        )?;
    }

    let mut steps = Vec::new();
    if !resolved.shared {
        steps.extend(config_reference_steps(paths, ports, &resolved.name, to)?);
        steps.extend(selection_reference_steps(paths, ports, &resolved.name, to)?);
        steps.extend(usage_reference_steps(paths, ports, &resolved.name, to)?);
    }
    if let Some(last) = name_step(paths, ports, &resolved.id, &resolved.name, to)? {
        steps.push(last);
    }

    Ok(NameChangePlan {
        name: resolved.name,
        shared: resolved.shared,
        steps,
    })
}

/// Dry-run report for an in-place name rename (leaves directories, id, token, snapshot, Keychain untouched).
///
/// # Errors
///
/// Returns every validation error reported by [`rename_identity`] that requires no locks.
pub fn describe_identity_rename(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
    options: RenameOptions,
) -> Result<IdentityRenameReport, IdentityRenameError> {
    let plan = plan_name_change(paths, from, to, ports, options)?;
    Ok(IdentityRenameReport {
        from: plan.name,
        to: to.to_owned(),
        dry_run: true,
        shared: plan.shared,
        steps: plan.steps.into_iter().map(|s| s.description).collect(),
        warnings: Vec::new(),
    })
}

/// Atomically renames identity `from` (or id `from` with `options.by_id`) to `to`
/// without moving its directory.
///
/// # Errors
///
/// Rolls back rewritten files on failure or interrupt and preserves `NameRenameRecord` only when
/// resuming or if rollback fails.
pub fn rename_identity(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    ports: &IdentityRenamePorts<'_>,
    options: RenameOptions,
) -> Result<IdentityRenameReport, IdentityRenameError> {
    plan_name_change(paths, from, to, ports, options)?;

    let held = hold_locks(
        ports.fs,
        paths,
        ports.lock,
        ports.lock_options,
        ports.token_seed,
        || {
            remove_settled_name_renames(ports.fs, paths)?;
            let resolved = renamed_identity(ports.fs, paths, from, options)?;
            let id = resolved.id.clone();
            Ok((vec![resolved.id], id))
        },
    )?;
    let id = held.value.clone();

    let res = (|| -> Result<IdentityRenameReport, IdentityRenameError> {
        let mut plan = plan_name_change(paths, from, to, ports, options)?;
        let resumed = unfinished_name_renames(ports.fs, paths)?
            .into_iter()
            .find(|r| r.id == id && r.from == plan.name && r.to == to);
        let started_at = resumed.as_ref().map_or_else(
            || format_utc_iso_ms(ports.lock.now_ms()),
            |r| r.started_at.clone(),
        );
        write_name_rename_record(
            ports.fs,
            paths,
            &NameRenameRecord {
                version: RENAME_JOURNAL_VERSION,
                id: id.clone(),
                from: plan.name.clone(),
                to: to.to_owned(),
                started_at,
            },
        )?;

        let step_count = plan.steps.len();
        let interrupt_fn = || ports.interrupt.poll_interrupted();
        let mut before_fn = |_idx: usize| Ok(());
        let mut after_fn = |idx: usize| -> Result<(), IdentityRenameError> {
            if idx + 1 < step_count {
                held.refresh(ports.fs, ports.lock.now_ms())?;
            }
            Ok(())
        };
        let mut undo_fn = |_idx: usize| Ok(());

        let mut hooks = ApplyHooks {
            resuming: resumed.is_some(),
            interrupted: &interrupt_fn,
            before_step: &mut before_fn,
            after_step: &mut after_fn,
            after_undo: &mut undo_fn,
        };

        if let Err(err) = apply_all(&mut plan.steps, &mut hooks) {
            if resumed.is_none() && !matches!(err, IdentityRenameError::RollbackFailed { .. }) {
                remove_name_rename_record(ports.fs, paths, &plan.name, to);
            }
            return Err(err);
        }
        remove_name_rename_record(ports.fs, paths, &plan.name, to);
        Ok(IdentityRenameReport {
            from: plan.name,
            to: to.to_owned(),
            dry_run: false,
            shared: plan.shared,
            steps: plan.steps.into_iter().map(|s| s.description).collect(),
            warnings: Vec::new(),
        })
    })();

    held.release(ports.fs);
    res
}
