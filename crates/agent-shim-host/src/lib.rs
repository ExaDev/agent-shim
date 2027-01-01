//! What the host machine knows that pure code cannot: the time zone database and the locale's own time and date patterns.

pub mod anchor;
mod credential_io;
pub mod keychain;
mod real_machine;
mod real_ports;
pub mod tty_prompts;
mod wall_clock;
pub mod watcher;
mod web_url;

pub use anchor::{
    ANCHOR_SYNTAX, Anchor, AnchorError, WEEKDAYS, anchor_instants, due_anchor, format_anchor,
    machine_time_zone, parse_anchor, wall_time_to_utc_ms, zone_offset_ms,
};
pub use credential_io::{person_present, read_secret_file};
pub use keychain::{
    GO_KEYRING_BASE64_PREFIX, INTERACTIVE_LINE_LIMIT, KEYCHAIN_CACHE_SERVICE,
    KEYCHAIN_ITEM_NOT_FOUND_STATUS, KeychainError, KeychainErrorKind, KeychainLoginPlan,
    RealSecurityRunner, SecurityOutput, SecurityRunner, build_security_add_command,
    cached_credential_exists, claude_code_keychain_service, copy_keychain_login,
    delete_generic_password, has_claude_code_login, keychain_delete_command, lookup_attributes,
    parse_security_password_stderr, parse_security_plain_account, plan_keychain_login,
    read_generic_password, require_no_leftover_keychain_login, unpack_keyring_token,
    write_generic_password,
};
pub use real_machine::{
    RealSocketTrust, UnixHeadroomGet, ignores_case, locale_of, memory_use, same_directory,
    time_zone_of,
};
pub use real_ports::RealPorts;
pub use tty_prompts::{
    ConfirmParams, ConfirmState, KeyEvent, MultiselectParams, MultiselectState, PromptOption,
    PromptOutcome, PromptStep, PromptsPort, ScriptedAnswer, ScriptedPrompts, SelectParams,
    SelectState, TextParams, TextState, TtyPrompts, ValidateFn, decode_key_bytes,
};
pub use wall_clock::{
    ClockError, HourCycle, WallClock, format_wall_clock, is_time_zone, local_day,
};
pub use watcher::{DEFAULT_POLL_INTERVAL, DirectorySnapshot, DirectoryWatcher, EntryStamp};
pub use web_url::{
    ParsedWebUrl, canonical_ipv6_literal, canonical_request_target, dial_target_of,
    domain_to_ascii, parse_url, parse_web_url, resolve_web_url,
};

/// What names the contents of `path`, following symbolic links, as they are now: two reads under one revision read the same file. The change time and inode tell apart two writes of one size within a clock tick, and a permission change that makes a file readable. `None` when nothing is there.
///
/// # Errors
///
/// Returns the error of looking the file up when it is not that the file is absent.
pub fn file_revision(path: &std::path::Path) -> std::io::Result<Option<String>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let nanoseconds =
            |seconds: i64, rest: i64| i128::from(seconds) * 1_000_000_000 + i128::from(rest);
        Ok(Some(format!(
            "{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.len(),
            nanoseconds(meta.mtime(), meta.mtime_nsec()),
            nanoseconds(meta.ctime(), meta.ctime_nsec()),
        )))
    }
    #[cfg(not(unix))]
    {
        let modified = meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        Ok(Some(format!("{}:{modified}", meta.len())))
    }
}

/// `path` as an absolute, normalised path: a relative one is resolved against the directory the process runs in, as JavaScript's `path.resolve` does, with nothing looked up on the file system. A process whose directory was removed resolves against the root.
#[must_use]
pub fn absolute(path: &str) -> String {
    let joined = if std::path::Path::new(path).is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("/"))
            .join(path)
            .to_string_lossy()
            .into_owned()
    };
    agent_shim_core::path_join::resolve_absolute(&joined)
}
