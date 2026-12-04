//! Joining and normalising paths as Node's `path.join` does, on the POSIX form the statusline's paths are written in.

/// `base` and `name` joined with a separator and normalised: empty and `.` segments dropped, `..` taking the segment before it (and kept where there is none to take in a relative path, dropped at the root), a trailing separator kept only when `name` ends with one, and `.` for a path that is empty.
pub fn join_path(base: &str, name: &str) -> String {
    normalise(&format!("{base}/{name}"))
}

/// `path` normalised as `path.normalize` does.
pub fn normalise(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty(), trailing) {
        (true, true, _) => "/".to_owned(),
        (true, false, true) => format!("/{joined}/"),
        (true, false, false) => format!("/{joined}"),
        (false, true, true) => "./".to_owned(),
        (false, true, false) => ".".to_owned(),
        (false, false, true) => format!("{joined}/"),
        (false, false, false) => joined,
    }
}

/// The directory part of `path` as `path.dirname` writes it: everything before the last separator, `/` for a path directly under the root and `.` for one with no separator.
pub fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        return "/".to_owned();
    }
    match trimmed.rfind('/') {
        None => ".".to_owned(),
        Some(0) => "/".to_owned(),
        Some(at) => trimmed[..at].to_owned(),
    }
}

/// `path` as `path.resolve` writes an absolute one: normalised, with no trailing separator except the root's own. A relative path is not resolved against a working directory here, since pure code has none; callers pass the real one.
pub fn resolve_absolute(path: &str) -> String {
    let normalised = normalise(path);
    if normalised.len() > 1 {
        normalised.trim_end_matches('/').to_owned()
    } else {
        normalised
    }
}
