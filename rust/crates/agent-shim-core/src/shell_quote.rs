//! Writing text as one word a POSIX shell takes literally.

/// `value` as one POSIX shell word that the shell takes literally: in single quotes, with each single quote inside it closed, escaped and reopened.
pub fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
