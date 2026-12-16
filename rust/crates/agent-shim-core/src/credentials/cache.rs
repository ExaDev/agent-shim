//! Credential cache schemas, TTL/freshness evaluation, owner-isolated file
//! cache storage, and status formatting.

use std::cell::Cell;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::canonical_json::write_string;
use crate::config_store::ConfigFs;
use crate::names::is_stored_name;
use crate::numbers::js_number_string;
use crate::paths::LayoutPaths;
use crate::stores::identities::cache_file_name_for;

use super::CredentialSource;

/// Keychain service name holding cached credentials on macOS (one item per owner).
pub const KEYCHAIN_CACHE_SERVICE: &str = "agent-shim-credential-cache";

/// Exit code returned by `security` when an item is absent (`errSecItemNotFound`).
pub const KEYCHAIN_ITEM_NOT_FOUND_STATUS: i32 = 44;

const CACHE_DIR_NAME: &str = "credential-cache";
const TEMP_PREFIX: &str = ".tmp-";

const MS_PER_SECOND: u64 = 1_000;
const MS_PER_MINUTE: u64 = 60_000;
const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: u64 = 86_400_000;

/// Backing store selected for credential caching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialCacheStore {
    File,
    Keychain,
}

impl CredentialCacheStore {
    /// Lowercase store name matching the schema (`"file"` or `"keychain"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Keychain => "keychain",
        }
    }
}

impl fmt::Display for CredentialCacheStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Cache configuration attached to an identity or provider `credential` block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CredentialCacheConfig {
    /// Positive duration string (`<positive-int>[smhd]`), or `None` for no expiry.
    pub ttl: Option<String>,
    /// Store override (`"file"` or `"keychain"`), or platform default when `None`.
    pub store: Option<CredentialCacheStore>,
}

impl CredentialCacheConfig {
    /// Converts this config block into a JSON object matching the schema.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(ref ttl) = self.ttl {
            obj.insert("ttl".to_owned(), Value::String(ttl.clone()));
        }
        if let Some(store) = self.store {
            obj.insert("store".to_owned(), Value::String(store.as_str().to_owned()));
        }
        Value::Object(obj)
    }
}

/// A cached credential entry as persisted in the file or Keychain store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedCredential {
    /// Owner key recorded inside the file store (`"identity <id>"` / `"provider <name>"`).
    pub owner: Option<String>,
    /// Resolved non-empty token string.
    pub token: String,
    /// Epoch milliseconds when `token` was fetched.
    pub fetched_at: u64,
    /// Non-secret credential source descriptor that produced `token`.
    pub source: CredentialSource,
}

fn push_json_str(out: &mut String, s: &str) {
    write_string(s, out);
}

fn push_entry_fields(out: &mut String, entry: &CachedCredential) {
    out.push_str("\"token\":");
    push_json_str(out, &entry.token);
    out.push_str(",\"fetchedAt\":");
    out.push_str(&entry.fetched_at.to_string());
    out.push_str(",\"source\":");
    out.push_str(&entry.source.to_compact_json());
}

/// `entry` serialized without an `owner` field (for Keychain storage or `identity_entry_after_owner`).
#[must_use]
pub fn serialised_without_owner(entry: &CachedCredential) -> String {
    let mut out = String::from("{");
    push_entry_fields(&mut out, entry);
    out.push('}');
    out
}

/// `entry` serialized for the file store with `owner` recorded first (`{"owner":...,...}`).
#[must_use]
pub fn serialised_for(entry: &CachedCredential, owner: &str) -> String {
    let mut out = String::from("{\"owner\":");
    push_json_str(&mut out, owner);
    out.push(',');
    push_entry_fields(&mut out, entry);
    out.push('}');
    out
}

/// Tail of `serialised_without_owner(entry)` after the opening `{`, so prepending
/// `{"owner":"identity <id>",` matches `serialised_for` byte-for-byte.
#[must_use]
pub fn identity_entry_after_owner(entry: &CachedCredential) -> String {
    let json = serialised_without_owner(entry);
    json.strip_prefix('{').unwrap_or(&json).to_owned()
}

/// Exact serialized payload stored by `store` for `owner`.
#[must_use]
pub fn stored_entry(store: CredentialCacheStore, entry: &CachedCredential, owner: &str) -> String {
    match store {
        CredentialCacheStore::File => serialised_for(entry, owner),
        CredentialCacheStore::Keychain => serialised_without_owner(entry),
    }
}

fn json_nonneg_int(value: &Value) -> Option<u64> {
    let num = value.as_number()?;
    if let Some(u) = num.as_u64() {
        return Some(u);
    }
    let f = num.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
        return js_number_string(f).parse::<u64>().ok();
    }
    None
}

fn json_positive_int(value: &Value) -> Option<u64> {
    json_nonneg_int(value).filter(|n| *n >= 1)
}

fn validate_optional_command_fields(obj: &Map<String, Value>) -> bool {
    if let Some(inter) = obj.get("interactive")
        && !inter.is_boolean()
    {
        return false;
    }
    if let Some(timeout) = obj.get("timeoutMs")
        && json_positive_int(timeout).is_none()
    {
        return false;
    }
    true
}

pub(crate) fn parse_credential_source(value: &Value) -> Option<CredentialSource> {
    let obj = value.as_object()?;
    if let Some(env_val) = obj.get("env") {
        if obj.len() != 1 {
            return None;
        }
        let name = env_val.as_str().filter(|s| !s.is_empty())?;
        return Some(CredentialSource::Env {
            env: name.to_owned(),
        });
    }
    if let Some(file_val) = obj.get("file") {
        if obj.len() != 1 {
            return None;
        }
        let path = file_val
            .as_str()
            .filter(|s| s.starts_with("~/") || s.starts_with('/'))?;
        return Some(CredentialSource::File {
            file: path.to_owned(),
        });
    }
    if let Some(cmd_val) = obj.get("command") {
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "command" | "interactive" | "timeoutMs"))
            || !validate_optional_command_fields(obj)
        {
            return None;
        }
        let arr = cmd_val.as_array().filter(|a| !a.is_empty())?;
        let mut argv = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let s = item.as_str()?;
            if idx == 0 && s.is_empty() {
                return None;
            }
            argv.push(s.to_owned());
        }
        return Some(CredentialSource::Command {
            command: argv,
            interactive: obj.get("interactive").and_then(Value::as_bool),
            timeout_ms: obj.get("timeoutMs").and_then(json_positive_int),
        });
    }
    if let Some(op_val) = obj.get("op") {
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "op" | "interactive" | "timeoutMs"))
            || !validate_optional_command_fields(obj)
        {
            return None;
        }
        let reference = op_val.as_str().filter(|s| s.starts_with("op://"))?;
        return Some(CredentialSource::Op {
            op: reference.to_owned(),
            interactive: obj.get("interactive").and_then(Value::as_bool),
            timeout_ms: obj.get("timeoutMs").and_then(json_positive_int),
        });
    }
    if let Some(kc_val) = obj.get("keychain") {
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "keychain" | "interactive" | "timeoutMs"))
            || !validate_optional_command_fields(obj)
        {
            return None;
        }
        let kc = kc_val.as_object()?;
        if !kc
            .keys()
            .all(|k| matches!(k.as_str(), "service" | "account"))
        {
            return None;
        }
        let service = kc.get("service")?.as_str().filter(|s| !s.is_empty())?;
        let account = match kc.get("account") {
            Some(v) => Some(v.as_str().filter(|s| !s.is_empty())?.to_owned()),
            None => None,
        };
        return Some(CredentialSource::Keychain {
            keychain: super::CredentialKeychainSpec {
                service: service.to_owned(),
                account,
            },
            interactive: obj.get("interactive").and_then(Value::as_bool),
            timeout_ms: obj.get("timeoutMs").and_then(json_positive_int),
        });
    }
    if let Some(lit_val) = obj.get("literal")
        && obj.len() == 1
    {
        let literal = lit_val.as_str().filter(|s| !s.is_empty())?;
        return Some(CredentialSource::Literal {
            literal: literal.to_owned(),
        });
    }
    None
}

/// Parses raw JSON as a [`CachedCredential`] with strict schema validation.
/// Returns `None` on malformed JSON, wrong types, non-integer `fetchedAt`, empty `token`/`owner`,
/// invalid `source`, or unknown keys.
#[must_use]
pub fn parse_cached_credential(raw: &str) -> Option<CachedCredential> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "token" | "fetchedAt" | "source" | "owner"))
    {
        return None;
    }
    let token = obj.get("token")?.as_str().filter(|s| !s.is_empty())?;
    let fetched_at = json_nonneg_int(obj.get("fetchedAt")?)?;
    let source = parse_credential_source(obj.get("source")?)?;
    let owner = match obj.get("owner") {
        Some(v) => Some(v.as_str().filter(|s| !s.is_empty())?.to_owned()),
        None => None,
    };
    Some(CachedCredential {
        owner,
        token: token.to_owned(),
        fetched_at,
        source,
    })
}

/// Parses `raw` as a [`CachedCredential`] only if its recorded `owner` is absent (legacy entry)
/// or matches `owner`. Prevents lossy filenames from exposing another owner's token.
#[must_use]
pub fn entry_for_owner(raw: &str, owner: &str) -> Option<CachedCredential> {
    let entry = parse_cached_credential(raw)?;
    if let Some(ref recorded) = entry.owner
        && recorded != owner
    {
        return None;
    }
    Some(entry)
}

/// Whether `first` and `second` map to the same cache filename on case-insensitive filesystems.
#[must_use]
pub fn shares_cache_file(first: &str, second: &str) -> bool {
    cache_file_name_for(first).eq_ignore_ascii_case(&cache_file_name_for(second))
}

/// Whether `parsed` is recorded for a distinct owner of the same kind (`"identity "` or
/// `"provider "`) that collides on `cache_file_name_for`, so removing `owner` must preserve it.
#[must_use]
pub fn is_readable_by_another_owner(parsed: &CachedCredential, owner: &str) -> bool {
    let Some(ref recorded) = parsed.owner else {
        return false;
    };
    if recorded == owner {
        return false;
    }
    let prefix = if owner.starts_with("provider ") {
        "provider "
    } else {
        "identity "
    };
    let Some(rest) = recorded.strip_prefix(prefix) else {
        return false;
    };
    is_stored_name(rest) && shares_cache_file(recorded, owner)
}

/// Arguments for macOS `security` to delete the Keychain cache entry for `owner`.
#[must_use]
pub fn keychain_cache_delete_args(owner: &str) -> Vec<String> {
    vec![
        "delete-generic-password".to_owned(),
        "-s".to_owned(),
        KEYCHAIN_CACHE_SERVICE.to_owned(),
        "-a".to_owned(),
        owner.to_owned(),
    ]
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn is_uuid_or_counter(s: &str) -> bool {
    // Accepts UUIDs (`8-4-4-4-12` lower hex) produced by Node/Rust or numeric counters `.tmp-<pid>-<n>`.
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts
            .first()
            .is_some_and(|p| p.len() == 8 && is_lower_hex(p))
        && parts
            .get(1)
            .is_some_and(|p| p.len() == 4 && is_lower_hex(p))
        && parts
            .get(2)
            .is_some_and(|p| p.len() == 4 && is_lower_hex(p))
        && parts
            .get(3)
            .is_some_and(|p| p.len() == 4 && is_lower_hex(p))
        && parts
            .get(4)
            .is_some_and(|p| p.len() == 12 && is_lower_hex(p))
}

fn temp_file_pid(entry: &str) -> Option<u32> {
    if let Some(rest) = entry.strip_prefix(TEMP_PREFIX)
        && let Some((pid_str, suffix)) = rest.split_once('-')
        && !pid_str.is_empty()
        && pid_str.bytes().all(|b| b.is_ascii_digit())
        && is_uuid_or_counter(suffix)
    {
        return pid_str.parse::<u32>().ok();
    }
    if let Some(stem) = entry.strip_suffix(".tmp")
        && let Some((prefix, pid_str)) = stem.rsplit_once('.')
        && prefix.ends_with(".json")
        && prefix.len() > ".json".len()
        && !pid_str.is_empty()
        && pid_str.bytes().all(|b| b.is_ascii_digit())
    {
        return pid_str.parse::<u32>().ok();
    }
    None
}

/// Whether `entry` in `credential-cache/` is an abandoned temporary file whose writer PID is dead.
#[must_use]
pub fn is_abandoned_temp_file(entry: &str, pid_is_running: &dyn Fn(u32) -> bool) -> bool {
    temp_file_pid(entry).is_some_and(|pid| !pid_is_running(pid))
}

/// Returns whether `ttl` matches `^[1-9][0-9]*[smhd]$`.
#[must_use]
pub fn is_valid_ttl(ttl: &str) -> bool {
    let bytes = ttl.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let Some(&unit) = bytes.last() else {
        return false;
    };
    if !matches!(unit, b's' | b'm' | b'h' | b'd') {
        return false;
    }
    let digits = &bytes[..bytes.len() - 1];
    digits.first().is_some_and(|d| matches!(d, b'1'..=b'9'))
        && digits.iter().all(u8::is_ascii_digit)
}

/// Converts `cache.ttl` (e.g. `"12h"`) into milliseconds, or `Ok(None)` when absent.
///
/// # Errors
///
/// Returns an error if `cache.ttl` does not have a valid positive integer and unit in `[smhd]`.
pub fn ttl_ms(cache: &CredentialCacheConfig) -> Result<Option<u64>, String> {
    let Some(ref ttl) = cache.ttl else {
        return Ok(None);
    };
    if !is_valid_ttl(ttl) {
        return Err(format!(
            "credential cache ttl \"{ttl}\" has no recognised unit"
        ));
    }
    let (digits, unit) = ttl.split_at(ttl.len() - 1);
    let multiplier = match unit {
        "s" => MS_PER_SECOND,
        "m" => MS_PER_MINUTE,
        "h" => MS_PER_HOUR,
        "d" => MS_PER_DAY,
        _ => {
            return Err(format!(
                "credential cache ttl \"{ttl}\" has no recognised unit"
            ));
        }
    };
    let count: u64 = digits
        .parse()
        .map_err(|_| format!("credential cache ttl \"{ttl}\" has no recognised unit"))?;
    count
        .checked_mul(multiplier)
        .ok_or_else(|| format!("credential cache ttl \"{ttl}\" overflows millisecond range"))
        .map(Some)
}

/// Effective store selected by `cache` on this platform (`keychain` on macOS by default, `file` otherwise).
#[must_use]
pub fn effective_store(cache: &CredentialCacheConfig, is_macos: bool) -> CredentialCacheStore {
    cache.store.unwrap_or(if is_macos {
        CredentialCacheStore::Keychain
    } else {
        CredentialCacheStore::File
    })
}

/// Whether `entry` is still within `cache.ttl` at `now_ms`.
/// An entry timestamped in the future (`entry.fetched_at > now_ms`) is treated as expired.
///
/// # Errors
///
/// Returns an error if `cache.ttl` is invalid.
pub fn is_fresh(
    entry: &CachedCredential,
    cache: &CredentialCacheConfig,
    now_ms: u64,
) -> Result<bool, String> {
    let limit = ttl_ms(cache)?;
    if entry.fetched_at > now_ms {
        return Ok(false);
    }
    Ok(limit.is_none_or(|l| now_ms - entry.fetched_at < l))
}

/// Elapsed age of `entry` at `now_ms` (clamped at zero for future timestamps).
#[must_use]
pub const fn cache_age_ms(entry: &CachedCredential, now_ms: u64) -> u64 {
    now_ms.saturating_sub(entry.fetched_at)
}

/// Formats a millisecond duration as `<m>m`, `<h>h`, or `<d>d` matching `src/usage/preflight.ts`.
#[must_use]
pub fn format_age(ms: u64) -> String {
    let (amount, unit) = format_age_parts(ms);
    format!("{amount}{unit}")
}

const fn format_age_parts(ms: u64) -> (u64, char) {
    let minutes = ms / MS_PER_MINUTE;
    if minutes < 60 {
        return (minutes, 'm');
    }
    let hours = minutes / 60;
    if hours < 24 {
        return (hours, 'h');
    }
    (hours / 24, 'd')
}

/// Backing store port for cached credentials.
pub trait CredentialCachePort {
    /// Reads the cached entry for `owner` from `store`, returning `Ok(None)` when absent or unreadable-as-JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the store itself cannot be accessed (e.g., `keychain` requested on non-macOS).
    fn read(
        &self,
        store: CredentialCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredential>, String>;

    /// Writes `entry` for `owner` to `store`.
    ///
    /// # Errors
    ///
    /// Returns an error when the store write fails.
    fn write(
        &self,
        store: CredentialCacheStore,
        owner: &str,
        entry: &CachedCredential,
    ) -> Result<(), String>;

    /// Removes the cached entry for `owner` from `store` (when not owned by another colliding key).
    ///
    /// # Errors
    ///
    /// Returns an error when deletion fails.
    fn remove(&self, store: CredentialCacheStore, owner: &str) -> Result<(), String>;
}

/// Cache environment injected during credential resolution and status checks.
pub struct CredentialCacheEnv<'a> {
    pub port: &'a dyn CredentialCachePort,
    pub is_macos: bool,
    pub now_ms: &'a dyn Fn() -> u64,
}

/// Human-facing state of a cached credential without exposing its secret token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CachedCredentialState {
    Empty {
        store: CredentialCacheStore,
    },
    Unreadable {
        store: CredentialCacheStore,
        reason: String,
    },
    Present {
        store: CredentialCacheStore,
        fresh: bool,
        age_ms: u64,
        expires_in_ms: Option<i64>,
    },
}

/// Inspects the credential cache for `owner` without returning the token value.
#[must_use]
pub fn describe_cached_credential(
    port: &dyn CredentialCachePort,
    is_macos: bool,
    owner: &str,
    cache: &CredentialCacheConfig,
    now_ms: u64,
) -> CachedCredentialState {
    let store = effective_store(cache, is_macos);
    let entry = match port.read(store, owner) {
        Ok(Some(e)) => e,
        Ok(None) => return CachedCredentialState::Empty { store },
        Err(reason) => return CachedCredentialState::Unreadable { store, reason },
    };
    let limit = match ttl_ms(cache) {
        Ok(l) => l,
        Err(reason) => return CachedCredentialState::Unreadable { store, reason },
    };
    let age_ms = cache_age_ms(&entry, now_ms);
    let fresh = is_fresh(&entry, cache, now_ms).unwrap_or(false);
    let expires_in_ms = limit.map(|l| {
        let l_i64 = i64::try_from(l).unwrap_or(i64::MAX);
        let age_i64 = i64::try_from(age_ms).unwrap_or(i64::MAX);
        l_i64.saturating_sub(age_i64)
    });
    CachedCredentialState::Present {
        store,
        fresh,
        age_ms,
        expires_in_ms,
    }
}

/// Formats a [`CachedCredentialState`] onto one line for `check` and `doctor`.
#[must_use]
pub fn format_cached_credential_state(state: &CachedCredentialState) -> String {
    match state {
        CachedCredentialState::Empty { store } => {
            format!("no cached entry in the {store} store yet")
        }
        CachedCredentialState::Unreadable { store, reason } => {
            format!("the {store} store cannot be read here: {reason}")
        }
        CachedCredentialState::Present {
            fresh,
            age_ms,
            expires_in_ms,
            ..
        } => {
            if !fresh && (expires_in_ms.is_none() || *expires_in_ms > Some(0)) {
                return "cached with a timestamp in the future, treated as expired".to_owned();
            }
            let age = format!("cached {} ago", format_age(*age_ms));
            match expires_in_ms {
                None => format!("{age}, no expiry"),
                Some(exp) if *fresh => {
                    format!("{age}, expires in {}", format_age(exp.unsigned_abs()))
                }
                Some(exp) => {
                    format!("{age}, expired {} ago", format_age(exp.unsigned_abs()))
                }
            }
        }
    }
}

/// Requested change to an identity or provider credential cache block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CredentialCacheRequest {
    /// `Some(false)` removes the cache; `Some(true)` enables caching.
    pub enabled: Option<bool>,
    pub ttl: Option<String>,
    pub store: Option<CredentialCacheStore>,
}

/// Result of merging a [`CredentialCacheRequest`] over an existing cache configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheMergeOutcome {
    Unchanged,
    Remove,
    Set(CredentialCacheConfig),
}

/// Merges `request` over `existing`, validating any resulting `ttl`.
///
/// # Errors
///
/// Returns a user-facing validation error if the resulting `ttl` does not match `^[1-9][0-9]*[smhd]$`.
pub fn merge_credential_cache(
    request: &CredentialCacheRequest,
    existing: Option<&CredentialCacheConfig>,
) -> Result<CacheMergeOutcome, String> {
    if request.enabled == Some(false) {
        return Ok(CacheMergeOutcome::Remove);
    }
    if request.ttl.is_none() && request.store.is_none() && request.enabled != Some(true) {
        return Ok(CacheMergeOutcome::Unchanged);
    }
    let next = CredentialCacheConfig {
        ttl: request
            .ttl
            .clone()
            .or_else(|| existing.and_then(|e| e.ttl.clone())),
        store: request.store.or_else(|| existing.and_then(|e| e.store)),
    };
    if let Some(ref ttl) = next.ttl
        && !is_valid_ttl(ttl)
    {
        return Err(format!(
            "Invalid cache ttl \"{ttl}\": expected a positive integer followed by s, m, h, or d"
        ));
    }
    Ok(CacheMergeOutcome::Set(next))
}

/// Owner-isolated file-store implementation of [`CredentialCachePort`] over [`ConfigFs`].
///
/// Refuses [`CredentialCacheStore::Keychain`] so callers on non-macOS (or pure tests without
/// a Keychain adapter) receive the same error message as TypeScript's `requireKeychain`.
pub struct FileCredentialCache<'a> {
    fs: &'a dyn ConfigFs,
    paths: &'a LayoutPaths,
    pid: u32,
    seq: Cell<u64>,
    pid_is_running: &'a dyn Fn(u32) -> bool,
}

impl<'a> FileCredentialCache<'a> {
    /// Constructs a [`FileCredentialCache`] storing entries under `<root>/credential-cache`.
    #[must_use]
    pub const fn new(
        fs: &'a dyn ConfigFs,
        paths: &'a LayoutPaths,
        pid: u32,
        pid_is_running: &'a dyn Fn(u32) -> bool,
    ) -> Self {
        Self {
            fs,
            paths,
            pid,
            seq: Cell::new(0),
            pid_is_running,
        }
    }

    fn dir(&self) -> PathBuf {
        Path::new(&self.paths.root).join(CACHE_DIR_NAME)
    }

    fn file_path(&self, owner: &str) -> PathBuf {
        self.dir().join(cache_file_name_for(owner))
    }

    fn next_temp_path(&self, dir: &Path) -> PathBuf {
        let next = self.seq.get().wrapping_add(1);
        self.seq.set(next);
        dir.join(format!("{TEMP_PREFIX}{}-{next}", self.pid))
    }

    fn sweep_abandoned_temps(&self, dir: &Path) -> Result<(), String> {
        let entries = match self.fs.list_dir(dir) {
            Ok(Some(list)) => list,
            Ok(None) => return Ok(()),
            Err(err) => {
                if self.fs.fault_code(&err).as_deref() == Some("ENOENT") {
                    return Ok(());
                }
                return Err(err.to_string());
            }
        };
        for entry in entries {
            if is_abandoned_temp_file(&entry, self.pid_is_running) {
                let _ = self.fs.remove_file(&dir.join(&entry));
            }
        }
        Ok(())
    }
}

impl CredentialCachePort for FileCredentialCache<'_> {
    fn read(
        &self,
        store: CredentialCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredential>, String> {
        if store == CredentialCacheStore::Keychain {
            return Err(
                "the keychain credential store needs macOS; use --credential-cache-store file"
                    .to_owned(),
            );
        }
        let Ok(Some(raw)) = self.fs.read_utf8(&self.file_path(owner)) else {
            return Ok(None);
        };
        Ok(entry_for_owner(&raw, owner))
    }

    fn write(
        &self,
        store: CredentialCacheStore,
        owner: &str,
        entry: &CachedCredential,
    ) -> Result<(), String> {
        if store == CredentialCacheStore::Keychain {
            return Err(
                "the keychain credential store needs macOS; use --credential-cache-store file"
                    .to_owned(),
            );
        }
        let dir = self.dir();
        self.fs
            .create_dir_private(&dir)
            .map_err(|err| err.to_string())?;
        self.sweep_abandoned_temps(&dir)?;
        let target = self.file_path(owner);
        let temp = self.next_temp_path(&dir);
        let serialised = stored_entry(CredentialCacheStore::File, entry, owner);
        self.fs
            .write_private(&temp, &serialised, false)
            .map_err(|err| err.to_string())?;
        let renamed = self.fs.rename(&temp, &target);
        let _ = self.fs.remove_file(&temp);
        renamed.map_err(|err| err.to_string())
    }

    fn remove(&self, store: CredentialCacheStore, owner: &str) -> Result<(), String> {
        if store == CredentialCacheStore::Keychain {
            return Err(
                "the keychain credential store needs macOS; use --credential-cache-store file"
                    .to_owned(),
            );
        }
        let dir = self.dir();
        self.sweep_abandoned_temps(&dir)?;
        let target = self.file_path(owner);
        let Ok(Some(raw)) = self.fs.read_utf8(&target) else {
            return Ok(());
        };
        let keep = parse_cached_credential(&raw)
            .is_some_and(|parsed| is_readable_by_another_owner(&parsed, owner));
        if !keep {
            self.fs
                .remove_file(&target)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }
}
