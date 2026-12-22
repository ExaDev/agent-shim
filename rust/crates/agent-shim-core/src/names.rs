//! The names a stored file may have: what an identity, a profile or a provider is called on disk, and what the name of a new one may be.

use crate::path_join::join_path;

const FILESYSTEM_COMPONENT_BYTES: usize = 255;
const MAX_PID_DIGITS: usize = 10;
const UUID_CHARS: usize = 36;
/// What an atomic write adds to a name: the leading dot, `.json`, a dot, the process id, a dot, a UUID and `.tmp`.
const ATOMIC_WRITE_OVERHEAD_BYTES: usize =
    1 + ".json".len() + 1 + MAX_PID_DIGITS + 1 + UUID_CHARS + ".tmp".len();
/// What swapping a farm adds: the leading dot, `.previous.`, a process id, a dot and a UUID.
const FARM_SWAP_OVERHEAD_BYTES: usize = 1 + ".previous.".len() + MAX_PID_DIGITS + 1 + UUID_CHARS;

/// The longest a name may be in bytes: the longest a file name may be, less what a write or a swap adds to it.
pub const MAX_NAME_BYTES: usize = FILESYSTEM_COMPONENT_BYTES
    - if ATOMIC_WRITE_OVERHEAD_BYTES > FARM_SWAP_OVERHEAD_BYTES {
        ATOMIC_WRITE_OVERHEAD_BYTES
    } else {
        FARM_SWAP_OVERHEAD_BYTES
    };

/// Whether a name of a new thing is acceptable: it starts with a letter or digit and holds only letters, digits, dots, dashes, underscores and at signs, within the longest a name may be.
pub fn is_file_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && name.chars().count() <= MAX_NAME_BYTES
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '@' | '-')
        })
}

/// Whether a name already on disk is safe to use as a path component: not empty, within the longest a name may be in bytes, not `.` or `..`, and holding no path separator or NUL.
pub fn is_stored_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
}

/// Why a name cannot be used for a kind of thing.
#[derive(Debug, PartialEq, Eq)]
pub struct UnsafeName {
    /// `UnsafeNameError`, or `InvalidProviderNameError` for a provider.
    pub name: &'static str,
    pub message: String,
}

/// What a name given to something new must be.
#[must_use]
pub fn file_name_rule() -> String {
    format!(
        "must start with a letter or digit, contain only letters, digits, dots, dashes, underscores and at signs, and be at most {MAX_NAME_BYTES} bytes"
    )
}

/// What a name read from a file must be.
#[must_use]
pub fn stored_name_rule() -> String {
    format!(
        "must be non-empty, at most {MAX_NAME_BYTES} bytes, not \".\" or \"..\", and contain no path separator or NUL"
    )
}

/// The refusal of `attempted` as the name of a `kind`, by the rule it breaks.
#[must_use]
pub fn unsafe_name_message(attempted: &str, kind: &str, rule: &str) -> String {
    let quoted = serde_json::Value::from(attempted);
    format!("{quoted} is not a valid {kind} name: a name {rule}.")
}

fn unsafe_name(
    error: &'static str,
    attempted: &str,
    kind: &str,
    source: Option<&str>,
) -> UnsafeName {
    let quoted = serde_json::to_string(attempted).unwrap_or_default();
    let prefix = source.map_or_else(String::new, |source| format!("{source}: "));
    UnsafeName {
        name: error,
        message: format!(
            "{prefix}{quoted} is not a valid {kind} name: a name must be non-empty, at most {MAX_NAME_BYTES} bytes, not \".\" or \"..\", and contain no path separator or NUL."
        ),
    }
}

/// The path of `<name>.json` directly inside `directory`, for a configuration profile, refusing a name that would leave it; the message names `source` when it is given.
pub fn profile_file_path(
    directory: &str,
    name: &str,
    source: Option<&str>,
) -> Result<String, UnsafeName> {
    if !is_stored_name(name) {
        return Err(unsafe_name(
            "UnsafeNameError",
            name,
            "configuration profile",
            source,
        ));
    }
    Ok(join_path(directory, &format!("{name}.json")))
}

/// The path of `<name>.json` directly inside `directory`, for a provider, refusing a name that would leave it.
pub fn provider_file_path(
    directory: &str,
    name: &str,
    source: Option<&str>,
) -> Result<String, UnsafeName> {
    if !is_stored_name(name) {
        return Err(unsafe_name(
            "InvalidProviderNameError",
            name,
            "provider",
            source,
        ));
    }
    Ok(join_path(directory, &format!("{name}.json")))
}

/// Refuses a name of a new provider that is not a file name.
pub fn require_new_provider_name(name: &str) -> Result<(), UnsafeName> {
    if is_file_name(name) {
        return Ok(());
    }
    let quoted = serde_json::to_string(name).unwrap_or_default();
    Err(UnsafeName {
        name: "InvalidProviderNameError",
        message: format!(
            "{quoted} is not a valid provider name: a name must start with a letter or digit, contain only letters, digits, dots, dashes, underscores and at signs, and be at most {MAX_NAME_BYTES} bytes."
        ),
    })
}
