//! CLI handlers for `agent-shim credential <store|warm|forget|push>` and hidden `__identity-lock-v1 <name>`.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use agent_shim_core::config_store::ConfigStoreError;
use agent_shim_core::credentials::cache::{
    CachedCredential, CredentialCacheEnv, CredentialCachePort, CredentialCacheStore,
    effective_store, identity_entry_after_owner, parse_cached_credential, serialised_for,
    shares_cache_file, ttl_ms,
};
use agent_shim_core::credentials::{
    CREDENTIAL_INTERACTIVE_TIMEOUT_MS, CredentialBlock, CredentialPort, CredentialResolution,
    ResolveCredentialParams, describe_credential, resolve_credential,
};
use agent_shim_core::launcher_core::lock::IdentityLockError;
use agent_shim_core::names::{
    MAX_NAME_BYTES, is_file_name, is_stored_name, stored_name_rule, unsafe_name_message,
};
use agent_shim_core::shell_quote::shell_quoted;
use agent_shim_core::stores::identities::{
    IDENTITY_FILE, IdentityCredentialChange, cache_file_name_for, identity_cache_key,
    identity_id_of, identity_not_found, identity_records, provider_cache_key, read_identity_by_id,
    require_stored_identity_id, set_identity_credential, store_identity_token,
};
use agent_shim_core::stores::providers::read_provider;
use agent_shim_door::provider_route::parse_credential_block;
use agent_shim_host::parse_url;
use serde_json::{Value, json};

use crate::launcher::real_ports::{
    RealConfigFs, RealCredentialCachePort, RealCredentialPort, RealFarmFs, next_token,
    non_waiting_identity_names_lock_ports, now_epoch_ms_u64, real_identity_names_lock_ports,
    resolve_home_dir, with_identity_names_lock,
};
use crate::parse::Parsed;

use super::error::{CliError, EXIT_FAILURE};
use super::format::CliContext;
use super::parsers::is_time_zone;
use super::provider::provider_not_found;

const FILE_NAME_FIRST_CHARS: &str = "A-Za-z0-9";
const FILE_NAME_CHARS: &str = "A-Za-z0-9._@-";

fn file_name_rule() -> String {
    format!(
        "must start with a letter or digit, contain only letters, digits, dots, dashes, underscores and at signs, and be at most {MAX_NAME_BYTES} bytes"
    )
}

/// POSIX shell that sets `root` to the remote host's state root exactly as
/// `resolveAgentShimHome` would: `AGENT_SHIM_HOME`, else `CLAUDE_USE_HOME`,
/// else `~/.agent-shim`, else an existing `~/.claude-use`.
const REMOTE_ROOT_SCRIPT: &str = "root=\"${AGENT_SHIM_HOME:-${CLAUDE_USE_HOME:-}}\"; if [ -z \"$root\" ]; then if [ -d \"$HOME/.agent-shim\" ]; then root=\"$HOME/.agent-shim\"; elif [ -d \"$HOME/.claude-use\" ]; then root=\"$HOME/.claude-use\"; else root=\"$HOME/.agent-shim\"; fi; fi";

/// OpenSSH's exit status when it cannot complete the connection.
const SSH_CONNECTION_FAILURE_STATUS: i32 = 255;

const REMOTE_REPLY_MARKER: &str = "agent-shim-push-reply";
/// Frame written by `__identity-lock-v1` once payload JSON has been validated.
pub const REMOTE_LOCK_FRAME: &str = "\x00agent-shim-identity-lock-v1\x00";
/// Frame printed before the NUL-delimited refusal fields of the remote push script.
pub const REMOTE_REPLY_FRAME: &str = "\x00agent-shim-push-reply\x00";

const REMOTE_NO_IDENTITY_STATUS: u8 = 3;
const REMOTE_DUPLICATE_IDENTITY_STATUS: u8 = 4;
const REMOTE_UNSAFE_ID_STATUS: u8 = 5;
const REMOTE_FOREIGN_ENTRY_STATUS: u8 = 6;
const REMOTE_IDENTITY_BUSY_STATUS: u8 = 7;
const REMOTE_FOREIGN_ENTRY_FIELDS: usize = 4;

/// Output from invoking a remote command over SSH with stdin input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshResult {
    pub status: Option<i32>,
    pub stdout: String,
}

/// Everything the credential commands touch outside the config tree, injectable for tests.
pub struct CredentialCommandPorts<'a> {
    pub credentials: &'a dyn CredentialPort,
    pub cache: &'a dyn CredentialCachePort,
    pub is_macos: bool,
    pub now_ms: &'a dyn Fn() -> u64,
    pub ssh: &'a dyn Fn(&str, &str, &str) -> SshResult,
    pub read_input: &'a mut dyn FnMut() -> Result<String, String>,
}

struct CapturedCommand {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_command_with_stdin(
    program: &str,
    args: &[&str],
    input: &str,
    env: Option<&BTreeMap<String, String>>,
    inherit_stderr: bool,
    timeout_ms: u64,
) -> Result<CapturedCommand, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(env_map) = env {
        cmd.env_clear();
        for (k, v) in env_map {
            cmd.env(k, v);
        }
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    if inherit_stderr {
        cmd.stderr(Stdio::inherit());
    } else {
        cmd.stderr(Stdio::piped());
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to run {program}: {err}"))?;

    let mut in_pipe = child.stdin.take();
    let payload = input.as_bytes().to_vec();
    let in_handle = std::thread::spawn(move || {
        if let Some(mut pipe) = in_pipe.take() {
            let _ = pipe.write_all(&payload);
            let _ = pipe.flush();
        }
    });

    let mut out_pipe = child.stdout.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = out_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut err_pipe = child.stderr.take();
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = err_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let limit = Duration::from_millis(timeout_ms.max(1));
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code(),
            Ok(None) if started.elapsed() >= limit => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };

    let _ = in_handle.join();
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = if inherit_stderr {
        String::new()
    } else {
        err_handle.join().unwrap_or_default()
    };

    if timed_out {
        return Err(format!("{program} timed out after {timeout_ms}ms"));
    }

    Ok(CapturedCommand {
        status,
        stdout,
        stderr,
    })
}

fn read_standard_input() -> Result<String, String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|err| err.to_string())?;
    Ok(buf)
}

struct CredentialPortWithCache<'a> {
    base: &'a dyn CredentialPort,
    cache: &'a dyn CredentialCachePort,
    is_macos: bool,
    now_ms: &'a dyn Fn() -> u64,
}

impl CredentialPort for CredentialPortWithCache<'_> {
    fn read_secret_file(&self, file_path: &str) -> agent_shim_core::credentials::SecretFileRead {
        self.base.read_secret_file(file_path)
    }

    fn run_command(
        &self,
        argv: &[String],
        options: agent_shim_core::credentials::CredentialCommandOptions,
    ) -> agent_shim_core::credentials::CredentialCommandResult {
        self.base.run_command(argv, options)
    }

    fn person_present(&self) -> bool {
        self.base.person_present()
    }

    fn cache(&self) -> Option<CredentialCacheEnv<'_>> {
        Some(CredentialCacheEnv {
            port: self.cache,
            is_macos: self.is_macos,
            now_ms: self.now_ms,
        })
    }
}

/// Executes `agent-shim credential <verb>` using live OS/Keychain/SSH ports.
///
/// # Errors
///
/// Returns [`CliError`] on invalid usage, missing targets, lock conflicts, or unavailable credentials.
pub fn handle_credential(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let home = resolve_home_dir(&ctx.env);
    let env_for_ssh = ctx.env.clone();
    let cred_port = RealCredentialPort::without_cache(home);
    let cache_port = RealCredentialCachePort::new(ctx.paths.clone());
    let ssh_fn = |host: &str, remote_command: &str, input: &str| match run_command_with_stdin(
        "ssh",
        &["--", host, remote_command],
        input,
        Some(&env_for_ssh),
        true,
        CREDENTIAL_INTERACTIVE_TIMEOUT_MS,
    ) {
        Ok(out) => SshResult {
            status: out.status,
            stdout: out.stdout,
        },
        Err(_) => SshResult {
            status: None,
            stdout: String::new(),
        },
    };
    let mut read_stdin = read_standard_input;
    let mut ports = CredentialCommandPorts {
        credentials: &cred_port,
        cache: &cache_port,
        is_macos: cfg!(target_os = "macos"),
        now_ms: &now_epoch_ms_u64,
        ssh: &ssh_fn,
        read_input: &mut read_stdin,
    };
    handle_credential_with_ports(parsed, ctx, &mut ports)
}

/// Executes `agent-shim credential <verb>` against injected ports.
///
/// # Errors
///
/// Returns [`CliError`] on invalid usage, missing targets, lock conflicts, or unavailable credentials.
pub fn handle_credential_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &mut CredentialCommandPorts<'_>,
) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "store" => cmd_store(parsed, ctx, ports),
        "warm" => cmd_warm(parsed, ctx, ports),
        "forget" => cmd_forget(parsed, ctx, ports),
        "push" => cmd_push(parsed, ctx, ports),
        _ => Err(CliError::Usage(format!(
            "Unknown credential subcommand \"{verb}\"."
        ))),
    }
}

/// Executes hidden internal `__identity-lock-v1 <name>` using live OS ports.
///
/// # Errors
///
/// Returns [`CliError`] on invalid payload/name or exits silently with protocol status codes.
pub fn handle_identity_lock_v1(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let home = resolve_home_dir(&ctx.env);
    let cred_port = RealCredentialPort::without_cache(home);
    let cache_port = RealCredentialCachePort::new(ctx.paths.clone());
    let ssh_fn = |_: &str, _: &str, _: &str| SshResult {
        status: None,
        stdout: String::new(),
    };
    let mut read_stdin = read_standard_input;
    let mut ports = CredentialCommandPorts {
        credentials: &cred_port,
        cache: &cache_port,
        is_macos: cfg!(target_os = "macos"),
        now_ms: &now_epoch_ms_u64,
        ssh: &ssh_fn,
        read_input: &mut read_stdin,
    };
    handle_identity_lock_v1_with_ports(parsed, ctx, &mut ports)
}

/// Executes hidden internal `__identity-lock-v1 <name>` against injected ports.
///
/// # Errors
///
/// Returns [`CliError`] on invalid payload/name or exits silently with protocol status codes.
pub fn handle_identity_lock_v1_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &mut CredentialCommandPorts<'_>,
) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let input = (ports.read_input)()
        .map_err(|err| CliError::Failure(format!("Failed to read credential input: {err}")))?;
    let wrapped = format!("{{{input}");
    let Some(credential) = parse_cached_credential(&wrapped) else {
        return Err(CliError::Failure(
            "Invalid remote credential input.".to_owned(),
        ));
    };

    ctx.io.out_raw(REMOTE_LOCK_FRAME.as_bytes());

    let script = remote_identity_push_script(name)?;
    let farm_fs = RealFarmFs::new();
    let token = next_token();
    let lock_ports = non_waiting_identity_names_lock_ports(&farm_fs, &token);

    let outcome = with_identity_names_lock(&ctx.paths, &lock_ports, || -> Result<(), CliError> {
        let records = identity_records(&RealConfigFs, &ctx.paths)?;
        if !records.iter().any(|r| r.name.as_deref() == Some(name)) {
            return Err(CliError::SilentExit(REMOTE_NO_IDENTITY_STATUS));
        }

        let canonical_id = match identity_id_of(&RealConfigFs, &ctx.paths, name) {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Err(CliError::Failure(
                    "Remote identity disappeared while locked.".to_owned(),
                ));
            }
            Err(ConfigStoreError::DuplicateIdentityName { .. }) => {
                return Err(CliError::SilentExit(REMOTE_DUPLICATE_IDENTITY_STATUS));
            }
            Err(other) => return Err(CliError::from(other)),
        };

        let mut env = ctx.env.clone();
        env.insert("AGENT_SHIM_HOME".to_owned(), ctx.paths.root.clone());
        env.insert("AGENT_SHIM_RECEIVER_ID".to_owned(), canonical_id.clone());
        let full_script = format!("{REMOTE_ROOT_SCRIPT}; {script}");
        let result = run_command_with_stdin(
            "/bin/sh",
            &["-c", &full_script],
            "",
            Some(&env),
            false,
            CREDENTIAL_INTERACTIVE_TIMEOUT_MS,
        )
        .map_err(CliError::Failure)?;

        if result.status == Some(0) {
            let fields = remote_reply_fields(&result.stdout);
            let Some(checked_id) = fields.first().copied() else {
                return Err(CliError::Failure(
                    "Remote identity check returned an invalid id.".to_owned(),
                ));
            };
            if !is_file_name(checked_id) || checked_id != canonical_id {
                return Err(CliError::Failure(
                    "Remote identity check returned an invalid id.".to_owned(),
                ));
            }
            ports
                .cache
                .write(
                    CredentialCacheStore::File,
                    &identity_cache_key(checked_id),
                    &credential,
                )
                .map_err(CliError::Failure)?;
        }

        ctx.io.out_raw(result.stdout.as_bytes());
        ctx.io.err_raw(result.stderr.as_bytes());

        if result.status == Some(0) {
            Ok(())
        } else {
            let code = result
                .status
                .and_then(|s| u8::try_from(s).ok())
                .unwrap_or(EXIT_FAILURE);
            Err(CliError::SilentExit(code))
        }
    });

    match outcome {
        Ok(res) => res,
        Err(IdentityLockError::Busy { .. }) => {
            Err(CliError::SilentExit(REMOTE_IDENTITY_BUSY_STATUS))
        }
        Err(other @ (IdentityLockError::Lost { .. } | IdentityLockError::Fs(_))) => {
            Err(CliError::Failure(other.to_string()))
        }
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn map_lock_err(err: IdentityLockError) -> CliError {
    CliError::Failure(err.to_string())
}

fn is_ssh_host(host: &str) -> bool {
    let mut bytes = host.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let is_first_ok = first.is_ascii_alphanumeric() || matches!(first, b'.' | b'_' | b'@' | b':');
    is_first_ok
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b':' | b'-'))
}

fn remote_shell_command(script: &str) -> String {
    format!("exec /bin/sh -c {}", shell_quoted(script))
}

fn remote_reply(fields: &[&str]) -> String {
    format!(
        "printf '\\000%s\\000' '{REMOTE_REPLY_MARKER}'; printf '%s\\000' {}",
        fields.join(" ")
    )
}

fn remote_reply_fields(stdout: &str) -> Vec<&str> {
    let Some(at) = stdout.find(REMOTE_REPLY_FRAME) else {
        return Vec::new();
    };
    let after = &stdout[at + REMOTE_REPLY_FRAME.len()..];
    let mut parts: Vec<&str> = after.split('\x00').collect();
    if !parts.is_empty() {
        parts.pop();
    }
    parts
}

fn remote_owner_check() -> String {
    let reply = remote_reply(&["\"$root\"", "\"$file\"", "\"$other\"", "\"$present\""]);
    [
        "if [ -f \"$target\" ]; then".to_owned(),
        "all=$(grep -oE '\"owner\"[[:space:]]*:' \"$target\" | wc -l);".to_owned(),
        "mine=$(grep -oE '\"owner\"[[:space:]]*:[[:space:]]*\"([^\"\\\\]|\\\\.)*\"' \"$target\" | sed 's/^\"owner\"[[:space:]]*:[[:space:]]*//' | grep -cxF \"\\\"$owner\\\"\");".to_owned(),
        format!(
            "if [ $((all)) -ne $((mine)) ]; then other=$(grep -oE '\"owner\"[[:space:]]*:[[:space:]]*(\"([^\"\\\\]|\\\\.)*\")?' \"$target\" | sed 's/^\"owner\"[[:space:]]*:[[:space:]]*//' | grep -vxF \"\\\"$owner\\\"\" | head -n 1 | sed 's/^\"//; s/\"$//'); present=; case \"$other\" in *\\\\*) present=?;; \"provider \"*) if [ -f \"$root/providers/${{other#provider }}.json\" ]; then present=1; fi;; esac; {reply}; exit {REMOTE_FOREIGN_ENTRY_STATUS}; fi;"
        ),
        "fi".to_owned(),
    ]
    .join(" ")
}

fn remote_identity_push_script(name: &str) -> Result<String, CliError> {
    if !is_file_name(name) {
        return Err(CliError::Usage(format!(
            "\"{name}\" is not an identity name that can be pushed."
        )));
    }
    let reply_unsafe = remote_reply(&["\"$id\""]);
    let reply_ok = remote_reply(&["\"$id\""]);
    let owner_check = remote_owner_check();
    Ok([
        "export LC_ALL=C".to_owned(),
        "id=\"$AGENT_SHIM_RECEIVER_ID\"".to_owned(),
        format!(
            "case \"$id\" in [{FILE_NAME_FIRST_CHARS}]*) ;; *) {reply_unsafe}; exit {REMOTE_UNSAFE_ID_STATUS};; esac"
        ),
        format!(
            "rest=$(printf '%s/' \"$id\" | tr -d '{FILE_NAME_CHARS}'); if [ \"$rest\" = / ]; then :; else {reply_unsafe}; exit {REMOTE_UNSAFE_ID_STATUS}; fi"
        ),
        format!(
            "if [ \"${{#id}}\" -gt {MAX_NAME_BYTES} ]; then {reply_unsafe}; exit {REMOTE_UNSAFE_ID_STATUS}; fi"
        ),
        "file=\"identity_$(printf '%s' \"$id\" | tr -c 'A-Za-z0-9._-' '_').json\"; target=\"$root/credential-cache/$file\"".to_owned(),
        format!("owner=\"identity $id\"; {owner_check}"),
        reply_ok,
    ]
    .join("; "))
}

fn remote_provider_push_script(cache_key: &str) -> String {
    let file_expr = format!("file={}", shell_quoted(&cache_file_name_for(cache_key)));
    let owner_expr = format!("owner={}", shell_quoted(cache_key));
    let owner_check = remote_owner_check();
    [
        file_expr,
        "target=\"$root/credential-cache/$file\"".to_owned(),
        owner_expr,
        owner_check,
        "umask 077 && mkdir -p \"$root/credential-cache\" && cat > \"$target\"".to_owned(),
    ]
    .join("; ")
}

fn identity_aside_route(name: &str) -> String {
    format!(
        "On that host, give that identity another name with `agent-shim identity rename {name} {name}-old` (or another unused name), create the one to push to with `agent-shim identity add {name}`, which picks an id a push can write for, and push again. The identity renamed aside keeps its id, credential, cached entry and sign-in as they were."
    )
}

fn is_plain_shell_word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b':' | b'+' | b'=' | b'-')
        })
}

fn command_word(name: &str) -> String {
    if is_plain_shell_word(name) {
        name.to_owned()
    } else {
        shell_quoted(name)
    }
}

fn owner_from_reply(raw: &str) -> String {
    match serde_json::from_str::<Value>(&format!("\"{raw}\"")) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

fn provider_aside_route(name: &str, owner: &str, present: &str) -> String {
    let candidate = owner.strip_prefix("provider ");
    let other = candidate
        .filter(|c| is_stored_name(c) && shares_cache_file(owner, &provider_cache_key(name)));
    let Some(other) = other else {
        return format!(
            "No provider reads that entry: remove it there with `agent-shim credential forget --provider {}`, and push again.",
            command_word(name)
        );
    };
    let rename = format!(
        "`agent-shim provider rename {} {}`",
        command_word(other),
        command_word(&format!("{other}-2"))
    );
    let forget = format!(
        "`agent-shim credential forget --provider {}`",
        command_word(other)
    );
    let other_json = serde_json::to_string(other).unwrap_or_else(|_| format!("\"{other}\""));
    if present == "1" {
        return format!(
            "On that host, give provider {other_json} another name with {rename} (or another unused name), which moves its cached credential to that name's file, and push again."
        );
    }
    if present == "?" {
        format!(
            "Whether a provider {other_json} is defined on that host could not be told from its name in the entry: if `agent-shim provider list` there shows it, give it another name with {rename} (or another unused name), which moves its cached credential to that name's file, otherwise remove that entry there with {forget}, and push again."
        )
    } else {
        format!(
            "No provider on that host is named {other_json}: remove that entry there with {forget}, and push again."
        )
    }
}

struct Subject {
    name: String,
    subject: String,
    cache_key: String,
    credential: CredentialBlock,
}

fn subject_name(positional: Option<&str>, provider: Option<&str>) -> Result<String, CliError> {
    provider
        .or(positional)
        .map(str::to_owned)
        .ok_or_else(|| CliError::Usage("Name an identity, or pass --provider <name>.".to_owned()))
}

fn credential_subject(
    ctx: &CliContext<'_>,
    name: &str,
    as_provider: bool,
) -> Result<Subject, CliError> {
    if as_provider {
        let Some(provider) = read_provider(&RealConfigFs, &ctx.paths, name, &parse_url)? else {
            return Err(provider_not_found(name));
        };
        if provider.get("kind").and_then(Value::as_str) == Some("router") {
            return Err(CliError::Usage(format!(
                "Provider \"{name}\" is a router: it has no credential of its own."
            )));
        }
        let block = provider
            .get("credential")
            .and_then(parse_credential_block)
            .ok_or_else(|| {
                CliError::Failure(format!("Provider \"{name}\" has no credential block."))
            })?;
        return Ok(Subject {
            name: name.to_owned(),
            subject: format!("provider {name}"),
            cache_key: provider_cache_key(name),
            credential: block,
        });
    }

    let id = identity_id_of(&RealConfigFs, &ctx.paths, name)?;
    let identity = match &id {
        Some(id_str) => read_identity_by_id(&RealConfigFs, &ctx.paths, id_str, &is_time_zone)?,
        None => None,
    };
    let (Some(id), Some(identity)) = (id, identity) else {
        return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
    };
    let Some(cred_val) = identity.get("credential") else {
        return Err(CliError::Failure(format!(
            "Identity \"{name}\" has no credential block to cache; it uses its stored login. Give it one with `agent-shim identity set {name} --credential ...`."
        )));
    };
    let block = parse_credential_block(cred_val).ok_or_else(|| {
        CliError::Failure(format!(
            "Identity \"{name}\" has an unreadable credential block."
        ))
    })?;
    Ok(Subject {
        name: name.to_owned(),
        subject: format!("identity {name}"),
        cache_key: identity_cache_key(&id),
        credential: block,
    })
}

fn require_caching(
    subject: &Subject,
) -> Result<&agent_shim_core::credentials::cache::CredentialCacheConfig, CliError> {
    let Some(ref cache) = subject.credential.cache else {
        let flag = if subject.subject.starts_with("provider") {
            format!("provider set {}", subject.name)
        } else {
            format!("identity set {}", subject.name)
        };
        return Err(CliError::Failure(format!(
            "The credential for {} is not cached. Turn caching on with `agent-shim {flag} --credential-cache-ttl 12h` (or --credential-cache for no expiry).",
            subject.subject
        )));
    };
    Ok(cache)
}

fn cmd_store(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &mut CredentialCommandPorts<'_>,
) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <identity>.".to_owned()))?;
    if ctx.is_interactive {
        return Err(CliError::Usage(
            "Pass the token on standard input, so it never lands in your shell history: run `claude setup-token`, then pipe or redirect its token into this command."
                .to_owned(),
        ));
    }

    let farm_fs = RealFarmFs::new();
    let tok1 = next_token();
    let lock_ports1 = real_identity_names_lock_ports(&farm_fs, &tok1);
    let (selected_id, selected_file) = with_identity_names_lock(&ctx.paths, &lock_ports1, || {
        let id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
        let _ = read_identity_by_id(&RealConfigFs, &ctx.paths, &id, &is_time_zone)?;
        let id_path = Path::new(&ctx.paths.identities_dir)
            .join(&id)
            .join(IDENTITY_FILE);
        let file =
            std::fs::File::open(&id_path).map_err(|err| CliError::Failure(err.to_string()))?;
        Ok::<_, CliError>((id, file))
    })
    .map_err(map_lock_err)??;

    let input = (ports.read_input)()
        .map_err(|err| CliError::Failure(format!("Failed to read standard input: {err}")))?;

    let tok2 = next_token();
    let lock_ports2 = real_identity_names_lock_ports(&farm_fs, &tok2);
    let result = with_identity_names_lock(&ctx.paths, &lock_ports2, || -> Result<(), CliError> {
        let current_id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
        let original = selected_file
            .metadata()
            .map_err(|err| CliError::Failure(err.to_string()))?;
        let current_path = Path::new(&ctx.paths.identities_dir)
            .join(&current_id)
            .join(IDENTITY_FILE);
        let current =
            std::fs::metadata(&current_path).map_err(|err| CliError::Failure(err.to_string()))?;

        let same_inode = {
            #[cfg(unix)]
            {
                original.dev() == current.dev() && original.ino() == current.ino()
            }
            #[cfg(not(unix))]
            {
                let _ = (&original, &current);
                true
            }
        };

        if current_id != selected_id || !same_inode {
            return Err(CliError::Failure(format!(
                "Identity \"{name}\" changed while reading the token. Try again."
            )));
        }

        let stored = store_identity_token(
            &RealConfigFs,
            &ctx.paths,
            &current_id,
            &input,
            pid(),
            &next_token(),
        )?;
        let stored_path = stored.to_string_lossy().into_owned();
        let updated = set_identity_credential(
            &RealConfigFs,
            &ctx.paths,
            name,
            &IdentityCredentialChange::Update {
                sources: Some(vec![json!({ "file": stored_path })]),
                target: Some("oauthToken".to_owned()),
                cache: None,
            },
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        if let Some(block) = updated.get("credential").and_then(parse_credential_block) {
            ctx.io.out_line(&format!(
                "Identity \"{name}\" now authenticates with credential {}.",
                describe_credential(&block)
            ));
        }
        Ok(())
    })
    .map_err(map_lock_err)?;

    drop(selected_file);
    result
}

fn cmd_warm(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &mut CredentialCommandPorts<'_>,
) -> Result<(), CliError> {
    let positional = parsed.args.first().map(String::as_str);
    let provider_opt = parsed.str_opt("provider");
    let chosen = subject_name(positional, provider_opt)?;

    let work = |ctx: &mut CliContext<'_>| -> Result<(), CliError> {
        let subject = credential_subject(ctx, &chosen, provider_opt.is_some())?;
        let block = require_caching(&subject)?.clone();
        let port = CredentialPortWithCache {
            base: ports.credentials,
            cache: ports.cache,
            is_macos: ports.is_macos,
            now_ms: ports.now_ms,
        };
        let resolution = resolve_credential(&ResolveCredentialParams {
            credential: &subject.credential,
            env: &ctx.env,
            port: &port,
            subject: &subject.subject,
            cache_key: Some(&subject.cache_key),
            refresh: true,
        });
        match resolution {
            CredentialResolution::Unavailable { message, .. } => {
                return Err(CliError::CredentialUnavailable(message));
            }
            CredentialResolution::Resolved(_) => {}
        }
        let limit = ttl_ms(&block).map_err(CliError::Failure)?;
        let expiry_text = match limit {
            None => "no expiry".to_owned(),
            Some(_) => format!("expires after {}", block.ttl.as_deref().unwrap_or("")),
        };
        ctx.io.out_line(&format!(
            "Cached the credential for {} in the {} store ({expiry_text}).",
            subject.subject,
            effective_store(&block, ports.is_macos).as_str()
        ));
        Ok(())
    };

    if provider_opt.is_none() {
        let farm_fs = RealFarmFs::new();
        let tok = next_token();
        let lock_ports = real_identity_names_lock_ports(&farm_fs, &tok);
        let paths = ctx.paths.clone();
        with_identity_names_lock(&paths, &lock_ports, || work(ctx)).map_err(map_lock_err)?
    } else {
        work(ctx)
    }
}

fn cmd_forget(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &mut CredentialCommandPorts<'_>,
) -> Result<(), CliError> {
    let positional = parsed.args.first().map(String::as_str);
    let provider_opt = parsed.str_opt("provider");
    let chosen = subject_name(positional, provider_opt)?;

    let work = |ctx: &mut CliContext<'_>| -> Result<(), CliError> {
        let (subject_text, cache_key) = if provider_opt.is_some() {
            if !is_stored_name(&chosen) {
                return Err(CliError::Failure(unsafe_name_message(
                    &chosen,
                    "provider",
                    &stored_name_rule(),
                )));
            }
            if let Some(provider) = read_provider(&RealConfigFs, &ctx.paths, &chosen, &parse_url)?
                && provider.get("kind").and_then(Value::as_str) == Some("router")
            {
                return Err(CliError::Usage(format!(
                    "Provider \"{chosen}\" is a router: it has no credential of its own."
                )));
            }
            (format!("provider {chosen}"), provider_cache_key(&chosen))
        } else {
            let subject = credential_subject(ctx, &chosen, false)?;
            (subject.subject, subject.cache_key)
        };

        ports
            .cache
            .remove(CredentialCacheStore::File, &cache_key)
            .map_err(CliError::Failure)?;
        if ports.is_macos {
            ports
                .cache
                .remove(CredentialCacheStore::Keychain, &cache_key)
                .map_err(CliError::Failure)?;
        }
        ctx.io.out_line(&format!(
            "Removed the cached credential for {subject_text}."
        ));
        Ok(())
    };

    if provider_opt.is_none() {
        let farm_fs = RealFarmFs::new();
        let tok = next_token();
        let lock_ports = real_identity_names_lock_ports(&farm_fs, &tok);
        let paths = ctx.paths.clone();
        with_identity_names_lock(&paths, &lock_ports, || work(ctx)).map_err(map_lock_err)?
    } else {
        work(ctx)
    }
}

fn cmd_push(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &mut CredentialCommandPorts<'_>,
) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <identity>.".to_owned()))?;
    let host = parsed
        .args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <host>.".to_owned()))?;
    let provider_opt = parsed.str_opt("provider");

    if !is_ssh_host(host) {
        return Err(CliError::Usage(format!(
            "\"{host}\" is not a host ssh can take."
        )));
    }
    let is_provider = provider_opt.is_some();
    let chosen = subject_name(Some(name), provider_opt)?;

    let work = |ctx: &mut CliContext<'_>| -> Result<(), CliError> {
        let subject = credential_subject(ctx, &chosen, is_provider)?;
        if is_provider && !is_file_name(&subject.name) {
            let name_json = serde_json::to_string(&subject.name)
                .unwrap_or_else(|_| format!("\"{}\"", subject.name));
            return Err(CliError::Failure(format!(
                "Provider {name_json} cannot be pushed: its name {}, which the script on the other host and the cache file's owner need. Give it a name that does here with `agent-shim provider rename <name> <new name>`, and push again; nothing was sent.",
                file_name_rule()
            )));
        }
        let _ = require_caching(&subject)?;
        let port = CredentialPortWithCache {
            base: ports.credentials,
            cache: ports.cache,
            is_macos: ports.is_macos,
            now_ms: ports.now_ms,
        };
        let resolved = match resolve_credential(&ResolveCredentialParams {
            credential: &subject.credential,
            env: &ctx.env,
            port: &port,
            subject: &subject.subject,
            cache_key: Some(&subject.cache_key),
            refresh: false,
        }) {
            CredentialResolution::Resolved(res) => res,
            CredentialResolution::Unavailable { message, .. } => {
                return Err(CliError::CredentialUnavailable(message));
            }
        };

        let cached = CachedCredential {
            owner: None,
            token: resolved.token,
            fetched_at: resolved.cached_at.unwrap_or_else(ports.now_ms),
            source: resolved.source,
        };
        let entry = if is_provider {
            serialised_for(&cached, &subject.cache_key)
        } else {
            identity_entry_after_owner(&cached)
        };
        if !is_provider && !is_file_name(&subject.name) {
            return Err(CliError::Usage(format!(
                "\"{}\" is not an identity name that can be pushed.",
                subject.name
            )));
        }
        let remote_command = if is_provider {
            remote_shell_command(&format!(
                "{REMOTE_ROOT_SCRIPT}; {}",
                remote_provider_push_script(&subject.cache_key)
            ))
        } else {
            remote_shell_command(&format!(
                "exec agent-shim __identity-lock-v1 {}",
                subject.name
            ))
        };

        let SshResult { status, stdout } = (ports.ssh)(host, &remote_command, &entry);
        if !is_provider
            && status.is_some()
            && status != Some(SSH_CONNECTION_FAILURE_STATUS)
            && !stdout.contains(REMOTE_LOCK_FRAME)
        {
            return Err(CliError::Failure(format!(
                "The remote identity lock receiver on {host} did not confirm the transfer. Upgrade agent-shim there and retry."
            )));
        }
        if !is_provider && status == Some(i32::from(REMOTE_IDENTITY_BUSY_STATUS)) {
            return Err(CliError::Failure(format!(
                "An identity operation is in progress on {host}; retry the credential push when it finishes."
            )));
        }
        let reply = remote_reply_fields(&stdout);
        if !is_provider && status == Some(i32::from(REMOTE_NO_IDENTITY_STATUS)) {
            return Err(CliError::Failure(format!(
                "No identity on {host} is named \"{}\", so nothing was written there. Create it there with `agent-shim identity add {}`, then push again; if `agent-shim identity list` there already shows the name, do what it says for that identity there first instead, and push again.",
                subject.name, subject.name
            )));
        }
        if !is_provider && status == Some(i32::from(REMOTE_UNSAFE_ID_STATUS)) && !reply.is_empty() {
            let id_json =
                serde_json::to_string(reply[0]).unwrap_or_else(|_| format!("\"{}\"", reply[0]));
            return Err(CliError::Failure(format!(
                "The identity named \"{}\" on {host} is stored under the id {id_json}, which a push cannot write for, so nothing was written there. {}",
                subject.name,
                identity_aside_route(&subject.name)
            )));
        }
        if status == Some(i32::from(REMOTE_FOREIGN_ENTRY_STATUS))
            && reply.len() >= REMOTE_FOREIGN_ENTRY_FIELDS
        {
            let root = reply[0];
            let file = reply[1];
            let raw = reply[2];
            let present = reply[3];
            let owner = owner_from_reply(raw);
            let owner_text = if owner.is_empty() {
                "an owner that is not a string"
            } else {
                &owner
            };
            let held = format!(
                "The cache file {root}/credential-cache/{file} on {host} already holds a credential recorded for {owner_text}, not for {}, so nothing was written there, and that entry is left as it is.",
                subject.subject
            );
            let hint = if is_provider {
                provider_aside_route(&subject.name, &owner, present)
            } else {
                identity_aside_route(&subject.name)
            };
            return Err(CliError::Failure(format!("{held} {hint}")));
        }
        if !is_provider && status == Some(i32::from(REMOTE_DUPLICATE_IDENTITY_STATUS)) {
            return Err(CliError::Failure(format!(
                "More than one identity on {host} is named \"{}\", so nothing was written there. Rename all but one there by its id with `agent-shim identity rename <id> <new name> --id`.",
                subject.name
            )));
        }
        if status != Some(0) {
            let status_desc = match status {
                None => "without a status".to_owned(),
                Some(code) => code.to_string(),
            };
            return Err(CliError::Failure(format!(
                "Could not write the credential cache for {} on {host} (ssh exited {status_desc}).",
                subject.subject
            )));
        }

        let kind = if is_provider { "provider" } else { "identity" };
        ctx.io.out_line(&format!(
            "Wrote the credential for {} to {host}. There, set the credential's cache store to file: `agent-shim {kind} set {} --credential-cache-store file`.",
            subject.subject, subject.name
        ));
        Ok(())
    };

    if is_provider {
        work(ctx)
    } else {
        let farm_fs = RealFarmFs::new();
        let tok = next_token();
        let lock_ports = real_identity_names_lock_ports(&farm_fs, &tok);
        let paths = ctx.paths.clone();
        with_identity_names_lock(&paths, &lock_ports, || work(ctx)).map_err(map_lock_err)?
    }
}
