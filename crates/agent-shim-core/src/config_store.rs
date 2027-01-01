//! Writing a configuration file the way `JSON.stringify(value, null, 2)` writes it, and the atomic store around it: the text, the shallow patch, the keys a newer release put there and this one ignored, and the write that never leaves a half-written file.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use crate::canonical_json::write_string;
use crate::config_parse::{Issue, IssueKind, Parsed};
use crate::config_read::{
    ConfigRead, JsonText, Ordered, enumerated, parse_ordered, read_config_text, read_json_text,
};
use crate::identity_records::DuplicateIdentityName;
use crate::names::UnsafeName;
use crate::numbers::js_number_string;

fn write_pretty(value: &Ordered, depth: usize, out: &mut String) {
    let pad = |level: usize, out: &mut String| out.push_str(&"  ".repeat(level));
    match value {
        Ordered::Plain(Value::Null) => out.push_str("null"),
        Ordered::Plain(Value::Bool(flag)) => out.push_str(if *flag { "true" } else { "false" }),
        Ordered::Plain(Value::String(text)) => write_string(text, out),
        Ordered::Plain(Value::Number(number)) => match number.as_f64() {
            Some(figure) if figure.is_finite() => out.push_str(&js_number_string(figure)),
            _ => out.push_str("null"),
        },
        Ordered::Plain(Value::Array(items)) => {
            let ordered: Vec<Ordered> = items.iter().map(to_ordered).collect();
            write_pretty(&Ordered::Array(ordered), depth, out);
        }
        Ordered::Plain(Value::Object(members)) => {
            let ordered: Vec<(String, Ordered)> = members
                .iter()
                .map(|(name, member)| (name.clone(), to_ordered(member)))
                .collect();
            write_pretty(&Ordered::Object(ordered), depth, out);
        }
        Ordered::Number(figure) if figure.is_finite() => out.push_str(&js_number_string(*figure)),
        Ordered::Number(_) => out.push_str("null"),
        Ordered::Array(items) if items.is_empty() => out.push_str("[]"),
        Ordered::Array(items) => {
            out.push_str("[\n");
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push_str(",\n");
                }
                pad(depth + 1, out);
                write_pretty(item, depth + 1, out);
            }
            out.push('\n');
            pad(depth, out);
            out.push(']');
        }
        Ordered::Object(members) if members.is_empty() => out.push_str("{}"),
        Ordered::Object(members) => {
            out.push_str("{\n");
            for (at, name) in enumerated(members).iter().enumerate() {
                if at > 0 {
                    out.push_str(",\n");
                }
                pad(depth + 1, out);
                write_string(name, out);
                out.push_str(": ");
                if let Some((_, member)) = members.iter().find(|(known, _)| known == name) {
                    write_pretty(member, depth + 1, out);
                }
            }
            out.push('\n');
            pad(depth, out);
            out.push('}');
        }
    }
}

/// `value` as pretty-printed JSON with a closing newline, members in the order JavaScript lists them (array indices first, ascending, then the rest as written).
pub(crate) fn pretty_text(value: &Ordered) -> String {
    let mut out = String::new();
    write_pretty(value, 0, &mut out);
    out.push('\n');
    out
}

/// The text of a JSON document written back as a config file is: read as `JSON.parse` reads it, written as `JSON.stringify(value, null, 2)` plus a newline. Nothing when the text is not JSON.
pub fn rewrite_pretty(text: &str) -> Option<String> {
    parse_ordered(text).map(|parsed| pretty_text(&parsed))
}

/// `{ ...existing, ...patch }` for two objects given as JSON text, written as a config file: a key of the patch replaces the one of the same name in place, a new key goes last. Nothing when either is not an object.
pub fn merge_patch_text(existing: &str, patch: &str) -> Option<String> {
    let (Ordered::Object(mut members), Ordered::Object(replacements)) =
        (parse_ordered(existing)?, parse_ordered(patch)?)
    else {
        return None;
    };
    for (name, value) in replacements {
        match members.iter_mut().find(|(known, _)| *known == name) {
            Some(slot) => slot.1 = value,
            None => members.push((name, value)),
        }
    }
    Some(pretty_text(&Ordered::Object(members)))
}

/// Keys a file carries that the schema does not know, and where in the file they sit.
#[derive(Clone, Debug, PartialEq)]
pub struct IgnoredKeys {
    /// The path to the object holding the keys, empty for the file's top level.
    pub path: Vec<String>,
    pub keys: Vec<String>,
    /// What each ignored key held, so a write can put it back.
    pub values: Vec<(String, Value)>,
}

/// The ignored keys as one sentence naming the file and where each sits.
pub fn describe_ignored_keys(file: &str, ignored: &[IgnoredKeys]) -> String {
    let places: Vec<String> = ignored
        .iter()
        .map(|entry| {
            let prefix = if entry.path.is_empty() {
                String::new()
            } else {
                format!("{}.", entry.path.join("."))
            };
            format!("{prefix}{}", entry.keys.join(", "))
        })
        .collect();
    format!(
        "{file} has settings this version of agent-shim does not know and ignores: {}. A newer release may read them.",
        places.join("; ")
    )
}

/// The warnings already written on standard error by this process.
static WARNED_IGNORED_KEYS: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Warns once per process and distinct message on standard error that reading `file` ignored keys this version does not know, so a daemon that reads a file on every request does not repeat itself. Nothing is written when no key was ignored.
///
/// # Panics
///
/// Panics if the record of earlier warnings is poisoned by a panic in another thread while it was held.
pub fn note_ignored_keys(file: &str, ignored: &[IgnoredKeys]) {
    if ignored.is_empty() {
        return;
    }
    let message = format!(
        "agent-shim: warning: {}",
        describe_ignored_keys(file, ignored)
    );
    let first = WARNED_IGNORED_KEYS
        .lock()
        .expect("the record of warnings is never held across a panic")
        .insert(message.clone());
    if first {
        eprintln!("{message}");
    }
}

fn to_ordered(value: &Value) -> Ordered {
    Ordered::Plain(value.clone())
}

fn holder<'a>(value: &'a mut Ordered, path: &[String]) -> Option<&'a mut Vec<(String, Ordered)>> {
    let mut at = value;
    for step in path {
        let Ordered::Object(members) = at else {
            return None;
        };
        at = &mut members.iter_mut().find(|(name, _)| name == step)?.1;
    }
    match at {
        Ordered::Object(members) => Some(members),
        _ => None,
    }
}

/// `value`, given as JSON text, with the ignored keys put back wherever the object that held them still exists, written as a config file. A put-back key replaces the one of the same name in place, else goes last.
pub fn restore_ignored_text(value: &str, ignored: &[IgnoredKeys]) -> Option<String> {
    let mut restored = parse_ordered(value)?;
    for entry in ignored {
        if let Some(members) = holder(&mut restored, &entry.path) {
            for (key, held) in &entry.values {
                let held = to_ordered(held);
                match members.iter_mut().find(|(name, _)| name == key) {
                    Some(slot) => slot.1 = held,
                    None => members.push((key.clone(), held)),
                }
            }
        }
    }
    Some(pretty_text(&restored))
}

/// `value` with the keys a read ignored put back wherever the object that held them still exists, so a release that does not know a setting never deletes it from a file it edits. A put-back key replaces the one of the same name in place, else goes last.
#[must_use]
pub fn restore_ignored_keys(mut value: Value, ignored: &[IgnoredKeys]) -> Value {
    for entry in ignored {
        if let Some(members) = object_at_mut(&mut value, &entry.path) {
            for (key, held) in &entry.values {
                members.insert(key.clone(), held.clone());
            }
        }
    }
    value
}

/// The file operations a store needs, so a test can fail the rename between the write and the move.
pub trait StoreFs {
    fn write_utf8(&self, path: &Path, contents: &str) -> std::io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()>;
    /// Removes a file, succeeding when it is already gone.
    fn remove_file(&self, path: &Path) -> std::io::Result<()>;
}

/// The temporary name beside `file`: the file's own name, the process and a caller-chosen unique token, so two writers never share one.
pub fn temp_path(file: &Path, pid: u32, token: &str) -> PathBuf {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    file.with_file_name(format!(".{name}.{pid}.{token}.tmp"))
}

/// Writes `contents` to `file` by writing a temporary file in the same directory and renaming it over, so an interrupted write leaves the original untouched. A failed rename removes the temporary file and returns the error.
pub fn write_text_atomic(
    store: &dyn StoreFs,
    file: &Path,
    contents: &str,
    pid: u32,
    token: &str,
) -> std::io::Result<()> {
    if let Some(directory) = file
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
    {
        store.create_dir_all(directory)?;
    }
    let temporary = temp_path(file, pid, token);
    store.write_utf8(&temporary, contents)?;
    if let Err(error) = store.rename(&temporary, file) {
        store.remove_file(&temporary)?;
        return Err(error);
    }
    Ok(())
}

/// Entry kind observed without following symbolic links (`lstat`) or after following them (`stat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsEntryKind {
    File,
    Dir,
    Symlink,
}

/// Structured error produced by configuration stores and transactional renames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigStoreError {
    NotJson {
        file: PathBuf,
    },
    Validation {
        file: PathBuf,
        issues: Vec<Issue>,
    },
    Io {
        path: PathBuf,
        code: Option<String>,
        message: String,
    },
    NotFound {
        kind: &'static str,
        name: String,
        detail: String,
    },
    AlreadyExists {
        kind: &'static str,
        name: String,
        detail: String,
    },
    UnsafeName {
        name: String,
        kind: &'static str,
        message: String,
    },
    DuplicateIdentityName(DuplicateIdentityName),
    LegacyProvider {
        file: PathBuf,
        message: String,
    },
    KindMismatch(String),
    MissingTarget(String),
    Busy {
        message: String,
        lock_path: Option<PathBuf>,
        holder_pid: Option<u32>,
    },
    LockLost(String),
    /// An identity's `identity.json` is only in a superseded farm an interrupted resync left, so nothing can be written where it belongs.
    Displaced(String),
    Usage(String),
    /// A change that was understood and turned down, which exits as a failure where `Usage` exits as a mistake in the command line.
    Refused(String),
}

impl fmt::Display for ConfigStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJson { file } => write!(f, "{} is not valid JSON.", file.display()),
            Self::Validation { file, issues } => {
                writeln!(f, "Invalid configuration in {}:", file.display())?;
                for (index, issue) in issues.iter().enumerate() {
                    if index > 0 {
                        writeln!(f)?;
                    }
                    let at = if issue.path.is_empty() {
                        "(root)".to_owned()
                    } else {
                        issue.path.join(".")
                    };
                    write!(f, "  {at}: {}", issue.message)?;
                }
                Ok(())
            }
            Self::Io { message, .. }
            | Self::NotFound {
                detail: message, ..
            }
            | Self::AlreadyExists {
                detail: message, ..
            }
            | Self::UnsafeName { message, .. }
            | Self::LegacyProvider { message, .. }
            | Self::KindMismatch(message)
            | Self::MissingTarget(message)
            | Self::Busy { message, .. }
            | Self::LockLost(message)
            | Self::Displaced(message)
            | Self::Usage(message)
            | Self::Refused(message) => write!(f, "{message}"),
            Self::DuplicateIdentityName(err) => write!(f, "{}", err.message()),
        }
    }
}

impl std::error::Error for ConfigStoreError {}

impl From<UnsafeName> for ConfigStoreError {
    fn from(value: UnsafeName) -> Self {
        Self::UnsafeName {
            name: value.name.to_owned(),
            kind: value.name,
            message: value.message,
        }
    }
}

/// Safe single-line summary of a [`ConfigStoreError`] (matching TS `configFaultOf`).
#[must_use]
pub fn config_fault_of(error: &ConfigStoreError) -> String {
    error.fault_summary()
}

impl From<DuplicateIdentityName> for ConfigStoreError {
    fn from(value: DuplicateIdentityName) -> Self {
        Self::DuplicateIdentityName(value)
    }
}

impl ConfigStoreError {
    /// Error code associated with a system I/O refusal, if known.
    #[must_use]
    pub fn io_code(&self) -> Option<&str> {
        match self {
            Self::Io { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// Whether an I/O refusal code is a system file fault (`ENOENT`, `EACCES`, `EPERM`, `EISDIR`, `ENOTDIR`, `ELOOP`, `ENAMETOOLONG`).
    #[must_use]
    pub fn is_system_file_fault_code(code: Option<&str>) -> bool {
        matches!(
            code,
            Some("ENOENT" | "EACCES" | "EPERM" | "EISDIR" | "ENOTDIR" | "ELOOP" | "ENAMETOOLONG")
        )
    }

    /// Whether an I/O refusal code is a failure of the moment: any code that is not a fault of the file itself (see [`is_file_fault_code`]), so an unlisted one is never read as the person's configuration being wrong.
    #[must_use]
    pub fn is_transient_io_code(code: Option<&str>) -> bool {
        code.is_some_and(|code| !is_file_fault_code(code))
    }

    /// Safe summary suitable for diagnostics/clients (never exposing file paths or secret values).
    #[must_use]
    pub fn fault_summary(&self) -> String {
        match self {
            Self::Validation { issues, .. } => issues
                .iter()
                .map(|issue| {
                    let at = if issue.path.is_empty() {
                        "(root)".to_owned()
                    } else {
                        issue.path.join(".")
                    };
                    format!("{at}: {}", issue.message)
                })
                .collect::<Vec<_>>()
                .join("; "),
            Self::NotJson { .. } => "not valid JSON".to_owned(),
            Self::Io { code: Some(c), .. }
                if !c.is_empty()
                    && c.len() <= 32
                    && c.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') =>
            {
                c.clone()
            }
            Self::Io { .. } => "Error".to_owned(),
            // The messages of these name files and identity directories, which a request's client is never told.
            Self::DuplicateIdentityName(_) => "DuplicateIdentityNameError".to_owned(),
            Self::LegacyProvider { .. } => "LegacyProviderFileError".to_owned(),
            other => other.to_string(),
        }
    }
}

/// Abstract OS-free filesystem interface for stores and transactional rename workflows.
pub trait ConfigFs {
    /// `path` as an absolute, normalised path: a relative one is resolved against the directory the process runs in, with nothing looked up on the file system.
    fn absolute(&self, path: &str) -> String;
    /// Reads UTF-8 file contents, returning `Ok(None)` solely when the path does not exist.
    fn read_utf8(&self, path: &Path) -> std::io::Result<Option<String>>;
    fn write_utf8(&self, path: &Path, text: &str) -> std::io::Result<()>;
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;
    fn remove_file(&self, path: &Path) -> std::io::Result<()>;
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()>;
    /// Lists direct entry names in a directory, or `Ok(None)` when missing.
    fn list_dir(&self, path: &Path) -> std::io::Result<Option<Vec<String>>>;
    fn lstat_kind(&self, path: &Path) -> std::io::Result<Option<FsEntryKind>>;
    fn stat_kind(&self, path: &Path) -> std::io::Result<Option<FsEntryKind>>;

    fn write_private(&self, path: &Path, text: &str, _durable: bool) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.create_dir_private(parent)?;
        }
        self.write_utf8(path, text)
    }

    /// Writes an owner-only file beside a directory that is already there, touching nothing else: unlike [`Self::write_private`] it neither creates the directory nor narrows its permissions.
    fn write_file_private(&self, path: &Path, text: &str, durable: bool) -> std::io::Result<()> {
        self.write_private(path, text, durable)
    }

    fn write_exclusive(&self, path: &Path, text: &str) -> std::io::Result<bool> {
        if self.lstat_kind(path)?.is_some() {
            return Ok(false);
        }
        self.write_utf8(path, text)?;
        Ok(true)
    }

    fn create_dir_private(&self, path: &Path) -> std::io::Result<()> {
        self.create_dir_all(path)
    }

    fn can_enter(&self, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn can_write_dir(&self, _path: &Path) -> std::io::Result<()> {
        Ok(())
    }

    fn same_directory(&self, a: &Path, b: &Path) -> bool {
        let Ok(Some(ra)) = self.realpath(a) else {
            return false;
        };
        let Ok(Some(rb)) = self.realpath(b) else {
            return false;
        };
        matches!(self.stat_kind(&ra), Ok(Some(FsEntryKind::Dir))) && ra == rb
    }

    fn ignores_case(&self, _dir: &Path) -> bool {
        false
    }

    fn file_revision(&self, _path: &Path) -> std::io::Result<Option<String>> {
        Ok(None)
    }

    fn realpath(&self, path: &Path) -> std::io::Result<Option<PathBuf>> {
        if self.stat_kind(path)?.is_none() {
            return Ok(None);
        }
        Ok(Some(path.to_path_buf()))
    }

    fn fault_code(&self, err: &std::io::Error) -> Option<String> {
        default_io_fault_code(err)
    }

    /// Appends `text` to an owner-only file, creating it if absent.
    /// Real host filesystems override this with atomic `O_APPEND`; in-memory
    /// filesystems inherit read-concat-write_private semantics.
    fn append_private(&self, path: &Path, text: &str) -> std::io::Result<()> {
        let mut buf = self.read_utf8(path)?.unwrap_or_default();
        buf.push_str(text);
        self.write_private(path, &buf, false)
    }
}

/// The failures that say something about a file as it stands, which stay true until the file or a directory on its path changes: nothing there, a path through a file, a directory in its place, a symlink loop, a name too long, no permission and a read-only file system. Every other code is a failure of the moment.
const FILE_FAULT_CODES: [&str; 8] = [
    "ENOENT",
    "ENOTDIR",
    "EISDIR",
    "ELOOP",
    "ENAMETOOLONG",
    "EACCES",
    "EPERM",
    "EROFS",
];

/// Whether `code` is a read failure that is the file's own (see [`FILE_FAULT_CODES`]) and not one of the moment.
#[must_use]
pub fn is_file_fault_code(code: &str) -> bool {
    FILE_FAULT_CODES.contains(&code)
}

fn default_io_fault_code(err: &std::io::Error) -> Option<String> {
    let msg = err.to_string();
    if let Some(rest) = msg.strip_prefix('[')
        && let Some((code, _)) = rest.split_once(']')
        && !code.is_empty()
        && code.len() <= 32
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Some(code.to_owned());
    }
    system_error_code(err).map(str::to_owned)
}

/// The names of the system's error numbers, where they are the same on every Unix.
#[cfg(unix)]
const COMMON_ERRNO_NAMES: [(i32, &str); 14] = [
    (1, "EPERM"),
    (2, "ENOENT"),
    (4, "EINTR"),
    (5, "EIO"),
    (12, "ENOMEM"),
    (13, "EACCES"),
    (16, "EBUSY"),
    (17, "EEXIST"),
    (20, "ENOTDIR"),
    (21, "EISDIR"),
    (23, "ENFILE"),
    (24, "EMFILE"),
    (28, "ENOSPC"),
    (30, "EROFS"),
];

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const PLATFORM_ERRNO_NAMES: [(i32, &str); 5] = [
    (11, "EAGAIN"),
    (36, "ENAMETOOLONG"),
    (40, "ELOOP"),
    (110, "ETIMEDOUT"),
    (122, "EDQUOT"),
];

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const PLATFORM_ERRNO_NAMES: [(i32, &str); 5] = [
    (35, "EAGAIN"),
    (63, "ENAMETOOLONG"),
    (62, "ELOOP"),
    (60, "ETIMEDOUT"),
    (69, "EDQUOT"),
];

/// The system's name for what `err` failed with (`EACCES`), or none for an error the system did not raise.
#[must_use]
pub fn system_error_code(err: &std::io::Error) -> Option<&'static str> {
    #[cfg(unix)]
    if let Some(number) = err.raw_os_error()
        && let Some((_, name)) = COMMON_ERRNO_NAMES
            .iter()
            .chain(PLATFORM_ERRNO_NAMES.iter())
            .find(|(known, _)| *known == number)
    {
        return Some(name);
    }
    Some(match err.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::IsADirectory => "EISDIR",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        std::io::ErrorKind::TimedOut => "ETIMEDOUT",
        std::io::ErrorKind::WouldBlock => "EAGAIN",
        std::io::ErrorKind::Interrupted => "EINTR",
        std::io::ErrorKind::AlreadyExists => "EEXIST",
        std::io::ErrorKind::StorageFull => "ENOSPC",
        std::io::ErrorKind::ReadOnlyFilesystem => "EROFS",
        std::io::ErrorKind::ResourceBusy => "EBUSY",
        // A number the system gave and this list does not name is still the system's failure.
        _ if err.raw_os_error().is_some() => "EUNKNOWN",
        _ => return None,
    })
}

/// The store error of an operation on `path` the system refused, with the code `fs` gives it.
pub fn io_error_with_code(path: &Path, fs: &dyn ConfigFs, err: std::io::Error) -> ConfigStoreError {
    let code = fs.fault_code(&err);
    ConfigStoreError::Io {
        path: path.to_path_buf(),
        code,
        message: err.to_string(),
    }
}

/// Removes `path`, one that is not there being as good as removed.
///
/// # Errors
///
/// Returns the store error of a file that is there and cannot be removed.
pub fn remove_file_if_there(fs: &dyn ConfigFs, path: &Path) -> Result<(), ConfigStoreError> {
    match fs.remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(io_error_with_code(path, fs, error))
        }
        _ => Ok(()),
    }
}

/// Bridges `&dyn ConfigFs` to `&dyn StoreFs` for [`write_text_atomic`].
struct ConfigStoreFsAdapter<'a>(&'a dyn ConfigFs);

impl StoreFs for ConfigStoreFsAdapter<'_> {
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

#[derive(Clone, Debug)]
struct MemFile {
    text: String,
    rev: u64,
}

#[derive(Default)]
struct MemoryFsState {
    files: BTreeMap<PathBuf, MemFile>,
    dirs: BTreeSet<PathBuf>,
    symlinks: BTreeMap<PathBuf, PathBuf>,
    read_faults: BTreeMap<PathBuf, String>,
    write_faults: BTreeMap<PathBuf, String>,
    rename_faults: BTreeMap<PathBuf, String>,
    enter_faults: BTreeMap<PathBuf, String>,
    write_dir_faults: BTreeMap<PathBuf, String>,
    revision_disabled: bool,
    case_insensitive: bool,
    next_rev: u64,
}

/// Deterministic in-memory VFS supporting files, directories, symlinks, file revisions, case-folding simulation, and injected I/O errors.
pub struct MemoryConfigFs {
    state: RefCell<MemoryFsState>,
    unique_counter: Cell<u64>,
}

impl Default for MemoryConfigFs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryConfigFs {
    #[must_use]
    pub fn new() -> Self {
        let mut state = MemoryFsState::default();
        state.dirs.insert(PathBuf::from("/"));
        Self {
            state: RefCell::new(state),
            unique_counter: Cell::new(0),
        }
    }

    pub fn set_case_insensitive(&self, flag: bool) {
        self.state.borrow_mut().case_insensitive = flag;
    }

    pub fn set_file_revision_disabled(&self, disabled: bool) {
        self.state.borrow_mut().revision_disabled = disabled;
    }

    pub fn inject_read_fault(&self, path: impl AsRef<Path>, code: impl Into<String>) {
        self.state
            .borrow_mut()
            .read_faults
            .insert(Self::clean(path.as_ref()), code.into());
    }

    pub fn inject_write_fault(&self, path: impl AsRef<Path>, code: impl Into<String>) {
        self.state
            .borrow_mut()
            .write_faults
            .insert(Self::clean(path.as_ref()), code.into());
    }

    pub fn clear_write_fault(&self, path: impl AsRef<Path>) {
        self.state
            .borrow_mut()
            .write_faults
            .remove(&Self::clean(path.as_ref()));
    }

    pub fn inject_rename_fault(&self, path: impl AsRef<Path>, code: impl Into<String>) {
        self.state
            .borrow_mut()
            .rename_faults
            .insert(Self::clean(path.as_ref()), code.into());
    }

    pub fn clear_rename_fault(&self, path: impl AsRef<Path>) {
        self.state
            .borrow_mut()
            .rename_faults
            .remove(&Self::clean(path.as_ref()));
    }

    pub fn inject_enter_fault(&self, path: impl AsRef<Path>, code: impl Into<String>) {
        self.state
            .borrow_mut()
            .enter_faults
            .insert(Self::clean(path.as_ref()), code.into());
    }

    pub fn inject_write_dir_fault(&self, path: impl AsRef<Path>, code: impl Into<String>) {
        self.state
            .borrow_mut()
            .write_dir_faults
            .insert(Self::clean(path.as_ref()), code.into());
    }

    /// Inserts a symbolic link at `link` pointing to `target`, creating parent directories automatically.
    pub fn add_symlink(&self, link: impl AsRef<Path>, target: impl AsRef<Path>) {
        let mut state = self.state.borrow_mut();
        let cleaned = Self::clean(link.as_ref());
        if let Some(parent) = cleaned.parent() {
            Self::ensure_dirs_in(&mut state.dirs, parent);
        }
        state
            .symlinks
            .insert(cleaned, target.as_ref().to_path_buf());
    }

    /// Generates a deterministic unique token for atomic temp filenames or lock tokens.
    pub fn next_unique(&self) -> String {
        let n = self.unique_counter.get() + 1;
        self.unique_counter.set(n);
        format!("mem-{n}")
    }

    /// Reads exact UTF-8 content directly if stored at `path` (resolving symlinks).
    #[must_use]
    pub fn read_raw(&self, path: impl AsRef<Path>) -> Option<String> {
        self.read_utf8(path.as_ref()).ok().flatten()
    }

    fn clean(path: &Path) -> PathBuf {
        let mut stack: Vec<String> = Vec::new();
        let mut rooted = false;
        for comp in path.components() {
            match comp {
                Component::RootDir => {
                    rooted = true;
                    stack.clear();
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if !stack.is_empty() {
                        stack.pop();
                    }
                }
                Component::Normal(s) => stack.push(s.to_string_lossy().into_owned()),
                Component::Prefix(p) => stack.push(p.as_os_str().to_string_lossy().into_owned()),
            }
        }
        let mut out = if rooted {
            PathBuf::from("/")
        } else {
            PathBuf::new()
        };
        for seg in stack {
            out.push(seg);
        }
        if out.as_os_str().is_empty() {
            PathBuf::from("/")
        } else {
            out
        }
    }

    fn ensure_dirs_in(dirs: &mut BTreeSet<PathBuf>, dir: &Path) {
        let mut acc = PathBuf::from("/");
        dirs.insert(acc.clone());
        for comp in dir.components() {
            if let Component::Normal(part) = comp {
                acc.push(part);
                dirs.insert(acc.clone());
            }
        }
    }

    fn make_io_error(code: &str) -> std::io::Error {
        let kind = match code {
            "ENOENT" => std::io::ErrorKind::NotFound,
            "EACCES" | "EPERM" => std::io::ErrorKind::PermissionDenied,
            "EISDIR" => std::io::ErrorKind::IsADirectory,
            "ENOTDIR" => std::io::ErrorKind::NotADirectory,
            "ETIMEDOUT" => std::io::ErrorKind::TimedOut,
            "EAGAIN" | "EWOULDBLOCK" | "EBUSY" => std::io::ErrorKind::WouldBlock,
            _ => std::io::ErrorKind::Other,
        };
        std::io::Error::new(kind, format!("[{code}] {code}"))
    }

    fn fold_key(state: &MemoryFsState, p: &Path) -> PathBuf {
        if !state.case_insensitive {
            return Self::clean(p);
        }
        let s = Self::clean(p).to_string_lossy().to_lowercase();
        PathBuf::from(s)
    }

    fn lookup_key<'a, V>(
        state: &MemoryFsState,
        map: &'a BTreeMap<PathBuf, V>,
        p: &Path,
    ) -> Option<(&'a PathBuf, &'a V)> {
        let cleaned = Self::clean(p);
        if let Some(kv) = map.get_key_value(&cleaned) {
            return Some(kv);
        }
        if !state.case_insensitive {
            return None;
        }
        let needle = Self::fold_key(state, &cleaned);
        map.iter().find(|(k, _)| Self::fold_key(state, k) == needle)
    }

    fn has_dir(state: &MemoryFsState, p: &Path) -> bool {
        let cleaned = Self::clean(p);
        if state.dirs.contains(&cleaned) {
            return true;
        }
        if !state.case_insensitive {
            return false;
        }
        let needle = Self::fold_key(state, &cleaned);
        state
            .dirs
            .iter()
            .any(|d| Self::fold_key(state, d) == needle)
    }

    /// Resolves symlinks along components and optionally on the final component.
    fn resolve_path(
        state: &MemoryFsState,
        path: &Path,
        follow_last: bool,
    ) -> std::io::Result<PathBuf> {
        let mut current = PathBuf::from("/");
        let cleaned = Self::clean(path);
        let comps: Vec<String> = cleaned
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        let mut queue = comps;
        let mut idx = 0;
        let mut hops = 0usize;
        while idx < queue.len() {
            let is_last = idx + 1 == queue.len();
            current.push(&queue[idx]);
            idx += 1;
            if (!is_last || follow_last)
                && let Some((_k, target)) = Self::lookup_key(state, &state.symlinks, &current)
            {
                hops += 1;
                if hops > 40 {
                    return Err(Self::make_io_error("ELOOP"));
                }
                let base = current
                    .parent()
                    .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
                let resolved_target = if target.is_absolute() {
                    Self::clean(target)
                } else {
                    Self::clean(&base.join(target))
                };
                let mut rest: Vec<String> = resolved_target
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect();
                rest.extend(queue.drain(idx..));
                queue = rest;
                idx = 0;
                current = PathBuf::from("/");
            }
        }
        Ok(current)
    }
}

impl ConfigFs for MemoryConfigFs {
    fn absolute(&self, path: &str) -> String {
        crate::path_join::resolve_absolute(&format!(
            "{}{path}",
            if path.starts_with('/') { "" } else { "/" }
        ))
    }

    fn read_utf8(&self, path: &Path) -> std::io::Result<Option<String>> {
        let state = self.state.borrow();
        let cleaned = Self::clean(path);
        if let Some((_, code)) = Self::lookup_key(&state, &state.read_faults, &cleaned) {
            return Err(Self::make_io_error(code));
        }
        let resolved = Self::resolve_path(&state, &cleaned, true)?;
        if let Some((_, code)) = Self::lookup_key(&state, &state.read_faults, &resolved) {
            return Err(Self::make_io_error(code));
        }
        if Self::has_dir(&state, &resolved) {
            return Err(Self::make_io_error("EISDIR"));
        }
        Ok(Self::lookup_key(&state, &state.files, &resolved).map(|(_, f)| f.text.clone()))
    }

    fn write_utf8(&self, path: &Path, text: &str) -> std::io::Result<()> {
        let mut state = self.state.borrow_mut();
        let resolved = Self::resolve_path(&state, path, false)?;
        if let Some((_, code)) = Self::lookup_key(&state, &state.write_faults, &resolved) {
            return Err(Self::make_io_error(code));
        }
        let parent = resolved
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let parent_resolved = Self::resolve_path(&state, &parent, true)?;
        Self::ensure_dirs_in(&mut state.dirs, &parent_resolved);
        let file_key = parent_resolved.join(
            resolved
                .file_name()
                .map_or_else(|| "file".into(), |n| n.to_os_string()),
        );
        if let Some((existing_key, _)) = Self::lookup_key(&state, &state.files, &file_key) {
            let exact = existing_key.clone();
            state.next_rev += 1;
            let rev = state.next_rev;
            state.files.insert(
                exact,
                MemFile {
                    text: text.to_owned(),
                    rev,
                },
            );
        } else {
            state.next_rev += 1;
            let rev = state.next_rev;
            state.files.insert(
                file_key,
                MemFile {
                    text: text.to_owned(),
                    rev,
                },
            );
        }
        Ok(())
    }

    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        let mut state = self.state.borrow_mut();
        let resolved = Self::resolve_path(&state, path, false)?;
        Self::ensure_dirs_in(&mut state.dirs, &resolved);
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let mut state = self.state.borrow_mut();
        let src = Self::resolve_path(&state, from, false)?;
        let dst = Self::resolve_path(&state, to, false)?;
        if let Some((_, code)) = Self::lookup_key(&state, &state.rename_faults, &src) {
            return Err(Self::make_io_error(code));
        }
        if let Some((_, code)) = Self::lookup_key(&state, &state.rename_faults, &dst) {
            return Err(Self::make_io_error(code));
        }
        if let Some(parent) = dst.parent() {
            Self::ensure_dirs_in(&mut state.dirs, parent);
        }
        if let Some((exact_link, target)) = Self::lookup_key(&state, &state.symlinks, &src) {
            let exact_link = exact_link.clone();
            let target = target.clone();
            state.symlinks.remove(&exact_link);
            state.symlinks.insert(dst, target);
            return Ok(());
        }
        if let Some((exact_file, mem)) = Self::lookup_key(&state, &state.files, &src) {
            let exact_file = exact_file.clone();
            let mut mem = mem.clone();
            state.next_rev += 1;
            mem.rev = state.next_rev;
            state.files.remove(&exact_file);
            if let Some((old_dst, _)) = Self::lookup_key(&state, &state.files, &dst) {
                let old_dst = old_dst.clone();
                state.files.remove(&old_dst);
            }
            state.files.insert(dst, mem);
            return Ok(());
        }
        if Self::has_dir(&state, &src) {
            let src_clean = Self::clean(&src);
            let moved_dirs: Vec<PathBuf> = state
                .dirs
                .iter()
                .filter(|d| *d == &src_clean || d.starts_with(&src_clean))
                .cloned()
                .collect();
            for old in moved_dirs {
                state.dirs.remove(&old);
                let rel = old.strip_prefix(&src_clean).expect("prefix");
                state.dirs.insert(dst.join(rel));
            }
            let moved_files: Vec<(PathBuf, MemFile)> = state
                .files
                .iter()
                .filter(|(f, _)| f.starts_with(&src_clean))
                .map(|(f, m)| (f.clone(), m.clone()))
                .collect();
            for (old, mem) in moved_files {
                state.files.remove(&old);
                let rel = old.strip_prefix(&src_clean).expect("prefix");
                state.files.insert(dst.join(rel), mem);
            }
            let moved_links: Vec<(PathBuf, PathBuf)> = state
                .symlinks
                .iter()
                .filter(|(l, _)| l.starts_with(&src_clean))
                .map(|(l, t)| (l.clone(), t.clone()))
                .collect();
            for (old, target) in moved_links {
                state.symlinks.remove(&old);
                let rel = old.strip_prefix(&src_clean).expect("prefix");
                state.symlinks.insert(dst.join(rel), target);
            }
            return Ok(());
        }
        Err(Self::make_io_error("ENOENT"))
    }

    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        let mut state = self.state.borrow_mut();
        let target = Self::resolve_path(&state, path, false)?;
        if let Some((k, _)) = Self::lookup_key(&state, &state.symlinks, &target) {
            let k = k.clone();
            state.symlinks.remove(&k);
            return Ok(());
        }
        if let Some((k, _)) = Self::lookup_key(&state, &state.files, &target) {
            let k = k.clone();
            state.files.remove(&k);
            return Ok(());
        }
        Err(Self::make_io_error("ENOENT"))
    }

    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        let mut state = self.state.borrow_mut();
        let target = Self::resolve_path(&state, path, false)?;
        // Removing a symlink removes the link alone, never what it points to.
        if let Some((k, _)) = Self::lookup_key(&state, &state.symlinks, &target) {
            let k = k.clone();
            state.symlinks.remove(&k);
            return Ok(());
        }
        if let Some((k, _)) = Self::lookup_key(&state, &state.files, &target) {
            let k = k.clone();
            state.files.remove(&k);
            return Ok(());
        }
        let target_clean = Self::clean(&target);
        state
            .dirs
            .retain(|d| d != &target_clean && !d.starts_with(&target_clean));
        state.files.retain(|f, _| !f.starts_with(&target_clean));
        state.symlinks.retain(|l, _| !l.starts_with(&target_clean));
        Ok(())
    }

    fn list_dir(&self, path: &Path) -> std::io::Result<Option<Vec<String>>> {
        let state = self.state.borrow();
        let resolved = Self::resolve_path(&state, path, true)?;
        if let Some((_, code)) = Self::lookup_key(&state, &state.read_faults, &resolved) {
            return Err(Self::make_io_error(code));
        }
        if !Self::has_dir(&state, &resolved) {
            return Ok(None);
        }
        let folded_dir = Self::fold_key(&state, &resolved);
        let mut names = BTreeSet::new();
        for dir in &state.dirs {
            if let Some(parent) = dir.parent()
                && Self::fold_key(&state, parent) == folded_dir
                && let Some(name) = dir.file_name()
            {
                names.insert(name.to_string_lossy().into_owned());
            }
        }
        for file in state.files.keys() {
            if let Some(parent) = file.parent()
                && Self::fold_key(&state, parent) == folded_dir
                && let Some(name) = file.file_name()
            {
                names.insert(name.to_string_lossy().into_owned());
            }
        }
        for link in state.symlinks.keys() {
            if let Some(parent) = link.parent()
                && Self::fold_key(&state, parent) == folded_dir
                && let Some(name) = link.file_name()
            {
                names.insert(name.to_string_lossy().into_owned());
            }
        }
        Ok(Some(names.into_iter().collect()))
    }

    fn lstat_kind(&self, path: &Path) -> std::io::Result<Option<FsEntryKind>> {
        let state = self.state.borrow();
        let parent = path.parent().unwrap_or_else(|| Path::new("/"));
        let parent_resolved = match Self::resolve_path(&state, parent, true) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let target = match path.file_name() {
            Some(name) => parent_resolved.join(name),
            None => Self::clean(path),
        };
        if Self::lookup_key(&state, &state.symlinks, &target).is_some() {
            return Ok(Some(FsEntryKind::Symlink));
        }
        if Self::lookup_key(&state, &state.files, &target).is_some() {
            return Ok(Some(FsEntryKind::File));
        }
        if Self::has_dir(&state, &target) {
            return Ok(Some(FsEntryKind::Dir));
        }
        Ok(None)
    }

    fn stat_kind(&self, path: &Path) -> std::io::Result<Option<FsEntryKind>> {
        let state = self.state.borrow();
        let resolved = Self::resolve_path(&state, path, true)?;
        if Self::lookup_key(&state, &state.files, &resolved).is_some() {
            return Ok(Some(FsEntryKind::File));
        }
        if Self::has_dir(&state, &resolved) {
            return Ok(Some(FsEntryKind::Dir));
        }
        Ok(None)
    }

    fn can_enter(&self, path: &Path) -> Result<(), String> {
        let state = self.state.borrow();
        let cleaned = Self::clean(path);
        if let Some((_, code)) = Self::lookup_key(&state, &state.enter_faults, &cleaned) {
            return Err(code.clone());
        }
        if let Ok(resolved) = Self::resolve_path(&state, &cleaned, true)
            && let Some((_, code)) = Self::lookup_key(&state, &state.enter_faults, &resolved)
        {
            return Err(code.clone());
        }
        Ok(())
    }

    fn can_write_dir(&self, path: &Path) -> std::io::Result<()> {
        let state = self.state.borrow();
        let cleaned = Self::clean(path);
        if let Some((_, code)) = Self::lookup_key(&state, &state.write_dir_faults, &cleaned) {
            return Err(Self::make_io_error(code));
        }
        Ok(())
    }

    fn same_directory(&self, a: &Path, b: &Path) -> bool {
        let state = self.state.borrow();
        let Ok(ra) = Self::resolve_path(&state, a, true) else {
            return false;
        };
        let Ok(rb) = Self::resolve_path(&state, b, true) else {
            return false;
        };
        Self::has_dir(&state, &ra)
            && Self::has_dir(&state, &rb)
            && Self::fold_key(&state, &ra) == Self::fold_key(&state, &rb)
    }

    fn ignores_case(&self, _dir: &Path) -> bool {
        self.state.borrow().case_insensitive
    }

    fn file_revision(&self, path: &Path) -> std::io::Result<Option<String>> {
        let state = self.state.borrow();
        if state.revision_disabled {
            return Ok(None);
        }
        let resolved = match Self::resolve_path(&state, path, true) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        Ok(
            Self::lookup_key(&state, &state.files, &resolved)
                .map(|(_, f)| format!("rev:{}", f.rev)),
        )
    }

    fn realpath(&self, path: &Path) -> std::io::Result<Option<PathBuf>> {
        let state = self.state.borrow();
        let resolved = Self::resolve_path(&state, path, true)?;
        if Self::has_dir(&state, &resolved)
            || Self::lookup_key(&state, &state.files, &resolved).is_some()
        {
            return Ok(Some(resolved));
        }
        Ok(None)
    }
}

/// Navigates mutable JSON object/array along `path` to reach the holding `Map`.
fn object_at_mut<'a>(value: &'a mut Value, path: &[String]) -> Option<&'a mut Map<String, Value>> {
    let mut cursor = value;
    for segment in path {
        cursor = match cursor {
            Value::Array(items) => {
                let idx = segment.parse::<usize>().ok()?;
                items.get_mut(idx)?
            }
            Value::Object(map) => map.get_mut(segment)?,
            _ => return None,
        };
    }
    cursor.as_object_mut()
}

/// `data`, what reading `raw` gave, with the keys of every object in the order `raw` holds them and the keys only `data` has after those: a reader lists an object's fields in the order its type declares them, and a file keeps the order it was written in.
#[must_use]
pub fn in_order_of(raw: &Value, data: Value) -> Value {
    match data {
        Value::Array(items) => {
            let given = raw.as_array().map_or(&[][..], Vec::as_slice);
            Value::Array(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| {
                        in_order_of(given.get(index).unwrap_or(&Value::Null), item)
                    })
                    .collect(),
            )
        }
        Value::Object(mut members) => {
            let mut ordered = Map::with_capacity(members.len());
            for (key, given) in raw.as_object().into_iter().flatten() {
                if let Some(member) = members.shift_remove(key) {
                    ordered.insert(key.clone(), in_order_of(given, member));
                }
            }
            for (key, member) in members {
                ordered.insert(key, in_order_of(&Value::Null, member));
            }
            Value::Object(ordered)
        }
        plain => plain,
    }
}

/// Validates `raw`, repeatedly stripping any keys reported as `UnexpectedProperty` (recording them into [`IgnoredKeys`]) so files written by a newer release still load cleanly.
///
/// # Errors
///
/// Returns the remaining validation issues when non-unknown-key problems keep the value invalid.
pub fn strip_unknown_keys_and_parse(
    raw: &Value,
    validate: &dyn Fn(&Value) -> Parsed,
) -> Result<(Value, Vec<IgnoredKeys>), Vec<Issue>> {
    let mut candidate = raw.clone();
    let mut ignored: Vec<IgnoredKeys> = Vec::new();
    for _pass in 0..64 {
        match validate(&candidate) {
            Ok(parsed) => return Ok((in_order_of(&candidate, parsed), ignored)),
            Err(issues) => {
                let unexpected: Vec<Vec<String>> = issues
                    .iter()
                    .filter(|issue| {
                        issue.kind == IssueKind::UnexpectedProperty && !issue.path.is_empty()
                    })
                    .map(|issue| issue.path.clone())
                    .collect();
                if unexpected.is_empty() {
                    return Err(issues);
                }
                let mut removed_any = false;
                for path in unexpected {
                    let Some((key, parent_path)) = path.split_last() else {
                        continue;
                    };
                    let Some(holder) = object_at_mut(&mut candidate, parent_path) else {
                        continue;
                    };
                    let Some(held_value) = holder.shift_remove(key) else {
                        continue;
                    };
                    removed_any = true;
                    match ignored
                        .iter_mut()
                        .find(|entry| entry.path.as_slice() == parent_path)
                    {
                        Some(entry) => {
                            if !entry.keys.iter().any(|k| k == key) {
                                entry.keys.push(key.clone());
                                entry.values.push((key.clone(), held_value));
                            }
                        }
                        None => {
                            ignored.push(IgnoredKeys {
                                path: parent_path.to_vec(),
                                keys: vec![key.clone()],
                                values: vec![(key.clone(), held_value)],
                            });
                        }
                    }
                }
                if !removed_any {
                    return Err(issues);
                }
            }
        }
    }
    validate(&candidate).map(|parsed| (in_order_of(&candidate, parsed), ignored))
}

/// Result of reading a validated configuration JSON file, including any stripped forward-compatible keys and entry insertion orders.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadJsonOutcome {
    pub value: Value,
    pub ignored: Vec<IgnoredKeys>,
    pub entry_order: Vec<String>,
    pub rule_entry_orders: Vec<Vec<String>>,
}

/// Converts [`Ordered`] JSON AST back to plain `serde_json::Value`.
fn ordered_to_value(ordered: &Ordered) -> Value {
    match ordered {
        Ordered::Plain(v) => v.clone(),
        Ordered::Number(n) => crate::numbers::json_number(*n),
        Ordered::Array(items) => Value::Array(items.iter().map(ordered_to_value).collect()),
        Ordered::Object(members) => {
            let mut map = Map::with_capacity(members.len());
            for (k, v) in members {
                map.insert(k.clone(), ordered_to_value(v));
            }
            Value::Object(map)
        }
    }
}

/// `value` as JavaScript writes it with two-space indentation: `JSON.stringify(value, null, 2)`, whose whole numbers carry no fraction.
#[must_use]
pub fn json_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_pretty(&to_ordered(value), 0, &mut out);
    out
}

/// Serializes `value` using JavaScript 2-space pretty formatting and a trailing newline.
#[must_use]
pub fn format_json_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_pretty(&to_ordered(value), 0, &mut out);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Reads raw JSON from `path`, returning `Ok(None)` only when the file is missing.
///
/// # Errors
///
/// Returns `ConfigStoreError::NotJson` for non-JSON content (blank text and a BOM included) or `ConfigStoreError::Io` for system read faults.
pub fn read_raw_json(
    fs: &dyn ConfigFs,
    path: &Path,
) -> Result<Option<(Value, String)>, ConfigStoreError> {
    let Some(text) = fs
        .read_utf8(path)
        .map_err(|err| io_error_with_code(path, fs, err))?
    else {
        return Ok(None);
    };
    match read_json_text(&text) {
        None => Err(ConfigStoreError::NotJson {
            file: path.to_path_buf(),
        }),
        Some(JsonText { value, .. }) => Ok(Some((value, text))),
    }
}

/// Reads and validates a JSON file of the store through `validate`, tolerating forward-compatible unknown keys. Only a file that is not there is `Ok(None)`: one that is blank or holds `null` is damaged.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io` errors.
pub fn read_json_file(
    fs: &dyn ConfigFs,
    path: &Path,
    validate: &dyn Fn(&Value) -> Parsed,
) -> Result<Option<ReadJsonOutcome>, ConfigStoreError> {
    let Some(text) = fs
        .read_utf8(path)
        .map_err(|err| io_error_with_code(path, fs, err))?
    else {
        return Ok(None);
    };
    let read = read_json_text(&text).ok_or_else(|| ConfigStoreError::NotJson {
        file: path.to_path_buf(),
    })?;
    validated(path, read, validate).map(Some)
}

/// Reads and validates a file a launch cascades over, as [`read_json_file`] does, except that one that is blank or holds `null` configures nothing and is `Ok(None)` too.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io` errors.
pub fn read_cascade_file(
    fs: &dyn ConfigFs,
    path: &Path,
    validate: &dyn Fn(&Value) -> Parsed,
) -> Result<Option<ReadJsonOutcome>, ConfigStoreError> {
    let Some(text) = fs
        .read_utf8(path)
        .map_err(|err| io_error_with_code(path, fs, err))?
    else {
        return Ok(None);
    };
    match read_config_text(&text) {
        ConfigRead::Absent => Ok(None),
        ConfigRead::NotJson => Err(ConfigStoreError::NotJson {
            file: path.to_path_buf(),
        }),
        ConfigRead::Value {
            value,
            entry_order,
            rule_entry_orders,
        } => validated(
            path,
            JsonText {
                value,
                entry_order,
                rule_entry_orders,
            },
            validate,
        )
        .map(Some),
    }
}

fn validated(
    path: &Path,
    read: JsonText,
    validate: &dyn Fn(&Value) -> Parsed,
) -> Result<ReadJsonOutcome, ConfigStoreError> {
    let (value, ignored) =
        strip_unknown_keys_and_parse(&read.value, validate).map_err(|issues| {
            ConfigStoreError::Validation {
                file: path.to_path_buf(),
                issues,
            }
        })?;
    note_ignored_keys(&path.to_string_lossy(), &ignored);
    Ok(ReadJsonOutcome {
        value,
        ignored,
        entry_order: read.entry_order,
        rule_entry_orders: read.rule_entry_orders,
    })
}

/// Atomically writes `value` as 2-space formatted JSON with a trailing newline to `path`.
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` when directory creation, write, or rename fails.
pub fn write_json_file_atomic(
    fs: &dyn ConfigFs,
    path: &Path,
    value: &Value,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let text = format_json_pretty(value);
    write_text_atomic(&ConfigStoreFsAdapter(fs), path, &text, pid, token)
        .map_err(|err| io_error_with_code(path, fs, err))
}

/// Atomically writes `text` to `path` as it is, in the same way [`write_json_file_atomic`] writes a document.
///
/// # Errors
///
/// Returns `ConfigStoreError::Io` when directory creation, write, or rename fails.
pub fn write_text_file_atomic(
    fs: &dyn ConfigFs,
    path: &Path,
    text: &str,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    write_text_atomic(&ConfigStoreFsAdapter(fs), path, text, pid, token)
        .map_err(|err| io_error_with_code(path, fs, err))
}

/// Reads an existing configuration JSON file (preserving key order and forward-compatible unknown keys),
/// updates top-level keys (`Some(v)` sets, `None` deletes), validates the merged object with `validate`,
/// restores unknown keys, and writes the result atomically.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io` errors without modifying disk if validation fails.
pub fn patch_json_fields(
    fs: &dyn ConfigFs,
    path: &Path,
    fields: &[(&str, Option<&Value>)],
    validate: &dyn Fn(&Value) -> Parsed,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let existing = fs
        .read_utf8(path)
        .map_err(|err| io_error_with_code(path, fs, err))?;

    let mut members: Vec<(String, Ordered)> = match existing {
        None => Vec::new(),
        Some(ref text) => {
            let read = read_json_text(text).ok_or_else(|| ConfigStoreError::NotJson {
                file: path.to_path_buf(),
            })?;
            strip_unknown_keys_and_parse(&read.value, validate).map_err(|issues| {
                ConfigStoreError::Validation {
                    file: path.to_path_buf(),
                    issues,
                }
            })?;
            match parse_ordered(text) {
                Some(Ordered::Object(m)) => m,
                _ => match to_ordered(&read.value) {
                    Ordered::Object(m) => m,
                    _ => Vec::new(),
                },
            }
        }
    };

    for (key, value) in fields {
        match value {
            Some(v) => {
                let ord = to_ordered(v);
                if let Some(slot) = members.iter_mut().find(|(k, _)| k == key) {
                    slot.1 = ord;
                } else {
                    members.push(((*key).to_owned(), ord));
                }
            }
            None => {
                members.retain(|(k, _)| k != key);
            }
        }
    }

    let merged_value = ordered_to_value(&Ordered::Object(members));
    let (validated, ignored) =
        strip_unknown_keys_and_parse(&merged_value, validate).map_err(|issues| {
            ConfigStoreError::Validation {
                file: path.to_path_buf(),
                issues,
            }
        })?;

    let base_text = format_json_pretty(&validated);
    let mut final_text = if ignored.is_empty() {
        base_text
    } else {
        restore_ignored_text(&base_text, &ignored).unwrap_or(base_text)
    };
    if !final_text.ends_with('\n') {
        final_text.push('\n');
    }

    write_text_atomic(&ConfigStoreFsAdapter(fs), path, &final_text, pid, token)
        .map_err(|err| io_error_with_code(path, fs, err))?;
    Ok(validated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_read_document_keeps_the_order_it_was_written_in() {
        let raw = serde_json::json!({"z": 1, "list": [{"b": 1, "a": 2}], "a": {"y": 1, "x": 2}});
        let read = serde_json::json!({"a": {"added": 0, "x": 2, "y": 1}, "list": [{"a": 2, "b": 1}], "new": true, "z": 1});
        assert_eq!(
            in_order_of(&raw, read).to_string(),
            r#"{"z":1,"list":[{"b":1,"a":2}],"a":{"y":1,"x":2,"added":0},"new":true}"#
        );
    }

    #[test]
    fn ignored_keys_are_put_back_where_their_holder_still_stands() {
        let ignored = [
            IgnoredKeys {
                path: Vec::new(),
                keys: vec!["surprise".to_owned()],
                values: vec![("surprise".to_owned(), serde_json::json!(1))],
            },
            IgnoredKeys {
                path: vec!["gone".to_owned()],
                keys: vec!["lost".to_owned()],
                values: vec![("lost".to_owned(), serde_json::json!(2))],
            },
        ];
        let restored = restore_ignored_keys(serde_json::json!({"a": 1}), &ignored);
        assert_eq!(restored.to_string(), r#"{"a":1,"surprise":1}"#);
    }

    struct Recording {
        calls: RefCell<Vec<String>>,
        fail_rename: bool,
    }

    impl StoreFs for Recording {
        fn write_utf8(&self, path: &Path, _: &str) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("write {}", path.display()));
            Ok(())
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("rename {} {}", from.display(), to.display()));
            if self.fail_rename {
                Err(std::io::Error::other("refused"))
            } else {
                Ok(())
            }
        }
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("mkdir {}", path.display()));
            Ok(())
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("remove {}", path.display()));
            Ok(())
        }
    }

    #[test]
    fn a_write_goes_through_a_sibling_temporary_file() {
        let store = Recording {
            calls: RefCell::new(Vec::new()),
            fail_rename: false,
        };
        write_text_atomic(&store, Path::new("/d/c.json"), "{}", 7, "u").expect("writes");
        assert_eq!(
            *store.calls.borrow(),
            [
                "mkdir /d",
                "write /d/.c.json.7.u.tmp",
                "rename /d/.c.json.7.u.tmp /d/c.json"
            ]
        );
    }

    #[test]
    fn a_failed_rename_removes_the_temporary_file_and_reports_the_error() {
        let store = Recording {
            calls: RefCell::new(Vec::new()),
            fail_rename: true,
        };
        let error =
            write_text_atomic(&store, Path::new("/d/c.json"), "{}", 7, "u").expect_err("fails");
        assert_eq!(error.to_string(), "refused");
        assert_eq!(
            store.calls.borrow().last().map(String::as_str),
            Some("remove /d/.c.json.7.u.tmp")
        );
    }

    #[test]
    fn memory_fs_handles_symlinks_case_folding_revisions_and_faults() {
        let fs = MemoryConfigFs::new();
        fs.create_dir_all(Path::new("/ids/real"))
            .expect("mkdir real");
        fs.write_utf8(Path::new("/ids/real/identity.json"), "{\"name\":\"work\"}")
            .expect("write");
        fs.add_symlink(Path::new("/ids/alias"), Path::new("/ids/real"));

        assert!(fs.same_directory(Path::new("/ids/real"), Path::new("/ids/alias")));
        assert_eq!(
            fs.lstat_kind(Path::new("/ids/alias")).expect("lstat"),
            Some(FsEntryKind::Symlink)
        );
        assert_eq!(
            fs.stat_kind(Path::new("/ids/alias")).expect("stat"),
            Some(FsEntryKind::Dir)
        );
        assert_eq!(
            fs.read_raw(Path::new("/ids/alias/identity.json"))
                .as_deref(),
            Some("{\"name\":\"work\"}")
        );

        // Removing symlink leaves target untouched.
        fs.remove_dir_all(Path::new("/ids/alias"))
            .expect("rm symlink");
        assert!(fs.read_raw(Path::new("/ids/real/identity.json")).is_some());

        let r1 = fs
            .file_revision(Path::new("/ids/real/identity.json"))
            .expect("rev")
            .expect("some");
        fs.write_utf8(Path::new("/ids/real/identity.json"), "{\"name\":\"work2\"}")
            .expect("update");
        let r2 = fs
            .file_revision(Path::new("/ids/real/identity.json"))
            .expect("rev2")
            .expect("some");
        assert_ne!(r1, r2);
    }

    #[test]
    fn strip_unknown_keys_and_patch_json_fields_preserve_ignored_and_distinguish_null_vs_remove() {
        let fs = MemoryConfigFs::new();
        let file = Path::new("/p/profile.json");
        fs.write_utf8(
            file,
            "{\n  \"description\": \"hello\",\n  \"futureFlag\": 42,\n  \"launch\": {\n    \"pause\": true,\n    \"futureNested\": \"x\"\n  }\n}\n",
        )
        .expect("seed");

        let parsed = read_json_file(&fs, file, &crate::config_parse::parse_config_profile)
            .expect("read")
            .expect("present");
        assert!(parsed.value.get("futureFlag").is_none());
        assert_eq!(parsed.ignored.len(), 2);

        // Patch: update description and remove launch; unknown root key `futureFlag` is restored!
        patch_json_fields(
            &fs,
            file,
            &[
                ("description", Some(&Value::String("updated".to_owned()))),
                ("launch", None),
            ],
            &crate::config_parse::parse_config_profile,
            9,
            "t1",
        )
        .expect("patch");

        let disk = fs.read_raw(file).expect("disk");
        let raw_val: Value = serde_json::from_str(&disk).expect("valid json");
        assert_eq!(raw_val["description"], "updated");
        assert_eq!(raw_val["futureFlag"], 42);
        assert!(raw_val.get("launch").is_none());

        // NotJson summary never leaks file path or secret token text.
        let bad = Path::new("/p/bad.json");
        fs.write_utf8(bad, concat!("sk-", "ant-not-json-secret"))
            .expect("seed bad");
        let err = read_json_file(&fs, bad, &crate::config_parse::parse_config_profile)
            .expect_err("not json");
        assert_eq!(err.fault_summary(), "not valid JSON");
    }
}
