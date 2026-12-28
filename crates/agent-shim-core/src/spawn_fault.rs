//! The words for a program that could not be started, which are Node's: they reach the terminal, a log and the typed API.

use std::io::{Error, ErrorKind};

/// The errno name of a failed start, where Node has one for it.
#[must_use]
pub fn code(error: &Error) -> Option<&'static str> {
    // The kinds cover several numbers each, and two numbers have no kind at all; all but ELOOP agree between Linux and macOS.
    #[cfg(unix)]
    match error.raw_os_error() {
        Some(1) => return Some("EPERM"),
        Some(23) => return Some("ENFILE"),
        Some(24) => return Some("EMFILE"),
        Some(40) if cfg!(target_os = "linux") => return Some("ELOOP"),
        Some(62) if cfg!(target_os = "macos") => return Some("ELOOP"),
        _ => {}
    }
    Some(match error.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::WouldBlock => "EAGAIN",
        ErrorKind::OutOfMemory => "ENOMEM",
        ErrorKind::ArgumentListTooLong => "E2BIG",
        ErrorKind::ExecutableFileBusy => "ETXTBSY",
        ErrorKind::InvalidFilename => "ENAMETOOLONG",
        ErrorKind::ReadOnlyFilesystem => "EROFS",
        _ => return None,
    })
}

/// Why `bin` could not be started, as Node words the failure of its `call` (`spawn` or `spawnSync`).
#[must_use]
pub fn failure(call: &str, bin: &str, error: &Error) -> String {
    match code(error) {
        Some(code) => format!("{call} {bin} {code}"),
        None => format!("{call} {bin}: {error}"),
    }
}

/// Why the background process `what` could not be started. Node reports these five codes through an event the caller does not wait for, so what it says is that there is no process id; every other code is thrown by the call itself.
#[must_use]
pub fn detached_failure(what: &str, error: &Error) -> String {
    match code(error) {
        Some("ENOENT" | "EACCES" | "EAGAIN" | "EMFILE" | "ENFILE") => {
            format!("spawning {what} returned no pid")
        }
        Some(code) => format!("spawn {code}"),
        None => format!("spawn: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_cannot_be_started_is_named_with_nodes_code() {
        let missing = Error::from(ErrorKind::NotFound);
        assert_eq!(
            failure("spawnSync", "/bin/claude", &missing),
            "spawnSync /bin/claude ENOENT"
        );
    }

    #[test]
    fn a_background_process_is_said_to_have_no_pid_only_for_the_codes_node_defers() {
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::PermissionDenied,
            ErrorKind::WouldBlock,
        ] {
            assert_eq!(
                detached_failure("headroom", &Error::from(kind)),
                "spawning headroom returned no pid"
            );
        }
        assert_eq!(
            detached_failure("headroom", &Error::from(ErrorKind::NotADirectory)),
            "spawn ENOTDIR"
        );
    }

    #[cfg(unix)]
    #[test]
    fn descriptor_exhaustion_is_known_by_its_number() {
        assert_eq!(code(&Error::from_raw_os_error(24)), Some("EMFILE"));
        assert_eq!(code(&Error::from_raw_os_error(23)), Some("ENFILE"));
        assert_eq!(code(&Error::from_raw_os_error(1)), Some("EPERM"));
    }
}
