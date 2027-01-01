//! A file operation the system refused, in Node's words, which are what agent-shim reports it with.

use std::fmt;
use std::io::{Error, ErrorKind};

use crate::config_store::system_error_code;

/// What each code means, as libuv words it.
const MEANINGS: [(&str, &str); 19] = [
    ("E2BIG", "argument list too long"),
    ("EACCES", "permission denied"),
    ("EAGAIN", "resource temporarily unavailable"),
    ("EBUSY", "resource busy or locked"),
    ("EEXIST", "file already exists"),
    ("EINTR", "interrupted system call"),
    ("EIO", "i/o error"),
    ("EISDIR", "illegal operation on a directory"),
    ("ELOOP", "too many symbolic links encountered"),
    ("EMFILE", "too many open files"),
    ("ENAMETOOLONG", "name too long"),
    ("ENFILE", "file table overflow"),
    ("ENOENT", "no such file or directory"),
    ("ENOMEM", "not enough memory"),
    ("ENOSPC", "no space left on device"),
    ("ENOTDIR", "not a directory"),
    ("EPERM", "operation not permitted"),
    ("EROFS", "read-only file system"),
    ("ETIMEDOUT", "connection timed out"),
];

/// What `code` means, as Node words it, or none for a code it has no words for here.
#[must_use]
pub fn meaning_of(code: &str) -> Option<&'static str> {
    MEANINGS
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, meaning)| *meaning)
}

/// A file operation the system refused. [`fmt::Display`] gives Node's words for it (`EACCES: permission denied, open '/x'`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemFault {
    pub kind: ErrorKind,
    /// The system's name for the failure, or none for one it did not name.
    pub code: Option<&'static str>,
    pub message: String,
}

impl SystemFault {
    /// The fault of `call` (Node's name for the system call, such as `open`) on `path`.
    #[must_use]
    pub fn of(error: &Error, call: &str, path: &str) -> Self {
        Self::worded(error, &format!("{call} '{path}'"))
    }

    /// The fault of reading the text of `path`.
    #[must_use]
    pub fn reading(error: &Error, path: &str) -> Self {
        let code = system_error_code(error);
        Self {
            kind: error.kind(),
            code,
            message: code
                .and_then(|code| Self::read_message(code, path))
                .unwrap_or_else(|| format!("{error}, open '{path}'")),
        }
    }

    /// Node's words for reading `path` having failed with `code`, or none for a code it has no words for here.
    #[must_use]
    pub fn read_message(code: &str, path: &str) -> Option<String> {
        let meaning = meaning_of(code)?;
        // A directory opens and then cannot be read, and Node names no path for a read.
        Some(if code == "EISDIR" {
            format!("{code}: {meaning}, read")
        } else {
            format!("{code}: {meaning}, open '{path}'")
        })
    }

    /// The fault of `call` on two paths, such as a rename.
    #[must_use]
    pub fn between(error: &Error, call: &str, from: &str, to: &str) -> Self {
        Self::worded(error, &format!("{call} '{from}' -> '{to}'"))
    }

    fn worded(error: &Error, what: &str) -> Self {
        let code = system_error_code(error);
        let message = match code.and_then(|code| Some((code, meaning_of(code)?))) {
            Some((code, meaning)) => format!("{code}: {meaning}, {what}"),
            None => format!("{error}, {what}"),
        };
        Self {
            kind: error.kind(),
            code,
            message,
        }
    }
}

impl fmt::Display for SystemFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SystemFault {}

impl From<SystemFault> for Error {
    fn from(fault: SystemFault) -> Self {
        Self::new(fault.kind, fault)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_operation_is_worded_as_node_words_it() {
        let refused = Error::from(ErrorKind::PermissionDenied);
        assert_eq!(
            SystemFault::of(&refused, "open", "/x/y").to_string(),
            "EACCES: permission denied, open '/x/y'"
        );
        assert_eq!(
            SystemFault::between(&Error::from(ErrorKind::NotFound), "rename", "/a", "/b").message,
            "ENOENT: no such file or directory, rename '/a' -> '/b'"
        );
    }

    #[test]
    fn the_kind_and_code_survive_the_way_through_an_io_error() {
        let fault = SystemFault::of(&Error::from(ErrorKind::PermissionDenied), "open", "/x");
        let error = Error::from(fault.clone());
        assert_eq!(system_error_code(&error), fault.code);
        assert_eq!(error.to_string(), fault.message);
    }

    #[test]
    fn an_error_the_system_did_not_raise_keeps_its_own_words() {
        let odd = Error::other("odd");
        assert_eq!(
            SystemFault::of(&odd, "read", "/x").to_string(),
            "odd, read '/x'"
        );
    }
}
