//! Unix filesystem metadata (`lstat`), modes (`chmod`), private writes,
//! lockfiles, and symlink-traversal verification.

#[cfg(unix)]
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::io::{self, Write};
#[cfg(unix)]
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

#[cfg(unix)]
use rustix::fs::{FlockOperation, flock};

/// Kind of filesystem entry returned by [`lstat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link.
    Symlink,
    /// Unix domain socket.
    Socket,
    /// Named pipe / FIFO.
    Fifo,
    /// Block special device.
    BlockDevice,
    /// Character special device.
    CharDevice,
    /// Any other file type.
    Other,
}

/// Subset of `struct stat` fields needed across security checks and watchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatInfo {
    /// Entry kind without following trailing symlink.
    pub kind: StatKind,
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
    /// Raw POSIX mode bits (`st_mode`, including type + permission bits).
    pub mode: u32,
    /// Inode number.
    pub ino: u64,
    /// Device ID.
    pub dev: u64,
    /// File byte size.
    pub size: u64,
    /// Modification timestamp in nanoseconds since Unix epoch.
    pub mtime_ns: i128,
}

impl StatInfo {
    /// POSIX permission bits (`mode & 0o7777`).
    pub fn perm_bits(&self) -> u32 {
        self.mode & 0o7777
    }

    /// True if group-writable (`0o020`) or world-writable (`0o002`).
    pub fn is_group_or_world_writable(&self) -> bool {
        self.mode & 0o022 != 0
    }

    /// True if the sticky bit (`0o1000`) is set.
    pub fn has_sticky_bit(&self) -> bool {
        self.mode & 0o1000 != 0
    }
}

/// Maximum symlink hops permitted while walking ancestors (`MAXSYMLINKS` parity).
pub const MAX_SYMLINK_HOPS: usize = 40;

/// Inspect `path` via `lstat` (never following a trailing symlink).
///
/// Returns `Ok(None)` if the path or a parent directory component does not exist.
#[cfg(unix)]
pub fn lstat(path: &Path) -> io::Result<Option<StatInfo>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            let kind = if ft.is_symlink() {
                StatKind::Symlink
            } else if ft.is_dir() {
                StatKind::Directory
            } else if ft.is_file() {
                StatKind::File
            } else if ft.is_socket() {
                StatKind::Socket
            } else if ft.is_fifo() {
                StatKind::Fifo
            } else if ft.is_block_device() {
                StatKind::BlockDevice
            } else if ft.is_char_device() {
                StatKind::CharDevice
            } else {
                StatKind::Other
            };
            let secs = i128::from(meta.mtime());
            let nanos = i128::from(meta.mtime_nsec());
            Ok(Some(StatInfo {
                kind,
                uid: meta.uid(),
                gid: meta.gid(),
                mode: meta.mode(),
                ino: meta.ino(),
                dev: meta.dev(),
                size: meta.len(),
                mtime_ns: secs * 1_000_000_000 + nanos,
            }))
        }
        Err(err) if crate::is_file_fault_not_found(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Set POSIX permission bits on `path` (`chmod`).
#[cfg(unix)]
pub fn chmod_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Set `0o600` (owner read/write only) on `path`.
#[cfg(unix)]
pub fn chmod_0600(path: &Path) -> io::Result<()> {
    chmod_mode(path, 0o600)
}

/// Set `0o700` (owner read/write/execute only) on `path`.
#[cfg(unix)]
pub fn chmod_0700(path: &Path) -> io::Result<()> {
    chmod_mode(path, 0o700)
}

/// Ensure directory `dir` exists and has `0o700` permissions.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    create_private_dirs(dir)?;
    chmod_0700(dir)
}

/// Creates `dir` and every missing parent owner-only. A directory already there keeps its permissions.
#[cfg(unix)]
fn create_private_dirs(dir: &Path) -> io::Result<()> {
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .recursive(true)
        .create(dir)
}

/// Atomically write `content` to `path` via a sibling temp file with mode `0o600`.
#[cfg(unix)]
pub fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    // A parent that exists is someone else's to have set: the file alone is made owner-only.
    create_private_dirs(parent)?;
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.tmp.{pid}.{seq}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("private")
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(content)?;
        file.sync_all()?;
        chmod_0600(&tmp)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
}

#[cfg(unix)]
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Walk every component from `/` down to `dir` (following symlinks up to
/// [`MAX_SYMLINK_HOPS`]) and return each traversed ancestor directory path and
/// its `lstat` metadata.
///
/// Mirrors `src/headroom/socket.ts` `pathDirectories` / symlink-hop checks so
/// higher layers can reject untrusted group/world-writable ancestors.
#[cfg(unix)]
pub fn walk_ancestor_dirs(dir: &Path) -> io::Result<Vec<(PathBuf, StatInfo)>> {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let mut visited = Vec::new();
    let mut cur = PathBuf::from("/");
    let mut hops = 0usize;

    let mut pending: Vec<std::ffi::OsString> = abs
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_os_string()),
            _ => None,
        })
        .collect();
    pending.reverse();

    if let Some(root_stat) = lstat(&cur)? {
        visited.push((cur.clone(), root_stat));
    }

    while let Some(seg) = pending.pop() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            cur.pop();
            continue;
        }
        cur.push(&seg);
        let Some(info) = lstat(&cur)? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("ancestor not found: {}", cur.display()),
            ));
        };
        if info.kind == StatKind::Symlink {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "too many levels of symbolic links",
                ));
            }
            let target = std::fs::read_link(&cur)?;
            if target.is_absolute() {
                cur = PathBuf::from("/");
                if let Some(root_stat) = lstat(&cur)? {
                    visited.push((cur.clone(), root_stat));
                }
            } else {
                cur.pop();
            }
            let mut target_segs: Vec<std::ffi::OsString> = target
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_os_string()),
                    Component::ParentDir => Some(std::ffi::OsString::from("..")),
                    _ => None,
                })
                .collect();
            target_segs.reverse();
            pending.extend(target_segs);
            continue;
        }
        visited.push((cur.clone(), info));
    }
    Ok(visited)
}

/// Verify that `socket_dir` and all ancestors resolved from `/` are owned by
/// `expected_uid` or root (`0`), and that no non-sticky ancestor directory is
/// group- or world-writable.
#[cfg(unix)]
pub fn verify_private_dir_ancestors(socket_dir: &Path, expected_uid: u32) -> io::Result<()> {
    let ancestors = walk_ancestor_dirs(socket_dir)?;
    for (path, info) in &ancestors {
        if info.kind != StatKind::Directory {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("ancestor is not a directory: {}", path.display()),
            ));
        }
        let is_root_dir = path == Path::new("/");
        if is_root_dir {
            continue;
        }
        if info.uid != expected_uid && info.uid != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "untrusted owner uid {} on directory {}",
                    info.uid,
                    path.display()
                ),
            ));
        }
        if info.is_group_or_world_writable() && !(info.uid == 0 && info.has_sticky_bit()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "insecure permissions {:o} on directory {}",
                    info.perm_bits(),
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// RAII advisory file lock backed by `flock(2)`.
#[cfg(unix)]
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

#[cfg(unix)]
impl FileLock {
    /// Open or create `path` and acquire an exclusive non-blocking `flock`.
    pub fn try_lock_exclusive(path: &Path) -> io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Self { file })),
            Err(err) if err == rustix::io::Errno::WOULDBLOCK || err == rustix::io::Errno::AGAIN => {
                Ok(None)
            }
            Err(err) => Err(io::Error::from(err)),
        }
    }

    /// Open or create `path` and acquire an exclusive blocking `flock`.
    pub fn lock_exclusive(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        flock(&file, FlockOperation::LockExclusive).map_err(io::Error::from)?;
        Ok(Self { file })
    }

    /// Mutable access to the locked file handle (e.g. to write PID metadata).
    pub fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

/// Atomically create a PID lockfile via `O_CREAT | O_EXCL` with `0o600` mode.
#[cfg(unix)]
pub fn try_create_pid_lock(path: &Path, pid: u32) -> io::Result<bool> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => {
            let _ = writeln!(f, "{pid}");
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "agent-shim-os-fs-{name}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp dir");
        base
    }

    #[cfg(unix)]
    #[test]
    fn lstat_chmod_and_private_write_work() {
        let dir = temp_dir("lstat");
        let file_path = dir.join("secret.json");
        write_private_file(&file_path, b"{\"ok\":true}\n").expect("write private");

        let info = lstat(&file_path).expect("lstat").expect("exists");
        assert_eq!(info.kind, StatKind::File);
        assert_eq!(info.perm_bits(), 0o600);
        assert!(!info.is_group_or_world_writable());

        let link_path = dir.join("link");
        std::os::unix::fs::symlink(&file_path, &link_path).expect("symlink");
        let link_info = lstat(&link_path).expect("lstat link").expect("link exists");
        assert_eq!(link_info.kind, StatKind::Symlink);

        chmod_0700(&dir).expect("chmod dir");
        let dir_info = lstat(&dir).expect("lstat dir").expect("dir exists");
        assert_eq!(dir_info.perm_bits(), 0o700);
        assert_eq!(lstat(&dir.join("missing")).expect("lstat missing"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_walk_and_ancestor_verification_work() {
        let dir = temp_dir("walk");
        let priv_dir = dir.join("private");
        ensure_private_dir(&priv_dir).expect("ensure private dir");
        chmod_0700(&dir).expect("chmod parent");
        verify_private_dir_ancestors(&priv_dir, crate::current_uid()).expect("trusted ancestors");

        // Self-referencing symlink loop triggers ELOOP error instead of infinite loop.
        let loop_a = dir.join("loop_a");
        let loop_b = dir.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).expect("symlink a");
        std::os::unix::fs::symlink(&loop_a, &loop_b).expect("symlink b");
        let err = walk_ancestor_dirs(&loop_a).expect_err("symlink loop should fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Group-writable directory is rejected by verify_private_dir_ancestors.
        let insecure = dir.join("insecure");
        std::fs::create_dir(&insecure).expect("mkdir insecure");
        chmod_mode(&insecure, 0o770).expect("chmod 770");
        let err = verify_private_dir_ancestors(&insecure, crate::current_uid())
            .expect_err("group-writable dir should fail");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn file_lock_and_pid_lock_detect_contention() {
        let dir = temp_dir("locks");
        let flock_path = dir.join("daemon.lock");
        let guard = FileLock::try_lock_exclusive(&flock_path)
            .expect("flock call")
            .expect("acquired flock");
        assert!(
            FileLock::try_lock_exclusive(&flock_path)
                .expect("second flock call")
                .is_none()
        );
        drop(guard);
        assert!(
            FileLock::try_lock_exclusive(&flock_path)
                .expect("reacquire after drop")
                .is_some()
        );

        let pid_lock = dir.join("move.lock");
        assert!(try_create_pid_lock(&pid_lock, 123).expect("create pid lock"));
        assert!(!try_create_pid_lock(&pid_lock, 456).expect("second pid lock blocked"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
