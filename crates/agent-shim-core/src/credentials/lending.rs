//! Login lending grants, stored lender login parsing, and pure routing/merging
//! helpers for Remote Control, Artifacts, Connectors, Tool Surfaces, and Web Search.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::numbers::js_number_string;
use crate::stores::identities::{GrantSessions, IdentityGrant, grant_covers_session};

/// Filename holding a stored Claude Code login inside an identity's directory.
pub const CREDENTIALS_FILE: &str = ".credentials.json";

/// Grace window before a lender's `expiresAt` when lending surfaces stop offering its login.
pub const LENDER_LOGIN_GRACE_MS: u64 = 30_000;

/// MCP path for the Artifacts server.
pub const ARTIFACTS_MCP_PATH: &str = "/api/artifacts/mcp";

/// MCP tool name listing artifacts across logins.
pub const LIST_ARTIFACTS_TOOL: &str = "list_artifacts";

/// Maximum declared body size inspected for Claude Code's web-search side call.
pub const WEB_SEARCH_BODY_CAP_BYTES: usize = 65_536;

const FRAME_PREFIX: &str = "/api/frame/";
const SLUG_AFTER_SEGMENTS: [&str; 3] = ["read", "content", "perm"];
const OPERATION_SEGMENTS: [&str; 8] = [
    "contract", "deploy", "track", "db", "sync", "read", "content", "perm",
];
const WEB_SEARCH_TOOL_PREFIX: &str = "web_search_";

const SURFACE_PATHS: [(&str, &str); 5] = [
    ("design", "/v1/design"),
    ("claude-test", "/v1/claude/test"),
    ("pages", "/v1/pages"),
    ("triggers", "/v1/code/triggers"),
    ("triggers", "/v1/code/webhook-triggers"),
];

/// Parsed OAuth login read from a lending identity's `.credentials.json` or Keychain item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LenderLogin {
    pub token: String,
    pub expires_at: Option<u64>,
}

/// Reads an optional finite non-negative number as `u64`.
fn parse_expires_at(value: Option<&Value>) -> Option<u64> {
    let val = value?;
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
        js_number_string(f).parse::<u64>().ok()
    } else if f.is_finite() && f >= 0.0 {
        js_number_string(f.floor()).parse::<u64>().ok()
    } else {
        None
    }
}

/// Parses `.credentials.json` or a Keychain login payload (either nested under `claudeAiOauth`
/// or flat at top level), returning `None` unless a non-empty `accessToken` is present.
#[must_use]
pub fn parse_stored_login(raw: &str) -> Option<LenderLogin> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let root = parsed.as_object()?;
    let holder = match root.get("claudeAiOauth").and_then(Value::as_object) {
        Some(oauth) => oauth,
        None => root,
    };
    let token = holder
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())?;
    let expires_at = parse_expires_at(holder.get("expiresAt"));
    Some(LenderLogin {
        token: token.to_owned(),
        expires_at,
    })
}

/// Whether `login` has not expired and still has more than `grace_ms` before expiry.
#[must_use]
pub const fn lender_login_usable(login: &LenderLogin, now_ms: u64, grace_ms: u64) -> bool {
    match login.expires_at {
        None => true,
        Some(exp) => exp > grace_ms && exp - grace_ms > now_ms,
    }
}

/// Port reading stored login text for a lending identity (file first, Keychain fallback).
pub trait LenderLoginPort {
    /// Reads `.credentials.json` inside `identity_dir`, returning `None` when absent or unreadable.
    fn read_credentials_file(&self, identity_dir: &str) -> Option<String>;

    /// Reads the macOS Keychain login item for `identity_dir`, or `None` when absent/unsupported.
    fn read_keychain_login(&self, identity_dir: &str) -> Option<String>;
}

/// Reads a lender's stored OAuth login, checking `<identities_dir>/<id>/.credentials.json` first
/// and falling back to its Keychain item.
#[must_use]
pub fn read_lender_login(
    port: &dyn LenderLoginPort,
    identities_dir: &str,
    identity_id: &str,
) -> Option<LenderLogin> {
    let dir = Path::new(identities_dir).join(identity_id);
    let dir_str = dir.to_string_lossy();
    if let Some(raw) = port.read_credentials_file(&dir_str) {
        return parse_stored_login(&raw);
    }
    let raw = port.read_keychain_login(&dir_str)?;
    parse_stored_login(&raw)
}

/// Read-only view of an identity's id, display name, grants, and tool-login selections.
#[derive(Clone, Debug)]
pub struct IdentityGrantView<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub grants: &'a [IdentityGrant],
    pub tool_logins: &'a BTreeMap<String, String>,
}

/// A login lent to a borrower by another identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorrowedLogin {
    pub from: String,
    pub features: Vec<String>,
    pub sessions: Option<GrantSessions>,
}

/// Lists every login lent to `borrower_id` by identities in `identities`, preserving input order
/// and excluding self-grants.
#[must_use]
pub fn logins_lent_to(
    identities: &[IdentityGrantView<'_>],
    borrower_id: &str,
) -> Vec<BorrowedLogin> {
    let mut out = Vec::new();
    for identity in identities {
        if identity.id == borrower_id {
            continue;
        }
        for grant in identity.grants {
            if grant.to == borrower_id {
                out.push(BorrowedLogin {
                    from: identity.name.to_owned(),
                    features: grant.features.clone(),
                    sessions: grant.sessions.clone(),
                });
            }
        }
    }
    out
}

/// An identity permitted to mirror/control `session_id` of a borrower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcController {
    pub identity_id: String,
    pub name: String,
}

/// Identities holding a `remote-control` grant covering `session_id` on `borrower_id`, in input
/// order and excluding `borrower_id` itself.
#[must_use]
pub fn rc_controllers_of(
    identities: &[IdentityGrantView<'_>],
    borrower_id: &str,
    session_id: &str,
) -> Vec<RcController> {
    identities
        .iter()
        .filter(|identity| {
            identity.id != borrower_id
                && identity
                    .grants
                    .iter()
                    .any(|grant| grant.to == borrower_id && grant_covers_session(grant, session_id))
        })
        .map(|identity| RcController {
            identity_id: identity.id.to_owned(),
            name: identity.name.to_owned(),
        })
        .collect()
}

/// Minimal shape of a frame item returned by the artifact service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactFrameEntry {
    pub slug: String,
    pub owner_account: Option<String>,
    pub extra: BTreeMap<String, Value>,
}

/// Frames fetched on behalf of one lending identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactSource {
    pub identity_id: String,
    pub frames: Vec<ArtifactFrameEntry>,
}

/// Concatenates the borrower's frames followed by each lender's frames in order.
#[must_use]
pub fn merge_artifact_frames(
    borrower_frames: &[ArtifactFrameEntry],
    lenders: &[ArtifactSource],
) -> Vec<ArtifactFrameEntry> {
    let extra: usize = lenders.iter().map(|l| l.frames.len()).sum();
    let mut out = Vec::with_capacity(borrower_frames.len() + extra);
    out.extend(borrower_frames.iter().cloned());
    for lender in lenders {
        out.extend(lender.frames.iter().cloned());
    }
    out
}

/// Finds which identity owns `slug` among the borrower and its artifact lenders.
#[must_use]
pub fn artifact_owner_of(
    slug: &str,
    borrower_id: &str,
    borrower_frames: &[ArtifactFrameEntry],
    lenders: &[ArtifactSource],
) -> Option<String> {
    if borrower_frames.iter().any(|frame| frame.slug == slug) {
        return Some(borrower_id.to_owned());
    }
    lenders
        .iter()
        .find(|lender| lender.frames.iter().any(|frame| frame.slug == slug))
        .map(|lender| lender.identity_id.clone())
}

/// Whether `lender_id` grants `artifacts` to `borrower_id`.
#[must_use]
pub fn artifact_grant_covers(
    lender_id: &str,
    borrower_id: &str,
    identities: &[IdentityGrantView<'_>],
) -> bool {
    identities
        .iter()
        .find(|identity| identity.id == lender_id)
        .is_some_and(|lender| {
            lender.grants.iter().any(|grant| {
                grant.to == borrower_id && grant.features.iter().any(|f| f == "artifacts")
            })
        })
}

/// How an incoming request to the artifact host identifies its target artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactRoute {
    Path { slug: String },
    Body,
    Mcp,
}

fn percent_decode_strict(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = *bytes.get(idx + 1)?;
            let lo = *bytes.get(idx + 2)?;
            let hi_val = hex_nibble(hi)?;
            let lo_val = hex_nibble(lo)?;
            out.push((hi_val << 4) | lo_val);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Classifies an artifact service request by HTTP method and request target (path + query).
#[must_use]
pub fn artifact_route_of(method: Option<&str>, target: Option<&str>) -> Option<ArtifactRoute> {
    let target = target?;
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    if path == ARTIFACTS_MCP_PATH {
        return (method == Some("POST")).then_some(ArtifactRoute::Mcp);
    }
    let rest = path.strip_prefix(FRAME_PREFIX)?;
    let mut segments = rest.split('/');
    let first = segments.next().filter(|s| !s.is_empty())?;
    if !OPERATION_SEGMENTS.contains(&first) {
        let slug = percent_decode_strict(first).filter(|s| !s.is_empty())?;
        return Some(ArtifactRoute::Path { slug });
    }
    if SLUG_AFTER_SEGMENTS.contains(&first) {
        let second = segments.next()?;
        let slug = percent_decode_strict(second).filter(|s| !s.is_empty())?;
        return Some(ArtifactRoute::Path { slug });
    }
    let second = segments.next();
    let body_route = (first == "deploy" && second == Some("direct"))
        || (first == "db" && second == Some("agent"))
        || (first == "track" && second.is_none());
    (method == Some("POST") && body_route).then_some(ArtifactRoute::Body)
}

/// Extracts a non-empty top-level string `"slug"` from a JSON request body.
#[must_use]
pub fn slug_of_frame_body(text: &str) -> Option<String> {
    let val: Value = serde_json::from_str(text).ok()?;
    val.as_object()?
        .get("slug")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Classified JSON-RPC call sent to the artifacts MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpCall {
    List,
    Slug(String),
    Other,
}

/// Classifies a JSON-RPC request body sent to `/api/artifacts/mcp`.
#[must_use]
pub fn mcp_call_of(text: &str) -> McpCall {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return McpCall::Other;
    };
    if val.get("method").and_then(Value::as_str) != Some("tools/call") {
        return McpCall::Other;
    }
    let Some(params) = val.get("params") else {
        return McpCall::Other;
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return McpCall::Other;
    };
    if name == LIST_ARTIFACTS_TOOL {
        return McpCall::List;
    }
    if let Some(slug) = params
        .get("arguments")
        .and_then(|a| a.get("slug"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return McpCall::Slug(slug.to_owned());
    }
    McpCall::Other
}

struct ArtifactsBlock {
    content: Vec<Value>,
    block_index: usize,
    holder: Map<String, Value>,
    frames: Vec<Value>,
}

fn find_artifacts_block(body: &Value) -> Option<ArtifactsBlock> {
    let content = body.get("result")?.get("content")?.as_array()?.clone();
    for (idx, block) in content.iter().enumerate() {
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Ok(Value::Object(holder)) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if let Some(frames) = holder.get("artifacts").and_then(Value::as_array).cloned() {
            return Some(ArtifactsBlock {
                content,
                block_index: idx,
                holder,
                frames,
            });
        }
    }
    None
}

/// Folds `lender_frames` into the `artifacts` array inside a `list_artifacts` JSON-RPC result
/// (deduplicating by `slug`, borrower's entry winning). Returns `None` if `list_body` does not
/// match the `list_artifacts` response shape.
#[must_use]
pub fn merged_artifact_list(list_body: &Value, lender_frames: &[Value]) -> Option<Value> {
    let ArtifactsBlock {
        content,
        block_index,
        mut holder,
        frames,
    } = find_artifacts_block(list_body)?;
    let mut held: BTreeSet<Option<String>> = frames
        .iter()
        .map(|f| f.get("slug").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect();
    let mut merged_frames = frames;
    for frame in lender_frames {
        let slug = frame
            .get("slug")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if held.insert(slug) {
            merged_frames.push(frame.clone());
        }
    }
    holder.insert("artifacts".to_owned(), Value::Array(merged_frames));
    let merged_text = serde_json::to_string(&Value::Object(holder)).ok()?;

    let mut merged_block = content
        .get(block_index)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged_block.insert("text".to_owned(), Value::String(merged_text));

    let next_content: Vec<Value> = content
        .into_iter()
        .enumerate()
        .map(|(i, other)| {
            if i == block_index {
                Value::Object(merged_block.clone())
            } else {
                other
            }
        })
        .collect();

    let mut result_obj = list_body
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    result_obj.insert("content".to_owned(), Value::Array(next_content));

    let mut root_obj = list_body.as_object().cloned().unwrap_or_default();
    root_obj.insert("result".to_owned(), Value::Object(result_obj));
    Some(Value::Object(root_obj))
}

/// Minimal claude.ai connector entry preserving arbitrary pass-through fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorEntry {
    pub id: String,
    pub display_name: Option<String>,
    pub extra: BTreeMap<String, Value>,
}

impl ConnectorEntry {
    /// Parses a connector JSON object (requiring a string `id`).
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let id = obj.get("id")?.as_str()?.to_owned();
        let display_name = obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let mut extra = BTreeMap::new();
        for (k, v) in obj {
            if k != "id" && k != "display_name" {
                extra.insert(k.clone(), v.clone());
            }
        }
        Some(Self {
            id,
            display_name,
            extra,
        })
    }

    /// Serializes this entry back into a JSON object, preserving pass-through fields.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        if let Some(ref name) = self.display_name {
            obj.insert("display_name".to_owned(), Value::String(name.clone()));
        }
        for (k, v) in &self.extra {
            obj.insert(k.clone(), v.clone());
        }
        Value::Object(obj)
    }
}

/// Remembered owner of a connector id for a borrower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectorOwner {
    Own,
    Lent { lender_id: String },
}

/// In-memory lookup table mapping `(borrower_id, connector_id)` to [`ConnectorOwner`].
#[derive(Clone, Debug, Default)]
pub struct ConnectorOwnersMemo {
    by_borrower: BTreeMap<String, BTreeMap<String, ConnectorOwner>>,
}

impl ConnectorOwnersMemo {
    /// Creates an empty [`ConnectorOwnersMemo`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            by_borrower: BTreeMap::new(),
        }
    }

    /// Looks up the remembered owner of `server_id` for `borrower_id`.
    #[must_use]
    pub fn lookup(&self, borrower_id: &str, server_id: &str) -> Option<&ConnectorOwner> {
        self.by_borrower
            .get(borrower_id)
            .and_then(|map| map.get(server_id))
    }

    /// Records `owner` for `(borrower_id, server_id)`.
    pub fn learn(&mut self, borrower_id: &str, server_id: &str, owner: ConnectorOwner) {
        self.by_borrower
            .entry(borrower_id.to_owned())
            .or_default()
            .insert(server_id.to_owned(), owner);
    }

    /// Replaces everything known of `borrower_id` with the owners in the list it was just served, so a revoked lender's connectors are forgotten.
    pub fn remember(&mut self, borrower_id: &str, owners: BTreeMap<String, ConnectorOwner>) {
        self.by_borrower.insert(borrower_id.to_owned(), owners);
    }
}

/// Lending identity and its connector list passed to [`merge_connector_lists`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorLenderList {
    pub identity: String,
    pub name: String,
    pub data: Vec<ConnectorEntry>,
}

/// Merged `GET /v1/mcp_servers` `data` array alongside owner attribution per id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedConnectors {
    pub data: Vec<ConnectorEntry>,
    pub owners: BTreeMap<String, ConnectorOwner>,
}

/// Merges `lenders`' connector lists after `borrower_data`, tagging each lent item's `display_name`
/// with `" (<lender.name>)"` and deduplicating ids so the borrower's entry wins.
#[must_use]
pub fn merge_connector_lists(
    borrower_data: &[ConnectorEntry],
    lenders: &[ConnectorLenderList],
) -> MergedConnectors {
    let mut owners: BTreeMap<String, ConnectorOwner> = borrower_data
        .iter()
        .map(|entry| (entry.id.clone(), ConnectorOwner::Own))
        .collect();
    let mut data: Vec<ConnectorEntry> = borrower_data.to_vec();
    for lender in lenders {
        for entry in &lender.data {
            if !owners.contains_key(&entry.id) {
                owners.insert(
                    entry.id.clone(),
                    ConnectorOwner::Lent {
                        lender_id: lender.identity.clone(),
                    },
                );
                let mut tagged = entry.clone();
                let label = tagged
                    .display_name
                    .as_deref()
                    .unwrap_or(&tagged.id)
                    .to_owned();
                tagged.display_name = Some(format!("{label} ({})", lender.name));
                data.push(tagged);
            }
        }
    }
    MergedConnectors { data, owners }
}

/// An identity lending its connectors to a borrower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorLender {
    pub identity_id: String,
    pub name: String,
}

/// Every identity lending `connectors` to `borrower_id`, in input order and excluding self.
#[must_use]
pub fn connector_lenders_of(
    identities: &[IdentityGrantView<'_>],
    borrower_id: &str,
) -> Vec<ConnectorLender> {
    identities
        .iter()
        .filter(|identity| {
            identity.id != borrower_id
                && identity.grants.iter().any(|grant| {
                    grant.to == borrower_id && grant.features.iter().any(|f| f == "connectors")
                })
        })
        .map(|identity| ConnectorLender {
            identity_id: identity.id.to_owned(),
            name: identity.name.to_owned(),
        })
        .collect()
}

/// Extracts and percent-decodes `{server_id}` from `/v1/mcp/{server_id}...`.
#[must_use]
pub fn connector_proxy_server_id(target: &str) -> Option<String> {
    let rest = target.strip_prefix("/v1/mcp/")?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    percent_decode_strict(&rest[..end])
}

/// Maps an API host request target (with or without query string) to its borrowable tool surface.
#[must_use]
pub fn tool_surface_of_path(target: &str) -> Option<&'static str> {
    let path = target.split_once('?').map_or(target, |(p, _)| p);
    SURFACE_PATHS
        .iter()
        .find(|(_, prefix)| {
            path == *prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
        .map(|(surface, _)| *surface)
}

/// Audit record emitted when a lent request uses a lender's login instead of the borrower's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LentRequest {
    pub surface: String,
    pub borrower: String,
    pub lender: String,
}

/// Selects a usable lender bearer token for `borrower_id` on `surface`, verifying both
/// the borrower's `tool_logins[surface]` selection and an active `server-tools` grant on the lender.
#[must_use]
pub fn select_lending_bearer(
    identities: &[IdentityGrantView<'_>],
    login_port: &dyn LenderLoginPort,
    identities_dir: &str,
    borrower_id: &str,
    surface: &str,
    now_ms: u64,
) -> Option<(String, LentRequest)> {
    let borrower = identities.iter().find(|id| id.id == borrower_id)?;
    let lender_id = borrower.tool_logins.get(surface)?;
    let lender = identities.iter().find(|id| id.id == lender_id)?;
    let granted = lender
        .grants
        .iter()
        .any(|grant| grant.to == borrower_id && grant.features.iter().any(|f| f == "server-tools"));
    if !granted {
        return None;
    }
    let login = read_lender_login(login_port, identities_dir, lender_id)?;
    if !lender_login_usable(&login, now_ms, LENDER_LOGIN_GRACE_MS) {
        return None;
    }
    Some((
        login.token,
        LentRequest {
            surface: surface.to_owned(),
            borrower: borrower.name.to_owned(),
            lender: lender.name.to_owned(),
        },
    ))
}

/// Whether a `POST /v1/messages` JSON body is Claude Code's web-search side call
/// (carrying a `tools` array with an entry whose `type` starts with `"web_search_"`).
#[must_use]
pub fn is_web_search_request_body(body_text: &str) -> bool {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body_text) else {
        return false;
    };
    let Some(tools) = obj.get("tools").and_then(Value::as_array) else {
        return false;
    };
    tools.iter().any(|tool| {
        tool.as_object()
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.starts_with(WEB_SEARCH_TOOL_PREFIX))
    })
}
