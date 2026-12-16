//! macOS Keychain backend (`security` CLI), `go-keyring-base64:` envelope
//! unpacking, and Claude Code Keychain login copy/rollback planning.
//!
//! Secret bytes are transmitted via stdin (`security -i`) and read via `-g` on
//! stderr, and are never included in error messages or command arguments.

use std::fmt;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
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
        let mut cmd = Command::new("security");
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
            "Cannot create identity \"{name}\": the Keychain already holds a Claude Code login filed for {config_dir} (service {service}{acct_clause}), left by an identity stored there that was moved with `identity rename --move` or removed. A new identity there would start signed in as that account. If you do not need it, delete it with `{del_cmd}` and run the command again. To create the identity signed in as that account on purpose, run `agent-shim identity add {name} --keep-keychain-login`."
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
                "The Keychain already holds a login filed for {to_dir} (service {to_service}). Remove it with `{}` or choose another name.",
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
/// Never exposes raw stderr in errors.
pub fn read_generic_password(
    runner: &dyn SecurityRunner,
    service: &str,
    account: Option<&str>,
) -> Result<Option<Vec<u8>>, KeychainError> {
    let mut args = vec!["find-generic-password", "-s", service];
    if let Some(acct) = account {
        args.extend(["-a", acct]);
    }
    args.push("-g");
    let res = runner.run(&args, None, PERSON_PROMPT_TIMEOUT);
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

/// Execute [`KeychainLoginPlan`]: read old password, write under new service via
/// `security -i`, verify presence, and roll back the destination copy on failure.
pub fn copy_keychain_login(
    runner: &dyn SecurityRunner,
    plan: &KeychainLoginPlan,
) -> Result<(), KeychainError> {
    if plan.already_copied {
        return Ok(());
    }
    let Some(bytes) = read_generic_password(runner, &plan.from_service, Some(&plan.account))?
    else {
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "The login stored under {} disappeared before it could be copied.",
                plan.from_service
            ),
            status: None,
        });
    };
    if bytes.is_empty() {
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: format!(
                "The login stored under {} has an empty password, so there is nothing to copy.",
                plan.from_service
            ),
            status: None,
        });
    }
    if let Err(err) = write_generic_password(runner, &plan.to_service, &plan.account, &bytes) {
        let _ = delete_generic_password(runner, &plan.to_service, Some(&plan.account));
        return Err(err);
    }
    let present = lookup_attributes(runner, &plan.to_service, None)?.is_some();
    if !present {
        let rollback = delete_generic_password(runner, &plan.to_service, Some(&plan.account));
        let mut msg = format!(
            "The login under {} was not found afterwards, so the copy was removed and the old login kept.",
            plan.to_service
        );
        if let Err(rb_err) = rollback {
            msg.push(' ');
            msg.push_str(&rb_err.message);
        }
        return Err(KeychainError {
            kind: KeychainErrorKind::Login,
            message: msg,
            status: None,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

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
    fn service_hash_matches_sha256_prefix() {
        let svc = claude_code_keychain_service("/tmp/test-config");
        assert!(svc.starts_with("Claude Code-credentials-"));
        assert_eq!(svc.len(), "Claude Code-credentials-".len() + 8);
    }

    #[test]
    fn unpack_keyring_token_decodes_envelope_and_falls_back() {
        // {"token":{"access_token":"sk-ant-test-123"}} base64 = eyJ0b2tlbiI6eyJhY2Nlc3NfdG9rZW4iOiJzay1hbnQtdGVzdC0xMjMifX0=
        let wrapped =
            "  go-keyring-base64:eyJ0b2tlbiI6eyJhY2Nlc3NfdG9rZW4iOiJzay1hbnQtdGVzdC0xMjMifX0=  ";
        assert_eq!(unpack_keyring_token(wrapped), "sk-ant-test-123");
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
