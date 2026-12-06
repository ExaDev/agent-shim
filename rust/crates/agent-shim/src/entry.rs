//! How the binary is entered: the name it was invoked under, the environment with the old variable names aliased, and handing a call it does not implement to the TypeScript executable.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use agent_shim_core::legacy::{alias_legacy_env, is_invoked_as_claude};
use agent_shim_core::paths::resolve_agent_shim_home;

use crate::embedded;

/// The environment variable naming the TypeScript executable a call is handed to when it is not answered natively.
pub const DELEGATE_VARIABLE: &str = "AGENT_SHIM_TS_EXECUTABLE";

/// The environment variable through which the TypeScript side learns the name this binary was invoked under, which Windows cannot hand over as an argument zero.
pub const INVOKED_VARIABLE: &str = "AGENT_SHIM_INVOKED_AS";

/// The environment variable through which the TypeScript side learns which executable to re-enter by, so a daemon it starts runs what is native.
pub const ENTRY_VARIABLE: &str = "AGENT_SHIM_ENTRY";

/// The process's environment with each `CLAUDE_USE_*` variable also under its `AGENT_SHIM_*` name, unless that is set.
pub fn environment() -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    alias_legacy_env(&mut env);
    env
}

/// The name the binary was invoked under: the last component of its first argument.
pub fn invoked_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|path| {
            std::path::Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "agent-shim".to_owned())
}

/// Whether the binary was invoked as the client's own command, which launches the client under an identity.
pub fn invoked_as_claude() -> bool {
    is_invoked_as_claude(&invoked_name())
}

/// The path of this running binary, which the TypeScript side re-enters by.
fn entry_path() -> OsString {
    std::env::current_exe()
        .map(PathBuf::into_os_string)
        .unwrap_or_default()
}

/// The TypeScript executable calls are handed to: the one `AGENT_SHIM_TS_EXECUTABLE` names, else the one this build carries, written out under the state root on first use.
pub fn delegate_target() -> Option<OsString> {
    if let Some(named) = std::env::var_os(DELEGATE_VARIABLE).filter(|path| !path.is_empty()) {
        return Some(named);
    }
    if embedded::EMBEDDED.is_empty() {
        return None;
    }
    let env = environment();
    let home = env
        .get("HOME")
        .cloned()
        .filter(|home| !home.is_empty())
        .unwrap_or_else(|| "/".to_owned());
    let root = resolve_agent_shim_home(&|name| env.get(name).cloned(), &home, &|path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
    });
    let name = if cfg!(windows) {
        "agent-shim-ts.exe"
    } else {
        "agent-shim-ts"
    };
    let token = format!("{}", std::process::id());
    embedded::extract(
        std::path::Path::new(&root),
        embedded::EMBEDDED,
        name,
        &token,
    )
    .ok()
    .map(PathBuf::into_os_string)
}

/// Replaces this process with the TypeScript executable: the same arguments, the aliased environment, and the name the binary was invoked under as its own, so what dispatches on the name sees the one it would have seen. The process id, the open descriptors and the signals are the TypeScript process's own. Returns only when that cannot be done.
#[cfg(unix)]
pub fn hand_over(args: &[String], explain: &str) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let Some(executable) = delegate_target() else {
        eprintln!(
            "agent-shim: {explain}, and this build carries no TypeScript executable and none is named in {DELEGATE_VARIABLE}"
        );
        return ExitCode::from(1);
    };
    let error = std::process::Command::new(&executable)
        .arg0(invoked_name())
        .args(args)
        .env_clear()
        .envs(environment())
        .env(ENTRY_VARIABLE, entry_path())
        .env(INVOKED_VARIABLE, invoked_name())
        .exec();
    eprintln!(
        "agent-shim: cannot run {}: {error}",
        executable.to_string_lossy()
    );
    ExitCode::from(1)
}

/// Runs the TypeScript executable with the same arguments and the aliased environment and exits as it does; the process cannot be replaced here.
#[cfg(not(unix))]
pub fn hand_over(args: &[String], explain: &str) -> ExitCode {
    let Some(executable) = delegate_target() else {
        eprintln!(
            "agent-shim: {explain}, and this build carries no TypeScript executable and none is named in {DELEGATE_VARIABLE}"
        );
        return ExitCode::from(1);
    };
    match std::process::Command::new(&executable)
        .args(args)
        .env_clear()
        .envs(environment())
        .env(ENTRY_VARIABLE, entry_path())
        .env(INVOKED_VARIABLE, invoked_name())
        .status()
    {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(error) => {
            eprintln!(
                "agent-shim: cannot run {}: {error}",
                executable.to_string_lossy()
            );
            ExitCode::from(1)
        }
    }
}
