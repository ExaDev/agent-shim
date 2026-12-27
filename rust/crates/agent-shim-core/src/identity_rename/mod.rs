//! Pure, OS-free transactional identity rename and `--move` state machine.
//!
//! Mirrors `src/identityRename.ts`, `src/identityRenameJournal.ts`,
//! `src/identityNameRenameRecord.ts`, `src/identityNameLocations.ts`,
//! `src/renamedCredentialSources.ts`, `src/identityRenameLocks.ts`, and
//! `src/identityRenameTarget.ts` over injected filesystems, clocks, Keychain,
//! credential cache, session probe, and interrupt ports.

pub mod credential_sources;
pub mod engine;
pub mod journal;
pub mod locations;
pub mod locks;

#[cfg(test)]
mod tests;

use std::fmt;
use std::path::{Path, PathBuf};

use crate::config_store::ConfigStoreError;

pub use credential_sources::{
    MovedPaths, MovedPlace, names_moved_path, places_through_real_parent, repointed_sources,
};
pub use engine::{
    CachedCredentialEntry, CredentialCacheRenamePort, CredentialCacheStore, DiscardedRenameJournal,
    FARM_MANIFEST_FILENAME, IdentityRenamePorts, IdentityRenameReport, InterruptPort,
    KeychainLoginPlan, KeychainRenamePort, NoopCredentialCachePort, NoopInterruptPort,
    NoopKeychainPort, NoopSessionProbe, NoopUsageLogPort, RenameOptions, ResolvedRenameTarget,
    SessionProbePort, SessionProcess, UsageLogPort, claude_code_keychain_service,
    describe_identity_move, describe_identity_rename, discard_rename_journal,
    guard_identity_add_name, guard_identity_remove_name, guard_identity_unfinished,
    manifest_with_identity, move_identity, rename_identity, renamed_identity, same_identity_name,
};
pub use journal::{
    NameRenameRecord, RENAME_JOURNAL_SUFFIX, RENAME_JOURNAL_VERSION, RenameFinishability,
    RenameJournal, RenameJournalListing, RenameJournalStep, UnfinishedRename,
    UnreadableRenameJournal, describe_interrupted_name_rename, describe_unfinishable,
    describe_unfinished_rename, discard_journal_command, finish_move_command, finishability_of,
    format_utc_iso_ms, is_name_rename_settled, list_rename_journals, missing_identity_remedy,
    name_rename_record_file, read_name_rename_records, read_rename_journal, read_rename_journals,
    records_nothing_applied, remove_name_rename_record, remove_rename_journal,
    remove_settled_name_renames, rename_journal_file, rename_pair_file_name,
    require_name_free_of_unfinished_rename, require_no_interrupted_name_rename,
    stray_name_rename_record_files, unfinished_name_renames, unfinished_rename_for,
    write_name_rename_record, write_rename_journal,
};
pub use locations::{
    IDENTITY_NAME_LOCATIONS, LayoutPathLocation, NameLocation, classify_layout_paths,
};
pub use locks::{
    AcquiredLock, DEFAULT_MAX_ATTEMPTS, DEFAULT_RETRY_DELAY_MS, DEFAULT_STALE_MS, HeldRenameLocks,
    IDENTITY_NAMES_LOCK_NAME, LockOptions, LockPorts, acquire_identity_lock,
    acquire_identity_names_lock, hold_locks,
};

/// Process exit status for usage errors (`CliError` / `UsageError` parity).
pub const EXIT_USAGE: i32 = 2;
/// Process exit status for expected operational failures.
pub const EXIT_FAILURE: i32 = 1;

/// Exhaustive error type produced by identity rename, move, lock, and journal APIs.
#[derive(Debug)]
pub enum IdentityRenameError {
    Usage(String),
    UnsafeName {
        kind: &'static str,
        name: String,
        message: String,
    },
    NotFound {
        message: String,
    },
    UnknownIdentityId {
        id: String,
        message: String,
    },
    NamelessIdentity {
        id: String,
        problem: String,
        message: String,
    },
    DisplacedIdentity {
        action: &'static str,
        name: String,
        id: String,
        message: String,
    },
    DuplicateIdentityName {
        name: String,
        ids: Vec<String>,
        message: String,
    },
    AlreadyExists {
        name: String,
        message: String,
    },
    DirectoryNotNamedAfterIdentity {
        name: String,
        id: String,
        message: String,
    },
    CaseOnlyMove {
        from: String,
        to: String,
        message: String,
    },
    LinkToDirectory {
        from: String,
        to: String,
        message: String,
    },
    RenameTargetTaken(String),
    IdentityInUse {
        identity: String,
        directory: String,
        sessions: Vec<(u32, String)>,
        message: String,
    },
    SnapshotUnreadable {
        file: String,
        detail: String,
        message: String,
    },
    UnreadableCredentialFile {
        file: String,
        detail: String,
        message: String,
    },
    JournalUnreadable {
        file: PathBuf,
        detail: String,
        message: String,
    },
    UnfinishedRename {
        from: String,
        to: String,
        journal: Box<RenameJournal>,
        message: String,
    },
    UnfinishableRename {
        from: String,
        to: String,
        both: bool,
        message: String,
    },
    FinishableRename {
        from: String,
        to: String,
        under_new: bool,
        message: String,
    },
    NoRenameToDiscard {
        from: String,
        to: String,
        message: String,
    },
    /// An operation on a name was refused because an unfinished `--move` names it.
    NameHeldByUnfinishedRename(String),
    InterruptedNameRename {
        held: String,
        from: String,
        to: String,
        message: String,
    },
    Keychain {
        lookup_only: bool,
        message: String,
    },
    LockBusy {
        name: String,
        path: PathBuf,
        holder_pid: Option<u32>,
        is_names_lock: bool,
    },
    LockLost {
        name: String,
        path: PathBuf,
        is_names_lock: bool,
    },
    Interrupted {
        signal: &'static str,
        exit_code: i32,
        resuming: bool,
        message: String,
    },
    JournalWrite {
        where_label: String,
        failure: String,
        outcome: Option<String>,
    },
    RollbackFailed {
        cause: String,
        leftovers: Vec<String>,
        unrecorded: Vec<String>,
        message: String,
    },
    RollbackNotRecorded {
        cause: String,
        unrecorded: Vec<String>,
        resuming: bool,
        exit_code: i32,
        message: String,
    },
    JournalNotRemoved {
        cause: String,
        /// Boxed because `PathBuf` is wider on Windows, where an inline one takes this variant, and so every `Result` carrying the error, over clippy's `result_large_err` threshold.
        file: Box<Path>,
        removal: String,
        discard_command: Option<String>,
        exit_code: i32,
        message: String,
    },
    StepFailed(String),
    Store(ConfigStoreError),
}

impl IdentityRenameError {
    /// Builds a [`Self::JournalUnreadable`] error with canonical wording.
    #[must_use]
    pub fn journal_unreadable(file: PathBuf, detail: String) -> Self {
        let message = format!(
            "{} is not a rename journal this agent-shim can read ({detail}). If no rename was left unfinished, remove it; otherwise look at what it names before renaming anything.",
            file.display()
        );
        Self::JournalUnreadable {
            file,
            detail,
            message,
        }
    }

    /// Exit code matching TypeScript `CliError.exitCode`.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::Interrupted { exit_code, .. }
            | Self::RollbackNotRecorded { exit_code, .. }
            | Self::JournalNotRemoved { exit_code, .. } => *exit_code,
            _ => EXIT_FAILURE,
        }
    }

    /// Attaches the rollback outcome to a [`Self::JournalWrite`] error if not already present.
    #[must_use]
    pub fn with_journal_outcome(self, outcome: String) -> Self {
        match self {
            Self::JournalWrite {
                where_label,
                failure,
                outcome: None,
            } => Self::JournalWrite {
                where_label,
                failure,
                outcome: Some(outcome),
            },
            other => other,
        }
    }
}

impl fmt::Display for IdentityRenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m)
            | Self::UnsafeName { message: m, .. }
            | Self::NotFound { message: m }
            | Self::UnknownIdentityId { message: m, .. }
            | Self::NamelessIdentity { message: m, .. }
            | Self::DisplacedIdentity { message: m, .. }
            | Self::DuplicateIdentityName { message: m, .. }
            | Self::AlreadyExists { message: m, .. }
            | Self::DirectoryNotNamedAfterIdentity { message: m, .. }
            | Self::CaseOnlyMove { message: m, .. }
            | Self::LinkToDirectory { message: m, .. }
            | Self::RenameTargetTaken(m)
            | Self::IdentityInUse { message: m, .. }
            | Self::SnapshotUnreadable { message: m, .. }
            | Self::UnreadableCredentialFile { message: m, .. }
            | Self::JournalUnreadable { message: m, .. }
            | Self::UnfinishedRename { message: m, .. }
            | Self::UnfinishableRename { message: m, .. }
            | Self::FinishableRename { message: m, .. }
            | Self::NoRenameToDiscard { message: m, .. }
            | Self::NameHeldByUnfinishedRename(m)
            | Self::InterruptedNameRename { message: m, .. }
            | Self::Keychain { message: m, .. }
            | Self::Interrupted { message: m, .. }
            | Self::RollbackFailed { message: m, .. }
            | Self::RollbackNotRecorded { message: m, .. }
            | Self::JournalNotRemoved { message: m, .. }
            | Self::StepFailed(m) => f.write_str(m),
            Self::LockBusy {
                name,
                path,
                holder_pid,
                is_names_lock,
            } => {
                let holder = holder_pid.map_or_else(String::new, |pid| format!(" (pid {pid})"));
                if *is_names_lock {
                    write!(
                        f,
                        "Another agent-shim identity operation{holder} holds the lock at {} after the full retry budget; nothing was changed.",
                        path.display()
                    )
                } else {
                    write!(
                        f,
                        "Another agent-shim resync is already running for the identity stored under identities/{name}{holder}. Its lock at {} was still held after the full retry budget; nothing was changed.",
                        path.display()
                    )
                }
            }
            Self::LockLost { name, .. } => write!(
                f,
                "The lock on identity \"{name}\" was taken over by another process while it was held, so nothing it guards can be assumed unchanged."
            ),
            Self::JournalWrite {
                where_label,
                failure,
                outcome,
            } => {
                let tail = outcome
                    .as_ref()
                    .map_or_else(String::new, |o| format!(": {o}"));
                write!(
                    f,
                    "The journal under identity-renames/ could not be written {where_label} ({failure}), so the rename went no further{tail}."
                )
            }
            Self::Store(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for IdentityRenameError {}

impl From<ConfigStoreError> for IdentityRenameError {
    fn from(value: ConfigStoreError) -> Self {
        match value {
            ConfigStoreError::UnsafeName {
                kind,
                name,
                message,
            } => Self::UnsafeName {
                kind,
                name,
                message,
            },
            ConfigStoreError::NotFound { detail, .. } => Self::NotFound { message: detail },
            ConfigStoreError::AlreadyExists { name, detail, .. } => Self::AlreadyExists {
                name,
                message: detail,
            },
            ConfigStoreError::DuplicateIdentityName(dup) => Self::DuplicateIdentityName {
                name: dup.name.clone(),
                ids: dup.ids.clone(),
                message: dup.message(),
            },
            ConfigStoreError::Usage(msg) => Self::Usage(msg),
            ConfigStoreError::Busy {
                message,
                lock_path,
                holder_pid,
            } => Self::LockBusy {
                name: String::new(),
                path: lock_path.unwrap_or_default(),
                holder_pid,
                is_names_lock: false,
            }
            .into_busy_or_msg(message),
            other => Self::Store(other),
        }
    }
}

impl IdentityRenameError {
    fn into_busy_or_msg(self, message: String) -> Self {
        match self {
            Self::LockBusy { path, .. } if path.as_os_str().is_empty() => Self::StepFailed(message),
            other => other,
        }
    }
}
