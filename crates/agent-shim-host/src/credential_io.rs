//! What resolving a credential asks the machine: a secret file's contents, and whether a person can answer a prompt.

use std::path::Path;
#[cfg(target_os = "macos")]
use std::time::Duration;

use agent_shim_core::credentials::SecretFileRead;
use agent_shim_core::path_norm::expand_tilde;

/// What `launchctl managername` prints inside a logged-in macOS desktop session. A process reached over SSH or started by a daemon has another manager.
#[cfg(target_os = "macos")]
const MACOS_GUI_SESSION_MANAGER: &str = "Aqua";
/// How long `launchctl` may take to name the session manager, which it answers from memory.
#[cfg(target_os = "macos")]
const DESKTOP_SESSION_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads the secret file `file_path`, absolute or under `~`, which is `home`. The mode is given only where files have permission bits.
#[must_use]
pub fn read_secret_file(file_path: &str, home: &str) -> SecretFileRead {
    let expanded = expand_tilde(file_path, home);
    let path = Path::new(&expanded);
    let read = std::fs::metadata(path).and_then(|meta| Ok((meta, std::fs::read(path)?)));
    match read {
        Ok((meta, content)) => SecretFileRead::Found {
            content: String::from_utf8_lossy(&content).into_owned(),
            mode: mode_of(&meta),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => SecretFileRead::Missing,
        Err(err) => SecretFileRead::Unreadable(format!("cannot be read ({err})")),
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.mode())
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

/// Whether a person can answer a prompt now: standard input is a terminal, or there is a desktop session to show a dialog in. Blocks while macOS is asked which session this is.
#[must_use]
pub fn person_present() -> bool {
    #[cfg(unix)]
    let terminal = agent_shim_os::tty::isatty_stdin();
    #[cfg(windows)]
    let terminal = agent_shim_win::console::is_console_stdin();
    terminal || has_desktop_session()
}

#[cfg(target_os = "macos")]
fn has_desktop_session() -> bool {
    let asked =
        crate::keychain::run_within("launchctl", &["managername"], None, DESKTOP_SESSION_TIMEOUT);
    asked.status == Some(0) && asked.stdout.trim() == MACOS_GUI_SESSION_MANAGER
}

#[cfg(all(unix, not(target_os = "macos")))]
fn has_desktop_session() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Windows is not asked, so only a terminal counts there.
#[cfg(windows)]
fn has_desktop_session() -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_secret_file_that_cannot_be_read_is_not_a_missing_one() {
        let home = std::env::temp_dir().join(format!("secret-file-{}", std::process::id()));
        std::fs::create_dir_all(home.join("directory")).expect("mkdir");
        std::fs::write(home.join("token"), "secret").expect("write");
        let home_text = home.to_string_lossy();
        let found = read_secret_file("~/token", &home_text);
        let missing = read_secret_file("~/absent", &home_text);
        let unreadable = read_secret_file("~/directory", &home_text);
        std::fs::remove_dir_all(&home).expect("remove");
        assert!(
            matches!(found, SecretFileRead::Found { content, mode: Some(_) } if content == "secret")
        );
        assert_eq!(missing, SecretFileRead::Missing);
        assert!(matches!(unreadable, SecretFileRead::Unreadable(_)));
    }
}
