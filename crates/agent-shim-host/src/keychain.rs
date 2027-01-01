//! macOS Keychain backend (`security` CLI), `go-keyring-base64:` envelope
//! unpacking, and Claude Code Keychain login copy/rollback planning.
//!
//! Secret bytes are transmitted via stdin (`security -i`) and read via `-g` on
//! stderr, and are never included in error messages or command arguments.

use std::fmt;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use agent_shim_core::sha256::{hex, sha256};
use agent_shim_core::shell_quote::shell_quoted;

/// Keychain service name storing cached credentials (`agent-shim-credential-cache`).
pub const KEYCHAIN_CACHE_SERVICE: &str = "agent-shim-credential-cache";

/// `security` exit status when no matching Keychain item exists (`errSecItemNotFound`).
pub const KEYCHAIN_ITEM_NOT_FOUND_STATUS: i32 = 44;

/// Longest command line `security -i` accepts cleanly without splitting.
pub const INTERACTIVE_LINE_LIMIT: usize = 4095;

/// Envelope prefix used by `go-keyring` when storing OAuth JSON payloads.
pub const GO_KEYRING_BASE64_PREFIX: &str = "go-keyring-base64:";

const KEYCHAIN_SERVICE_PREFIX: &str = "Claude Code-credentials";
const KEYCHAIN_SERVICE_HASH_DIGITS: usize = 8;
const MAX_DETAIL_CHARS: usize = 200;
const ATTRIBUTE_TIMEOUT: Duration = Duration::from_secs(10);
const PERSON_PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Error classification distinguishing Keychain unavailability vs login conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainErrorKind {
    /// Could not query `security` (missing tool, locked Keychain, timeout).
    Lookup,
    /// Login item invalid, blocked, too large, or failed during read/write/delete.
    Login,
    /// Deleting a cached credential failed while the entry remains stored.
    CacheDelete,
}

/// Error returned by Keychain operations; never includes secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeychainError {
    /// Category of failure.
    pub kind: KeychainErrorKind,
    /// Human-readable error message.
    pub message: String,
    /// Exit status code when `security` failed on cache removal.
    pub status: Option<i32>,
}

impl fmt::Display for KeychainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KeychainError {}

/// Process output returned by a [`SecurityRunner`] invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityOutput {
    /// Exit status code, or `None` on spawn failure or timeout.
    pub status: Option<i32>,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
}

/// Abstraction over invoking `/usr/bin/security` so tests can simulate Keychain
/// responses cleanly on any OS.
pub trait SecurityRunner {
    /// Run `security` with `args`, optional `stdin`, and timeout bound `timeout`.
    fn run(&self, args: &[&str], stdin: Option<&str>, timeout: Duration) -> SecurityOutput;
}

/// Real `security` CLI runner backed by `std::process::Command`.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealSecurityRunner;

impl SecurityRunner for RealSecurityRunner {
    fn run(&self, args: &[&str], stdin: Option<&str>, timeout: Duration) -> SecurityOutput {
        run_within("security", args, stdin, timeout)
    }
}

/// The system user this process runs as, which Claude Code files its Keychain items under, or `None` when the system names none. Only an answer is remembered, so a lookup that failed is made again.
#[must_use]
pub fn system_user() -> Option<String> {
    static USER: OnceLock<String> = OnceLock::new();
    if let Some(user) = USER.get() {
        return Some(user.clone());
    }
    let named = run_within("/usr/bin/id", &["-un"], None, ATTRIBUTE_TIMEOUT);
    let user = named.stdout.trim();
    (named.status == Some(0) && !user.is_empty())
        .then(|| USER.get_or_init(|| user.to_owned()).clone())
}

/// Runs `program`, giving it `stdin` and killing it when it takes longer than `timeout`.
pub(crate) fn run_within(
    program: &str,
    args: &[&str],
    stdin: Option<&str>,
    timeout: Duration,
) -> SecurityOutput {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let Ok(mut child) = cmd.spawn() else {
        return SecurityOutput {
            status: None,
            stdout: String::new(),
            stderr: String::new(),
        };
    };

    if let Some(input) = stdin
        && let Some(mut child_in) = child.stdin.take()
    {
        let _ = child_in.write_all(input.as_bytes());
    }

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = out_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = err_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code(),
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    SecurityOutput {
        status,
        stdout,
        stderr,
    }
}

/// Plan for copying a Claude Code login between configuration directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeychainLoginPlan {
    /// Original service name (`Claude Code-credentials-<8hex>`).
    pub from_service: String,
    /// Destination service name (`Claude Code-credentials-<8hex>`).
    pub to_service: String,
    /// Plain OS account attribute stored on the item.
    pub account: String,
    /// True if resuming an interrupted move where `to_service` already exists.
    pub already_copied: bool,
}

/// Claude Code Keychain service name for a configuration directory (`config_dir`),
/// matching `Claude Code-credentials-<first 8 sha256 hex chars>`.
pub fn claude_code_keychain_service(config_dir: &str) -> String {
    let digest = hex(&sha256(config_dir.as_bytes()));
    format!(
        "{KEYCHAIN_SERVICE_PREFIX}-{}",
        &digest[..KEYCHAIN_SERVICE_HASH_DIGITS]
    )
}

/// Unpack a `go-keyring-base64:<base64-json>` token envelope, extracting
/// `.token.access_token` when valid; otherwise returns `raw.trim()`.
pub fn unpack_keyring_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(b64) = trimmed.strip_prefix(GO_KEYRING_BASE64_PREFIX) else {
        return trimmed.to_owned();
    };
    let Some(decoded_bytes) = decode_base64(b64) else {
        return trimmed.to_owned();
    };
    let Ok(text) = std::str::from_utf8(&decoded_bytes) else {
        return trimmed.to_owned();
    };
    let Ok(serde_json::Value::Object(root)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return trimmed.to_owned();
    };
    if let Some(access_token) = root
        .get("token")
        .and_then(|v| v.as_object())
        .and_then(|obj| obj.get("access_token"))
        .and_then(|v| v.as_str())
    {
        let token = access_token.trim();
        if !token.is_empty() {
            return token.to_owned();
        }
    }
    trimmed.to_owned()
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || clean.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if i < 2 || (i == 2 && chunk.len() == 4 && chunk[3] != b'=') {
                    return None;
                }
                pad += 1;
                vals[i] = 0;
            } else {
                if pad > 0 {
                    return None;
                }
                vals[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' | b'-' => 62,
                    b'/' | b'_' => 63,
                    _ => return None,
                };
            }
        }
        let n = (u32::from(vals[0]) << 18)
            | (u32::from(vals[1]) << 12)
            | (u32::from(vals[2]) << 6)
            | u32::from(vals[3]);
        out.push(((n >> 16) & 0xff) as u8);
        if chunk.len() > 2 && pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk.len() == 4 && pad == 0 {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}

/// Extract password bytes from `security find-generic-password -g` stderr output:
/// either `password: 0x<HEX> ...` or `password: "<text>"`.
pub fn parse_security_password_stderr(stderr: &str) -> Option<Vec<u8>> {
    for line in stderr.lines() {
        let trimmed = line.trim_end_matches('\r');
        let Some(rest) = trimmed.strip_prefix("password: ") else {
            continue;
        };
        if let Some(after_0x) = rest.strip_prefix("0x") {
            let hex_part = after_0x.split_whitespace().next().unwrap_or("");
            if !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) || hex_part.len() % 2 != 0 {
                return None;
            }
            let mut bytes = Vec::with_capacity(hex_part.len() / 2);
            for pair in hex_part.as_bytes().as_chunks::<2>().0 {
                let s = std::str::from_utf8(pair).ok()?;
                bytes.push(u8::from_str_radix(s, 16).ok()?);
            }
            return Some(bytes);
        }
        if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
            return Some(rest.as_bytes()[1..rest.len() - 1].to_vec());
        }
    }
    None
}

/// Extract a plain non-empty `"acct"<blob>="<name>"` attribute from `security`
/// attribute output, returning `None` if escaped, empty, or containing control chars.
pub fn parse_security_plain_account(attributes: &str) -> Option<String> {
    for line in attributes.lines() {
        if !line.contains("\"acct\"<blob>=") {
            continue;
        }
        let (_, rhs) = line.split_once('=')?;
        let val = rhs.trim();
        let inner = val.strip_prefix('"')?.strip_suffix('"')?;
        if inner.is_empty() || inner.contains('"') || inner.contains('\\') {
            return None;
        }
        if inner.chars().any(char::is_control) {
            return None;
        }
        return Some(inner.to_owned());
    }
    None
}

/// Format the shell command that removes a Keychain item.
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

fn security_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Build an interactive `security -i` `add-generic-password` line (<= 4095 chars),
/// preferring `-X <hex>` for arbitrary binary fidelity and falling back to
/// quoted printable ASCII `-w "..."` when the hex line exceeds the limit.
pub fn build_security_add_command(
    service: &str,
    account: &str,
    secret_bytes: &[u8],
) -> Option<String> {
    if service.chars().any(char::is_control) || account.chars().any(char::is_control) {
        return None;
    }
    let prefix = format!(
        "add-generic-password -s {} -a {}",
        security_quoted(service),
        security_quoted(account)
    );
    let hex_cmd = format!("{prefix} -X {}", hex(secret_bytes));
    if hex_cmd.len() <= INTERACTIVE_LINE_LIMIT {
        return Some(hex_cmd);
    }
    if secret_bytes.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
        let text = std::str::from_utf8(secret_bytes).ok()?;
        let text_cmd = format!("{prefix} -w {}", security_quoted(text));
        if text_cmd.len() <= INTERACTIVE_LINE_LIMIT {
            return Some(text_cmd);
        }
    }
    None
}

fn status_phrase(status: Option<i32>) -> String {
    status.map_or_else(|| "without a status".to_owned(), |s| s.to_string())
}

fn describe_detail(stderr: &str) -> String {
    let first = stderr.trim().lines().next().unwrap_or("");
    if first.is_empty() {
        String::new()
    } else {
        let truncated: String = first.chars().take(MAX_DETAIL_CHARS).collect();
        format!(" ({truncated})")
    }
}

/// Look up an item by service (and optional account) returning attributes only
/// (`Ok(Some(attrs))`), absence (`Ok(None)`), or a [`KeychainErrorKind::Lookup`]
/// error without prompting for the secret.
pub fn lookup_attributes(
    runner: &dyn SecurityRunner,
    service: &str,
    account: Option<&str>,
) -> Result<Option<String>, KeychainError> {
    let mut args = vec!["find-generic-password", "-s", service];
    if let Some(acct) = account {
        args.extend(["-a", acct]);
    }
    let res = runner.run(&args, None, ATTRIBUTE_TIMEOUT);
    match res.status {
        Some(0) => Ok(Some(res.stdout)),
        Some(KEYCHAIN_ITEM_NOT_FOUND_STATUS) => Ok(None),
        _ => Err(KeychainError {
            kind: KeychainErrorKind::Lookup,
            message: format!(
                "Could not look up the Keychain item {service}: security exited {}{}.",
                status_phrase(res.status),
                describe_detail(&res.stderr)
            ),
            status: res.status,
        }),
    }
}

/// Check whether `Claude Code-credentials-<hash>` exists for `config_dir`.
pub fn has_claude_code_login(
    runner: &dyn SecurityRunner,
    config_dir: &str,
) -> Result<bool, KeychainError> {
    let service = claude_code_keychain_service(config_dir);
    Ok(lookup_attributes(runner, &service, None)?.is_some())
}

/// Verify no leftover Claude Code Keychain login exists for `config_dir` when
/// creating an identity (off macOS returns `Ok(())` without running `security`).
pub fn require_no_leftover_keychain_login(
    runner: &dyn SecurityRunner,
    is_macos: bool,
    config_dir: &str,
    name: &str,
    keep_login: bool,
) -> Result<(), KeychainError> {
    if keep_login || !is_macos {
        return Ok(());
    }
    let service = claude_code_keychain_service(config_dir);
    let Some(attrs) = lookup_attributes(runner, &service, None)? else {
        return Ok(());
    };
    let account = parse_security_plain_account(&attrs);
    let acct_clause = account
        .as_deref()
        .map_or_else(String::new, |a| format!(", account {a}"));
    let del_cmd = keychain_delete_command(&service, account.as_deref());
    Err(KeychainError {
        kind: KeychainErrorKind::Login,
        message: format!(
            "Cannot create identity \"{name}\": the Keychain already holds a Claude Code login filed for {config_dir} (service {service}{acct_clause}), left by an identity stored there that was moved with `identity rename --move` or removed. A new identity there would start signed in as that account. If you do not need it, delete it with `{del_cmd}` and run the command again. To create the identity signed in as that account on purpose, run `agent-shim identity add {name} --keep-keychain-login`. If another identity holds a copy of that login, as an identity moved with `identity rename --move` does when its old item could not be deleted, keeping it makes the two share one login."
        ),
        status: None,
    })
}

/// Plan copying a Claude Code login from `from_dir` to `to_dir`, or return
/// `Ok(None)` when `from_dir` has no Keychain item.
pub fn plan_keychain_login(
    runner: &dyn SecurityRunner,
    from_dir: &str,
    to_dir: &str,
    resuming: bool,
) -> Result<Option<KeychainLoginPlan>, KeychainError> {
    let from_service = claude_code_keychain_service(from_dir);
    let to_service = claude_code_keychain_service(to_dir);
    let Some(from_attrs) = lookup_attributes(runner, &from_service, None)? else {
        return Ok(None);
    };
    let already_copied = lookup_attributes(runner, &to_service, None)?.is_some();
    if already_copied && !resuming {
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "The Keychain already holds a login filed for {to_dir} (service {to_service}). It is left by an identity stored there that was removed, since `identity remove` does not delete the Claude Code login. If you do not need it, remove it with `{}`, or choose another name.",
                keychain_delete_command(&to_service, None)
            ),
            status: None,
        });
    }
    let Some(account) = parse_security_plain_account(&from_attrs) else {
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "The Keychain item {from_service} has no plain account name, so its login cannot be copied."
            ),
            status: None,
        });
    };
    Ok(Some(KeychainLoginPlan {
        from_service,
        to_service,
        account,
        already_copied,
    }))
}

/// Read secret bytes for `(service, account)` using `find-generic-password -g`.
/// Never exposes raw stderr in errors. Naming the account keeps an older item another account left under the service from being read; `timeout` ends a read that waits on a person.
pub fn read_generic_password(
    runner: &dyn SecurityRunner,
    service: &str,
    account: &str,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, KeychainError> {
    let args = ["find-generic-password", "-s", service, "-a", account, "-g"];
    let res = runner.run(&args, None, timeout);
    match res.status {
        Some(0) => {
            let bytes =
                parse_security_password_stderr(&res.stderr).ok_or_else(|| KeychainError {
                    kind: KeychainErrorKind::Login,
                    message: format!(
                        "The item stored under {service} has no password this tool can read."
                    ),
                    status: Some(0),
                })?;
            Ok(Some(bytes))
        }
        Some(KEYCHAIN_ITEM_NOT_FOUND_STATUS) => Ok(None),
        _ => Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "Could not read the item stored under {service}: security exited {} while reading it.",
                status_phrase(res.status)
            ),
            status: res.status,
        }),
    }
}

/// Write a generic password item via `security -i` so the secret never enters argv.
pub fn write_generic_password(
    runner: &dyn SecurityRunner,
    service: &str,
    account: &str,
    secret_bytes: &[u8],
) -> Result<(), KeychainError> {
    let Some(command) = build_security_add_command(service, account, secret_bytes) else {
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "The secret for {service} cannot be sent through `security -i` within {INTERACTIVE_LINE_LIMIT} characters."
            ),
            status: None,
        });
    };
    let stdin = format!("{command}\n");
    let res = runner.run(&["-i"], Some(&stdin), PERSON_PROMPT_TIMEOUT);
    if res.status != Some(0) {
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "Could not write Keychain item {service}: security exited {} while adding it.",
                status_phrase(res.status)
            ),
            status: res.status,
        });
    }
    Ok(())
}

/// Delete a generic password item; absence (`status 44`) counts as success.
pub fn delete_generic_password(
    runner: &dyn SecurityRunner,
    service: &str,
    account: Option<&str>,
) -> Result<(), KeychainError> {
    let mut args = vec!["delete-generic-password", "-s", service];
    if let Some(acct) = account {
        args.extend(["-a", acct]);
    }
    let res = runner.run(&args, None, PERSON_PROMPT_TIMEOUT);
    if matches!(res.status, Some(0 | KEYCHAIN_ITEM_NOT_FOUND_STATUS)) {
        Ok(())
    } else {
        Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "Could not delete the Keychain item {service}: security exited {}{}.",
                status_phrase(res.status),
                describe_detail(&res.stderr)
            ),
            status: res.status,
        })
    }
}

fn login_error(message: String) -> KeychainError {
    KeychainError {
        kind: KeychainErrorKind::Login,
        message,
        status: None,
    }
}

/// Reads the password bytes of the login `plan` copies, which can wait on a person approving the read.
///
/// # Errors
///
/// A [`KeychainErrorKind::Login`] error when `security` does not give them: it failed, the item has gone, or it holds no password this tool can read. No message carries any text the tool printed, which holds the password itself.
pub fn read_keychain_login(
    runner: &dyn SecurityRunner,
    plan: &KeychainLoginPlan,
) -> Result<Vec<u8>, KeychainError> {
    let service = &plan.from_service;
    let read = runner.run(
        &[
            "find-generic-password",
            "-s",
            service,
            "-a",
            &plan.account,
            "-g",
        ],
        None,
        PERSON_PROMPT_TIMEOUT,
    );
    if read.status != Some(0) {
        return Err(login_error(format!(
            "Could not read the login stored under {service}: security exited {} while reading it.",
            status_phrase(read.status)
        )));
    }
    parse_security_password_stderr(&read.stderr)
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| {
            login_error(format!(
                "The login stored under {service} has no password this tool can read, so there is nothing to copy."
            ))
        })
}

/// Removes whatever of the copy exists and gives the error that says `message`, with the reason added when the removal fails too.
fn abandon_copy(
    runner: &dyn SecurityRunner,
    plan: &KeychainLoginPlan,
    message: String,
) -> KeychainError {
    match delete_generic_password(runner, &plan.to_service, Some(&plan.account)) {
        Ok(()) => login_error(message),
        Err(failed) => login_error(format!("{message} {}", failed.message)),
    }
}

/// Writes `bytes`, as read by [`read_keychain_login`], under the new service through `security -i`, so they are never in an argument list, then checks the new item is there.
///
/// # Errors
///
/// A [`KeychainErrorKind::Login`] error when the login does not fit one interactive line, when adding it fails, or when it is not there afterwards. Whatever of the copy exists is removed, and the old item is untouched.
pub fn write_keychain_login(
    runner: &dyn SecurityRunner,
    plan: &KeychainLoginPlan,
    bytes: &[u8],
) -> Result<(), KeychainError> {
    let KeychainLoginPlan {
        from_service,
        to_service,
        account,
        ..
    } = plan;
    let Some(command) = build_security_add_command(to_service, account, bytes) else {
        return Err(login_error(format!(
            "The login stored under {from_service} is too large to copy through the input line of `security -i`, which takes at most {INTERACTIVE_LINE_LIMIT} characters of a line, in the hex form or the quoted form. Nothing has been changed. To rename anyway, delete that Keychain item with `{}`, then run the rename again (with no item there, nothing is left to copy), then sign in under the new name. This discards the stored login.",
            keychain_delete_command(from_service, Some(account))
        )));
    };
    let added = runner.run(
        &["-i"],
        Some(&format!("{command}\n")),
        PERSON_PROMPT_TIMEOUT,
    );
    if added.status != Some(0) {
        return Err(abandon_copy(
            runner,
            plan,
            format!(
                "Could not create the login under {to_service}: security exited {} while adding it.",
                status_phrase(added.status)
            ),
        ));
    }
    let found = runner.run(
        &["find-generic-password", "-s", to_service],
        None,
        ATTRIBUTE_TIMEOUT,
    );
    if found.status != Some(0) {
        return Err(abandon_copy(
            runner,
            plan,
            format!(
                "The login under {to_service} was not found afterwards, so the copy was removed and the old login kept."
            ),
        ));
    }
    Ok(())
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                let index = (n >> (18 - 6 * i)) & 0x3f;
                out.push(char::from(BASE64_ALPHABET[index as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The JSON the Keychain store keeps for `owner`, or nothing when `security` gave none: a missing item and any other failure to read are both no entry.
#[must_use]
pub fn read_cached_credential(runner: &dyn SecurityRunner, owner: &str) -> Option<String> {
    let read = runner.run(
        &[
            "find-generic-password",
            "-s",
            KEYCHAIN_CACHE_SERVICE,
            "-a",
            owner,
            "-w",
        ],
        None,
        PERSON_PROMPT_TIMEOUT,
    );
    if read.status != Some(0) {
        return None;
    }
    String::from_utf8(decode_base64(read.stdout.trim())?).ok()
}

/// Keeps `json` as the cached credential of `owner`, replacing any: base64, which has no space or quote to escape, through `security -i`, so the token is never an argument.
///
/// # Errors
///
/// A [`KeychainErrorKind::Login`] error when `security` does not add it.
pub fn write_cached_credential(
    runner: &dyn SecurityRunner,
    owner: &str,
    json: &str,
) -> Result<(), KeychainError> {
    let command = format!(
        "add-generic-password -U -s {KEYCHAIN_CACHE_SERVICE} -a {} -w {}\n",
        security_quoted(owner),
        encode_base64(json.as_bytes())
    );
    if runner
        .run(&["-i"], Some(&command), PERSON_PROMPT_TIMEOUT)
        .status
        == Some(0)
    {
        Ok(())
    } else {
        Err(login_error(format!(
            "could not write the keychain credential cache for {owner}"
        )))
    }
}

/// Deletes the cached credential of `owner`; one that is not there is already deleted. `removed_identity` names an identity already removed when this is its last step, so that the message says only the entry is left.
///
/// # Errors
///
/// A [`KeychainErrorKind::CacheDelete`] error, with the command that deletes the entry, when it is still there.
pub fn delete_cached_credential(
    runner: &dyn SecurityRunner,
    owner: &str,
    removed_identity: Option<&str>,
) -> Result<(), KeychainError> {
    let deleted = runner.run(
        &[
            "delete-generic-password",
            "-s",
            KEYCHAIN_CACHE_SERVICE,
            "-a",
            owner,
        ],
        None,
        PERSON_PROMPT_TIMEOUT,
    );
    if matches!(deleted.status, Some(0 | KEYCHAIN_ITEM_NOT_FOUND_STATUS)) {
        return Ok(());
    }
    let (opening, which) = match removed_identity {
        None => ("Could not delete".to_owned(), format!("for {owner} ")),
        Some(name) => (
            format!("Removed identity \"{name}\", but could not delete its"),
            format!("({owner}) "),
        ),
    };
    Err(KeychainError {
        kind: KeychainErrorKind::CacheDelete,
        message: format!(
            "{opening} cached credential {which}from the Keychain: security exited {}. It is still there; delete it with `{}`.",
            status_phrase(deleted.status),
            keychain_delete_command(KEYCHAIN_CACHE_SERVICE, Some(owner))
        ),
        status: deleted.status,
    })
}

/// Whether the Keychain store holds a cached credential for `owner`, asked by attributes alone, so no secret is read and nothing prompts.
///
/// # Errors
///
/// A [`KeychainErrorKind::Lookup`] error when the Keychain could not be asked, which says nothing about whether an entry is there.
pub fn cached_credential_exists(
    runner: &dyn SecurityRunner,
    owner: &str,
) -> Result<bool, KeychainError> {
    let found = runner.run(
        &[
            "find-generic-password",
            "-s",
            KEYCHAIN_CACHE_SERVICE,
            "-a",
            owner,
        ],
        None,
        ATTRIBUTE_TIMEOUT,
    );
    match found.status {
        Some(0) => Ok(true),
        Some(KEYCHAIN_ITEM_NOT_FOUND_STATUS) => Ok(false),
        _ => Err(KeychainError {
            kind: KeychainErrorKind::Lookup,
            message: format!(
                "Could not look up the cached credential {owner} in the Keychain: security exited {}{}.",
                status_phrase(found.status),
                describe_detail(&found.stderr)
            ),
            status: found.status,
        }),
    }
}

/// Execute [`KeychainLoginPlan`]: read the old login and write it under the new service.
///
/// # Errors
///
/// As [`read_keychain_login`] and [`write_keychain_login`].
pub fn copy_keychain_login(
    runner: &dyn SecurityRunner,
    plan: &KeychainLoginPlan,
) -> Result<(), KeychainError> {
    if plan.already_copied {
        return Ok(());
    }
    let bytes = read_keychain_login(runner, plan)?;
    write_keychain_login(runner, plan, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[cfg(unix)]
    #[test]
    fn the_system_user_is_the_one_this_process_runs_as() {
        let whoami = Command::new("whoami").output().unwrap();
        let named = String::from_utf8(whoami.stdout).unwrap();
        assert_eq!(system_user().as_deref(), Some(named.trim()));
    }

    #[derive(Default)]
    struct FakeRunner {
        calls: RefCell<Vec<(Vec<String>, Option<String>)>>,
        responses: RefCell<Vec<SecurityOutput>>,
    }

    impl FakeRunner {
        fn push(&self, status: Option<i32>, stdout: &str, stderr: &str) {
            self.responses.borrow_mut().push(SecurityOutput {
                status,
                stdout: stdout.to_owned(),
                stderr: stderr.to_owned(),
            });
        }
    }

    impl SecurityRunner for FakeRunner {
        fn run(&self, args: &[&str], stdin: Option<&str>, _timeout: Duration) -> SecurityOutput {
            self.calls.borrow_mut().push((
                args.iter().map(|s| (*s).to_owned()).collect(),
                stdin.map(str::to_owned),
            ));
            let mut list = self.responses.borrow_mut();
            if list.is_empty() {
                SecurityOutput {
                    status: Some(KEYCHAIN_ITEM_NOT_FOUND_STATUS),
                    stdout: String::new(),
                    stderr: String::new(),
                }
            } else {
                list.remove(0)
            }
        }
    }

    #[test]
    fn a_cached_credential_round_trips_as_base64_without_entering_an_argument() {
        let runner = FakeRunner::default();
        runner.push(Some(0), "", "");
        write_cached_credential(&runner, "identity work", "{\"token\":\"ab\"}").expect("write");
        let (args, stdin) = runner.calls.borrow()[0].clone();
        assert_eq!(args, ["-i"]);
        let stdin = stdin.expect("on standard input");
        assert!(stdin.starts_with(
            "add-generic-password -U -s agent-shim-credential-cache -a \"identity work\" -w "
        ));
        let encoded = stdin.trim_end().rsplit(' ').next().expect("the value");
        runner.push(Some(0), &format!("{encoded}\n"), "");
        assert_eq!(
            read_cached_credential(&runner, "identity work").as_deref(),
            Some("{\"token\":\"ab\"}")
        );
        for length in 0..8 {
            let bytes = vec![0xfb_u8; length];
            let text = encode_base64(&bytes);
            assert_eq!(text.len() % 4, 0, "{text}");
            if length > 0 {
                assert_eq!(decode_base64(&text), Some(bytes));
            }
        }
    }

    #[test]
    fn a_keychain_that_cannot_be_asked_is_never_read_as_no_entry() {
        let runner = FakeRunner::default();
        runner.push(Some(36), "", "User interaction is not allowed.");
        let refused = cached_credential_exists(&runner, "identity work").expect_err("locked");
        assert_eq!(refused.kind, KeychainErrorKind::Lookup);
        runner.push(Some(36), "", "");
        let kept = delete_cached_credential(&runner, "identity work", Some("work"))
            .expect_err("still there");
        assert_eq!(kept.kind, KeychainErrorKind::CacheDelete);
        assert!(kept.message.starts_with(
            "Removed identity \"work\", but could not delete its cached credential (identity work) from the Keychain: security exited 36."
        ));
    }

    #[test]
    fn a_login_left_behind_is_refused_by_its_attributes_alone_unless_it_is_kept() {
        let runner = FakeRunner::default();
        let add = |keep| require_no_leftover_keychain_login(&runner, true, "/ids/w", "w", keep);
        let service = claude_code_keychain_service("/ids/w");
        runner.push(Some(0), "    \"acct\"<blob>=\"alex\"\n", "");
        let refused = add(false).expect_err("a login");
        assert_eq!(refused.kind, KeychainErrorKind::Login);
        for said in [
            format!("security delete-generic-password -s '{service}' -a 'alex'"),
            "agent-shim identity add w --keep-keychain-login".to_owned(),
        ] {
            assert!(refused.message.contains(&said), "{}", refused.message);
        }
        // Neither -w nor -g, which would ask the Keychain for the login itself.
        let asked = ["find-generic-password", "-s", &service].map(str::to_owned);
        assert_eq!(*runner.calls.borrow(), [(asked.to_vec(), None)]);
        assert_eq!(add(true), Ok(()));
        assert_eq!(runner.calls.borrow().len(), 1);
        runner.push(Some(36), "", "");
        assert_eq!(
            add(false).expect_err("locked").kind,
            KeychainErrorKind::Lookup
        );
        assert_eq!(add(false), Ok(()));
    }

    #[test]
    fn a_copy_that_is_not_there_afterwards_is_removed_and_an_empty_login_is_never_copied() {
        let plan = KeychainLoginPlan {
            from_service: "from".to_owned(),
            to_service: "to".to_owned(),
            account: "me".to_owned(),
            already_copied: false,
        };
        let runner = FakeRunner::default();
        runner.push(Some(0), "", "password: \"\"\n");
        assert!(read_keychain_login(&runner, &plan).is_err());
        runner.push(Some(0), "", "");
        runner.push(Some(44), "", "");
        runner.push(Some(0), "", "");
        assert!(write_keychain_login(&runner, &plan, b"secret").is_err());
        let last = runner.calls.borrow().last().expect("a call").0.clone();
        assert_eq!(last[0], "delete-generic-password");
    }

    #[test]
    fn service_hash_matches_sha256_prefix() {
        let svc = claude_code_keychain_service("/tmp/test-config");
        assert!(svc.starts_with("Claude Code-credentials-"));
        assert_eq!(svc.len(), "Claude Code-credentials-".len() + 8);
    }

    #[test]
    fn unpack_keyring_token_decodes_envelope_and_falls_back() {
        // The envelope is base64 of {"token":{"access_token":...}} holding the token expected below.
        let wrapped =
            "  go-keyring-base64:eyJ0b2tlbiI6eyJhY2Nlc3NfdG9rZW4iOiJzay1hbnQtdGVzdC0xMjMifX0=  ";
        assert_eq!(
            unpack_keyring_token(wrapped),
            concat!("sk-", "ant-test-123")
        );
        assert_eq!(unpack_keyring_token("sk-ant-plain"), "sk-ant-plain");
        assert_eq!(
            unpack_keyring_token("go-keyring-base64:not-valid!!!"),
            "go-keyring-base64:not-valid!!!"
        );
    }

    #[test]
    fn password_and_account_parsers_handle_text_and_hex() {
        let hex_out = "class: \"genp\"\npassword: 0x73656372657421  \"secret!\"\n";
        assert_eq!(
            parse_security_password_stderr(hex_out),
            Some(b"secret!".to_vec())
        );
        let text_out = "password: \"plain-pass\"\n";
        assert_eq!(
            parse_security_password_stderr(text_out),
            Some(b"plain-pass".to_vec())
        );

        let attrs = "keychain: \"login\"\n    \"acct\"<blob>=\"alice\"\n";
        assert_eq!(
            parse_security_plain_account(attrs),
            Some("alice".to_owned())
        );
        assert_eq!(
            parse_security_plain_account("    \"acct\"<blob>=\"a\\\"b\"\n"),
            None
        );
    }

    #[test]
    fn add_command_prefers_hex_and_falls_back_to_quoted_within_limit() {
        let short = build_security_add_command("svc", "acct", b"tok\x01").unwrap();
        assert!(short.contains(" -X 746f6b01"));
        assert!(short.len() <= INTERACTIVE_LINE_LIMIT);

        let long_ascii = vec![b'a'; 2500];
        let cmd = build_security_add_command("svc", "acct", &long_ascii).unwrap();
        assert!(cmd.contains(" -w \"aaa"));
        assert!(cmd.len() <= INTERACTIVE_LINE_LIMIT);

        let too_long = vec![b'a'; 5000];
        assert!(build_security_add_command("svc", "acct", &too_long).is_none());
    }

    #[test]
    fn copy_login_reads_writes_verifies_and_never_leaks_secret_on_error() {
        let runner = FakeRunner::default();
        // plan_keychain_login: lookup from (found), lookup to (missing)
        runner.push(Some(0), "    \"acct\"<blob>=\"bob\"\n", "");
        runner.push(Some(44), "", "");
        let plan = plan_keychain_login(&runner, "/from", "/to", false)
            .unwrap()
            .unwrap();
        assert_eq!(plan.account, "bob");
        assert!(!plan.already_copied);

        // copy_keychain_login: read -g -> add -i -> verify lookup
        runner.push(Some(0), "", "password: \"super-secret-xyz\"\n");
        runner.push(Some(0), "", "");
        runner.push(Some(0), "attributes", "");
        copy_keychain_login(&runner, &plan).expect("copy succeeds");

        // Error path: verification fails -> deletes copy without leaking password.
        runner.push(Some(0), "", "password: \"top-secret-password\"\n");
        runner.push(Some(0), "", "");
        runner.push(Some(44), "", "");
        runner.push(Some(0), "", "");
        let err = copy_keychain_login(&runner, &plan).unwrap_err();
        assert!(!err.message.contains("top-secret-password"));
    }
}
