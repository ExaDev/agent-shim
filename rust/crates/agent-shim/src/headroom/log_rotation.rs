//! Size-capped copy-and-truncate log rotation and bounded UTF-8 tail reading (`src/logRotation.ts`).

use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use agent_shim_door::state::{DoorFs, RealDoorFs};

/// When a log is rotated and how many historical generations are retained beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogRotationLimits {
    /// Size in bytes above which the live file is rotated.
    pub max_bytes: u64,
    /// Number of retained generations (`<log>.1` .. `<log>.<kept_generations>`).
    pub kept_generations: usize,
}

/// Filesystem primitives required by [`rotate_log_if_over`].
pub trait LogRotationFs: Send + Sync {
    /// Returns file size via `lstat` (or `Ok(None)` when absent).
    ///
    /// # Errors
    ///
    /// Returns underlying I/O errors other than `NotFound`.
    fn lstat_size(&self, path: &Path) -> io::Result<Option<u64>>;
    /// Atomically renames `from` to `to`.
    ///
    /// # Errors
    ///
    /// Returns underlying I/O errors.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Removes a path recursively if present.
    ///
    /// # Errors
    ///
    /// Returns underlying I/O errors other than `NotFound`.
    fn remove_recursive(&self, path: &Path) -> io::Result<()>;
    /// Copies file `from` to `to`.
    ///
    /// # Errors
    ///
    /// Returns underlying I/O errors.
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Truncates `path` to empty in place so open append descriptors keep writing at offset 0.
    ///
    /// # Errors
    ///
    /// Returns underlying I/O errors.
    fn truncate_empty(&self, path: &Path) -> io::Result<()>;
}

/// Production [`LogRotationFs`] backed by `std::fs`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealLogRotationFs;

impl LogRotationFs for RealLogRotationFs {
    fn lstat_size(&self, path: &Path) -> io::Result<Option<u64>> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_recursive(&self, path: &Path) -> io::Result<()> {
        RealDoorFs.remove_recursive(path)
    }

    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        let _ = std::fs::copy(from, to)?;
        Ok(())
    }

    fn truncate_empty(&self, path: &Path) -> io::Result<()> {
        // Open with truncate=true rather than replacing via rename so a child's open O_APPEND fd keeps writing into this live inode.
        let _file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(())
    }
}

/// Builds `<log_path>.<generation>`.
#[must_use]
pub fn generation_path(log_path: &Path, generation: usize) -> PathBuf {
    let mut os = OsString::from(log_path.as_os_str());
    os.push(format!(".{generation}"));
    PathBuf::from(os)
}

/// Rotates `log_path` when its size strictly exceeds `limits.max_bytes`, returning whether it rotated.
///
/// Copies `<log>` to `<log>.1` and empties `<log>` in place so open `O_APPEND` descriptors held by
/// child processes keep writing into the emptied live file.
///
/// # Errors
///
/// Propagates underlying filesystem errors.
pub fn rotate_log_if_over(
    fs: &dyn LogRotationFs,
    log_path: &Path,
    limits: LogRotationLimits,
) -> io::Result<bool> {
    if fs.lstat_size(log_path)?.unwrap_or(0) <= limits.max_bytes {
        return Ok(false);
    }
    if limits.kept_generations == 0 {
        fs.truncate_empty(log_path)?;
        return Ok(true);
    }
    fs.remove_recursive(&generation_path(log_path, limits.kept_generations))?;
    for index in (1..limits.kept_generations).rev() {
        let src = generation_path(log_path, index);
        if fs.lstat_size(&src)?.is_some() {
            fs.rename(&src, &generation_path(log_path, index + 1))?;
        }
    }
    fs.copy_file(log_path, &generation_path(log_path, 1))?;
    fs.truncate_empty(log_path)?;
    Ok(true)
}

/// Size of `path` in bytes, returning `0` when absent (`realFileSize`).
///
/// # Errors
///
/// Propagates errors other than `NotFound`.
pub fn real_file_size(path: &Path) -> io::Result<u64> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err),
    }
}

/// Counts leading UTF-8 continuation bytes (`10xxxxxx`) up to 3 bytes when a read slices inside a code point.
fn leading_continuation_bytes(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take(3)
        .take_while(|&&b| (b & 0xC0) == 0x80)
        .count()
}

/// Reads `path` from byte `from_byte` to EOF, bounded to its last `max_bytes`, without loading a whole
/// multi-megabyte log into memory (`realReadFileTail`). Returns empty string when absent.
///
/// # Errors
///
/// Propagates underlying filesystem read errors.
pub fn real_read_file_tail(path: &Path, from_byte: u64, max_bytes: usize) -> io::Result<String> {
    let size = real_file_size(path)?;
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let start = from_byte.max(size.saturating_sub(max_u64));
    if start >= size {
        return Ok(String::new());
    }
    let to_read = usize::try_from(size - start).unwrap_or(max_bytes);
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => return Err(err),
    };
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = vec![0u8; to_read];
    let mut read = 0usize;
    while read < buffer.len() {
        let got = file.read(&mut buffer[read..])?;
        if got == 0 {
            break;
        }
        read += got;
    }
    let bytes = &buffer[..read];
    if start == from_byte {
        return Ok(String::from_utf8_lossy(bytes).into_owned());
    }
    let slice = match bytes.iter().position(|&b| b == b'\n') {
        Some(idx) => &bytes[idx + 1..],
        None => &bytes[leading_continuation_bytes(bytes)..],
    };
    Ok(String::from_utf8_lossy(slice).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::Mutex;

    const LIMITS: LogRotationLimits = LogRotationLimits {
        max_bytes: 10,
        kept_generations: 2,
    };

    #[derive(Default)]
    struct MemLogFs {
        files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    }

    impl MemLogFs {
        fn with_log(path: &Path, content: &[u8]) -> Self {
            let fs = Self::default();
            fs.write(path, content);
            fs
        }

        fn write(&self, path: &Path, content: &[u8]) {
            self.files
                .lock()
                .expect("lock mem fs")
                .insert(path.to_path_buf(), content.to_vec());
        }

        fn read(&self, path: &Path) -> Option<String> {
            self.files
                .lock()
                .expect("lock mem fs")
                .get(path)
                .map(|b| String::from_utf8_lossy(b).into_owned())
        }

        fn exists(&self, path: &Path) -> bool {
            self.files.lock().expect("lock mem fs").contains_key(path)
        }
    }

    impl LogRotationFs for MemLogFs {
        fn lstat_size(&self, path: &Path) -> io::Result<Option<u64>> {
            Ok(self
                .files
                .lock()
                .expect("lock mem fs")
                .get(path)
                .map(|b| b.len() as u64))
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut files = self.files.lock().expect("lock mem fs");
            if let Some(data) = files.remove(from) {
                files.insert(to.to_path_buf(), data);
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            }
        }

        fn remove_recursive(&self, path: &Path) -> io::Result<()> {
            self.files.lock().expect("lock mem fs").remove(path);
            Ok(())
        }

        fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut files = self.files.lock().expect("lock mem fs");
            let data = files
                .get(from)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
            files.insert(to.to_path_buf(), data);
            Ok(())
        }

        fn truncate_empty(&self, path: &Path) -> io::Result<()> {
            self.files
                .lock()
                .expect("lock mem fs")
                .insert(path.to_path_buf(), Vec::new());
            Ok(())
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir()
                .join(format!("as-logrot-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rotation_edge_cases_match_ts_unit_tests() {
        let log = Path::new("/logs/daemon.log");

        // At or under cap is untouched.
        let fs = MemLogFs::with_log(log, b"0123456789");
        assert!(!rotate_log_if_over(&fs, log, LIMITS).unwrap());
        assert_eq!(fs.read(log).as_deref(), Some("0123456789"));
        assert!(!fs.exists(&generation_path(log, 1)));

        // Absent log is under cap.
        let empty = MemLogFs::default();
        assert!(!rotate_log_if_over(&empty, log, LIMITS).unwrap());

        // Oversized moves to .1 and empties live file.
        let fs = MemLogFs::with_log(log, b"01234567890");
        assert!(rotate_log_if_over(&fs, log, LIMITS).unwrap());
        assert_eq!(
            fs.read(&generation_path(log, 1)).as_deref(),
            Some("01234567890")
        );
        assert_eq!(fs.read(log).as_deref(), Some(""));

        // Shifts existing generations and drops oldest.
        let fs = MemLogFs::with_log(log, b"newest log text");
        fs.write(&generation_path(log, 1), b"first generation");
        fs.write(&generation_path(log, 2), b"second generation");
        assert!(rotate_log_if_over(&fs, log, LIMITS).unwrap());
        assert_eq!(
            fs.read(&generation_path(log, 1)).as_deref(),
            Some("newest log text")
        );
        assert_eq!(
            fs.read(&generation_path(log, 2)).as_deref(),
            Some("first generation")
        );
        assert!(!fs.exists(&generation_path(log, 3)));

        // Single generation keeps only .1.
        let fs = MemLogFs::with_log(log, b"newest log text");
        fs.write(&generation_path(log, 1), b"first generation");
        assert!(
            rotate_log_if_over(
                &fs,
                log,
                LogRotationLimits {
                    max_bytes: 10,
                    kept_generations: 1,
                },
            )
            .unwrap()
        );
        assert_eq!(
            fs.read(&generation_path(log, 1)).as_deref(),
            Some("newest log text")
        );
        assert!(!fs.exists(&generation_path(log, 2)));

        // Double rotation.
        let fs = MemLogFs::with_log(log, b"01234567890");
        assert!(rotate_log_if_over(&fs, log, LIMITS).unwrap());
        assert!(!rotate_log_if_over(&fs, log, LIMITS).unwrap());
        fs.write(log, b"abcdefghijk");
        assert!(rotate_log_if_over(&fs, log, LIMITS).unwrap());
        assert_eq!(
            fs.read(&generation_path(log, 2)).as_deref(),
            Some("01234567890")
        );
    }

    #[test]
    fn open_append_descriptor_keeps_writing_into_emptied_live_file() {
        let dir = TempDir::new("append");
        let log = dir.0.join("daemon.log");
        let mut handle = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .expect("open append");
        handle.write_all(b"before the rotation\n").unwrap();
        assert!(
            rotate_log_if_over(
                &RealLogRotationFs,
                &log,
                LogRotationLimits {
                    max_bytes: 5,
                    kept_generations: 2,
                },
            )
            .unwrap()
        );
        handle.write_all(b"after the rotation\n").unwrap();
        drop(handle);

        assert_eq!(
            std::fs::read_to_string(generation_path(&log, 1)).unwrap(),
            "before the rotation\n"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "after the rotation\n"
        );
    }

    #[test]
    fn real_read_file_tail_bounds_reads_and_respects_utf8_and_line_boundaries() {
        let dir = TempDir::new("tail");
        let log = dir.0.join("tail.log");
        assert_eq!(real_file_size(&log).unwrap(), 0);
        assert_eq!(real_read_file_tail(&log, 0, 100).unwrap(), "");

        std::fs::write(&log, "first\nsecond\nthird\n").unwrap();
        assert_eq!(
            real_read_file_tail(&log, 0, 100).unwrap(),
            "first\nsecond\nthird\n"
        );
        // Cut inside "second\n" skips partial line up to "third\n".
        assert_eq!(real_read_file_tail(&log, 0, 10).unwrap(), "third\n");

        // No newline with multi-byte character split at the left boundary skips continuation bytes.
        let single_line = dir.0.join("utf8.log");
        std::fs::write(&single_line, "abc😀xyz").unwrap(); // 😀 is 4 bytes at indices 3..7
        let tail = real_read_file_tail(&single_line, 0, 5).unwrap(); // starts mid-emoji, drops continuation bytes
        assert_eq!(tail, "xyz");
    }
}
