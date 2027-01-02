//! The statusline's ports on the real machine.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::SystemTime;
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(unix)]
use agent_shim_core::path_join::join_path;
use agent_shim_core::path_join::{normalise, resolve_absolute};
use agent_shim_core::ports::{EntryKind, FileRange, Ports};

/// The longest a program the statusline starts may run: a refresh waits for it, so a program that hangs must cost a bounded wait.
pub const RUN_TIMEOUT_MS: u64 = 2_000;
/// The most standard output a program the statusline starts may produce: more than this is as good as none.
pub const RUN_MAX_OUTPUT_BYTES: usize = 1_048_576;
#[cfg(unix)]
const STATE_FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const STATE_DIRECTORY_MODE: u32 = 0o700;
#[cfg(unix)]
const ULIMIT_BLOCK_BYTES: usize = 512;
#[cfg(unix)]
const RUN_DIRECTORY_PREFIX: &str = "agent-shim-run-";
#[cfg(unix)]
const STALE_AFTER_TIMEOUTS: u64 = 10;

/// The ports on the machine the process runs on, keeping the statusline's own state in `state_directory`.
pub struct RealPorts {
    state_directory: String,
    home_directory: String,
    working_directory: String,
    time_zone: String,
}

impl RealPorts {
    /// Ports whose local days are told in `time_zone`, which the caller has checked is a zone that exists.
    pub fn new(
        state_directory: String,
        home_directory: String,
        working_directory: String,
        time_zone: String,
    ) -> Self {
        Self {
            state_directory,
            home_directory,
            working_directory,
            time_zone,
        }
    }
}

fn text_of(path: &Path) -> Option<String> {
    path.to_str().map(str::to_owned)
}

/// The standard output of a program on a pipe, bounded in size and time; the program is killed when it outruns the time.
fn run_with_pipe(file: &str, args: &[&str], cwd: &str) -> Option<String> {
    let mut child = Command::new(file)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 8192];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if buffer.len() + count > RUN_MAX_OUTPUT_BYTES {
                        return None;
                    }
                    buffer.extend_from_slice(&chunk[..count]);
                }
            }
        }
        Some(buffer)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > Duration::from_millis(RUN_TIMEOUT_MS) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break None,
        }
    };
    let output = reader.join().ok()?;
    if !status?.success() {
        return None;
    }
    output.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

impl Ports for RealPorts {
    fn run(&self, file: &str, args: &[&str], cwd: &str) -> Option<String> {
        run_with_pipe(file, args, cwd)
    }

    fn run_in_file(&self, file: &str, args: &[&str], cwd: &str) -> Option<String> {
        #[cfg(not(unix))]
        {
            run_with_pipe(file, args, cwd)
        }
        #[cfg(unix)]
        {
            let root = join_path(&self.state_directory, "run");
            sweep_stale_run_directories(&root);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(STATE_DIRECTORY_MODE)
                .create(&root)
                .ok()?;
            let unique = format!(
                "{RUN_DIRECTORY_PREFIX}{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_nanos()
            );
            let directory = join_path(&root, &unique);
            fs::DirBuilder::new()
                .mode(STATE_DIRECTORY_MODE)
                .create(&directory)
                .ok()?;
            let result = (|| {
                let output_path = join_path(&directory, "stdout");
                let output = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .mode(STATE_FILE_MODE)
                    .open(&output_path)
                    .ok()?;
                let mut child = Command::new("/bin/sh")
                    .args([
                        "-c",
                        &format!(
                            "ulimit -f {}; exec \"$0\" \"$@\"",
                            RUN_MAX_OUTPUT_BYTES / ULIMIT_BLOCK_BYTES
                        ),
                        file,
                    ])
                    .args(args)
                    .current_dir(cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(output.try_clone().ok()?))
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()?;
                let started = Instant::now();
                let status = loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break Some(status),
                        Ok(None) if started.elapsed() > Duration::from_millis(RUN_TIMEOUT_MS) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break None;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                        Err(_) => break None,
                    }
                };
                if !status?.success() {
                    return None;
                }
                let size = output.metadata().ok()?.len();
                // A program that wrote as much as the limit was cut off there, so its output is as good as none.
                if usize::try_from(size).ok()? >= RUN_MAX_OUTPUT_BYTES {
                    return None;
                }
                let mut bytes = Vec::new();
                let mut reader = output;
                reader.seek(SeekFrom::Start(0)).ok()?;
                reader.read_to_end(&mut bytes).ok()?;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            })();
            let _ = fs::remove_dir_all(&directory);
            result
        }
    }

    fn home_directory(&self) -> String {
        self.home_directory.clone()
    }

    fn entry_kind(&self, path: &str) -> Option<EntryKind> {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(if metadata.is_dir() {
            EntryKind::Directory
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        })
    }

    fn real_path(&self, path: &str) -> Option<String> {
        text_of(&crate::real_path(Path::new(path)).ok()?)
    }

    fn read_range(&self, path: &str, start: u64, length: u64) -> Option<FileRange> {
        if !fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let mut file = fs::File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        let wanted = length.min(size.saturating_sub(start));
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        file.take(wanted).read_to_end(&mut bytes).ok()?;
        Some(FileRange { size, bytes })
    }

    fn read_text(&self, path: &str) -> Option<String> {
        fs::read(path)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn file_size(&self, path: &str) -> Option<u64> {
        let metadata = fs::metadata(path).ok()?;
        metadata.is_file().then_some(metadata.len())
    }

    fn list_directory(&self, path: &str) -> Option<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(path).ok()? {
            names.push(entry.ok()?.file_name().into_string().ok()?);
        }
        Some(names)
    }

    fn write_text(&self, path: &str, text: &str) {
        let target = Path::new(path);
        let (Some(parent), Some(base)) = (
            target.parent(),
            target.file_name().and_then(|name| name.to_str()),
        ) else {
            return;
        };
        let temporary = parent.join(format!(".{base}.{}.tmp", std::process::id()));
        let written = (|| -> std::io::Result<()> {
            let mut dir_builder = fs::DirBuilder::new();
            dir_builder.recursive(true);
            #[cfg(unix)]
            dir_builder.mode(STATE_DIRECTORY_MODE);
            dir_builder.create(parent)?;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            opts.mode(STATE_FILE_MODE);
            let mut file = opts.open(&temporary)?;
            file.write_all(text.as_bytes())?;
            fs::rename(&temporary, target)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
    }

    fn remove_path(&self, path: &str) {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                let _ = fs::remove_dir_all(path);
            }
            Ok(_) => {
                let _ = fs::remove_file(path);
            }
            Err(_) => {}
        }
    }

    fn state_directory(&self) -> String {
        self.state_directory.clone()
    }

    fn absolute_path(&self, path: &str) -> String {
        resolve_host_absolute(path, &self.working_directory, cfg!(windows))
    }

    fn local_day(&self, now_ms: f64) -> String {
        crate::local_day(now_ms, &self.time_zone).unwrap_or_default()
    }

    fn modified_at_ms(&self, path: &str) -> Option<f64> {
        let metadata = fs::metadata(path).ok()?;
        #[cfg(unix)]
        {
            Some(metadata.mtime() as f64 * 1000.0 + (metadata.mtime_nsec() as f64) / 1_000_000.0)
        }
        #[cfg(not(unix))]
        {
            metadata
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs_f64() * 1000.0)
        }
    }
}

/// Resolve `path` against `working_directory`, recognizing POSIX leading `/`,
/// and Windows drive-letter (`C:\...`, `C:/...`) or UNC (`\\...`, `//...`) paths.
fn resolve_host_absolute(path: &str, working_directory: &str, is_windows: bool) -> String {
    if is_windows {
        let slashes = path.replace('\\', "/");
        let bytes = slashes.as_bytes();
        if slashes.starts_with("//") {
            let rest = &slashes[1..];
            return format!("/{}", resolve_absolute(rest));
        }
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/'
        {
            let drive = &slashes[..2];
            let tail = resolve_absolute(&slashes[2..]);
            return format!("{drive}{tail}");
        }
        let cwd_slashes = working_directory.replace('\\', "/");
        let cwd_bytes = cwd_slashes.as_bytes();
        let combined = if slashes.starts_with('/') {
            if cwd_bytes.len() >= 2 && cwd_bytes[0].is_ascii_alphabetic() && cwd_bytes[1] == b':' {
                format!("{}{}", &cwd_slashes[..2], resolve_absolute(&slashes))
            } else {
                resolve_absolute(&slashes)
            }
        } else {
            return resolve_host_absolute(
                &format!("{cwd_slashes}/{slashes}"),
                working_directory,
                true,
            );
        };
        return combined;
    }
    if path.starts_with('/') {
        resolve_absolute(path)
    } else {
        resolve_absolute(&normalise(&format!("{working_directory}/{path}")))
    }
}

/// Removes the run directories under `root` that a cancelled call left behind: those older than ten times the longest a program may run.
#[cfg(unix)]
fn sweep_stale_run_directories(root: &str) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(RUN_DIRECTORY_PREFIX) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age > Duration::from_millis(RUN_TIMEOUT_MS * STALE_AFTER_TIMEOUTS))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_host_absolute_handles_posix_and_windows_drive_unc() {
        assert_eq!(
            resolve_host_absolute("sub/../file.json", "/work/app", false),
            "/work/app/file.json"
        );
        assert_eq!(
            resolve_host_absolute("/etc/hosts", "/work/app", false),
            "/etc/hosts"
        );
        assert_eq!(
            resolve_host_absolute(r"C:\work\a\..\b.json", r"D:\other", true),
            "C:/work/b.json"
        );
        assert_eq!(
            resolve_host_absolute(r"\\server\share\dir\..\file", r"C:\work", true),
            "//server/share/file"
        );
        assert_eq!(
            resolve_host_absolute("sub\\file.json", "C:\\work", true),
            "C:/work/sub/file.json"
        );
    }
}
