//! What the statusline asks of the machine beyond reading files: the headroom proxy's socket, who owns a path, how much memory is in use, and where and how the machine tells the time.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use agent_shim_core::headroom::SocketPathKind;
use agent_shim_core::headroom::{HeadroomGet, HeadroomTarget, SocketPathStat, SocketTrust};
use agent_shim_core::memory::{memory_use_from_meminfo, used_bytes_from_vm_stat};

/// The permission bits of a path's mode.
#[cfg(unix)]
const PERMISSION_BITS: u32 = 0o777;
/// The most of a proxy's answer that is read.
#[cfg(unix)]
const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Authenticates the daemon's socket against the real file system and the user this process runs as.
pub struct RealSocketTrust;

impl SocketTrust for RealSocketTrust {
    fn has_unix_sockets(&self) -> bool {
        cfg!(unix)
    }

    fn current_uid(&self) -> u32 {
        #[cfg(unix)]
        {
            agent_shim_os::current_uid()
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    fn lstat(&self, path: &str) -> Option<SocketPathStat> {
        #[cfg(unix)]
        {
            let metadata = std::fs::symlink_metadata(path).ok()?;
            let file_type = metadata.file_type();
            let kind = if file_type.is_symlink() {
                SocketPathKind::Symlink
            } else if file_type.is_dir() {
                SocketPathKind::Directory
            } else if file_type.is_file() {
                SocketPathKind::File
            } else if file_type.is_socket() {
                SocketPathKind::Socket
            } else {
                SocketPathKind::Other
            };
            Some(SocketPathStat {
                kind,
                uid: metadata.uid(),
                mode: metadata.mode() & PERMISSION_BITS,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }
}

/// Asks headroom's proxy over its unix socket. A proxy named by a URL is not reached here.
pub struct UnixHeadroomGet;

impl HeadroomGet for UnixHeadroomGet {
    fn get(
        &self,
        target: &HeadroomTarget,
        request_path: &str,
        timeout_ms: u64,
    ) -> Option<(u16, String)> {
        #[cfg(unix)]
        {
            let HeadroomTarget::Socket(socket_path) = target else {
                return None;
            };
            let timeout = Some(Duration::from_millis(timeout_ms));
            let mut stream = UnixStream::connect(socket_path).ok()?;
            stream.set_read_timeout(timeout).ok()?;
            stream.set_write_timeout(timeout).ok()?;
            stream.write_all(format!("GET {request_path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n").as_bytes()).ok()?;
            let mut received: Vec<u8> = Vec::new();
            let mut chunk = [0_u8; 8192];
            loop {
                if response_is_complete(&received) {
                    break;
                }
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        received.extend_from_slice(&chunk[..count]);
                        if received.len() > MAX_RESPONSE_BYTES {
                            return None;
                        }
                    }
                    Err(_) => return None,
                }
            }
            parse_response(&received)
        }
        #[cfg(not(unix))]
        {
            let _ = (target, request_path, timeout_ms);
            None
        }
    }
}

/// Where a response's head ends and its body begins, and what the head says of the body.
#[cfg(unix)]
struct Head {
    status: u16,
    body_start: usize,
    content_length: Option<usize>,
    chunked: bool,
}

#[cfg(unix)]
fn parse_head(bytes: &[u8]) -> Option<Head> {
    let end = bytes.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&bytes[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.parse().ok(),
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            _ => {}
        }
    }
    Some(Head {
        status,
        body_start: end + 4,
        content_length,
        chunked,
    })
}

/// Whether what has been read is the whole response, so reading can stop without waiting for the proxy to close the connection.
#[cfg(unix)]
fn response_is_complete(bytes: &[u8]) -> bool {
    let Some(head) = parse_head(bytes) else {
        return false;
    };
    let body = &bytes[head.body_start..];
    if head.chunked {
        return decode_chunked(body).is_some();
    }
    head.content_length
        .is_some_and(|length| body.len() >= length)
}

/// A chunked body decoded, or None when it is not complete yet or is malformed.
#[cfg(unix)]
fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    loop {
        let line_end = body.windows(2).position(|window| window == b"\r\n")?;
        let size_text = std::str::from_utf8(&body[..line_end])
            .ok()?
            .split(';')
            .next()?
            .trim();
        let size = usize::from_str_radix(size_text, 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(decoded);
        }
        if body.len() < size + 2 {
            return None;
        }
        decoded.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(unix)]
fn parse_response(bytes: &[u8]) -> Option<(u16, String)> {
    let head = parse_head(bytes)?;
    let body = &bytes[head.body_start..];
    let body = if head.chunked {
        decode_chunked(body)?
    } else if let Some(length) = head.content_length {
        body.get(..length)?.to_vec()
    } else {
        body.to_vec()
    };
    Some((head.status, String::from_utf8_lossy(&body).into_owned()))
}

/// How much of the machine's memory is in use and how much it has, as the platform reports it: macOS through `vm_stat`, Linux through `/proc/meminfo`.
pub fn memory_use(run: &dyn Fn(&str, &[&str]) -> Option<String>) -> Option<(f64, f64)> {
    if cfg!(target_os = "macos") {
        let used = used_bytes_from_vm_stat(&run("/usr/bin/vm_stat", &[])?)?;
        let total: f64 = run("/usr/sbin/sysctl", &["-n", "hw.memsize"])?
            .trim()
            .parse()
            .ok()?;
        return Some((used, total));
    }
    if cfg!(target_os = "linux") {
        let meminfo = std::fs::read("/proc/meminfo")
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())?;
        return memory_use_from_meminfo(&meminfo)
            .map(|usage| (usage.used_bytes, usage.total_bytes));
    }
    None
}

/// The locale a machine tells the time in, from its environment as `Intl.DateTimeFormat` reads it: the first of `LC_ALL`, `LC_MESSAGES` and `LANG` that is set, without its code set or modifier, written as a BCP 47 tag; the C locale is `en-US`.
pub fn locale_of(env: &BTreeMap<String, String>) -> String {
    let raw = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|name| env.get(*name))
        .find(|value| !value.is_empty())
        .map_or("", String::as_str);
    let base = raw.split(['.', '@']).next().unwrap_or("");
    if base.is_empty() || base == "C" || base == "POSIX" {
        "en-US".to_owned()
    } else {
        base.replace('_', "-")
    }
}

/// The time zone a machine tells the time in: the one `TZ` names, else the system's.
pub fn time_zone_of(env: &BTreeMap<String, String>) -> Option<String> {
    if let Some(zone) = env
        .get("TZ")
        .map(|zone| zone.trim_start_matches(':'))
        .filter(|zone| !zone.is_empty())
    {
        return Some(zone.to_owned());
    }
    jiff::tz::TimeZone::system().iana_name().map(str::to_owned)
}

/// What stat says of a path in the one respect the comparison needs, or None when the path has no such answer because of what it names or points through (it does not exist, a component is not a directory, a link loops, the name is too long, it may not be reached): a fault of the path's own. Any other failure is a failure of the moment, which is reported.
fn reachable_identity(path: &str) -> Result<Option<(u64, u64)>, std::io::Error> {
    #[cfg(unix)]
    {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(agent_shim_os::is_file_fault) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    #[cfg(windows)]
    {
        match agent_shim_win::fs::file_identity(std::path::Path::new(path)) {
            Ok(id) => Ok(Some((u64::from(id.volume_serial), id.file_index))),
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(agent_shim_os::is_file_fault) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Whether two paths are one directory on disk, by device and inode: true for a name that differs only in case on a file system that ignores case, and for a link to the directory. False when either does not exist or cannot be reached.
pub fn same_directory(first: &str, second: &str) -> Result<bool, std::io::Error> {
    Ok(
        match (reachable_identity(first)?, reachable_identity(second)?) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    )
}

/// `name` with the case of every letter reversed.
fn case_swapped(name: &str) -> String {
    name.chars()
        .map(|letter| {
            if letter.is_ascii_lowercase() {
                letter.to_ascii_uppercase()
            } else {
                letter.to_ascii_lowercase()
            }
        })
        .collect()
}

/// Whether names directly inside `directory` that differ only in case are one name, which is what a file system that ignores case does. False for a directory that does not exist.
pub fn ignores_case(directory: &str) -> Result<bool, std::io::Error> {
    if !std::path::Path::new(directory).exists() {
        return Ok(false);
    }
    let probe = std::path::Path::new(directory).join(format!(
        ".case-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    std::fs::create_dir(&probe)?;
    let swapped = probe.with_file_name(case_swapped(
        &probe
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
    ));
    let same = same_directory(&probe.to_string_lossy(), &swapped.to_string_lossy());
    std::fs::remove_dir_all(&probe)?;
    same
}
