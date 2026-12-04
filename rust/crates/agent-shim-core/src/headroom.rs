//! What headroom's proxy reports having saved a session: finding the proxy, authenticating its socket, asking it, and reading the answer.

use serde_json::Value;

use crate::path_join::dirname;
use crate::paths::LayoutPaths;
use crate::ports::Ports;
use crate::shape::{self, Bound, Shape, opt};

/// The longest the statusline waits for the proxy to answer.
pub const HEADROOM_TIMEOUT_MS: u64 = 500;

/// Where the proxy is reached.
#[derive(Debug, PartialEq, Eq)]
pub enum HeadroomTarget {
    Socket(String),
    /// A proxy named by `HEADROOM_PROXY_URL`, which is reached over the network.
    Http(String),
}

/// What the proxy saved a session, each figure when the proxy reported it.
#[derive(Debug, PartialEq)]
pub struct HeadroomStats {
    pub tokens_saved: Option<f64>,
    pub savings_percent: Option<f64>,
    pub savings_usd: Option<f64>,
}

impl HeadroomStats {
    /// The stats as the summary holds them: a figure the proxy did not report is left out.
    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        for (name, figure) in [
            ("tokensSaved", self.tokens_saved),
            ("savingsPercent", self.savings_percent),
            ("savingsUsd", self.savings_usd),
        ] {
            if let Some(figure) = figure {
                object.insert(name.to_owned(), Value::from(figure));
            }
        }
        Value::Object(object)
    }
}

/// Asks the proxy for a path, returning the status and the body, or None when it cannot be reached or does not answer in time.
pub trait HeadroomGet {
    fn get(
        &self,
        target: &HeadroomTarget,
        request_path: &str,
        timeout_ms: u64,
    ) -> Option<(u16, String)>;
}

/// The id of the session the proxy knows it by: the client's own session id, else the one this tool's launcher put in the custom headers.
pub fn headroom_session_id_of(
    payload: &Value,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    if let Some(id) = payload.get("session_id").and_then(Value::as_str) {
        let trimmed = id.trim_matches(crate::sanitise::is_js_space);
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    for line in env
        .get("ANTHROPIC_CUSTOM_HEADERS")
        .map_or("", String::as_str)
        .split('\n')
    {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim_matches(crate::sanitise::is_js_space);
        if name
            .trim_matches(crate::sanitise::is_js_space)
            .to_lowercase()
            == "x-agent-shim-session"
            && !value.is_empty()
        {
            return Some(value.to_owned());
        }
    }
    None
}

/// The proxy to ask: the one `HEADROOM_PROXY_URL` names, else the supervised daemon's socket.
pub fn headroom_target_of(
    env: &std::collections::BTreeMap<String, String>,
    supervised_socket: Option<&str>,
) -> Option<HeadroomTarget> {
    if let Some(url) = env
        .get("HEADROOM_PROXY_URL")
        .map(|url| url.trim_matches(crate::sanitise::is_js_space))
        .filter(|url| !url.is_empty())
    {
        return Some(HeadroomTarget::Http(url.trim_end_matches('/').to_owned()));
    }
    supervised_socket.map(|path| HeadroomTarget::Socket(path.to_owned()))
}

/// `text` as `encodeURIComponent` writes it: everything but letters, digits and `-_.!~*'()` as percent-encoded UTF-8.
pub fn encode_uri_component(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

const NON_NEGATIVE: Shape = Shape::Number {
    whole: false,
    bound: Bound::NonNegative,
};
const SESSION_ROW: [crate::shape::Field; 3] = [
    opt("tokens_saved", &NON_NEGATIVE),
    opt("savings_percent", &NON_NEGATIVE),
    opt("compression_savings_usd", &NON_NEGATIVE),
];

/// The path the proxy answers a session's stats on.
pub fn headroom_session_path(session_id: &str) -> String {
    format!("/stats/sessions/{}", encode_uri_component(session_id))
}

/// What the proxy saved the session, from the answer it gave: None for anything but a 200 with a session row that reports at least one figure. A row may carry other fields, which are ignored; the three it is read for must be numbers of the right kind when present.
pub fn headroom_stats_of(status: u16, text: &str) -> Option<HeadroomStats> {
    if status != 200 {
        return None;
    }
    let body: Value = serde_json::from_str(text).ok()?;
    let object = body.as_object()?;
    if !SESSION_ROW.iter().all(|field| {
        object
            .get(field.name)
            .is_none_or(|value| shape::holds(value, field.shape))
    }) {
        return None;
    }
    let figure = |name: &str| object.get(name).and_then(Value::as_f64);
    let stats = HeadroomStats {
        tokens_saved: figure("tokens_saved"),
        savings_percent: figure("savings_percent"),
        savings_usd: figure("compression_savings_usd"),
    };
    (stats.tokens_saved.is_some() || stats.savings_percent.is_some() || stats.savings_usd.is_some())
        .then_some(stats)
}

/// What the proxy saved a session, or None when it cannot be asked or its answer holds no figure.
pub fn fetch_headroom_session_stats(
    get: &dyn HeadroomGet,
    target: &HeadroomTarget,
    session_id: &str,
) -> Option<HeadroomStats> {
    let (status, text) = get.get(
        target,
        &headroom_session_path(session_id),
        HEADROOM_TIMEOUT_MS,
    )?;
    headroom_stats_of(status, &text)
}

/// What lies at a path, as the socket's owner check reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketPathKind {
    Directory,
    File,
    Socket,
    Symlink,
    Other,
}

/// A path's kind, owner and permission bits.
#[derive(Clone, Copy, Debug)]
pub struct SocketPathStat {
    pub kind: SocketPathKind,
    pub uid: u32,
    pub mode: u32,
}

/// What authenticating the daemon's socket asks of the machine.
pub trait SocketTrust {
    /// Whether the platform has unix domain sockets.
    fn has_unix_sockets(&self) -> bool;
    fn current_uid(&self) -> u32;
    /// What lies at `path`, not following a final link, or None when nothing does.
    fn lstat(&self, path: &str) -> Option<SocketPathStat>;
}

const GROUP_OR_OTHER_BITS: u32 = 0o077;

fn owner_only(stat: Option<SocketPathStat>, expected: SocketPathKind, uid: u32) -> bool {
    let Some(stat) = stat else { return false };
    stat.kind == expected
        && stat.kind != SocketPathKind::Symlink
        && stat.uid == uid
        && stat.mode & GROUP_OR_OTHER_BITS == 0
}

/// The daemon's socket when it is the real thing: its directory and the socket itself are the real directory and socket, owned by this user and reachable by no one else.
pub fn verified_headroom_socket(socket_path: &str, trust: &dyn SocketTrust) -> Option<String> {
    if !trust.has_unix_sockets() {
        return None;
    }
    let uid = trust.current_uid();
    let directory = dirname(socket_path);
    (owner_only(trust.lstat(&directory), SocketPathKind::Directory, uid)
        && owner_only(trust.lstat(socket_path), SocketPathKind::Socket, uid))
    .then(|| socket_path.to_owned())
}

const STATE_FIELDS: [crate::shape::Field; 9] = [
    opt(
        "supervisorPid",
        &Shape::Number {
            whole: true,
            bound: Bound::Positive,
        },
    ),
    opt(
        "headroomPid",
        &Shape::Number {
            whole: true,
            bound: Bound::Positive,
        },
    ),
    opt("socketPath", &Shape::TextWhere(|text| !text.is_empty())),
    opt("version", &Shape::Text),
    opt("allowlistHash", &Shape::Text),
    opt("settingsHash", &Shape::Text),
    opt("installedSource", &Shape::Text),
    opt("installing", &Shape::Text),
    opt("lastError", &Shape::Text),
];
static HEADROOM_STATE: Shape = Shape::Strict(&STATE_FIELDS);

/// The socket path a state file records, or None when the file is missing, blank, not JSON or not a state of the schema this tool reads.
fn recorded_socket_path(ports: &dyn Ports, state_file: &str) -> Option<String> {
    let raw = ports.read_text(state_file)?;
    if raw.trim_matches(crate::sanitise::is_js_space).is_empty() {
        return None;
    }
    let state: Value = serde_json::from_str(&raw).ok()?;
    shape::holds(&state, &HEADROOM_STATE)
        .then(|| {
            state
                .get("socketPath")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .flatten()
}

/// The daemon's socket as the door's hop may use it: the one the state file records, else the one the earlier release's file records, and only when authenticated.
pub fn headroom_socket_target(
    ports: &dyn Ports,
    trust: &dyn SocketTrust,
    paths: &LayoutPaths,
) -> Option<String> {
    let socket_path = recorded_socket_path(ports, &paths.headroom_state_file)
        .or_else(|| recorded_socket_path(ports, &paths.headroom_legacy_state_file))?;
    verified_headroom_socket(&socket_path, trust)
}
