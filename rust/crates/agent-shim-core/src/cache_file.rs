//! What the statusline learns about sessions between refreshes, kept in files under its state directory, each one kind of state about one transcript.

use serde_json::Value;

use crate::ports::{EntryKind, Ports};
use crate::sha256::{hex, sha256};

/// The directory of what the statusline learns about sessions between refreshes, under its state directory.
const SESSION_CACHE_DIRECTORY: &str = "session";
/// Thirty days: a transcript that has not grown for a month belongs to a session that is over.
const RETENTION_DAYS: f64 = 30.0;
/// How long a cache file may go without a write before it is removed.
pub const CACHE_RETENTION_MS: f64 = RETENTION_DAYS * 24.0 * 60.0 * 60.0 * 1000.0;

fn cache_directory(ports: &dyn Ports) -> String {
    format!("{}/{SESSION_CACHE_DIRECTORY}", ports.state_directory())
}

/// The cache file one kind of state about one transcript lives in: named by the kind and a digest of the path it is given for the transcript, so each such path has one file of each kind.
pub fn cache_file_for(ports: &dyn Ports, kind: &str, transcript_path: &str) -> String {
    format!(
        "{}/{kind}-{}.json",
        cache_directory(ports),
        hex(&sha256(transcript_path.as_bytes()))
    )
}

/// Removes the cache files last written before `cutoff_ms`, the ones of sessions that are over.
fn prune_cache(ports: &dyn Ports, cutoff_ms: f64) {
    let directory = cache_directory(ports);
    for name in ports.list_directory(&directory).into_iter().flatten() {
        let file = format!("{directory}/{name}");
        if ports
            .modified_at_ms(&file)
            .is_some_and(|modified| modified < cutoff_ms)
        {
            ports.remove_path(&file);
        }
    }
}

/// The text of a file of the statusline's own state, or `None` when it cannot be read or is not a regular file once a final symbolic link is followed, in which case it is not opened, since opening a FIFO waits for a writer.
pub fn read_state_text(ports: &dyn Ports, file: &str) -> Option<String> {
    ports.file_size(file)?;
    ports.read_text(file)
}

/// What a cache file holds as `read` reads it, or `None` when it is absent, is not a regular file or is not JSON `read` accepts, so a file another release wrote or a write that was cut short is read as absent, never a failure.
pub fn load_cache<T>(
    ports: &dyn Ports,
    file: &str,
    read: impl Fn(&Value) -> Option<T>,
) -> Option<T> {
    let parsed: Value = serde_json::from_str(&read_state_text(ports, file)?).ok()?;
    read(&parsed)
}

/// Replaces a cache file with `value`, and returns whether anything but an entry that is itself a regular file was at its path before the write was attempted, in which case the files of sessions that are over are removed.
pub fn save_cache(ports: &dyn Ports, file: &str, value: &Value, now_ms: f64) -> bool {
    let is_new = ports.entry_kind(file) != Some(EntryKind::File);
    ports.write_text(file, &value.to_string());
    if is_new {
        prune_cache(ports, now_ms - CACHE_RETENTION_MS);
    }
    is_new
}
