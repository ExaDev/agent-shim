//! OS-free credential resolution, secret-free summaries, cache integration, and
//! login lending grant evaluation.

pub mod cache;
pub mod lending;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::canonical_json::write_string;
use cache::{CredentialCacheConfig, CredentialCacheEnv, effective_store, is_fresh};

/// Exit status returned when a selected provider or identity has no usable credential (`EX_USAGE`).
pub const CREDENTIAL_UNAVAILABLE_EXIT: i32 = 64;

/// Default timeout in milliseconds for non-interactive credential commands.
pub const CREDENTIAL_COMMAND_TIMEOUT_MS: u64 = 10_000;

/// Default timeout in milliseconds for interactive credential commands.
pub const CREDENTIAL_INTERACTIVE_TIMEOUT_MS: u64 = 120_000;

/// POSIX group and other permission bits (`0o077`): refused on secret files.
pub const GROUP_OTHER_PERMISSION_BITS: u32 = 0o077;

const PERMISSION_BITS: u32 = 0o777;

/// Prefix of Go keyring base64-wrapped secret payloads.
pub const GO_KEYRING_BASE64_PREFIX: &str = "go-keyring-base64:";

const NO_PERSON_REASON: &str =
    "needs a person to approve it, but there is no terminal or desktop session";

/// Which environment variable / HTTP auth header receives a resolved token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CredentialTarget {
    #[default]
    Bearer,
    ApiKey,
    OauthToken,
}

impl CredentialTarget {
    /// Wire string matching the schema (`"bearer"`, `"apiKey"`, `"oauthToken"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::ApiKey => "apiKey",
            Self::OauthToken => "oauthToken",
        }
    }
}

/// Child-process credential environment variables produced by [`credential_variables`].
/// A `Some` variable is set to the resolved token; `None` indicates the caller must unset it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialEnvVars {
    pub anthropic_auth_token: Option<String>,
    pub anthropic_api_key: Option<String>,
    pub claude_code_oauth_token: Option<String>,
}

/// Maps `target` + `token` to `(ANTHROPIC_AUTH_TOKEN, ANTHROPIC_API_KEY, CLAUDE_CODE_OAUTH_TOKEN)`,
/// setting the target variable to `Some(token)` and marking the other two as `None` (unset).
#[must_use]
pub fn credential_variables(target: CredentialTarget, token: &str) -> CredentialEnvVars {
    CredentialEnvVars {
        anthropic_auth_token: (target == CredentialTarget::Bearer).then(|| token.to_owned()),
        anthropic_api_key: (target == CredentialTarget::ApiKey).then(|| token.to_owned()),
        claude_code_oauth_token: (target == CredentialTarget::OauthToken).then(|| token.to_owned()),
    }
}

/// Service/account locator inside a Keychain credential source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialKeychainSpec {
    pub service: String,
    pub account: Option<String>,
}

/// Single ordered credential source configured on an identity or provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialSource {
    Env {
        env: String,
    },
    File {
        file: String,
    },
    Command {
        command: Vec<String>,
        interactive: Option<bool>,
        timeout_ms: Option<u64>,
    },
    Op {
        op: String,
        interactive: Option<bool>,
        timeout_ms: Option<u64>,
    },
    Keychain {
        keychain: CredentialKeychainSpec,
        interactive: Option<bool>,
        timeout_ms: Option<u64>,
    },
    Literal {
        literal: String,
    },
}

fn push_opt_cmd_fields(out: &mut String, interactive: Option<bool>, timeout_ms: Option<u64>) {
    if let Some(inter) = interactive {
        out.push_str(",\"interactive\":");
        out.push_str(if inter { "true" } else { "false" });
    }
    if let Some(ms) = timeout_ms {
        out.push_str(",\"timeoutMs\":");
        out.push_str(&ms.to_string());
    }
}

impl CredentialSource {
    /// Serializes this source to compact JSON matching schema field order.
    #[must_use]
    pub fn to_compact_json(&self) -> String {
        let mut out = String::from("{");
        match self {
            Self::Env { env } => {
                out.push_str("\"env\":");
                write_string(env, &mut out);
            }
            Self::File { file } => {
                out.push_str("\"file\":");
                write_string(file, &mut out);
            }
            Self::Command {
                command,
                interactive,
                timeout_ms,
            } => {
                out.push_str("\"command\":[");
                for (i, item) in command.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(item, &mut out);
                }
                out.push(']');
                push_opt_cmd_fields(&mut out, *interactive, *timeout_ms);
            }
            Self::Op {
                op,
                interactive,
                timeout_ms,
            } => {
                out.push_str("\"op\":");
                write_string(op, &mut out);
                push_opt_cmd_fields(&mut out, *interactive, *timeout_ms);
            }
            Self::Keychain {
                keychain,
                interactive,
                timeout_ms,
            } => {
                out.push_str("\"keychain\":{\"service\":");
                write_string(&keychain.service, &mut out);
                if let Some(ref account) = keychain.account {
                    out.push_str(",\"account\":");
                    write_string(account, &mut out);
                }
                out.push('}');
                push_opt_cmd_fields(&mut out, *interactive, *timeout_ms);
            }
            Self::Literal { literal } => {
                out.push_str("\"literal\":");
                write_string(literal, &mut out);
            }
        }
        out.push('}');
        out
    }

    /// Converts this source into a [`serde_json::Value`].
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::from_str(&self.to_compact_json()).unwrap_or(Value::Null)
    }
}

/// Credential block configured on an identity or provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialBlock {
    pub target: Option<CredentialTarget>,
    pub sources: Vec<CredentialSource>,
    pub cache: Option<CredentialCacheConfig>,
}

/// Secret-free summary of a single [`CredentialSource`] for `check`, `doctor`, and JSON output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialSourceSummary {
    Env {
        variable: String,
    },
    File {
        path: String,
    },
    Command {
        program: String,
    },
    Op {
        reference: String,
    },
    Keychain {
        service: String,
        account: Option<String>,
    },
    Literal,
}

impl CredentialSourceSummary {
    /// Converts this secret-free source summary to its wire JSON representation.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        match self {
            Self::Env { variable } => {
                obj.insert("kind".to_owned(), Value::String("env".to_owned()));
                obj.insert("variable".to_owned(), Value::String(variable.clone()));
            }
            Self::File { path } => {
                obj.insert("kind".to_owned(), Value::String("file".to_owned()));
                obj.insert("path".to_owned(), Value::String(path.clone()));
            }
            Self::Command { program } => {
                obj.insert("kind".to_owned(), Value::String("command".to_owned()));
                obj.insert("program".to_owned(), Value::String(program.clone()));
            }
            Self::Op { reference } => {
                obj.insert("kind".to_owned(), Value::String("op".to_owned()));
                obj.insert("reference".to_owned(), Value::String(reference.clone()));
            }
            Self::Keychain { service, account } => {
                obj.insert("kind".to_owned(), Value::String("keychain".to_owned()));
                obj.insert("service".to_owned(), Value::String(service.clone()));
                if let Some(acct) = account {
                    obj.insert("account".to_owned(), Value::String(acct.clone()));
                }
            }
            Self::Literal => {
                obj.insert("kind".to_owned(), Value::String("literal".to_owned()));
            }
        }
        Value::Object(obj)
    }
}

/// Secret-free summary of a [`CredentialBlock`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialSummary {
    pub target: CredentialTarget,
    pub sources: Vec<CredentialSourceSummary>,
    pub cache: Option<CredentialCacheConfig>,
}

impl CredentialSummary {
    /// Converts this summary to its wire JSON object without leaking any secrets.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "target".to_owned(),
            Value::String(self.target.as_str().to_owned()),
        );
        obj.insert(
            "sources".to_owned(),
            Value::Array(
                self.sources
                    .iter()
                    .map(CredentialSourceSummary::to_json)
                    .collect(),
            ),
        );
        if let Some(ref cache) = self.cache {
            obj.insert("cache".to_owned(), cache.to_json());
        }
        Value::Object(obj)
    }
}

/// Command argv compiled from a command-backed source (`command`, `op`, or `keychain`), or `None`
/// for `env`, `file`, and `literal` sources.
#[must_use]
pub fn command_argv(source: &CredentialSource) -> Option<Vec<String>> {
    match source {
        CredentialSource::Command { command, .. } => Some(command.clone()),
        CredentialSource::Op { op, .. } => {
            Some(vec!["op".to_owned(), "read".to_owned(), op.clone()])
        }
        CredentialSource::Keychain { keychain, .. } => {
            let mut argv = vec![
                "security".to_owned(),
                "find-generic-password".to_owned(),
                "-s".to_owned(),
                keychain.service.clone(),
            ];
            if let Some(ref account) = keychain.account {
                argv.push("-a".to_owned());
                argv.push(account.clone());
            }
            argv.push("-w".to_owned());
            Some(argv)
        }
        CredentialSource::Env { .. }
        | CredentialSource::File { .. }
        | CredentialSource::Literal { .. } => None,
    }
}

/// Whether `source` expects a person present to approve an interactive prompt.
#[must_use]
pub fn is_interactive_source(source: &CredentialSource, env: &BTreeMap<String, String>) -> bool {
    match source {
        CredentialSource::Command { interactive, .. }
        | CredentialSource::Keychain { interactive, .. } => interactive.unwrap_or(false),
        CredentialSource::Op { interactive, .. } => interactive.unwrap_or_else(|| {
            env.get("OP_SERVICE_ACCOUNT_TOKEN")
                .is_none_or(String::is_empty)
        }),
        CredentialSource::Env { .. }
        | CredentialSource::File { .. }
        | CredentialSource::Literal { .. } => false,
    }
}

/// Summarises a single [`CredentialSource`] without exposing any token or `literal` value.
#[must_use]
pub fn summarise_source(source: &CredentialSource) -> CredentialSourceSummary {
    match source {
        CredentialSource::Env { env } => CredentialSourceSummary::Env {
            variable: env.clone(),
        },
        CredentialSource::File { file } => CredentialSourceSummary::File { path: file.clone() },
        CredentialSource::Command { command, .. } => CredentialSourceSummary::Command {
            program: command.first().cloned().unwrap_or_default(),
        },
        CredentialSource::Op { op, .. } => CredentialSourceSummary::Op {
            reference: op.clone(),
        },
        CredentialSource::Keychain { keychain, .. } => CredentialSourceSummary::Keychain {
            service: keychain.service.clone(),
            account: keychain.account.clone(),
        },
        CredentialSource::Literal { .. } => CredentialSourceSummary::Literal,
    }
}

/// Summarises a [`CredentialBlock`] without exposing secrets, resolving `target` to its default.
#[must_use]
pub fn summarise_credential(credential: &CredentialBlock) -> CredentialSummary {
    CredentialSummary {
        target: credential.target.unwrap_or(CredentialTarget::Bearer),
        sources: credential.sources.iter().map(summarise_source).collect(),
        cache: credential.cache.clone(),
    }
}

/// Formats a [`CredentialSourceSummary`] into human-readable non-secret text.
#[must_use]
pub fn format_source_summary(summary: &CredentialSourceSummary) -> String {
    match summary {
        CredentialSourceSummary::Env { variable } => format!("env {variable}"),
        CredentialSourceSummary::File { path } => format!("file {path}"),
        CredentialSourceSummary::Command { program } => format!("command {program}"),
        CredentialSourceSummary::Op { reference } => format!("op {reference}"),
        CredentialSourceSummary::Keychain { service, account } => match account {
            Some(acct) => format!("keychain {service} (account {acct})"),
            None => format!("keychain {service}"),
        },
        CredentialSourceSummary::Literal => "literal (non-secret placeholder)".to_owned(),
    }
}

/// Describes a [`CredentialSource`] on one line without leaking any secret.
#[must_use]
pub fn describe_source(source: &CredentialSource) -> String {
    format_source_summary(&summarise_source(source))
}

/// Formats a [`CredentialSummary`] onto one line (`<target> from <sources>[ , cached ...]`).
#[must_use]
pub fn format_credential_summary(summary: &CredentialSummary) -> String {
    let sources: Vec<String> = summary.sources.iter().map(format_source_summary).collect();
    let cache = summary.cache.as_ref().map_or_else(String::new, |cfg| {
        let ttl_part = cfg
            .ttl
            .as_deref()
            .map_or_else(|| "with no expiry".to_owned(), |t| format!("for {t}"));
        let store_part = cfg
            .store
            .map_or_else(String::new, |s| format!(" in the {s} store"));
        format!(", cached {ttl_part}{store_part}")
    });
    format!(
        "{} from {}{}",
        summary.target.as_str(),
        sources.join(", then "),
        cache
    )
}

/// Describes a [`CredentialBlock`] onto one line without leaking secrets.
#[must_use]
pub fn describe_credential(credential: &CredentialBlock) -> String {
    format_credential_summary(&summarise_credential(credential))
}

pub(crate) fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    fn sextet(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.as_chunks::<4>().0 {
        let a = sextet(chunk[0])?;
        let b = sextet(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = sextet(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = sextet(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return None;
        }
    }
    Some(out)
}

/// Unpacks a token wrapped in a Go keyring base64 envelope (`go-keyring-base64:<base64-json>`),
/// extracting `.token.access_token`. Returns the trimmed raw input on any non-matching or malformed input.
#[must_use]
pub fn unpack_keyring_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(encoded) = trimmed.strip_prefix(GO_KEYRING_BASE64_PREFIX) else {
        return trimmed.to_owned();
    };
    let Some(decoded_bytes) = decode_standard_base64(encoded) else {
        return trimmed.to_owned();
    };
    let Ok(decoded) = String::from_utf8(decoded_bytes) else {
        return trimmed.to_owned();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&decoded) else {
        return trimmed.to_owned();
    };
    if let Some(access_token) = val
        .as_object()
        .and_then(|o| o.get("token"))
        .and_then(serde_json::Value::as_object)
        .and_then(|tok| tok.get("access_token"))
        .and_then(serde_json::Value::as_str)
    {
        let inner = access_token.trim();
        if !inner.is_empty() {
            return inner.to_owned();
        }
    }
    trimmed.to_owned()
}

/// Result of reading a secret `file` source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretFileRead {
    Missing,
    /// Something is there that could not be read, and why.
    Unreadable(String),
    Found {
        content: String,
        mode: Option<u32>,
    },
}

/// Execution parameters passed to [`CredentialPort::run_command`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CredentialCommandOptions {
    pub timeout_ms: u64,
    pub interactive: bool,
}

/// Result of running a command-backed credential source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialCommandResult {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Host boundary required by [`resolve_credential`].
pub trait CredentialPort {
    /// Reads a secret `file` source path (which may start with `~/`).
    fn read_secret_file(&self, file_path: &str) -> SecretFileRead;

    /// Executes a command-backed credential source directly (no shell).
    fn run_command(
        &self,
        argv: &[String],
        options: CredentialCommandOptions,
    ) -> CredentialCommandResult;

    /// Whether a person is present to answer an interactive secret prompt.
    fn person_present(&self) -> bool;

    /// Backing cache environment when configured, or `None` to resolve live on every call.
    fn cache(&self) -> Option<CredentialCacheEnv<'_>>;
}

/// Inputs to [`resolve_credential`].
pub struct ResolveCredentialParams<'a> {
    pub credential: &'a CredentialBlock,
    pub env: &'a BTreeMap<String, String>,
    pub port: &'a dyn CredentialPort,
    pub subject: &'a str,
    pub cache_key: Option<&'a str>,
    pub refresh: bool,
}

/// Successful credential resolution payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub target: CredentialTarget,
    pub token: String,
    pub source: CredentialSource,
    pub warnings: Vec<String>,
    pub cached_at: Option<u64>,
}

/// Outcome of resolving a [`CredentialBlock`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialResolution {
    Resolved(ResolvedCredential),
    Unavailable { message: String, exit_code: i32 },
}

enum SourceOutcome {
    Token(String),
    Declined { reason: String, warn: bool },
    Failed(String),
}

fn cache_key_of<'a>(params: &'a ResolveCredentialParams<'a>) -> &'a str {
    params.cache_key.unwrap_or(params.subject)
}

fn warm_command_for(subject: &str) -> String {
    let mut parts = subject.splitn(2, ' ');
    let kind = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if kind == "provider" {
        format!("agent-shim credential warm --provider {name}")
    } else {
        format!("agent-shim credential warm {name}")
    }
}

fn timeout_of(source: &CredentialSource, interactive: bool) -> u64 {
    let explicit = match source {
        CredentialSource::Command { timeout_ms, .. }
        | CredentialSource::Op { timeout_ms, .. }
        | CredentialSource::Keychain { timeout_ms, .. } => *timeout_ms,
        CredentialSource::Env { .. }
        | CredentialSource::File { .. }
        | CredentialSource::Literal { .. } => None,
    };
    explicit.unwrap_or(if interactive {
        CREDENTIAL_INTERACTIVE_TIMEOUT_MS
    } else {
        CREDENTIAL_COMMAND_TIMEOUT_MS
    })
}

fn try_source(source: &CredentialSource, params: &ResolveCredentialParams<'_>) -> SourceOutcome {
    if let Some(argv) = command_argv(source) {
        let interactive = is_interactive_source(source, params.env);
        if interactive && !params.port.person_present() {
            return SourceOutcome::Declined {
                reason: NO_PERSON_REASON.to_owned(),
                warn: false,
            };
        }
        let timeout_ms = timeout_of(source, interactive);
        let result = params.port.run_command(
            &argv,
            CredentialCommandOptions {
                timeout_ms,
                interactive,
            },
        );
        if result.timed_out {
            return SourceOutcome::Declined {
                reason: format!("timed out after {timeout_ms}ms"),
                warn: false,
            };
        }
        if result.status != Some(0) {
            let stderr = result.stderr.trim();
            let outcome = match result.status {
                None => "could not be run or was killed by a signal".to_owned(),
                Some(code) => format!("exited with status {code}"),
            };
            let reason = if stderr.is_empty() {
                outcome
            } else {
                format!("{outcome}: {stderr}")
            };
            return SourceOutcome::Declined {
                reason,
                warn: false,
            };
        }
        let token = unpack_keyring_token(result.stdout.trim());
        return if token.is_empty() {
            SourceOutcome::Declined {
                reason: "printed no token".to_owned(),
                warn: false,
            }
        } else {
            SourceOutcome::Token(token)
        };
    }

    match source {
        CredentialSource::Env { env } => match crate::process_env::value_of(params.env, env) {
            Some(v) if !v.is_empty() => SourceOutcome::Token(unpack_keyring_token(v)),
            _ => SourceOutcome::Declined {
                reason: "is unset or empty".to_owned(),
                warn: false,
            },
        },
        CredentialSource::Literal { literal } => SourceOutcome::Token(literal.clone()),
        CredentialSource::File { file } => match params.port.read_secret_file(file) {
            SecretFileRead::Missing => SourceOutcome::Declined {
                reason: "does not exist".to_owned(),
                warn: false,
            },
            SecretFileRead::Unreadable(reason) => SourceOutcome::Failed(reason),
            SecretFileRead::Found { content, mode } => {
                if let Some(bits) = mode
                    && (bits & GROUP_OTHER_PERMISSION_BITS) != 0
                {
                    let perm = bits & PERMISSION_BITS;
                    return SourceOutcome::Declined {
                        reason: format!(
                            "is readable or writable by group or others (mode {perm:o}); run `chmod 600 {file}`"
                        ),
                        warn: true,
                    };
                }
                let token = unpack_keyring_token(content.trim());
                if token.is_empty() {
                    SourceOutcome::Declined {
                        reason: "is empty".to_owned(),
                        warn: false,
                    }
                } else {
                    SourceOutcome::Token(token)
                }
            }
        },
        CredentialSource::Command { .. }
        | CredentialSource::Op { .. }
        | CredentialSource::Keychain { .. } => unreachable!("handled via command_argv"),
    }
}

/// Resolves a credential block from a fresh cache entry (unless `params.refresh`) or by trying
/// each configured source in order. Never leaks tokens in failure messages or warnings.
#[must_use]
pub fn resolve_credential(params: &ResolveCredentialParams<'_>) -> CredentialResolution {
    let target = params.credential.target.unwrap_or(CredentialTarget::Bearer);
    let cache_block = params.credential.cache.as_ref();
    let cache_env = cache_block.and_then(|_| params.port.cache());
    let store = cache_block
        .zip(cache_env.as_ref())
        .map(|(cfg, env)| effective_store(cfg, env.is_macos));
    let cache_key = cache_key_of(params);

    if let (Some(cfg), Some(env), Some(store_kind)) = (cache_block, &cache_env, store)
        && !params.refresh
        && let Ok(Some(entry)) = env.port.read(store_kind, cache_key)
        && is_fresh(&entry, cfg, (env.now_ms)()) == Ok(true)
    {
        return CredentialResolution::Resolved(ResolvedCredential {
            target,
            token: entry.token,
            source: entry.source,
            warnings: Vec::new(),
            cached_at: Some(entry.fetched_at),
        });
    }

    let mut attempts = Vec::new();
    let mut warnings = Vec::new();
    for source in &params.credential.sources {
        match try_source(source, params) {
            SourceOutcome::Token(token) => {
                if let (Some(env), Some(store_kind)) = (&cache_env, store) {
                    let entry = cache::CachedCredential {
                        owner: None,
                        token: token.clone(),
                        fetched_at: (env.now_ms)(),
                        source: source.clone(),
                    };
                    if let Err(err) = env.port.write(store_kind, cache_key, &entry) {
                        return CredentialResolution::Unavailable {
                            message: err,
                            exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
                        };
                    }
                }
                return CredentialResolution::Resolved(ResolvedCredential {
                    target,
                    token,
                    source: source.clone(),
                    warnings,
                    cached_at: None,
                });
            }
            // The next source could hold another login, so a fault in this one is not passed over.
            SourceOutcome::Failed(reason) => {
                return CredentialResolution::Unavailable {
                    message: format!(
                        "{} has no usable credential: {} {reason}",
                        params.subject,
                        describe_source(source)
                    ),
                    exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
                };
            }
            SourceOutcome::Declined { reason, warn } => {
                let attempt = format!("{} {reason}", describe_source(source));
                if warn {
                    warnings.push(format!("agent-shim: {}: skipped {attempt}", params.subject));
                }
                attempts.push(attempt);
            }
        }
    }

    let hint = cache_block.map_or_else(String::new, |_| {
        format!(
            "; fill the cache from a terminal with `{}`",
            warm_command_for(params.subject)
        )
    });
    CredentialResolution::Unavailable {
        message: format!(
            "{} has no usable credential: {}{}",
            params.subject,
            attempts.join("; "),
            hint
        ),
        exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
    }
}
