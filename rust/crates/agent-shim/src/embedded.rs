//! The TypeScript executable carried inside the binary: written out once per content hash under the state root, and the same file is reused by every later call.

use std::io;
use std::path::{Path, PathBuf};

use agent_shim_core::sha256::{hex, sha256};

/// The bytes of the TypeScript executable this build carries; empty when the build named none.
pub static EMBEDDED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/delegate.bin"));

/// The directory under `root` that holds the executable whose content is `bytes`: named by the SHA-256 of the content, so a different build never reuses or overwrites another's.
pub fn directory_for(root: &Path, bytes: &[u8]) -> PathBuf {
    root.join("delegate").join(hex(&sha256(bytes)))
}

/// Writes `bytes` as the executable `name` under the directory for its content, unless a file of that length is already there, and returns its path. The write goes through a sibling temporary file and a rename, so a call running at the same moment never sees half of it.
pub fn extract(root: &Path, bytes: &[u8], name: &str, token: &str) -> io::Result<PathBuf> {
    let directory = directory_for(root, bytes);
    let target = directory.join(name);
    if std::fs::metadata(&target).is_ok_and(|held| held.len() == bytes.len() as u64) {
        return Ok(target);
    }
    std::fs::create_dir_all(&directory)?;
    let temporary = directory.join(format!(".{name}.{token}.tmp"));
    std::fs::write(&temporary, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
    }
    if let Err(error) = std::fs::rename(&temporary, &target) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("agent-shim-embedded-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        path
    }

    #[test]
    fn extracts_once_per_content_and_keeps_distinct_builds_apart() {
        let root = scratch("once");
        let first = extract(&root, b"one", "ts", "a").expect("extracts");
        assert_eq!(std::fs::read(&first).expect("reads"), b"one");
        let again = extract(&root, b"one", "ts", "b").expect("reuses");
        assert_eq!(first, again);
        let other = extract(&root, b"two", "ts", "c").expect("extracts another");
        assert_ne!(first, other);
        assert_eq!(std::fs::read(&first).expect("still there"), b"one");
        let leftovers = std::fs::read_dir(first.parent().expect("a directory"))
            .expect("lists")
            .count();
        assert_eq!(leftovers, 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_extracted_file_can_be_run() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("mode");
        let path = extract(&root, b"#!/bin/sh\n", "ts", "a").expect("extracts");
        let mode = std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }
}
