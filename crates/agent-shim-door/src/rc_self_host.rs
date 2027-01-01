//! Self-hosted Remote Control CCR v2 service, minting/backfill/doctor facts, launch & peer ownership attribution, local non-`/v1/` & OAuth host answers, and offline guard.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::doctor::RcSelfHostMintFacts;
use agent_shim_core::identity_records::identity_id_in;
use agent_shim_core::identity_rename::format_utc_iso_ms;
use agent_shim_core::launcher_core::farm::{FarmFs, FarmNodeKind, FarmStat};
use agent_shim_core::launcher_core::launch_records::launch_identities_of;
use agent_shim_core::names::is_file_name;
use agent_shim_core::sha256::base64url;
use agent_shim_core::stores::identities::identity_records;
use agent_shim_core::system_fault::SystemFault;
use agent_shim_net::http_client::{BoxBody, empty_body, full_body};
use agent_shim_net::http_server::random_uuid_v4;
use agent_shim_net::x509::random_bytes;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

use crate::capability::is_live_capability;
use crate::control_api::CONTROL_BODY_CAP_BYTES;
use crate::provider_route::DoorConfigFs;
use crate::rc_web_fetch::{RC_WEB_FETCH_MAX_BYTES, RcWebFetchOutcome, RcWebFetcher};
use crate::route::{
    FrontDoorRoute, PROVIDER_HEADER, RoutedRequest, RoutedResponse, internal_header_value,
};
use crate::state::{
    DoorFs, FrontDoorLaunch, FrontDoorSession, is_session_record_name,
    read_front_door_session_record,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Environment variable enabling the self-hosted Remote Control service at door start (`"1"` = on).
pub const RC_SELF_HOST_ENV: &str = "AGENT_SHIM_FRONTDOOR_RC_SELF_HOST";
/// Lifetime in seconds carried by locally minted worker JWTs (`expires_in = 46800`).
pub const RC_SELF_HOST_WORKER_JWT_TTL_SECONDS: u64 = 46_800;
/// Keepalive comment interval on open SSE streams (`15 s`).
pub const RC_SELF_HOST_KEEPALIVE_MS: u64 = 15_000;
/// Event retention, idle session lifetime, and presence expiration window (`600 s`).
pub const RC_SELF_HOST_RETENTION_MS: u64 = 600_000;
/// Maximum events accepted in one client, worker, or teleport write batch.
pub const RC_SELF_HOST_MAX_BATCH_EVENTS: usize = 100;
/// Single-worker epoch minted by `/bridge` and `/worker/register`.
pub const RC_SELF_HOST_WORKER_EPOCH: u64 = 1;
/// Synthetic `.invalid` account email returned in locally minted profile/account blocks.
pub const RC_SELF_HOST_EMAIL: &str = "selfhost@agent-shim.invalid";
/// Full Claude Code OAuth scope list written on mint and echoed on `/api/oauth/validate` & refresh.
pub const RC_SELF_HOST_SCOPE_LIST: [&str; 5] = [
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
];
/// Directory under `<frontdoorDir>` holding the self-hosted minted credential record.
pub const RC_SELF_HOST_RECORD_DIR: &str = "rc-selfhost";
/// Filename holding the door's self-hosted minted credential record.
pub const RC_SELF_HOST_RECORD_FILE: &str = "credential.json";
/// Random byte count used to mint opaque tokens (`randomBytes(32).toString("base64url")`).
pub const MINTED_TOKEN_RANDOM_BYTES: usize = 32;
/// Envelope source string for events written by a worker half.
pub const RC_SOURCE_WORKER: &str = "worker";
/// Envelope source string for events written by a client half.
pub const RC_SOURCE_CLIENT: &str = "client";

const RC_SESSIONS_PATH_PREFIX: &str = "/v1/code/sessions";
const RC_COMPAT_SESSIONS_PATH: &str = "/v1/sessions";
/// Path prefix of the conversation family on the self-hosted CCR v2 surface.
pub const RC_CONVERSATIONS_PATH_PREFIX: &str = "/v1/code/conversations";
const RC_SESSION_ID_PREFIX: &str = "cse_";
const RC_CONVERSATION_ID_PREFIX: &str = "conv_";
const RC_SELF_HOST_API_BASE_URL: &str = "https://api.anthropic.com";
const RC_SELF_HOST_OAUTH_HOST: &str = "platform.claude.com";
const RC_SELF_HOST_OAUTH_TOKEN_TTL_SECONDS: u64 = 3_600;
const RC_PRESENCE_REFRESH_SECONDS: u64 = 60;
const RC_STREAM_EVENT_NAME: &str = "client_event";
const CONFLICT_REASON_HEADER: &str = "x-ccr-conflict-reason";
const CONFLICT_REASON_EPOCH_STALE: &str = "epoch_stale";
const CLIENT_PLATFORM_HEADER: &str = "anthropic-client-platform";

const CREDENTIALS_FILE: &str = ".credentials.json";
const CLAUDE_JSON: &str = ".claude.json";
const SELF_HOST_SUBSCRIPTION_TYPE: &str = "max";
const MS_PER_SECOND: u64 = 1_000;

/// Whether the environment enables the self-hosted Remote Control service.
#[must_use]
pub fn rc_self_host_from_env(env: &BTreeMap<String, String>) -> bool {
    env.get(RC_SELF_HOST_ENV).map(String::as_str) == Some("1")
}

/// Returns `true` for raw JSON/env checks (`Some("1")`).
#[must_use]
pub fn rc_self_host_from_value(value: Option<&str>) -> bool {
    value == Some("1")
}

// ---------------------------------------------------------------------------
// Offline Guard Table
// ---------------------------------------------------------------------------

/// Offline JSON answer returned when a self-hosted session hits an unhandled Anthropic endpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct RcSelfHostOfflineAnswer {
    pub status: u16,
    pub body: Value,
}

fn is_github_sync_path(pathname: &str) -> bool {
    let Some(rest) = pathname.strip_prefix("/api/oauth/organizations/") else {
        return false;
    };
    let Some(org) = rest.strip_suffix("/sync/github/auth") else {
        return false;
    };
    !org.is_empty() && !org.contains('/')
}

/// Returns whether `pathname` belongs to the Remote Control session family (`/v1/code/sessions`
/// or `/v1/sessions`).
#[must_use]
pub fn is_rc_session_family_path(pathname: &str) -> bool {
    pathname == RC_SESSIONS_PATH_PREFIX
        || pathname.starts_with(&format!("{RC_SESSIONS_PATH_PREFIX}/"))
        || pathname == RC_COMPAT_SESSIONS_PATH
        || pathname.starts_with(&format!("{RC_COMPAT_SESSIONS_PATH}/"))
}

/// Local answer for any intercepted Anthropic endpoint unhandled by self-host routes or provider
/// forwarding: returns an "off/empty" 200 shape where Claude Code parses one cleanly, and 404
/// naming the self-hosted mode otherwise (never 401).
#[must_use]
pub fn rc_self_host_offline_answer(pathname: &str) -> RcSelfHostOfflineAnswer {
    match pathname {
        "/api/claude_cli/bootstrap" => RcSelfHostOfflineAnswer {
            status: 200,
            body: json!({}),
        },
        "/api/claude_code_penguin_mode" => RcSelfHostOfflineAnswer {
            status: 200,
            body: json!({ "enabled": false, "disabled_reason": "preference" }),
        },
        "/v1/mcp_servers" => RcSelfHostOfflineAnswer {
            status: 200,
            body: json!({ "data": [], "next_page": null }),
        },
        "/mcp-registry/v0/servers" => RcSelfHostOfflineAnswer {
            status: 200,
            body: json!({ "servers": [], "metadata": { "count": 0 } }),
        },
        _ if is_github_sync_path(pathname) => RcSelfHostOfflineAnswer {
            status: 200,
            body: json!({ "is_authenticated": false }),
        },
        _ => RcSelfHostOfflineAnswer {
            status: 404,
            body: json!({
                "type": "error",
                "error": {
                    "type": "not_found_error",
                    "message": format!(
                        "the front door's self-hosted Remote Control mode serves nothing at {pathname}: a self-hosted session's calls are answered on this machine and never forwarded to the Anthropic hosts"
                    ),
                },
            }),
        },
    }
}

// ---------------------------------------------------------------------------
// Credential Minting, Reading, Backfill & Doctor Facts
// ---------------------------------------------------------------------------

/// Persisted self-hosted credential record under `<frontdoorDir>/rc-selfhost/credential.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcSelfHostCredentialRecord {
    pub access_token: String,
    pub refresh_token: String,
    pub organization_uuid: String,
    pub account_uuid: String,
    pub identity_id: Option<String>,
}

impl RcSelfHostCredentialRecord {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "accessToken".to_owned(),
            Value::String(self.access_token.clone()),
        );
        map.insert(
            "refreshToken".to_owned(),
            Value::String(self.refresh_token.clone()),
        );
        map.insert(
            "organizationUuid".to_owned(),
            Value::String(self.organization_uuid.clone()),
        );
        map.insert(
            "accountUuid".to_owned(),
            Value::String(self.account_uuid.clone()),
        );
        if let Some(ref id) = self.identity_id {
            map.insert("identityId".to_owned(), Value::String(id.clone()));
        }
        Value::Object(map)
    }
}

/// Non-secret summary returned by [`mint_rc_self_host_credential`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcSelfHostMintResult {
    pub identity: String,
    pub organization_uuid: String,
    pub credentials_file: String,
    pub claude_json_file: String,
    pub record_file: String,
    pub replaced: bool,
}

/// Outcome of [`backfill_rc_self_host_identity`] inspecting legacy mints lacking `identityId`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcSelfHostBackfill {
    NotNeeded,
    Backfilled { identity_id: String },
    Unmatched { holders: usize },
}

/// Dependencies required to mint a local self-hosted Remote Control credential.
pub struct RcSelfHostMintDeps {
    pub fs: Arc<dyn DoorFs>,
    pub identities_dir: String,
    pub frontdoor_dir: String,
    pub identity: String,
    pub new_uuid: Arc<dyn Fn() -> String + Send + Sync>,
    pub random_token: Arc<dyn Fn() -> String + Send + Sync>,
    pub force: bool,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
}

fn read_json_object_door(fs: &dyn DoorFs, path: &Path) -> Option<Map<String, Value>> {
    let raw = fs.read_file_utf8(path).ok().flatten()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.as_object().cloned()
}

/// Reads `<frontdoorDir>/rc-selfhost/credential.json`, returning `None` when absent or invalid.
#[must_use]
pub fn read_rc_self_host_record(
    fs: &dyn DoorFs,
    frontdoor_dir: &Path,
) -> Option<RcSelfHostCredentialRecord> {
    let file = frontdoor_dir
        .join(RC_SELF_HOST_RECORD_DIR)
        .join(RC_SELF_HOST_RECORD_FILE);
    let parsed = read_json_object_door(fs, &file)?;
    let str_field = |key: &str| -> Option<String> {
        parsed
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Some(RcSelfHostCredentialRecord {
        access_token: str_field("accessToken")?,
        refresh_token: str_field("refreshToken")?,
        organization_uuid: str_field("organizationUuid")?,
        account_uuid: str_field("accountUuid")?,
        identity_id: str_field("identityId"),
    })
}

fn identities_holding_mint(
    fs: &dyn DoorFs,
    identities_dir: &Path,
    record: &RcSelfHostCredentialRecord,
) -> Vec<String> {
    let Ok(names) = fs.readdir(identities_dir) else {
        return Vec::new();
    };
    let mut holders = Vec::new();
    for id in names {
        if id.starts_with('.') {
            continue;
        }
        let creds_path = identities_dir.join(&id).join(CREDENTIALS_FILE);
        let Some(creds) = read_json_object_door(fs, &creds_path) else {
            continue;
        };
        let Some(oauth) = creds.get("claudeAiOauth").and_then(Value::as_object) else {
            continue;
        };
        if let Some(tok) = oauth.get("accessToken").and_then(Value::as_str)
            && is_live_capability(tok, &[record.access_token.as_str()])
        {
            holders.push(id);
        }
    }
    holders
}

/// Returns `doctor` attribution facts for any minted self-hosted Remote Control credential.
#[must_use]
pub fn rc_self_host_mint_facts(
    fs: &dyn DoorFs,
    identities_dir: &Path,
    frontdoor_dir: &Path,
) -> Option<RcSelfHostMintFacts> {
    let record = read_rc_self_host_record(fs, frontdoor_dir)?;
    if record.identity_id.is_some() {
        return Some(RcSelfHostMintFacts {
            attributable: true,
            holders: None,
        });
    }
    let holders = identities_holding_mint(fs, identities_dir, &record).len();
    Some(RcSelfHostMintFacts {
        attributable: holders == 1,
        holders: Some(holders),
    })
}

/// Backfills `identityId` onto a pre-attribution mint record when a single identity holds it.
#[must_use]
pub fn backfill_rc_self_host_identity(
    fs: &dyn DoorFs,
    identities_dir: &Path,
    frontdoor_dir: &Path,
) -> RcSelfHostBackfill {
    let Some(mut record) = read_rc_self_host_record(fs, frontdoor_dir) else {
        return RcSelfHostBackfill::NotNeeded;
    };
    if record.identity_id.is_some() {
        return RcSelfHostBackfill::NotNeeded;
    }
    let holders = identities_holding_mint(fs, identities_dir, &record);
    if holders.len() != 1 {
        return RcSelfHostBackfill::Unmatched {
            holders: holders.len(),
        };
    }
    let identity_id = holders[0].clone();
    record.identity_id = Some(identity_id.clone());
    let file = frontdoor_dir
        .join(RC_SELF_HOST_RECORD_DIR)
        .join(RC_SELF_HOST_RECORD_FILE);
    if fs
        .write_file_private(
            &file,
            &agent_shim_core::config_store::format_json_pretty(&record.to_json()),
        )
        .is_ok()
    {
        return RcSelfHostBackfill::Backfilled { identity_id };
    }
    RcSelfHostBackfill::Unmatched { holders: 1 }
}

/// Mints a local self-hosted Remote Control credential for `deps.identity`.
///
/// # Errors
///
/// Returns a descriptive error string when `identity` is invalid/unknown, holds a non-minted OAuth
/// token without `force`, or disk writes fail. Never includes secret token values in errors or output.
pub fn mint_rc_self_host_credential(
    deps: &RcSelfHostMintDeps,
) -> Result<RcSelfHostMintResult, String> {
    if !is_file_name(&deps.identity) {
        return Err(format!(
            "\"{}\" is not a valid identity name.",
            deps.identity
        ));
    }
    let paths = agent_shim_core::paths::LayoutPaths::build(
        Path::new(&deps.identities_dir)
            .parent()
            .unwrap_or_else(|| Path::new(&deps.identities_dir))
            .to_string_lossy()
            .as_ref(),
    );
    let cfg_fs = DoorConfigFs(Arc::clone(&deps.fs));
    let mut records_paths = paths;
    records_paths
        .identities_dir
        .clone_from(&deps.identities_dir);
    let records = identity_records(&cfg_fs as &dyn ConfigFs, &records_paths)
        .map_err(|error| error.to_string())?;
    let id = identity_id_in(&records, &deps.identity)
        .map_err(|dup| dup.message())?
        .ok_or_else(|| format!("No identity named \"{}\".", deps.identity))?;

    let identity_dir = Path::new(&deps.identities_dir).join(&id);
    let credentials_file = identity_dir.join(CREDENTIALS_FILE);
    let claude_json_file = identity_dir.join(CLAUDE_JSON);
    let frontdoor_dir = Path::new(&deps.frontdoor_dir);
    let record_dir = frontdoor_dir.join(RC_SELF_HOST_RECORD_DIR);
    let record_file = record_dir.join(RC_SELF_HOST_RECORD_FILE);

    let previous_record = read_rc_self_host_record(deps.fs.as_ref(), frontdoor_dir);
    let existing_credentials = read_json_object_door(deps.fs.as_ref(), &credentials_file);
    let existing_token = existing_credentials
        .as_ref()
        .and_then(|c| c.get("claudeAiOauth"))
        .and_then(Value::as_object)
        .and_then(|o| o.get("accessToken"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let existing_is_own = existing_token.as_ref().is_some_and(|tok| {
        previous_record
            .as_ref()
            .is_some_and(|prev| prev.access_token == *tok)
    });
    if existing_token.is_some() && !existing_is_own && !deps.force {
        return Err(format!(
            "identity {} already holds an OAuth credential this door did not mint (a real claude.ai login): pass --force to replace it, or mint into an identity with no login. The self-hosted mode expects no Anthropic credential to be in play.",
            deps.identity
        ));
    }

    let access_token = format!("sk-ant-oat{}", (deps.random_token)());
    let refresh_token = (deps.random_token)();
    let organization_uuid = (deps.new_uuid)();
    let account_uuid = (deps.new_uuid)();
    let minted_at = format_utc_iso_ms((deps.now_ms)());

    let mut creds_doc = existing_credentials.unwrap_or_default();
    creds_doc.insert(
        "claudeAiOauth".to_owned(),
        json!({
            "accessToken": access_token,
            "refreshToken": refresh_token,
            "expiresAt": null,
            "scopes": RC_SELF_HOST_SCOPE_LIST,
            "subscriptionType": SELF_HOST_SUBSCRIPTION_TYPE,
            "rateLimitTier": null,
        }),
    );
    deps.fs
        .mkdir_private(&identity_dir)
        .map_err(|e| e.to_string())?;
    let creds_text = agent_shim_core::config_store::json_pretty(&Value::Object(creds_doc));
    deps.fs
        .write_file_private(&credentials_file, &format!("{creds_text}\n"))
        .map_err(|e| e.to_string())?;

    let mut claude_doc =
        read_json_object_door(deps.fs.as_ref(), &claude_json_file).unwrap_or_default();
    let mut oauth_account = claude_doc
        .get("oauthAccount")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    oauth_account.insert(
        "accountUuid".to_owned(),
        Value::String(account_uuid.clone()),
    );
    oauth_account.insert(
        "emailAddress".to_owned(),
        Value::String(RC_SELF_HOST_EMAIL.to_owned()),
    );
    oauth_account.insert(
        "organizationUuid".to_owned(),
        Value::String(organization_uuid.clone()),
    );
    oauth_account.insert(
        "organizationName".to_owned(),
        Value::String("agent-shim self-hosted".to_owned()),
    );
    oauth_account.insert(
        "billingType".to_owned(),
        Value::String("stripe_subscription".to_owned()),
    );
    oauth_account.insert(
        "accountCreatedAt".to_owned(),
        Value::String(minted_at.clone()),
    );
    oauth_account.insert("subscriptionCreatedAt".to_owned(), Value::String(minted_at));
    claude_doc.insert("oauthAccount".to_owned(), Value::Object(oauth_account));

    let mut gb = claude_doc
        .get("cachedGrowthBookFeatures")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    gb.insert("tengu_ccr_bridge".to_owned(), Value::Bool(true));
    gb.insert("tengu_bridge_repl_v2".to_owned(), Value::Bool(true));
    gb.insert(
        "tengu_bridge_repl_v2_cse_shim_enabled".to_owned(),
        Value::Bool(true),
    );
    claude_doc.insert("cachedGrowthBookFeatures".to_owned(), Value::Object(gb));

    let claude_text = agent_shim_core::config_store::json_pretty(&Value::Object(claude_doc));
    deps.fs
        .write_file_private(&claude_json_file, &format!("{claude_text}\n"))
        .map_err(|e| e.to_string())?;

    deps.fs
        .mkdir_private(&record_dir)
        .map_err(|e| e.to_string())?;
    let record = RcSelfHostCredentialRecord {
        access_token,
        refresh_token,
        organization_uuid: organization_uuid.clone(),
        account_uuid,
        identity_id: Some(id),
    };
    let rec_text = agent_shim_core::config_store::json_pretty(&record.to_json());
    deps.fs
        .write_file_private(&record_file, &format!("{rec_text}\n"))
        .map_err(|e| e.to_string())?;

    Ok(RcSelfHostMintResult {
        identity: deps.identity.clone(),
        organization_uuid,
        credentials_file: credentials_file.to_string_lossy().into_owned(),
        claude_json_file: claude_json_file.to_string_lossy().into_owned(),
        record_file: record_file.to_string_lossy().into_owned(),
        replaced: existing_is_own,
    })
}

// ---------------------------------------------------------------------------
// Launch & Peer Ownership Attribution
// ---------------------------------------------------------------------------

pub(crate) struct DoorFarmFs<'a>(pub(crate) &'a dyn DoorFs);

impl DoorFarmFs<'_> {
    /// The fault of an operation no identity lock asks for, which is all the door uses this port for.
    fn unsupported(call: &str, path: &str) -> SystemFault {
        SystemFault::of(&std::io::ErrorKind::Unsupported.into(), call, path)
    }
}

impl FarmFs for DoorFarmFs<'_> {
    fn lstat(&self, path: &str) -> Result<Option<FarmStat>, SystemFault> {
        let p = Path::new(path);
        if self.0.is_dir(p) {
            return Ok(Some(FarmStat {
                kind: FarmNodeKind::Dir,
                mtime_ms: 0.0,
                size_bytes: 0.0,
            }));
        }
        let found = self
            .0
            .lstat_fingerprint(p)
            .map_err(|err| SystemFault::of(&err, "lstat", path))?;
        Ok(found.map(|fp| FarmStat {
            kind: FarmNodeKind::File,
            #[allow(clippy::cast_precision_loss)]
            mtime_ms: fp.mtime_ms as f64,
            #[allow(clippy::cast_precision_loss)]
            size_bytes: fp.size_bytes as f64,
        }))
    }

    fn resolves(&self, path: &str) -> Result<bool, SystemFault> {
        Err(Self::unsupported("stat", path))
    }

    fn readdir(&self, path: &str) -> Result<Vec<String>, SystemFault> {
        self.0
            .readdir(Path::new(path))
            .map_err(|err| SystemFault::of(&err, "scandir", path))
    }

    fn mkdirp(&self, path: &str) -> Result<(), SystemFault> {
        self.0
            .mkdirp(Path::new(path))
            .map_err(|err| SystemFault::of(&err, "mkdir", path))
    }

    fn symlink(&self, _target: &str, link_path: &str) -> Result<(), SystemFault> {
        Err(Self::unsupported("symlink", link_path))
    }

    fn rename(&self, from: &str, _to: &str) -> Result<(), SystemFault> {
        Err(Self::unsupported("rename", from))
    }

    fn remove_recursive(&self, path: &str) -> Result<(), SystemFault> {
        self.0
            .remove_recursive(Path::new(path))
            .map_err(|err| SystemFault::of(&err, "rm", path))
    }

    fn copy_recursive(&self, from: &str, _to: &str) -> Result<(), SystemFault> {
        Err(Self::unsupported("cp", from))
    }

    fn read_file_utf8(&self, path: &str) -> Result<Option<String>, SystemFault> {
        self.0
            .read_file_utf8(Path::new(path))
            .map_err(|err| SystemFault::reading(&err, path))
    }

    fn write_file_utf8(&self, path: &str, _contents: &str) -> Result<(), SystemFault> {
        Err(Self::unsupported("open", path))
    }

    fn mkdir_private(&self, path: &str) -> Result<(), SystemFault> {
        self.0
            .mkdir_private(Path::new(path))
            .map_err(|err| SystemFault::of(&err, "mkdir", path))
    }

    fn write_file_private(
        &self,
        path: &str,
        contents: &str,
        _durable: bool,
    ) -> Result<(), SystemFault> {
        self.0
            .write_file_private(Path::new(path), contents)
            .map_err(|err| SystemFault::of(&err, "open", path))
    }

    fn append_file_private(&self, path: &str, _contents: &str) -> Result<(), SystemFault> {
        Err(Self::unsupported("open", path))
    }

    fn write_file_exclusive(&self, path: &str, contents: &str) -> Result<bool, SystemFault> {
        self.0
            .write_file_exclusive(Path::new(path), contents)
            .map_err(|err| SystemFault::of(&err, "open", path))
    }

    fn hash_file(&self, path: &str) -> Result<Option<String>, SystemFault> {
        Err(Self::unsupported("open", path))
    }
}

/// Callback reading the minted credential record fresh on every call.
pub type CredentialRecordFn = Arc<dyn Fn() -> Option<RcSelfHostCredentialRecord> + Send + Sync>;
/// Callback returning the owning PID of a loopback client port on this machine.
pub type PeerProcessFn =
    Arc<dyn Fn(u16) -> Pin<Box<dyn Future<Output = Option<u32>> + Send>> + Send + Sync>;
/// Callback returning the `(pid -> ppid)` process tree table on this machine.
pub type ParentTableFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<BTreeMap<u32, u32>>> + Send>> + Send + Sync>;
/// Callback determining whether a redirected loopback client `port` belongs to the self-hosted identity.
pub type OwnsPeerFn = Arc<dyn Fn(u16) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;
/// Log line sink used across the self-hosted Remote Control surface.
pub type SelfHostLogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Callback extracting the Claude Code version carried by a recorded front-door launch.
pub type SelfHostLaunchVersionFn = Arc<dyn Fn(&FrontDoorLaunch) -> Option<String> + Send + Sync>;

/// Dependencies for [`create_rc_self_host_launch_check`].
pub struct RcSelfHostLaunchCheckDeps {
    pub fs: Arc<dyn DoorFs>,
    pub sessions_dir: PathBuf,
    pub launches_dir: PathBuf,
    pub identities_dir: PathBuf,
    pub minted_record: CredentialRecordFn,
    pub peer_process_of: PeerProcessFn,
    pub parent_table: ParentTableFn,
    pub door_pid: u32,
}

/// Fail-closed ownership decisions separating self-hosted launches from native/provider ones.
#[derive(Clone)]
pub struct RcSelfHostLaunchCheck {
    owns_launch_cb: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    owns_peer_cb: OwnsPeerFn,
}

impl RcSelfHostLaunchCheck {
    /// Whether the CONNECT tunnel presenting `capability` belongs to the self-hosted identity.
    #[must_use]
    pub fn owns_launch(&self, capability: &str) -> bool {
        (self.owns_launch_cb)(capability)
    }

    /// Whether the redirected loopback client port `port` belongs to the self-hosted identity.
    pub fn owns_peer(&self, port: u16) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        (self.owns_peer_cb)(port)
    }
}

enum MintedAttribution {
    None,
    Every,
    Identity(String),
}

fn minted_attribution(record: Option<RcSelfHostCredentialRecord>) -> MintedAttribution {
    match record {
        None => MintedAttribution::None,
        Some(r) => match r.identity_id {
            None => MintedAttribution::Every,
            Some(id) => MintedAttribution::Identity(id),
        },
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in base.components().chain(path.components()) {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else if !base.is_absolute() && !path.is_absolute() {
                    stack.push(comp);
                }
            }
            _ => stack.push(comp),
        }
    }
    stack.into_iter().collect()
}

fn launch_runs_minted(
    fs: &Arc<dyn DoorFs>,
    launches_dir: &Path,
    identities_dir: &Path,
    session: &FrontDoorSession,
    minted_id: &str,
) -> bool {
    if let Some(ref config_dir) = session.config_dir {
        return normalize_lexical_path(Path::new(config_dir))
            == normalize_lexical_path(&identities_dir.join(minted_id));
    }
    let config_fs = DoorConfigFs(Arc::clone(fs));
    // Records that cannot be read attribute the launch to nobody, which fails closed as no record does.
    launch_identities_of(&config_fs, &launches_dir.to_string_lossy(), session.pid)
        .map_or(true, |recorded| {
            recorded.is_empty() || recorded.iter().any(|id| id == minted_id)
        })
}

fn read_sessions(fs: &dyn DoorFs, sessions_dir: &Path) -> Vec<FrontDoorSession> {
    let Ok(names) = fs.readdir(sessions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in names {
        if !is_session_record_name(&name) {
            continue;
        }
        if let Ok(Some(record)) = read_front_door_session_record(fs, sessions_dir, &name, false) {
            out.push(record);
        }
    }
    out
}

/// Builds fail-closed launch capability and loopback peer attribution predicates.
#[must_use]
pub fn create_rc_self_host_launch_check(deps: RcSelfHostLaunchCheckDeps) -> RcSelfHostLaunchCheck {
    let deps = Arc::new(deps);
    let deps_launch = Arc::clone(&deps);
    let owns_launch_cb: Arc<dyn Fn(&str) -> bool + Send + Sync> =
        Arc::new(move |capability: &str| {
            let minted_id = match minted_attribution((deps_launch.minted_record)()) {
                MintedAttribution::None => return false,
                MintedAttribution::Every => return true,
                MintedAttribution::Identity(id) => id,
            };
            let sessions = read_sessions(deps_launch.fs.as_ref(), &deps_launch.sessions_dir);
            let found = sessions
                .into_iter()
                .find(|rec| is_live_capability(capability, &[rec.token.as_str()]));
            match found {
                None => true,
                Some(session) => launch_runs_minted(
                    &deps_launch.fs,
                    &deps_launch.launches_dir,
                    &deps_launch.identities_dir,
                    &session,
                    &minted_id,
                ),
            }
        });

    let deps_peer = Arc::clone(&deps);
    let owns_peer_cb: OwnsPeerFn = Arc::new(move |port: u16| {
        let deps = Arc::clone(&deps_peer);
        Box::pin(async move {
            let minted_id = match minted_attribution((deps.minted_record)()) {
                MintedAttribution::None => return false,
                MintedAttribution::Every => return true,
                MintedAttribution::Identity(id) => id,
            };
            let peer = (deps.peer_process_of)(port).await;
            let parents = match peer {
                Some(_) => (deps.parent_table)().await,
                None => None,
            };
            let (Some(mut pid), Some(parents)) = (peer, parents) else {
                return true;
            };
            let sessions = read_sessions(deps.fs.as_ref(), &deps.sessions_dir);
            let by_pid: HashMap<u32, FrontDoorSession> =
                sessions.into_iter().map(|s| (s.pid, s)).collect();
            let mut seen = HashSet::new();
            while pid > 0 && seen.insert(pid) {
                if pid == deps.door_pid {
                    return false;
                }
                if let Some(launch) = by_pid.get(&pid) {
                    return launch_runs_minted(
                        &deps.fs,
                        &deps.launches_dir,
                        &deps.identities_dir,
                        launch,
                        &minted_id,
                    );
                }
                match parents.get(&pid).copied() {
                    Some(ppid) => pid = ppid,
                    None => break,
                }
            }
            false
        })
    });

    RcSelfHostLaunchCheck {
        owns_launch_cb,
        owns_peer_cb,
    }
}

// ---------------------------------------------------------------------------
// Local Surface
// ---------------------------------------------------------------------------

/// Result of [`RcSelfHostLocal::serve`], returning an unconsumed [`Request`] on pass-through so
/// `/v1/code/sessions*` and provider-routed `/v1/*` requests keep their streaming body intact.
pub enum LocalServeOutcome {
    Handled(Response<BoxBody>),
    PassThrough(Request<BoxBody>),
}

/// Self-hosted answers for non-`/v1/` Anthropic activation endpoints and `platform.claude.com`
/// OAuth token refresh, consulted before pipeline routing or blind piping.
#[derive(Clone)]
pub struct RcSelfHostLocal {
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    credential_record: CredentialRecordFn,
    owns_launch_cb: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    owns_peer_cb: OwnsPeerFn,
    log: Option<SelfHostLogFn>,
}

impl RcSelfHostLocal {
    /// Whether the CONNECT launch carrying `capability` belongs to the self-hosted identity.
    #[must_use]
    pub fn owns_launch(&self, capability: &str) -> bool {
        (self.owns_launch_cb)(capability)
    }

    /// Whether the redirected TCP loopback connection from client `port` belongs to the
    /// self-hosted identity.
    pub fn owns_peer(&self, port: u16) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        (self.owns_peer_cb)(port)
    }

    /// Key identifying the currently attributed self-hosted mint generation (`"none"`, `"every"`,
    /// or `"identity:<id>"`).
    #[must_use]
    pub fn mint_generation(&self) -> String {
        match (self.credential_record)() {
            None => "none".to_owned(),
            Some(r) => match r.identity_id {
                None => "every".to_owned(),
                Some(id) => format!("identity:{id}"),
            },
        }
    }

    /// Serves a request from a self-hosted session on `host` (`platform.claude.com` or
    /// `api.anthropic.com`), answering activation/telemetry/OAuth calls locally or returning
    /// [`LocalServeOutcome::PassThrough`] when pipeline routing should handle `/v1/*`.
    pub async fn serve(&self, host: &str, req: Request<BoxBody>) -> LocalServeOutcome {
        let method = req.method().as_str().to_ascii_uppercase();
        let raw_target = req
            .uri()
            .path_and_query()
            .map_or_else(|| "/".to_owned(), ToString::to_string);
        let pathname = canonical_pathname(&raw_target);
        let minted = (self.credential_record)();
        if let Some(ref rec) = minted
            && rec.identity_id.is_none()
        {
            self.emit_log(&format!(
                "rc selfhost: refused {method} {pathname}: the minted credential names no identity; mint it again"
            ));
            return LocalServeOutcome::Handled(json_http_response(
                503,
                &json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "the front door's self-hosted Remote Control credential was minted before the door recorded its identity, so no launch can be told apart from it; run agent-shim frontdoor rc selfhost mint <identity> again",
                    },
                }),
            ));
        }

        if host.eq_ignore_ascii_case(RC_SELF_HOST_OAUTH_HOST) {
            if method == "POST" && pathname == "/v1/oauth/token" {
                let parsed =
                    match read_capped_json_object(req.into_body(), CONTROL_BODY_CAP_BYTES).await {
                        Ok(obj) => obj,
                        Err(BodyReadError::TooLarge) => {
                            return LocalServeOutcome::Handled(body_too_large_response());
                        }
                        Err(BodyReadError::Stream) => None,
                    };
                let Some(record) = (self.credential_record)() else {
                    return LocalServeOutcome::Handled(json_http_response(
                        503,
                        &json!({
                            "error": "the front door's self-hosted Remote Control surface is on but no credential has been minted for it",
                        }),
                    ));
                };
                if let Some(gt) = parsed.as_ref().and_then(|b| b.get("grant_type"))
                    && gt.as_str() != Some("refresh_token")
                {
                    return LocalServeOutcome::Handled(json_http_response(
                        400,
                        &json!({ "error": "unsupported_grant_type" }),
                    ));
                }
                return LocalServeOutcome::Handled(json_http_response(
                    200,
                    &json!({
                        "access_token": record.access_token,
                        "refresh_token": record.refresh_token,
                        "expires_in": RC_SELF_HOST_OAUTH_TOKEN_TTL_SECONDS,
                        "scope": RC_SELF_HOST_SCOPE_LIST.join(" "),
                    }),
                ));
            }
            if method == "GET" && pathname == "/v1/oauth/hello" {
                return LocalServeOutcome::Handled(json_http_response(200, &json!({})));
            }
            return LocalServeOutcome::Handled(self.answer_offline_http(&method, &pathname));
        }

        if method == "POST" && pathname.starts_with("/api/eval/") {
            match drain_capped_body(req.into_body(), CONTROL_BODY_CAP_BYTES).await {
                Err(BodyReadError::TooLarge) => {
                    return LocalServeOutcome::Handled(body_too_large_response());
                }
                Ok(()) | Err(BodyReadError::Stream) => {}
            }
            return LocalServeOutcome::Handled(json_http_response(
                200,
                &json!({
                    "features": growth_book_features(),
                    "dateUpdated": (self.now_ms)() / MS_PER_SECOND,
                }),
            ));
        }
        if method == "GET" && pathname == "/api/oauth/profile" {
            let Some(record) = (self.credential_record)() else {
                return LocalServeOutcome::Handled(json_http_response(
                    503,
                    &json!({
                        "error": "the front door's self-hosted Remote Control surface is on but no credential has been minted for it",
                    }),
                ));
            };
            return LocalServeOutcome::Handled(json_http_response(
                200,
                &json!({
                    "account": {
                        "uuid": record.account_uuid,
                        "email": RC_SELF_HOST_EMAIL,
                        "display_name": "agent-shim self-hosted",
                        "created_at": format_utc_iso_ms(0),
                    },
                    "organization": {
                        "uuid": record.organization_uuid,
                        "organization_type": "claude_max",
                    },
                }),
            ));
        }
        if method == "GET" && pathname == "/api/claude_code/policy_limits" {
            return LocalServeOutcome::Handled(json_http_response(200, &json!({})));
        }
        if method == "POST" && pathname == "/api/oauth/validate" {
            match drain_capped_body(req.into_body(), CONTROL_BODY_CAP_BYTES).await {
                Err(BodyReadError::TooLarge) => {
                    return LocalServeOutcome::Handled(body_too_large_response());
                }
                Ok(()) | Err(BodyReadError::Stream) => {}
            }
            let Some(record) = (self.credential_record)() else {
                return LocalServeOutcome::Handled(json_http_response(
                    503,
                    &json!({
                        "error": "the front door's self-hosted Remote Control surface is on but no credential has been minted for it",
                    }),
                ));
            };
            return LocalServeOutcome::Handled(json_http_response(
                200,
                &json!({
                    "scopes": RC_SELF_HOST_SCOPE_LIST,
                    "expiresAt": null,
                    "subscriptionType": "max",
                    "account_uuid": record.account_uuid,
                    "organization_uuid": record.organization_uuid,
                }),
            ));
        }
        if method == "POST"
            && matches!(
                pathname.as_str(),
                "/api/event_logging/v2/batch"
                    | "/api/claude_code/metrics"
                    | "/api/claude_cli_feedback"
            )
        {
            match drain_capped_body(req.into_body(), CONTROL_BODY_CAP_BYTES).await {
                Err(BodyReadError::TooLarge) => {
                    return LocalServeOutcome::Handled(body_too_large_response());
                }
                Ok(()) | Err(BodyReadError::Stream) => {}
            }
            return LocalServeOutcome::Handled(json_http_response(200, &json!({})));
        }
        if method == "GET" && pathname == "/api/hello" {
            return LocalServeOutcome::Handled(json_http_response(200, &json!({})));
        }
        if pathname.starts_with("/v1/")
            && (is_rc_session_family_path(&pathname)
                || internal_header_value(req.headers(), PROVIDER_HEADER).is_some())
        {
            return LocalServeOutcome::PassThrough(req);
        }
        LocalServeOutcome::Handled(self.answer_offline_http(&method, &pathname))
    }

    fn answer_offline_http(&self, method: &str, pathname: &str) -> Response<BoxBody> {
        let offline = rc_self_host_offline_answer(pathname);
        self.emit_log(&format!(
            "rc selfhost: answered {method} {pathname} locally with {}; a self-hosted session's calls never leave the door",
            offline.status
        ));
        json_http_response(offline.status, &offline.body)
    }

    fn emit_log(&self, line: &str) {
        if let Some(ref cb) = self.log {
            cb(line);
        }
    }
}

fn growth_book_features() -> Value {
    json!({
        "tengu_ccr_bridge": { "defaultValue": true },
        "tengu_bridge_repl_v2": { "defaultValue": true },
        "tengu_bridge_repl_v2_cse_shim_enabled": { "defaultValue": true },
        "tengu_bridge_min_version": { "defaultValue": { "minVersion": "0.0.0" } },
    })
}

fn json_http_response(status: u16, body: &Value) -> Response<BoxBody> {
    let text = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_owned());
    let len = text.len().to_string();
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(CONTENT_TYPE, "application/json")
        .header(CONTENT_LENGTH, len)
        .body(full_body(Bytes::from(text)))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

fn body_too_large_response() -> Response<BoxBody> {
    json_http_response(
        413,
        &json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "request body exceeds the front door's self-hosted cap",
            },
        }),
    )
}

// ---------------------------------------------------------------------------
// CCR v2 Self-Hosted Surface
// ---------------------------------------------------------------------------

/// Classification of an unauthenticated Authorization presentation without disclosing credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentationRefusal {
    Absent,
    NotABearer,
    DoubledSchemeWord,
    Unrecognised,
}

impl PresentationRefusal {
    fn message(self) -> &'static str {
        match self {
            Self::Absent => {
                "the self-hosted Remote Control surface authenticates by the Authorization header, and this call carried none"
            }
            Self::NotABearer => {
                "the self-hosted Remote Control surface reads a Bearer authorization, and this call's Authorization header did not carry the Bearer scheme word"
            }
            Self::DoubledSchemeWord => {
                "the self-hosted Remote Control surface reads one Bearer scheme word, and this call's Authorization header carried it twice: a persisted session record holds the whole header value with the scheme word included, so prefixing Bearer onto it presents a different credential"
            }
            Self::Unrecognised => {
                "the self-hosted Remote Control surface did not recognise the presented credential"
            }
        }
    }
}

/// Result row emitted by a custom [`RcWebSearchBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcWebSearchResult {
    pub title: Option<String>,
    pub url: String,
    pub snippet: Option<String>,
}

/// Request parameters forwarded to [`RcWebSearchBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcWebSearchRequest {
    pub query: String,
    pub allowed_domains: Option<Vec<String>>,
    pub blocked_domains: Option<Vec<String>>,
    pub search_profile: Option<String>,
}

/// Answer returned by [`RcWebSearchBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcWebSearchAnswer {
    Results(Vec<RcWebSearchResult>),
    Refused {
        error_type: String,
        error_message: String,
    },
}

/// Pluggable search backend for `POST /{cse}/worker/web-search`.
pub type RcWebSearchBackend = Arc<
    dyn Fn(RcWebSearchRequest) -> Pin<Box<dyn Future<Output = RcWebSearchAnswer> + Send>>
        + Send
        + Sync,
>;

/// Lifecycle/event observer used by [`crate::rc_mirror::RcMirrorHub`].
pub trait RcSelfHostObserver: Send + Sync {
    fn session_started(&self, session_id: &str, identity_id: &str, title: Option<&str>);
    fn worker_event(&self, session_id: &str, payload: &Map<String, Value>);
    fn session_ended(&self, session_id: &str);
}

/// All dependencies constructing an [`RcSelfHostSurface`].
pub struct RcSelfHostDeps {
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub new_uuid: Arc<dyn Fn() -> String + Send + Sync>,
    pub random_token: Arc<dyn Fn() -> String + Send + Sync>,
    pub credential_record: CredentialRecordFn,
    pub web_fetch: RcWebFetcher,
    pub web_search: Option<RcWebSearchBackend>,
    pub owns_launch: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub owns_peer: OwnsPeerFn,
    pub launch_version_of: SelfHostLaunchVersionFn,
    pub log: Option<SelfHostLogFn>,
    pub observer: Option<Arc<dyn RcSelfHostObserver>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RcEventWriter {
    session: Option<String>,
    worker_half: bool,
}

#[derive(Clone, Debug)]
struct StoredEvent {
    sequence_num: u64,
    event_id: String,
    source: String,
    payload: Map<String, Value>,
    created_at: String,
    writer: RcEventWriter,
    stored_at: u64,
}

#[derive(Clone, Debug)]
struct StoredInternalEvent {
    event_id: String,
    event_type: String,
    payload: Map<String, Value>,
    is_compaction: bool,
    agent_id: Option<String>,
    created_at: String,
}

impl StoredInternalEvent {
    fn to_row(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("event_id".to_owned(), Value::String(self.event_id.clone()));
        m.insert(
            "event_type".to_owned(),
            Value::String(self.event_type.clone()),
        );
        m.insert("payload".to_owned(), Value::Object(self.payload.clone()));
        m.insert("is_compaction".to_owned(), Value::Bool(self.is_compaction));
        m.insert(
            "created_at".to_owned(),
            Value::String(self.created_at.clone()),
        );
        if let Some(ref agent_id) = self.agent_id {
            m.insert(
                "session_agent_id".to_owned(),
                Value::String(agent_id.clone()),
            );
        }
        m
    }
}

#[derive(Clone)]
struct StreamSink {
    id: u64,
    owner: String,
    tx: mpsc::UnboundedSender<Option<String>>,
}

struct SelfHostConversation {
    id: String,
    created_at: u64,
    sequence_num: u64,
    events: Vec<StoredEvent>,
    seen_payload_uuids: HashSet<String>,
    worker_streams: Vec<StreamSink>,
    client_streams: Vec<StreamSink>,
    clients: BTreeMap<String, u64>,
    session_ids: BTreeSet<String>,
    last_traffic_at: u64,
}

impl SelfHostConversation {
    fn new(id: String, now: u64) -> Self {
        Self {
            id,
            created_at: now,
            sequence_num: 0,
            events: Vec::new(),
            seen_payload_uuids: HashSet::new(),
            worker_streams: Vec::new(),
            client_streams: Vec::new(),
            clients: BTreeMap::new(),
            session_ids: BTreeSet::new(),
            last_traffic_at: now,
        }
    }

    fn row(&self) -> Value {
        let sessions: Vec<Value> = self
            .session_ids
            .iter()
            .cloned()
            .map(Value::String)
            .collect();
        json!({
            "id": self.id,
            "created_at": format_utc_iso_ms(self.created_at),
            "updated_at": format_utc_iso_ms(self.last_traffic_at),
            "sessions": sessions,
        })
    }
}

struct SelfHostSession {
    id: String,
    created_at: u64,
    title: Option<String>,
    conversation_id: String,
    worker_jwts: HashSet<String>,
    internal_events: Vec<StoredInternalEvent>,
    clients: BTreeMap<String, u64>,
    worker_status: Option<String>,
    external_metadata: Option<Map<String, Value>>,
    last_traffic_at: u64,
    launch_version: Option<String>,
}

impl SelfHostSession {
    fn row(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        if let Some(ref t) = self.title {
            obj.insert("title".to_owned(), Value::String(t.clone()));
        } else {
            obj.insert("title".to_owned(), Value::Null);
        }
        obj.insert(
            "created_at".to_owned(),
            Value::String(format_utc_iso_ms(self.created_at)),
        );
        obj.insert("status".to_owned(), Value::String("active".to_owned()));
        obj.insert(
            "conversation_id".to_owned(),
            Value::String(self.conversation_id.clone()),
        );
        Value::Object(obj)
    }

    fn compat_row(&self, now: u64) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        if let Some(ref t) = self.title {
            obj.insert("title".to_owned(), Value::String(t.clone()));
        } else {
            obj.insert("title".to_owned(), Value::Null);
        }
        obj.insert(
            "created_at".to_owned(),
            Value::String(format_utc_iso_ms(self.created_at)),
        );
        obj.insert(
            "updated_at".to_owned(),
            Value::String(format_utc_iso_ms(now)),
        );
        obj.insert(
            "session_status".to_owned(),
            Value::String("active".to_owned()),
        );
        Value::Object(obj)
    }
}

struct SurfaceState {
    sessions: HashMap<String, SelfHostSession>,
    conversations: HashMap<String, SelfHostConversation>,
    next_sink_id: u64,
    closed: bool,
}

impl SurfaceState {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            conversations: HashMap::new(),
            next_sink_id: 1,
            closed: false,
        }
    }
}

/// Complete served self-hosted CCR v2 instance.
pub struct RcSelfHostSurface {
    state: Arc<Mutex<SurfaceState>>,
    deps: Arc<RcSelfHostDeps>,
    close_tx: watch::Sender<bool>,
    /// Pipeline route serving `/v1/code/sessions*`, `/v1/sessions*`, and `/v1/code/conversations*`.
    pub route: Arc<dyn FrontDoorRoute>,
    /// Local non-`/v1/` and `platform.claude.com` surface checked prior to routing or piping.
    pub local: Arc<RcSelfHostLocal>,
}

impl RcSelfHostSurface {
    /// Returns the Claude Code binary version recorded on the launch that created `session_id`.
    #[must_use]
    pub fn launch_version_of(&self, session_id: &str) -> Option<String> {
        let Ok(guard) = self.state.lock() else {
            return None;
        };
        guard
            .sessions
            .get(session_id)
            .and_then(|s| s.launch_version.clone())
    }

    /// Files one client-half event into `session_id`'s conversation, returning `false` when unknown.
    #[must_use]
    pub fn inject_client_event(&self, session_id: &str, payload: Map<String, Value>) -> bool {
        let mut notify_worker: Option<(String, Map<String, Value>)> = None;
        {
            let Ok(mut guard) = self.state.lock() else {
                return false;
            };
            let Some(conv_id) = guard
                .sessions
                .get(session_id)
                .map(|s| s.conversation_id.clone())
            else {
                return false;
            };
            publish_locked(
                &mut guard,
                self.deps.as_ref(),
                &conv_id,
                RcEventWriter {
                    session: Some(session_id.to_owned()),
                    worker_half: false,
                },
                RC_SOURCE_CLIENT,
                payload,
                &mut notify_worker,
            );
        }
        if let Some((sid, ev_payload)) = notify_worker
            && let Some(ref obs) = self.deps.observer
        {
            obs.worker_event(&sid, &ev_payload);
        }
        true
    }

    /// Stops background sweep/keepalive tasks, retires every open SSE stream, and notifies observers.
    pub fn close(&self) {
        let _ = self.close_tx.send(true);
        let ended_ids: Vec<String>;
        {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            guard.closed = true;
            for conv in guard.conversations.values_mut() {
                for sink in conv.worker_streams.drain(..) {
                    let _ = sink.tx.send(None);
                }
                for sink in conv.client_streams.drain(..) {
                    let _ = sink.tx.send(None);
                }
            }
            ended_ids = guard.sessions.keys().cloned().collect();
            guard.sessions.clear();
            guard.conversations.clear();
        }
        if let Some(ref obs) = self.deps.observer {
            for id in ended_ids {
                obs.session_ended(&id);
            }
        }
    }
}

/// Constructs an in-memory self-hosted CCR v2 surface with sweep/keepalive tasks (when run inside a
/// Tokio runtime) and explicit shutdown via [`RcSelfHostSurface::close`].
#[must_use]
pub fn create_rc_self_host_surface(deps: RcSelfHostDeps) -> Arc<RcSelfHostSurface> {
    let deps = Arc::new(deps);
    let state = Arc::new(Mutex::new(SurfaceState::new()));
    let (close_tx, mut close_rx) = watch::channel(false);

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let state_sweep = Arc::clone(&state);
        let deps_sweep = Arc::clone(&deps);
        let mut rx_sweep = close_tx.subscribe();
        handle.spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_millis(RC_SELF_HOST_RETENTION_MS));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let ended = sweep_surface(&state_sweep, &deps_sweep);
                        if let Some(ref obs) = deps_sweep.observer {
                            for id in ended {
                                obs.session_ended(&id);
                            }
                        }
                    }
                    _ = rx_sweep.changed() => break,
                }
            }
        });

        let state_ka = Arc::clone(&state);
        handle.spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_millis(RC_SELF_HOST_KEEPALIVE_MS));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        send_keepalives(&state_ka);
                    }
                    _ = close_rx.changed() => break,
                }
            }
        });
    }

    let local = Arc::new(RcSelfHostLocal {
        now_ms: Arc::clone(&deps.now_ms),
        credential_record: Arc::clone(&deps.credential_record),
        owns_launch_cb: Arc::clone(&deps.owns_launch),
        owns_peer_cb: Arc::clone(&deps.owns_peer),
        log: deps.log.clone(),
    });

    let route: Arc<dyn FrontDoorRoute> = Arc::new(RcSelfHostRoute {
        state: Arc::clone(&state),
        deps: Arc::clone(&deps),
    });

    Arc::new(RcSelfHostSurface {
        state,
        deps,
        close_tx,
        route,
        local,
    })
}

fn send_keepalives(state: &Arc<Mutex<SurfaceState>>) {
    let Ok(guard) = state.lock() else {
        return;
    };
    for conv in guard.conversations.values() {
        for sink in conv.worker_streams.iter().chain(conv.client_streams.iter()) {
            let _ = sink.tx.send(Some(": keep-alive\n\n".to_owned()));
        }
    }
}

fn retire_session_locked(guard: &mut SurfaceState, session_id: &str, ended_ids: &mut Vec<String>) {
    let Some(session) = guard.sessions.remove(session_id) else {
        return;
    };
    if let Some(conv) = guard.conversations.get_mut(&session.conversation_id) {
        let mut kept_w = Vec::with_capacity(conv.worker_streams.len());
        for sink in conv.worker_streams.drain(..) {
            if sink.owner == session_id {
                let _ = sink.tx.send(None);
            } else {
                kept_w.push(sink);
            }
        }
        conv.worker_streams = kept_w;

        let mut kept_c = Vec::with_capacity(conv.client_streams.len());
        for sink in conv.client_streams.drain(..) {
            if sink.owner == session_id {
                let _ = sink.tx.send(None);
            } else {
                kept_c.push(sink);
            }
        }
        conv.client_streams = kept_c;
        conv.session_ids.remove(session_id);
    }
    ended_ids.push(session_id.to_owned());
}

fn sweep_locked(guard: &mut SurfaceState, now: u64, ended_ids: &mut Vec<String>) {
    let idle_sessions: Vec<String> = guard
        .sessions
        .iter()
        .filter_map(|(sid, session)| {
            let holds_stream = guard
                .conversations
                .get(&session.conversation_id)
                .is_some_and(|conv| {
                    conv.worker_streams
                        .iter()
                        .chain(conv.client_streams.iter())
                        .any(|sink| sink.owner == *sid)
                });
            (!holds_stream
                && now.saturating_sub(session.last_traffic_at) > RC_SELF_HOST_RETENTION_MS)
                .then(|| sid.clone())
        })
        .collect();

    for session in guard.sessions.values_mut() {
        session
            .clients
            .retain(|_, seen| now.saturating_sub(*seen) <= RC_SELF_HOST_RETENTION_MS);
    }
    for sid in idle_sessions {
        retire_session_locked(guard, &sid, ended_ids);
    }

    let mut drop_convs = Vec::new();
    for (cid, conv) in &mut guard.conversations {
        while let Some(first) = conv.events.first() {
            if now.saturating_sub(first.stored_at) > RC_SELF_HOST_RETENTION_MS {
                let dropped = conv.events.remove(0);
                if let Some(uuid) = non_empty_str_map(&dropped.payload, "uuid") {
                    conv.seen_payload_uuids.remove(&uuid);
                }
            } else {
                break;
            }
        }
        conv.clients
            .retain(|_, seen| now.saturating_sub(*seen) <= RC_SELF_HOST_RETENTION_MS);
        if conv.session_ids.is_empty()
            && conv.worker_streams.is_empty()
            && conv.client_streams.is_empty()
            && now.saturating_sub(conv.last_traffic_at) > RC_SELF_HOST_RETENTION_MS
        {
            drop_convs.push(cid.clone());
        }
    }
    for cid in drop_convs {
        guard.conversations.remove(&cid);
    }
}

fn sweep_surface(state: &Arc<Mutex<SurfaceState>>, deps: &Arc<RcSelfHostDeps>) -> Vec<String> {
    let now = (deps.now_ms)();
    let mut ended = Vec::new();
    if let Ok(mut guard) = state.lock() {
        sweep_locked(&mut guard, now, &mut ended);
    }
    ended
}

fn publish_locked(
    guard: &mut SurfaceState,
    deps: &RcSelfHostDeps,
    conversation_id: &str,
    writer: RcEventWriter,
    source: &str,
    payload: Map<String, Value>,
    notify_worker: &mut Option<(String, Map<String, Value>)>,
) -> Option<(u64, String, bool)> {
    let now = (deps.now_ms)();
    let conv = guard.conversations.get_mut(conversation_id)?;
    let uuid = non_empty_str_map(&payload, "uuid");
    let duplicate = uuid
        .as_ref()
        .is_some_and(|u| conv.seen_payload_uuids.contains(u));
    conv.sequence_num += 1;
    let seq = conv.sequence_num;
    let event_id = uuid.clone().unwrap_or_else(|| (deps.new_uuid)());
    let notify_payload = writer.worker_half.then(|| payload.clone());
    let stored_payload = if source == RC_SOURCE_WORKER {
        payload
    } else {
        let mut enriched = payload;
        enriched.insert(
            "server_received_wall_ms".to_owned(),
            Value::Number(now.into()),
        );
        enriched
    };
    let stored = StoredEvent {
        sequence_num: seq,
        event_id: event_id.clone(),
        source: source.to_owned(),
        payload: stored_payload,
        created_at: format_utc_iso_ms(now),
        writer: writer.clone(),
        stored_at: now,
    };
    let frame = frame_of_event(&stored);
    for sink in &conv.worker_streams {
        if reaches_worker_stream(&stored.writer, &sink.owner) {
            let _ = sink.tx.send(Some(frame.clone()));
        }
    }
    for sink in &conv.client_streams {
        let _ = sink.tx.send(Some(frame.clone()));
    }
    if let Some(p) = notify_payload
        && let Some(ref sid) = writer.session
    {
        *notify_worker = Some((sid.clone(), p));
    }
    if let Some(u) = uuid {
        conv.seen_payload_uuids.insert(u);
    }
    conv.last_traffic_at = now;
    conv.events.push(stored);
    Some((seq, event_id, duplicate))
}

fn reaches_worker_stream(writer: &RcEventWriter, owner: &str) -> bool {
    !(writer.worker_half && writer.session.as_deref() == Some(owner))
}

fn frame_of_event(event: &StoredEvent) -> String {
    let event_type =
        non_empty_str_map(&event.payload, "type").unwrap_or_else(|| "event".to_owned());
    let envelope = json!({
        "event_id": event.event_id,
        "event_type": event_type,
        "sequence_num": event.sequence_num,
        "source": event.source,
        "payload": Value::Object(event.payload.clone()),
        "created_at": event.created_at,
    });
    let json_text = serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".to_owned());
    format!(
        "event: {RC_STREAM_EVENT_NAME}\nid: {}\ndata: {json_text}\n\n",
        event.sequence_num
    )
}

fn mint_worker_jwt(random_token: &dyn Fn() -> String, issued_at_ms: u64) -> String {
    let header_json = r#"{"alg":"HS256","typ":"JWT"}"#;
    let iat = issued_at_ms / MS_PER_SECOND;
    let exp = (issued_at_ms.saturating_add(RC_SELF_HOST_WORKER_JWT_TTL_SECONDS * MS_PER_SECOND))
        / MS_PER_SECOND;
    let payload_json = serde_json::to_string(&json!({ "exp": exp, "iat": iat }))
        .unwrap_or_else(|_| r#"{"exp":0,"iat":0}"#.to_owned());
    let h = base64url(header_json.as_bytes());
    let p = base64url(payload_json.as_bytes());
    let sig = base64url(random_token().as_bytes());
    format!("{h}.{p}.{sig}")
}

fn with_client_platform(payload: &Map<String, Value>, headers: &HeaderMap) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in payload {
        if k != "client_platform" {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(platform) = single_header(headers, CLIENT_PLATFORM_HEADER).filter(|s| !s.is_empty())
    {
        out.insert("client_platform".to_owned(), Value::String(platform));
    }
    out
}

#[derive(Clone, Copy)]
enum StreamWhich {
    Worker,
    Client,
}

enum BodyReadError {
    TooLarge,
    Stream,
}

async fn drain_capped_body(mut body: BoxBody, cap: usize) -> Result<(), BodyReadError> {
    let mut total = 0usize;
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|_| BodyReadError::Stream)?;
        if let Some(data) = frame.data_ref() {
            total = total.saturating_add(data.len());
            if total > cap {
                return Err(BodyReadError::TooLarge);
            }
        }
    }
    Ok(())
}

async fn read_capped_text(mut body: BoxBody, cap: usize) -> Result<String, BodyReadError> {
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|_| BodyReadError::Stream)?;
        if let Some(data) = frame.data_ref() {
            if buf.len().saturating_add(data.len()) > cap {
                return Err(BodyReadError::TooLarge);
            }
            buf.extend_from_slice(data);
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn read_capped_json_object(
    body: BoxBody,
    cap: usize,
) -> Result<Option<Map<String, Value>>, BodyReadError> {
    let text = read_capped_text(body, cap).await?;
    Ok(serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.as_object().cloned()))
}

struct RcSelfHostRoute {
    state: Arc<Mutex<SurfaceState>>,
    deps: Arc<RcSelfHostDeps>,
}

impl RcSelfHostRoute {
    fn log(&self, msg: &str) {
        if let Some(ref cb) = self.deps.log {
            cb(msg);
        }
    }

    fn credential_refusal(&self, headers: &HeaderMap) -> Option<PresentationRefusal> {
        let expected = (self.deps.credential_record)().map(|r| r.access_token);
        let presented = bearer_of(headers);
        if let (Some(exp), Some(pres)) = (expected.as_deref(), presented.as_deref())
            && is_live_capability(pres, &[exp])
        {
            return None;
        }
        Some(presentation_refusal(headers))
    }

    fn worker_refusal_for_session(
        &self,
        headers: &HeaderMap,
        worker_jwts: &HashSet<String>,
    ) -> Option<PresentationRefusal> {
        if let Some(pres) = bearer_of(headers) {
            let live: Vec<&str> = worker_jwts.iter().map(String::as_str).collect();
            if is_live_capability(&pres, &live) {
                return None;
            }
        }
        Some(presentation_refusal(headers))
    }

    async fn answer_json(
        &self,
        response: &Arc<dyn RoutedResponse>,
        status: u16,
        body: &Value,
        extra_headers: &[(&str, &str)],
    ) {
        let text = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_owned());
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), "application/json".to_owned());
        headers.insert("content-length".to_owned(), text.len().to_string());
        for &(k, v) in extra_headers {
            headers.insert(k.to_owned(), v.to_owned());
        }
        response.start(status, headers);
        response.write(Bytes::from(text)).await;
        response.end().await;
    }

    async fn answer_unauthorized(
        &self,
        response: &Arc<dyn RoutedResponse>,
        refusal: PresentationRefusal,
    ) {
        self.answer_json(
            response,
            401,
            &json!({
                "type": "error",
                "error": {
                    "type": "authentication_error",
                    "message": refusal.message(),
                },
            }),
            &[],
        )
        .await;
    }

    async fn answer_no_credential(&self, response: &Arc<dyn RoutedResponse>) {
        self.answer_json(
            response,
            503,
            &json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": "the front door's self-hosted Remote Control surface is on but no credential has been minted for it; run agent-shim frontdoor rc selfhost mint first",
                },
            }),
            &[],
        )
        .await;
    }

    async fn answer_epoch_stale(&self, response: &Arc<dyn RoutedResponse>) {
        self.answer_json(
            response,
            409,
            &json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": "worker_epoch does not match the session's live epoch",
                },
            }),
            &[(CONFLICT_REASON_HEADER, CONFLICT_REASON_EPOCH_STALE)],
        )
        .await;
    }

    async fn hold_stream(
        &self,
        conversation_id: &str,
        owner: &str,
        which: StreamWhich,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) {
        let params = parse_query_params(&request.url);
        let cursor = query_get_first(&params, "from_sequence_num")
            .and_then(|v| parse_digits_u64(&v))
            .or_else(|| {
                single_header(&request.headers, "last-event-id").and_then(|v| parse_digits_u64(&v))
            });

        type StreamInitResult =
            Result<(u64, mpsc::UnboundedReceiver<Option<String>>), (u16, Value)>;
        let stream_init: StreamInitResult = match self.state.lock() {
            Err(_) => Err((500, json!({ "type": "error" }))),
            Ok(mut guard) => {
                let sink_id = guard.next_sink_id;
                guard.next_sink_id += 1;
                let now = (self.deps.now_ms)();
                match guard.conversations.get_mut(conversation_id) {
                    None => Err((
                        404,
                        json!({
                            "type": "error",
                            "error": { "type": "api_error", "message": "conversation not found" },
                        }),
                    )),
                    Some(conv) => {
                        conv.last_traffic_at = now;
                        let (tx, rx) = mpsc::unbounded_channel();
                        if let Some(c) = cursor {
                            for ev in &conv.events {
                                let matches_half = match which {
                                    StreamWhich::Worker => reaches_worker_stream(&ev.writer, owner),
                                    StreamWhich::Client => true,
                                };
                                if matches_half && ev.sequence_num > c {
                                    let _ = tx.send(Some(frame_of_event(ev)));
                                }
                            }
                        }
                        let sink = StreamSink {
                            id: sink_id,
                            owner: owner.to_owned(),
                            tx,
                        };
                        match which {
                            StreamWhich::Worker => conv.worker_streams.push(sink),
                            StreamWhich::Client => conv.client_streams.push(sink),
                        }
                        Ok((sink_id, rx))
                    }
                }
            }
        };
        let (sink_id, mut rx) = match stream_init {
            Ok(v) => v,
            Err((status, body)) => {
                self.answer_json(&response, status, &body, &[]).await;
                return;
            }
        };

        let mut hdrs = BTreeMap::new();
        hdrs.insert("content-type".to_owned(), "text/event-stream".to_owned());
        hdrs.insert("cache-control".to_owned(), "no-cache".to_owned());
        response.start(200, hdrs);
        response.flush();

        let mut abort = request.abort;
        loop {
            if *abort.borrow() {
                break;
            }
            tokio::select! {
                maybe = rx.recv() => {
                    match maybe {
                        Some(Some(frame)) => {
                            response.write(Bytes::from(frame)).await;
                        }
                        Some(None) | None => break,
                    }
                }
                res = abort.changed() => {
                    let _ = res;
                    break;
                }
            }
        }

        if let Ok(mut guard) = self.state.lock()
            && let Some(conv) = guard.conversations.get_mut(conversation_id)
        {
            match which {
                StreamWhich::Worker => conv.worker_streams.retain(|s| s.id != sink_id),
                StreamWhich::Client => conv.client_streams.retain(|s| s.id != sink_id),
            }
        }
        response.end().await;
    }

    async fn serve_client_channels(
        &self,
        is_session: bool,
        host_id: &str,
        conversation_id: &str,
        tail: &str,
        request: RoutedRequest,
        response: &Arc<dyn RoutedResponse>,
    ) -> bool {
        let method_upper = request.method.as_str().to_ascii_uppercase();
        let method = method_upper.as_str();
        if tail == "client/presence" && method == "POST" {
            let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await {
                Ok(obj) => obj,
                Err(BodyReadError::TooLarge) => {
                    self.answer_json(response, 413, &json!({ "type": "error" }), &[])
                        .await;
                    return true;
                }
                Err(BodyReadError::Stream) => None,
            };
            let client_id = body
                .as_ref()
                .and_then(|b| non_empty_str_map(b, "client_id"));
            let clear = body.as_ref().and_then(|b| b.get("clear"));
            let valid_clear = clear.is_none() || clear.is_some_and(Value::is_boolean);
            let Some(cid) = client_id.filter(|_| valid_clear) else {
                self.answer_json(
                    response,
                    400,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": "a presence announcement is JSON naming a non-empty client_id, with clear only as a boolean or absent",
                        },
                    }),
                    &[],
                )
                .await;
                return true;
            };
            let clear_bool = clear.and_then(Value::as_bool) == Some(true);
            let count_msg: Option<String> = {
                let Ok(mut guard) = self.state.lock() else {
                    return true;
                };
                let now = (self.deps.now_ms)();
                let map = if is_session {
                    guard.sessions.get_mut(host_id).map(|s| &mut s.clients)
                } else {
                    guard
                        .conversations
                        .get_mut(conversation_id)
                        .map(|c| &mut c.clients)
                };
                if let Some(clients) = map {
                    if clear_bool {
                        clients.remove(&cid);
                        Some(format!(
                            "rc selfhost {host_id}: client {cid} cleared its presence"
                        ))
                    } else {
                        clients.insert(cid.clone(), now);
                        let suffix = if clients.len() == 1 {
                            String::new()
                        } else {
                            format!(" ({} clients now announced)", clients.len())
                        };
                        Some(format!(
                            "rc selfhost {host_id}: client {cid} announced its presence{suffix}"
                        ))
                    }
                } else {
                    None
                }
            };
            if let Some(msg) = count_msg {
                self.log(&msg);
            }
            self.answer_json(
                response,
                200,
                &json!({ "refresh_after_seconds": RC_PRESENCE_REFRESH_SECONDS }),
                &[],
            )
            .await;
            return true;
        }

        if tail == "mark_read" && method == "POST" {
            let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await {
                Ok(obj) => obj,
                Err(BodyReadError::TooLarge) => {
                    self.answer_json(response, 413, &json!({ "type": "error" }), &[])
                        .await;
                    return true;
                }
                Err(BodyReadError::Stream) => None,
            };
            let event_id = body.as_ref().and_then(|b| non_empty_str_map(b, "event_id"));
            let client_id = body
                .as_ref()
                .and_then(|b| non_empty_str_map(b, "client_id"));
            let bad_ev = body
                .as_ref()
                .is_some_and(|b| b.contains_key("event_id") && event_id.is_none());
            let bad_client = body
                .as_ref()
                .is_some_and(|b| b.contains_key("client_id") && client_id.is_none());
            if bad_ev || bad_client {
                self.answer_json(
                    response,
                    400,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": "a read receipt is JSON naming the event_id it read or none for the whole session, and client_id only as a non-empty string or absent",
                        },
                    }),
                    &[],
                )
                .await;
                return true;
            }
            let mut receipt_payload = Map::new();
            receipt_payload.insert("type".to_owned(), Value::String("mark_read".to_owned()));
            if let Some(ref eid) = event_id {
                receipt_payload.insert("event_id".to_owned(), Value::String(eid.clone()));
            }
            if let Some(ref cid) = client_id {
                receipt_payload.insert("client_id".to_owned(), Value::String(cid.clone()));
            }
            let source = client_id.as_deref().unwrap_or(RC_SOURCE_CLIENT);
            let writer = RcEventWriter {
                session: is_session.then(|| host_id.to_owned()),
                worker_half: false,
            };
            let seq = {
                let Ok(mut guard) = self.state.lock() else {
                    return true;
                };
                let mut unused = None;
                publish_locked(
                    &mut guard,
                    self.deps.as_ref(),
                    conversation_id,
                    writer,
                    source,
                    receipt_payload,
                    &mut unused,
                )
                .map(|r| r.0)
            };
            if let Some(s) = seq {
                let who = client_id
                    .as_deref()
                    .map_or_else(|| "an unnamed client".to_owned(), |c| format!("client {c}"));
                let what = event_id.as_deref().map_or_else(
                    || "the session read".to_owned(),
                    |e| format!("event {e} read"),
                );
                self.log(&format!(
                    "rc selfhost {host_id}: {who} marked {what} as sequence {s}"
                ));
            }
            self.answer_json(response, 200, &json!({}), &[]).await;
            return true;
        }

        if tail == "teleport-events" && method == "POST" {
            let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await {
                Ok(obj) => obj,
                Err(BodyReadError::TooLarge) => {
                    self.answer_json(response, 413, &json!({ "type": "error" }), &[])
                        .await;
                    return true;
                }
                Err(BodyReadError::Stream) => None,
            };
            let Some(events) = body
                .as_ref()
                .and_then(|b| b.get("events"))
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty() && arr.len() <= RC_SELF_HOST_MAX_BATCH_EVENTS)
            else {
                self.answer_json(
                    response,
                    400,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": format!(
                                "a teleport write is a non-empty array of at most {RC_SELF_HOST_MAX_BATCH_EVENTS} events"
                            ),
                        },
                    }),
                    &[],
                )
                .await;
                return true;
            };
            let mut payloads = Vec::with_capacity(events.len());
            for ev in events {
                let Some(p) = ev.get("payload").and_then(Value::as_object) else {
                    self.answer_json(
                        response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "every event in a teleport write is an object carrying one payload object",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return true;
                };
                payloads.push(with_client_platform(p, &request.headers));
            }
            let (results, ended) = {
                let Ok(mut guard) = self.state.lock() else {
                    return true;
                };
                let mut res = Vec::with_capacity(payloads.len());
                let mut unused = None;
                let writer = RcEventWriter {
                    session: is_session.then(|| host_id.to_owned()),
                    worker_half: false,
                };
                for p in payloads {
                    if let Some((seq, _, dup)) = publish_locked(
                        &mut guard,
                        self.deps.as_ref(),
                        conversation_id,
                        writer.clone(),
                        RC_SOURCE_CLIENT,
                        p,
                        &mut unused,
                    ) {
                        res.push(json!({ "sequence_num": seq.to_string(), "duplicate": dup }));
                    }
                }
                let mut ended = Vec::new();
                sweep_locked(&mut guard, (self.deps.now_ms)(), &mut ended);
                (res, ended)
            };
            if let Some(ref obs) = self.deps.observer {
                for id in ended {
                    obs.session_ended(&id);
                }
            }
            self.log(&format!(
                "rc selfhost {host_id}: teleport write published {} marker event(s)",
                results.len()
            ));
            self.answer_json(response, 200, &json!({ "results": results }), &[])
                .await;
            return true;
        }

        if tail == "teleport-events" && method == "GET" {
            let page = match self.state.lock() {
                Ok(guard) => guard.conversations.get(conversation_id).map(|conv| {
                    page_of_rc_channel(
                        &request.url,
                        &conv.events,
                        |e| e.event_id.clone(),
                        |e| {
                            let mut row = Map::new();
                            row.insert("event_id".to_owned(), Value::String(e.event_id.clone()));
                            row.insert("payload".to_owned(), Value::Object(e.payload.clone()));
                            row
                        },
                    )
                }),
                Err(_) => return true,
            };
            let Some(page) = page else {
                self.answer_json(response, 404, &json!({ "type": "error" }), &[])
                    .await;
                return true;
            };
            match page {
                Ok(val) => self.answer_json(response, 200, &val, &[]).await,
                Err(msg) => {
                    self.answer_json(
                        response,
                        400,
                        &json!({
                            "type": "error",
                            "error": { "type": "invalid_request_error", "message": msg },
                        }),
                        &[],
                    )
                    .await;
                }
            }
            return true;
        }

        false
    }

    async fn serve_session_path(
        &self,
        session_id: &str,
        tail: &str,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) {
        let method = request.method.as_str().to_ascii_uppercase();
        let session_meta: Option<(String, HashSet<String>)> = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let now = (self.deps.now_ms)();
            guard.sessions.get_mut(session_id).map(|s| {
                s.last_traffic_at = now;
                (s.conversation_id.clone(), s.worker_jwts.clone())
            })
        };
        let Some((conversation_id, worker_jwts)) = session_meta else {
            self.answer_json(
                &response,
                404,
                &json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "no such Remote Control session on this door",
                    },
                }),
                &[],
            )
            .await;
            return;
        };

        if tail.is_empty() {
            if method == "PATCH" || method == "PUT" {
                if let Some(refusal) = self.credential_refusal(&request.headers) {
                    self.answer_unauthorized(&response, refusal).await;
                    return;
                }
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                let Some(title) = body.as_ref().and_then(|b| non_empty_str_map(b, "title")) else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "a session update is JSON naming a non-empty title",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                if let Ok(mut guard) = self.state.lock()
                    && let Some(sess) = guard.sessions.get_mut(session_id)
                {
                    sess.title = Some(title);
                    sess.last_traffic_at = (self.deps.now_ms)();
                }
                self.log(&format!(
                    "rc selfhost {session_id}: retitled at its client's request"
                ));
                self.answer_json(&response, 200, &json!({}), &[]).await;
                return;
            }
            if method != "GET" {
                self.answer_json(
                    &response,
                    405,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": "the session read is a GET, and its update a PATCH or PUT",
                        },
                    }),
                    &[],
                )
                .await;
                return;
            }
            let row = {
                let Ok(guard) = self.state.lock() else {
                    return;
                };
                guard.sessions.get(session_id).map(SelfHostSession::row)
            };
            if let Some(r) = row {
                self.answer_json(&response, 200, &json!({ "session": r }), &[])
                    .await;
            }
            return;
        }

        if tail == "bridge" && method == "POST" {
            if let Some(refusal) = self.credential_refusal(&request.headers) {
                self.answer_unauthorized(&response, refusal).await;
                return;
            }
            let jwt = mint_worker_jwt(self.deps.random_token.as_ref(), (self.deps.now_ms)());
            if let Ok(mut guard) = self.state.lock()
                && let Some(sess) = guard.sessions.get_mut(session_id)
            {
                sess.worker_jwts.insert(jwt.clone());
            }
            self.log(&format!(
                "rc selfhost {session_id}: bridge registration minted a worker credential"
            ));
            self.answer_json(
                &response,
                200,
                &json!({
                    "worker_jwt": jwt,
                    "expires_in": RC_SELF_HOST_WORKER_JWT_TTL_SECONDS,
                    "api_base_url": RC_SELF_HOST_API_BASE_URL,
                    "worker_epoch": RC_SELF_HOST_WORKER_EPOCH,
                }),
                &[],
            )
            .await;
            return;
        }

        if tail == "archive" && method == "POST" {
            if let Some(refusal) = self.credential_refusal(&request.headers) {
                self.answer_unauthorized(&response, refusal).await;
                return;
            }
            let mut ended = Vec::new();
            if let Ok(mut guard) = self.state.lock() {
                retire_session_locked(&mut guard, session_id, &mut ended);
            }
            if let Some(ref obs) = self.deps.observer {
                for id in ended {
                    obs.session_ended(&id);
                }
            }
            self.log(&format!(
                "rc selfhost {session_id}: archived at its client's request"
            ));
            self.answer_json(&response, 200, &json!({}), &[]).await;
            return;
        }

        if tail == "worker" || tail.starts_with("worker/") {
            let worker_tail = tail.strip_prefix("worker/").unwrap_or("");
            let web_proxy = matches!(worker_tail, "web-fetch" | "web-search");
            let refusal = if web_proxy {
                if self
                    .worker_refusal_for_session(&request.headers, &worker_jwts)
                    .is_none()
                {
                    None
                } else {
                    self.credential_refusal(&request.headers)
                }
            } else {
                self.worker_refusal_for_session(&request.headers, &worker_jwts)
            };
            if let Some(refusal) = refusal {
                self.answer_unauthorized(&response, refusal).await;
                return;
            }

            if worker_tail.is_empty() && method == "GET" {
                let meta = {
                    let Ok(guard) = self.state.lock() else {
                        return;
                    };
                    guard
                        .sessions
                        .get(session_id)
                        .and_then(|s| s.external_metadata.clone())
                        .map_or(Value::Null, Value::Object)
                };
                self.answer_json(
                    &response,
                    200,
                    &json!({ "worker": { "external_metadata": meta } }),
                    &[],
                )
                .await;
                return;
            }
            if worker_tail.is_empty() && method == "PUT" {
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                if let Some(epoch) = body.as_ref().and_then(|b| number_u64_of(b, "worker_epoch"))
                    && epoch != RC_SELF_HOST_WORKER_EPOCH
                {
                    self.answer_epoch_stale(&response).await;
                    return;
                }
                if let Ok(mut guard) = self.state.lock()
                    && let Some(sess) = guard.sessions.get_mut(session_id)
                {
                    if let Some(status) = body
                        .as_ref()
                        .and_then(|b| non_empty_str_map(b, "worker_status"))
                    {
                        sess.worker_status = Some(status);
                    }
                    if let Some(ext) = body
                        .as_ref()
                        .and_then(|b| b.get("external_metadata"))
                        .and_then(Value::as_object)
                    {
                        sess.external_metadata = Some(ext.clone());
                    }
                }
                self.answer_json(&response, 200, &json!({}), &[]).await;
                return;
            }
            if worker_tail == "register" && method == "POST" {
                match drain_capped_body(request.body, CONTROL_BODY_CAP_BYTES).await {
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Ok(()) | Err(BodyReadError::Stream) => {}
                }
                self.answer_json(
                    &response,
                    200,
                    &json!({ "worker_epoch": RC_SELF_HOST_WORKER_EPOCH }),
                    &[],
                )
                .await;
                return;
            }
            if (worker_tail == "heartbeat"
                || worker_tail == "events/delivery"
                || worker_tail == "diagnostics")
                && method == "POST"
            {
                match drain_capped_body(request.body, CONTROL_BODY_CAP_BYTES).await {
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Ok(()) | Err(BodyReadError::Stream) => {}
                }
                self.answer_json(&response, 200, &json!({}), &[]).await;
                return;
            }
            if worker_tail == "events" && method == "POST" {
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                if let Some(epoch) = body.as_ref().and_then(|b| number_u64_of(b, "worker_epoch"))
                    && epoch != RC_SELF_HOST_WORKER_EPOCH
                {
                    self.answer_epoch_stale(&response).await;
                    return;
                }
                let Some(events) = body
                    .as_ref()
                    .and_then(|b| b.get("events"))
                    .and_then(Value::as_array)
                    .filter(|arr| !arr.is_empty() && arr.len() <= RC_SELF_HOST_MAX_BATCH_EVENTS)
                else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": format!(
                                    "a worker event batch is a non-empty array of at most {RC_SELF_HOST_MAX_BATCH_EVENTS} events"
                                ),
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                let mut payloads = Vec::with_capacity(events.len());
                for ev in events {
                    let Some(p) = ev.get("payload").and_then(Value::as_object) else {
                        self.answer_json(
                            &response,
                            400,
                            &json!({
                                "type": "error",
                                "error": {
                                    "type": "invalid_request_error",
                                    "message": "every event in a batch is an object carrying one payload object",
                                },
                            }),
                            &[],
                        )
                        .await;
                        return;
                    };
                    payloads.push(p.clone());
                }
                let (results, notifies, ended) = {
                    let Ok(mut guard) = self.state.lock() else {
                        return;
                    };
                    let mut res = Vec::with_capacity(payloads.len());
                    let mut notifications = Vec::new();
                    for p in payloads {
                        let mut one_notify = None;
                        if let Some((seq, eid, _)) = publish_locked(
                            &mut guard,
                            self.deps.as_ref(),
                            &conversation_id,
                            RcEventWriter {
                                session: Some(session_id.to_owned()),
                                worker_half: true,
                            },
                            RC_SOURCE_WORKER,
                            p,
                            &mut one_notify,
                        ) {
                            res.push(json!({ "event_id": eid, "sequence_num": seq.to_string() }));
                        }
                        if let Some(n) = one_notify {
                            notifications.push(n);
                        }
                    }
                    let mut ended = Vec::new();
                    sweep_locked(&mut guard, (self.deps.now_ms)(), &mut ended);
                    (res, notifications, ended)
                };
                if let Some(ref obs) = self.deps.observer {
                    for (sid, payload) in notifies {
                        obs.worker_event(&sid, &payload);
                    }
                    for id in ended {
                        obs.session_ended(&id);
                    }
                }
                self.answer_json(&response, 200, &json!({ "results": results }), &[])
                    .await;
                return;
            }
            if worker_tail == "events/stream" && method == "GET" {
                self.hold_stream(
                    &conversation_id,
                    session_id,
                    StreamWhich::Worker,
                    request,
                    response,
                )
                .await;
                return;
            }
            if worker_tail == "internal-events" && method == "POST" {
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                if let Some(epoch) = body.as_ref().and_then(|b| number_u64_of(b, "worker_epoch"))
                    && epoch != RC_SELF_HOST_WORKER_EPOCH
                {
                    self.answer_epoch_stale(&response).await;
                    return;
                }
                let posted = body
                    .as_ref()
                    .and_then(|b| b.get("events"))
                    .and_then(Value::as_array);
                let mut filed = Vec::new();
                let mut valid = posted.is_some();
                if let Some(arr) = posted {
                    for item in arr {
                        if let Some(parsed) = internal_event_of(
                            item,
                            self.deps.new_uuid.as_ref(),
                            self.deps.now_ms.as_ref(),
                        ) {
                            filed.push(parsed);
                        } else {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "an internal event batch is an array of events, each carrying one typed payload object",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                }
                if let Ok(mut guard) = self.state.lock()
                    && let Some(sess) = guard.sessions.get_mut(session_id)
                {
                    sess.internal_events.extend(filed);
                }
                self.answer_json(&response, 200, &json!({}), &[]).await;
                return;
            }
            if worker_tail == "internal-events" && method == "GET" {
                let params = parse_query_params(&request.url);
                let agent_id = query_get_first(&params, "session_agent_id");
                let every_agent = query_has(&params, "subagents");
                let has_after_event_id = query_has(&params, "after_event_id");
                let page = match self.state.lock() {
                    Ok(guard) => guard.sessions.get(session_id).map(|sess| {
                        let filtered: Vec<&StoredInternalEvent> = sess
                            .internal_events
                            .iter()
                            .filter(|ev| match &agent_id {
                                Some(aid) => ev.agent_id.as_deref() == Some(aid.as_str()),
                                None => ev.agent_id.is_some() == every_agent,
                            })
                            .collect();
                        page_of_rc_channel(
                            &request.url,
                            &filtered,
                            |e| e.event_id.clone(),
                            |e| e.to_row(),
                        )
                    }),
                    Err(_) => return,
                };
                let Some(page) = page else {
                    self.answer_json(&response, 404, &json!({ "type": "error" }), &[])
                        .await;
                    return;
                };
                match page {
                    Ok(val) => self.answer_json(&response, 200, &val, &[]).await,
                    Err(msg) => {
                        let err_type = if has_after_event_id
                            && msg.starts_with("the anchor names an event id")
                        {
                            "after_event_id_not_found"
                        } else {
                            "invalid_request_error"
                        };
                        self.answer_json(
                            &response,
                            400,
                            &json!({
                                "type": "error",
                                "error": { "type": err_type, "message": msg },
                            }),
                            &[],
                        )
                        .await;
                    }
                }
                return;
            }
            if worker_tail == "web-fetch" && method == "POST" {
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                let Some(target) = body.as_ref().and_then(|b| non_empty_str_map(b, "url")) else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "a worker web-fetch carries one url",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                match (self.deps.web_fetch)(target.clone()).await {
                    RcWebFetchOutcome::Fetched {
                        url: _,
                        destination_url,
                        content_type,
                        text,
                    } => {
                        let mut answer_obj = Map::new();
                        answer_obj.insert("url".to_owned(), Value::String(target.clone()));
                        answer_obj.insert(
                            "destination_url".to_owned(),
                            Value::String(destination_url.clone()),
                        );
                        answer_obj.insert("text".to_owned(), Value::String(text));
                        if let Some(ct) = content_type {
                            answer_obj.insert("content_type".to_owned(), Value::String(ct));
                        }
                        let answer_val = Value::Object(answer_obj);
                        let serialized =
                            serde_json::to_string(&answer_val).unwrap_or_else(|_| "{}".to_owned());
                        if serialized.len() > RC_WEB_FETCH_MAX_BYTES {
                            self.log(&format!(
                                "rc selfhost {session_id}: worker web-fetch of {target} escaped past the reader cap when framed"
                            ));
                            self.answer_json(
                                &response,
                                200,
                                &json!({
                                    "error": {
                                        "error_type": "web_fetch_too_large",
                                        "error_message": format!(
                                            "the answer for {target} exceeds the {RC_WEB_FETCH_MAX_BYTES} byte cap the CLI's proxy client reads"
                                        ),
                                    },
                                }),
                                &[],
                            )
                            .await;
                            return;
                        }
                        self.log(&format!(
                            "rc selfhost {session_id}: worker web-fetch served {target} as {destination_url}"
                        ));
                        self.answer_json(&response, 200, &answer_val, &[]).await;
                    }
                    RcWebFetchOutcome::Refused {
                        error_type,
                        error_message,
                    } => {
                        self.log(&format!(
                            "rc selfhost {session_id}: worker web-fetch of {target} refused: {error_type}"
                        ));
                        self.answer_json(
                            &response,
                            200,
                            &json!({
                                "error": {
                                    "error_type": error_type,
                                    "error_message": error_message,
                                },
                            }),
                            &[],
                        )
                        .await;
                    }
                }
                return;
            }
            if worker_tail == "web-search" && method == "POST" {
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                let Some(query) = body.as_ref().and_then(|b| non_empty_str_map(b, "query")) else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "a worker web-search carries one query",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                let allowed = body
                    .as_ref()
                    .and_then(|b| optional_string_array(b, "allowed_domains"));
                let blocked = body
                    .as_ref()
                    .and_then(|b| optional_string_array(b, "blocked_domains"));
                if allowed.is_none() || blocked.is_none() {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "the domain filters of a worker web-search are string arrays",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                }
                let search_profile = body
                    .as_ref()
                    .and_then(|b| non_empty_str_map(b, "search_profile"));
                let Some(ref backend) = self.deps.web_search else {
                    self.log(&format!(
                        "rc selfhost {session_id}: worker web-search of \"{query}\" refused: no search backend serves this door"
                    ));
                    self.answer_json(
                        &response,
                        200,
                        &json!({
                            "results": [],
                            "error": {
                                "error_type": "web_search_unavailable",
                                "error_message": "this front door serves the Remote Control web-search proxy without a search backend, so no query can be served here",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                let answer = backend(RcWebSearchRequest {
                    query: query.clone(),
                    allowed_domains: allowed.flatten(),
                    blocked_domains: blocked.flatten(),
                    search_profile,
                })
                .await;
                self.log(&format!(
                    "rc selfhost {session_id}: worker web-search of \"{query}\" answered by its backend"
                ));
                match answer {
                    RcWebSearchAnswer::Refused {
                        error_type,
                        error_message,
                    } => {
                        self.answer_json(
                            &response,
                            200,
                            &json!({
                                "results": [],
                                "error": { "error_type": error_type, "error_message": error_message },
                            }),
                            &[],
                        )
                        .await;
                    }
                    RcWebSearchAnswer::Results(rows) => {
                        let mapped: Vec<Value> = rows
                            .into_iter()
                            .map(|r| {
                                json!({
                                    "title": r.title.unwrap_or_default(),
                                    "url": r.url,
                                    "snippet": r.snippet.unwrap_or_default(),
                                })
                            })
                            .collect();
                        self.answer_json(&response, 200, &json!({ "results": mapped }), &[])
                            .await;
                    }
                }
                return;
            }
            self.answer_json(
                &response,
                404,
                &json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": format!("the self-hosted Remote Control surface serves no worker path \"{worker_tail}\""),
                    },
                }),
                &[],
            )
            .await;
            return;
        }

        // Client half of session
        if let Some(refusal) = self.credential_refusal(&request.headers) {
            self.answer_unauthorized(&response, refusal).await;
            return;
        }

        if tail == "events" && method == "POST" {
            let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await {
                Ok(obj) => obj,
                Err(BodyReadError::TooLarge) => {
                    self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                        .await;
                    return;
                }
                Err(BodyReadError::Stream) => None,
            };
            let Some(events) = body
                .as_ref()
                .and_then(|b| b.get("events"))
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty() && arr.len() <= RC_SELF_HOST_MAX_BATCH_EVENTS)
            else {
                self.answer_json(
                    &response,
                    400,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": format!(
                                "a client event write is a non-empty array of at most {RC_SELF_HOST_MAX_BATCH_EVENTS} events"
                            ),
                        },
                    }),
                    &[],
                )
                .await;
                return;
            };
            let mut payloads = Vec::with_capacity(events.len());
            for ev in events {
                let Some(p) = ev.get("payload").and_then(Value::as_object) else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "every event in a write is an object carrying one payload object",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                payloads.push(with_client_platform(p, &request.headers));
            }
            let (results, ended) = {
                let Ok(mut guard) = self.state.lock() else {
                    return;
                };
                let mut res = Vec::with_capacity(payloads.len());
                let mut unused = None;
                for p in payloads {
                    if let Some((seq, _, dup)) = publish_locked(
                        &mut guard,
                        self.deps.as_ref(),
                        &conversation_id,
                        RcEventWriter {
                            session: Some(session_id.to_owned()),
                            worker_half: false,
                        },
                        RC_SOURCE_CLIENT,
                        p,
                        &mut unused,
                    ) {
                        res.push(json!({ "sequence_num": seq.to_string(), "duplicate": dup }));
                    }
                }
                let mut ended = Vec::new();
                sweep_locked(&mut guard, (self.deps.now_ms)(), &mut ended);
                (res, ended)
            };
            if let Some(ref obs) = self.deps.observer {
                for id in ended {
                    obs.session_ended(&id);
                }
            }
            self.answer_json(&response, 200, &json!({ "results": results }), &[])
                .await;
            return;
        }
        if tail == "events" && method == "GET" {
            let data = {
                let Ok(guard) = self.state.lock() else {
                    return;
                };
                guard
                    .conversations
                    .get(&conversation_id)
                    .map(conversation_events_json)
                    .unwrap_or_default()
            };
            self.answer_json(&response, 200, &json!({ "data": data }), &[])
                .await;
            return;
        }
        if tail == "events/stream" && method == "GET" {
            self.hold_stream(
                &conversation_id,
                session_id,
                StreamWhich::Client,
                request,
                response,
            )
            .await;
            return;
        }
        if self
            .serve_client_channels(true, session_id, &conversation_id, tail, request, &response)
            .await
        {
            return;
        }
        self.answer_json(
            &response,
            404,
            &json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": format!("the self-hosted Remote Control surface serves no path \"{tail}\""),
                },
            }),
            &[],
        )
        .await;
    }

    async fn serve_compat_sessions(
        &self,
        pathname: &str,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) {
        let method = request.method.as_str().to_ascii_uppercase();
        if pathname == RC_COMPAT_SESSIONS_PATH {
            if method != "GET" {
                self.answer_json(
                    &response,
                    405,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": "the compatibility session list is a GET",
                        },
                    }),
                    &[],
                )
                .await;
                return;
            }
            if let Some(refusal) = self.credential_refusal(&request.headers) {
                self.answer_unauthorized(&response, refusal).await;
                return;
            }
            let now = (self.deps.now_ms)();
            let rows: Vec<Value> = {
                let Ok(guard) = self.state.lock() else {
                    return;
                };
                guard.sessions.values().map(|s| s.compat_row(now)).collect()
            };
            self.answer_json(&response, 200, &json!({ "data": rows }), &[])
                .await;
            return;
        }
        let rest = pathname
            .strip_prefix(&format!("{RC_COMPAT_SESSIONS_PATH}/"))
            .unwrap_or("");
        let (address, compat_tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, ""),
        };
        if let Some(refusal) = self.credential_refusal(&request.headers) {
            self.answer_unauthorized(&response, refusal).await;
            return;
        }
        let resolved_id: Option<String> = {
            let Ok(guard) = self.state.lock() else {
                return;
            };
            if guard.sessions.contains_key(address) {
                Some(address.to_owned())
            } else {
                let prefixed = format!("{RC_SESSION_ID_PREFIX}{address}");
                guard.sessions.contains_key(&prefixed).then_some(prefixed)
            }
        };

        if compat_tail.is_empty() {
            if method == "GET" {
                let Some(sid) = resolved_id else {
                    self.answer_json(
                        &response,
                        404,
                        &json!({
                            "type": "error",
                            "error": { "type": "api_error", "message": format!("Session not found: {address}") },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                let now = (self.deps.now_ms)();
                let row = {
                    let Ok(guard) = self.state.lock() else {
                        return;
                    };
                    guard.sessions.get(&sid).map(|s| s.compat_row(now))
                };
                if let Some(r) = row {
                    self.answer_json(&response, 200, &r, &[]).await;
                }
                return;
            }
            if method == "PATCH" || method == "PUT" {
                let Some(sid) = resolved_id else {
                    self.answer_json(
                        &response,
                        404,
                        &json!({
                            "type": "error",
                            "error": { "type": "api_error", "message": format!("Session not found: {address}") },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await
                {
                    Ok(obj) => obj,
                    Err(BodyReadError::TooLarge) => {
                        self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                            .await;
                        return;
                    }
                    Err(BodyReadError::Stream) => None,
                };
                let Some(title) = body.as_ref().and_then(|b| non_empty_str_map(b, "title")) else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "a compatibility session update is JSON naming a non-empty title",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                let now = (self.deps.now_ms)();
                let row = {
                    let Ok(mut guard) = self.state.lock() else {
                        return;
                    };
                    if let Some(s) = guard.sessions.get_mut(&sid) {
                        s.title = Some(title);
                        s.last_traffic_at = now;
                        Some(s.compat_row(now))
                    } else {
                        None
                    }
                };
                self.log(&format!(
                    "rc selfhost {sid}: retitled through the compatibility family"
                ));
                if let Some(r) = row {
                    self.answer_json(&response, 200, &r, &[]).await;
                }
                return;
            }
            self.answer_json(
                &response,
                405,
                &json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "the compatibility session read is a GET and its update a PATCH or PUT",
                    },
                }),
                &[],
            )
            .await;
            return;
        }
        if (compat_tail == "archive" || compat_tail == "unarchive") && method == "POST" {
            match drain_capped_body(request.body, CONTROL_BODY_CAP_BYTES).await {
                Err(BodyReadError::TooLarge) => {
                    self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                        .await;
                    return;
                }
                Ok(()) | Err(BodyReadError::Stream) => {}
            }
            let Some(sid) = resolved_id else {
                self.answer_json(
                    &response,
                    404,
                    &json!({
                        "type": "error",
                        "error": { "type": "api_error", "message": format!("Session not found: {address}") },
                    }),
                    &[],
                )
                .await;
                return;
            };
            if compat_tail == "unarchive" {
                let now = (self.deps.now_ms)();
                let row = {
                    let Ok(guard) = self.state.lock() else {
                        return;
                    };
                    guard.sessions.get(&sid).map(|s| s.compat_row(now))
                };
                if let Some(r) = row {
                    self.answer_json(&response, 200, &r, &[]).await;
                }
                return;
            }
            let mut ended = Vec::new();
            if let Ok(mut guard) = self.state.lock() {
                retire_session_locked(&mut guard, &sid, &mut ended);
            }
            if let Some(ref obs) = self.deps.observer {
                for id in ended {
                    obs.session_ended(&id);
                }
            }
            self.log(&format!(
                "rc selfhost {sid}: archived through the compatibility family"
            ));
            self.answer_json(&response, 200, &json!({}), &[]).await;
            return;
        }
        self.answer_json(
            &response,
            404,
            &json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": format!("the compatibility session family serves no path \"{compat_tail}\""),
                },
            }),
            &[],
        )
        .await;
    }

    async fn serve_conversations(
        &self,
        pathname: &str,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) {
        if let Some(refusal) = self.credential_refusal(&request.headers) {
            self.answer_unauthorized(&response, refusal).await;
            return;
        }
        let method = request.method.as_str().to_ascii_uppercase();
        if pathname == RC_CONVERSATIONS_PATH_PREFIX {
            if method != "GET" {
                self.answer_json(
                    &response,
                    405,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": "the conversation collection is a GET; a conversation is born from a session create, never here",
                        },
                    }),
                    &[],
                )
                .await;
                return;
            }
            let data: Vec<Value> = {
                let Ok(guard) = self.state.lock() else {
                    return;
                };
                let mut convs: Vec<&SelfHostConversation> = guard.conversations.values().collect();
                convs.sort_by(|a, b| {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.id.cmp(&b.id))
                });
                convs.into_iter().map(SelfHostConversation::row).collect()
            };
            self.answer_json(&response, 200, &json!({ "data": data }), &[])
                .await;
            return;
        }
        let rest = pathname
            .strip_prefix(&format!("{RC_CONVERSATIONS_PATH_PREFIX}/"))
            .unwrap_or("");
        let (conversation_id, tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, ""),
        };
        if !conversation_id.starts_with(RC_CONVERSATION_ID_PREFIX) {
            self.answer_json(
                &response,
                404,
                &json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "the conversation family names one conv_-prefixed conversation id",
                    },
                }),
                &[],
            )
            .await;
            return;
        }
        let row_opt = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let now = (self.deps.now_ms)();
            guard.conversations.get_mut(conversation_id).map(|c| {
                c.last_traffic_at = now;
                c.row()
            })
        };
        let Some(conv_row) = row_opt else {
            self.answer_json(
                &response,
                404,
                &json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "no such Remote Control conversation on this door",
                    },
                }),
                &[],
            )
            .await;
            return;
        };
        if tail.is_empty() && method == "GET" {
            self.answer_json(&response, 200, &json!({ "conversation": conv_row }), &[])
                .await;
            return;
        }
        if tail == "events" && method == "POST" {
            let body = match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await {
                Ok(obj) => obj,
                Err(BodyReadError::TooLarge) => {
                    self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                        .await;
                    return;
                }
                Err(BodyReadError::Stream) => None,
            };
            let Some(events) = body
                .as_ref()
                .and_then(|b| b.get("events"))
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty() && arr.len() <= RC_SELF_HOST_MAX_BATCH_EVENTS)
            else {
                self.answer_json(
                    &response,
                    400,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": format!(
                                "a client event write is a non-empty array of at most {RC_SELF_HOST_MAX_BATCH_EVENTS} events"
                            ),
                        },
                    }),
                    &[],
                )
                .await;
                return;
            };
            let mut payloads = Vec::with_capacity(events.len());
            for ev in events {
                let Some(p) = ev.get("payload").and_then(Value::as_object) else {
                    self.answer_json(
                        &response,
                        400,
                        &json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "message": "every event in a write is an object carrying one payload object",
                            },
                        }),
                        &[],
                    )
                    .await;
                    return;
                };
                payloads.push(with_client_platform(p, &request.headers));
            }
            let (results, ended) = {
                let Ok(mut guard) = self.state.lock() else {
                    return;
                };
                let mut res = Vec::with_capacity(payloads.len());
                let mut unused = None;
                for p in payloads {
                    if let Some((seq, _, dup)) = publish_locked(
                        &mut guard,
                        self.deps.as_ref(),
                        conversation_id,
                        RcEventWriter {
                            session: None,
                            worker_half: false,
                        },
                        RC_SOURCE_CLIENT,
                        p,
                        &mut unused,
                    ) {
                        res.push(json!({ "sequence_num": seq.to_string(), "duplicate": dup }));
                    }
                }
                let mut ended = Vec::new();
                sweep_locked(&mut guard, (self.deps.now_ms)(), &mut ended);
                (res, ended)
            };
            if let Some(ref obs) = self.deps.observer {
                for id in ended {
                    obs.session_ended(&id);
                }
            }
            self.log(&format!(
                "rc selfhost {conversation_id}: a conversation client wrote {} event(s) into the shared space",
                results.len()
            ));
            self.answer_json(&response, 200, &json!({ "results": results }), &[])
                .await;
            return;
        }
        if tail == "events" && method == "GET" {
            let data = {
                let Ok(guard) = self.state.lock() else {
                    return;
                };
                guard
                    .conversations
                    .get(conversation_id)
                    .map(conversation_events_json)
                    .unwrap_or_default()
            };
            self.answer_json(&response, 200, &json!({ "data": data }), &[])
                .await;
            return;
        }
        if tail == "events/stream" && method == "GET" {
            self.hold_stream(
                conversation_id,
                conversation_id,
                StreamWhich::Client,
                request,
                response,
            )
            .await;
            return;
        }
        if self
            .serve_client_channels(
                false,
                conversation_id,
                conversation_id,
                tail,
                request,
                &response,
            )
            .await
        {
            return;
        }
        self.answer_json(
            &response,
            404,
            &json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": format!("the conversation family serves no path \"{tail}\""),
                },
            }),
            &[],
        )
        .await;
    }
}

impl FrontDoorRoute for RcSelfHostRoute {
    fn name(&self) -> &str {
        "rc-selfhost"
    }

    fn headroom_eligible(&self) -> bool {
        false
    }

    fn headroom_upstream(&self) -> Option<&str> {
        None
    }

    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let method = request.method.as_str().to_ascii_uppercase();
            let pathname = canonical_pathname(&request.url);
            if (self.deps.credential_record)().is_none() {
                self.answer_no_credential(&response).await;
                return;
            }
            if pathname == RC_COMPAT_SESSIONS_PATH
                || pathname.starts_with(&format!("{RC_COMPAT_SESSIONS_PATH}/"))
            {
                self.serve_compat_sessions(&pathname, request, response)
                    .await;
                return;
            }
            if pathname == RC_CONVERSATIONS_PATH_PREFIX
                || pathname.starts_with(&format!("{RC_CONVERSATIONS_PATH_PREFIX}/"))
            {
                self.serve_conversations(&pathname, request, response).await;
                return;
            }
            if pathname != RC_SESSIONS_PATH_PREFIX
                && !pathname.starts_with(&format!("{RC_SESSIONS_PATH_PREFIX}/"))
            {
                let offline = rc_self_host_offline_answer(&pathname);
                self.log(&format!(
                    "rc selfhost: answered {method} {pathname} locally with {}; a self-hosted session's calls never leave the door",
                    offline.status
                ));
                self.answer_json(&response, offline.status, &offline.body, &[])
                    .await;
                return;
            }

            if pathname == RC_SESSIONS_PATH_PREFIX {
                if method == "POST" {
                    if let Some(refusal) = self.credential_refusal(&request.headers) {
                        self.answer_unauthorized(&response, refusal).await;
                        return;
                    }
                    let req_identity = request.session.identity.clone();
                    let launch_version = request
                        .session
                        .launch
                        .as_ref()
                        .and_then(|l| (self.deps.launch_version_of)(l));
                    let body =
                        match read_capped_json_object(request.body, CONTROL_BODY_CAP_BYTES).await {
                            Ok(obj) => obj,
                            Err(BodyReadError::TooLarge) => {
                                self.answer_json(&response, 413, &json!({ "type": "error" }), &[])
                                    .await;
                                return;
                            }
                            Err(BodyReadError::Stream) => None,
                        };
                    let named_conversation = body
                        .as_ref()
                        .and_then(|b| non_empty_str_map(b, "conversation"));
                    let title = body.as_ref().and_then(|b| non_empty_str_map(b, "title"));
                    let created: Result<(String, String, Value), String> = {
                        let Ok(mut guard) = self.state.lock() else {
                            return;
                        };
                        let now = (self.deps.now_ms)();
                        let conv_id = match &named_conversation {
                            None => {
                                let cid = format!(
                                    "{RC_CONVERSATION_ID_PREFIX}{}",
                                    (self.deps.new_uuid)()
                                );
                                guard.conversations.insert(
                                    cid.clone(),
                                    SelfHostConversation::new(cid.clone(), now),
                                );
                                Ok(cid)
                            }
                            Some(cid) => {
                                if let Some(conv) = guard.conversations.get_mut(cid) {
                                    conv.last_traffic_at = now;
                                    Ok(cid.clone())
                                } else {
                                    Err(cid.clone())
                                }
                            }
                        };
                        match conv_id {
                            Err(missing_cid) => Err(missing_cid),
                            Ok(conv_id) => {
                                let sid =
                                    format!("{RC_SESSION_ID_PREFIX}{}", (self.deps.new_uuid)());
                                let session = SelfHostSession {
                                    id: sid.clone(),
                                    created_at: now,
                                    title: title.clone(),
                                    conversation_id: conv_id.clone(),
                                    worker_jwts: HashSet::new(),
                                    internal_events: Vec::new(),
                                    clients: BTreeMap::new(),
                                    worker_status: None,
                                    external_metadata: None,
                                    last_traffic_at: now,
                                    launch_version,
                                };
                                if let Some(conv) = guard.conversations.get_mut(&conv_id) {
                                    conv.session_ids.insert(sid.clone());
                                }
                                let row = session.row();
                                guard.sessions.insert(sid.clone(), session);
                                Ok((sid, conv_id, row))
                            }
                        }
                    };
                    let (sid, conv_id, row) = match created {
                        Ok(v) => v,
                        Err(missing_cid) => {
                            self.answer_json(
                                &response,
                                404,
                                &json!({
                                    "type": "error",
                                    "error": {
                                        "type": "api_error",
                                        "message": format!("no such Remote Control conversation on this door: {missing_cid}"),
                                    },
                                }),
                                &[],
                            )
                            .await;
                            return;
                        }
                    };
                    if let Some(ref ident) = req_identity
                        && let Some(ref obs) = self.deps.observer
                    {
                        obs.session_started(&sid, ident, title.as_deref());
                    }
                    let joined_note = if named_conversation.is_none() {
                        ""
                    } else {
                        " at its client's request"
                    };
                    self.log(&format!(
                        "rc selfhost {sid}: session created on the door's own surface, attached to conversation {conv_id}{joined_note}"
                    ));
                    self.answer_json(&response, 200, &json!({ "session": row }), &[])
                        .await;
                    return;
                }
                if method == "GET" {
                    if let Some(refusal) = self.credential_refusal(&request.headers) {
                        self.answer_unauthorized(&response, refusal).await;
                        return;
                    }
                    let data: Vec<Value> = {
                        let Ok(guard) = self.state.lock() else {
                            return;
                        };
                        guard
                            .sessions
                            .values()
                            .map(|s| {
                                let mut obj = Map::new();
                                obj.insert("id".to_owned(), Value::String(s.id.clone()));
                                if let Some(ref t) = s.title {
                                    obj.insert("title".to_owned(), Value::String(t.clone()));
                                } else {
                                    obj.insert("title".to_owned(), Value::Null);
                                }
                                obj.insert(
                                    "created_at".to_owned(),
                                    Value::String(format_utc_iso_ms(s.created_at)),
                                );
                                obj.insert(
                                    "updated_at".to_owned(),
                                    Value::String(format_utc_iso_ms(s.last_traffic_at)),
                                );
                                obj.insert(
                                    "session_status".to_owned(),
                                    Value::String("active".to_owned()),
                                );
                                obj.insert(
                                    "conversation_id".to_owned(),
                                    Value::String(s.conversation_id.clone()),
                                );
                                Value::Object(obj)
                            })
                            .collect()
                    };
                    self.answer_json(&response, 200, &json!({ "data": data }), &[])
                        .await;
                    return;
                }
                self.answer_json(
                    &response,
                    405,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": "the session collection is a POST (create) and a GET (list)",
                        },
                    }),
                    &[],
                )
                .await;
                return;
            }

            let rest = pathname
                .strip_prefix(&format!("{RC_SESSIONS_PATH_PREFIX}/"))
                .unwrap_or("");
            let (id, tail) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx + 1..]),
                None => (rest, ""),
            };
            if !id.starts_with(RC_SESSION_ID_PREFIX) {
                self.answer_json(
                    &response,
                    404,
                    &json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": "the session family names one cse_-prefixed session id",
                        },
                    }),
                    &[],
                )
                .await;
                return;
            }
            self.serve_session_path(id, tail, request, response).await;
        })
    }
}

fn conversation_events_json(conv: &SelfHostConversation) -> Vec<Value> {
    conv.events
        .iter()
        .map(|ev| {
            let ev_type =
                non_empty_str_map(&ev.payload, "type").unwrap_or_else(|| "event".to_owned());
            json!({
                "event_id": ev.event_id,
                "event_type": ev_type,
                "sequence_num": ev.sequence_num,
                "source": ev.source,
                "payload": Value::Object(ev.payload.clone()),
                "created_at": ev.created_at,
            })
        })
        .collect()
}

fn internal_event_of(
    val: &Value,
    new_uuid: &dyn Fn() -> String,
    now_ms: &dyn Fn() -> u64,
) -> Option<StoredInternalEvent> {
    let obj = val.as_object()?;
    let payload = obj.get("payload")?.as_object()?.clone();
    let event_type = non_empty_str_map(&payload, "type")?;
    Some(StoredInternalEvent {
        event_id: new_uuid(),
        event_type,
        payload,
        is_compaction: obj.get("is_compaction").and_then(Value::as_bool) == Some(true),
        agent_id: non_empty_str_map(obj, "session_agent_id"),
        created_at: format_utc_iso_ms(now_ms()),
    })
}

/// Paginates one internal or teleport event channel by `after_event_id`/`cursor` and `limit`.
fn page_of_rc_channel<T>(
    raw_url: &str,
    rows: &[T],
    id_of: impl Fn(&T) -> String,
    row_of: impl Fn(&T) -> Map<String, Value>,
) -> Result<Value, String> {
    let params = parse_query_params(raw_url);
    let anchor =
        query_get_first(&params, "after_event_id").or_else(|| query_get_first(&params, "cursor"));
    let raw_limit = query_get_first(&params, "limit");
    let limit = match raw_limit.as_deref() {
        None => None,
        Some(raw) => {
            if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                let parsed = raw.parse::<u64>().map_err(|_| {
                    "the limit names a whole number of rows of at least one".to_owned()
                })?;
                if parsed < 1 {
                    return Err("the limit names a whole number of rows of at least one".to_owned());
                }
                usize::try_from(parsed).ok()
            } else {
                None
            }
        }
    };
    let from = match anchor {
        None => 0,
        Some(ref a) => match rows.iter().position(|r| id_of(r) == *a) {
            Some(idx) => idx + 1,
            None => {
                return Err(format!(
                    "the anchor names an event id this surface holds no row for: {a}"
                ));
            }
        },
    };
    let slice = match limit {
        Some(lim) => {
            let end = from.saturating_add(lim).min(rows.len());
            &rows[from..end]
        }
        None => &rows[from..],
    };
    let data: Vec<Value> = slice.iter().map(|r| Value::Object(row_of(r))).collect();
    let mut out = Map::new();
    out.insert("data".to_owned(), Value::Array(data));
    if let Some(last) = slice.last() {
        out.insert("next_cursor".to_owned(), Value::String(id_of(last)));
    }
    Ok(Value::Object(out))
}

fn non_empty_str_map(map: &Map<String, Value>, field: &str) -> Option<String> {
    map.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn number_u64_of(map: &Map<String, Value>, field: &str) -> Option<u64> {
    match map.get(field) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => parse_digits_u64(s),
        _ => None,
    }
}

fn optional_string_array(map: &Map<String, Value>, field: &str) -> Option<Option<Vec<String>>> {
    match map.get(field) {
        None => Some(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(item.as_str()?.to_owned());
            }
            Some(Some(out))
        }
        Some(_) => None,
    }
}

fn parse_digits_u64(s: &str) -> Option<u64> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u64>().ok()
    } else {
        None
    }
}

fn single_header(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut vals = headers.get_all(name).iter();
    let first = vals.next()?;
    if vals.next().is_some() {
        return None;
    }
    first.to_str().ok().map(str::to_owned)
}

fn bearer_of(headers: &HeaderMap) -> Option<String> {
    let presented = single_header(headers, AUTHORIZATION.as_str())?;
    let prefix = presented.get(.."bearer ".len())?;
    prefix
        .eq_ignore_ascii_case("bearer ")
        .then(|| presented["bearer ".len()..].to_owned())
}

fn presentation_refusal(headers: &HeaderMap) -> PresentationRefusal {
    let Some(presented) = single_header(headers, AUTHORIZATION.as_str()) else {
        return PresentationRefusal::Absent;
    };
    let Some(prefix) = presented.get(.."bearer ".len()) else {
        return PresentationRefusal::NotABearer;
    };
    if !prefix.eq_ignore_ascii_case("bearer ") {
        return PresentationRefusal::NotABearer;
    }
    let bearer = &presented["bearer ".len()..];
    if bearer
        .get(.."bearer ".len())
        .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
    {
        PresentationRefusal::DoubledSchemeWord
    } else {
        PresentationRefusal::Unrecognised
    }
}

fn canonical_pathname(raw_url: &str) -> String {
    let no_frag = raw_url.split('#').next().unwrap_or(raw_url);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let path_part = if let Some(idx) = no_query.find("://") {
        let after = &no_query[idx + 3..];
        after.find('/').map_or("/", |slash| &after[slash..])
    } else if no_query.is_empty() {
        "/"
    } else {
        no_query
    };
    path_part.to_owned()
}

fn parse_query_params(raw_url: &str) -> Vec<(String, String)> {
    let no_frag = raw_url.split('#').next().unwrap_or(raw_url);
    let Some((_, q)) = no_frag.split_once('?') else {
        return Vec::new();
    };
    if q.is_empty() {
        return Vec::new();
    }
    q.split('&')
        .filter(|part| !part.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_query_component(k), decode_query_component(v))
        })
        .collect()
}

fn query_get_first(params: &[(String, String)], key: &str) -> Option<String> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn query_has(params: &[(String, String)], key: &str) -> bool {
    params.iter().any(|(k, _)| k == key)
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Generates cryptographic URL-safe random tokens for minting (`MINTED_TOKEN_RANDOM_BYTES` bytes).
#[must_use]
pub fn default_random_token() -> String {
    match random_bytes(MINTED_TOKEN_RANDOM_BYTES) {
        Ok(bytes) => base64url(&bytes),
        Err(_) => random_uuid_v4(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use http::Method;

    use crate::state::RealDoorFs;

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "agent-shim-selfhost-{prefix}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&p);
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn offline_table_matches_off_states_and_never_returns_401() {
        assert_eq!(
            rc_self_host_offline_answer("/api/claude_cli/bootstrap"),
            RcSelfHostOfflineAnswer {
                status: 200,
                body: json!({}),
            }
        );
        assert_eq!(
            rc_self_host_offline_answer("/api/claude_code_penguin_mode"),
            RcSelfHostOfflineAnswer {
                status: 200,
                body: json!({ "enabled": false, "disabled_reason": "preference" }),
            }
        );
        assert_eq!(
            rc_self_host_offline_answer("/api/oauth/organizations/org-123/sync/github/auth"),
            RcSelfHostOfflineAnswer {
                status: 200,
                body: json!({ "is_authenticated": false }),
            }
        );
        assert_eq!(
            rc_self_host_offline_answer("/v1/mcp_servers").body,
            json!({ "data": [], "next_page": null })
        );
        assert_eq!(
            rc_self_host_offline_answer("/mcp-registry/v0/servers").body,
            json!({ "servers": [], "metadata": { "count": 0 } })
        );
        let fallback = rc_self_host_offline_answer("/v1/messages");
        assert_eq!(fallback.status, 404);
        assert_ne!(fallback.status, 401);
        assert!(is_rc_session_family_path("/v1/code/sessions/cse_1/bridge"));
        assert!(is_rc_session_family_path("/v1/sessions"));
        assert!(!is_rc_session_family_path("/v1/messages"));
    }

    #[test]
    fn mint_backfill_and_doctor_facts_preserve_existing_fields_and_enforce_force() {
        let tmp = TempDir::new("mint");
        let fs = Arc::new(RealDoorFs);
        let identities_dir = tmp.0.join("identities");
        let frontdoor_dir = tmp.0.join("frontdoor");
        let work_dir = identities_dir.join("work");
        fs.mkdir_private(&work_dir).unwrap();
        fs.write_file_private(&work_dir.join("identity.json"), r#"{"name":"work"}"#)
            .unwrap();
        fs.write_file_private(
            &work_dir.join(".claude.json"),
            r#"{"theme":"dark","oauthAccount":{"customField":42}}"#,
        )
        .unwrap();

        let res = mint_rc_self_host_credential(&RcSelfHostMintDeps {
            fs: Arc::clone(&fs) as Arc<dyn DoorFs>,
            identities_dir: identities_dir.to_string_lossy().into_owned(),
            frontdoor_dir: frontdoor_dir.to_string_lossy().into_owned(),
            identity: "work".to_owned(),
            new_uuid: Arc::new(|| "uuid-1".to_owned()),
            random_token: Arc::new(|| "tok-1".to_owned()),
            force: false,
            now_ms: Arc::new(|| 1_700_000_000_000),
        })
        .expect("mint");
        assert!(!res.replaced);
        assert_eq!(
            rc_self_host_mint_facts(fs.as_ref(), &identities_dir, &frontdoor_dir),
            Some(RcSelfHostMintFacts {
                attributable: true,
                holders: None,
            })
        );
        let claude_json: Value = serde_json::from_str(
            &fs.read_file_utf8(&work_dir.join(".claude.json"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claude_json["theme"], json!("dark"));
        assert_eq!(claude_json["oauthAccount"]["customField"], json!(42));
        assert_eq!(
            claude_json["oauthAccount"]["emailAddress"],
            json!(RC_SELF_HOST_EMAIL)
        );
        assert_eq!(
            claude_json["cachedGrowthBookFeatures"]["tengu_ccr_bridge"],
            json!(true)
        );

        // Legacy mint missing identityId backfills cleanly when single holder matches.
        let rec_path = frontdoor_dir
            .join(RC_SELF_HOST_RECORD_DIR)
            .join(RC_SELF_HOST_RECORD_FILE);
        fs.write_file_private(
            &rec_path,
            concat!(r#"{"accessToken":"sk-"#, r#"ant-oattok-1","refreshToken":"tok-1","organizationUuid":"uuid-1","accountUuid":"uuid-1"}"#),
        )
        .unwrap();
        assert_eq!(
            rc_self_host_mint_facts(fs.as_ref(), &identities_dir, &frontdoor_dir),
            Some(RcSelfHostMintFacts {
                attributable: true,
                holders: Some(1),
            })
        );
        assert_eq!(
            backfill_rc_self_host_identity(fs.as_ref(), &identities_dir, &frontdoor_dir),
            RcSelfHostBackfill::Backfilled {
                identity_id: "work".to_owned(),
            }
        );

        // A second identity holding the same credential, or none, leaves the record as it is.
        let unnamed = concat!(
            r#"{"accessToken":"sk-"#,
            r#"ant-oattok-1","refreshToken":"tok-1","organizationUuid":"uuid-1","accountUuid":"uuid-1"}"#
        );
        let held = fs
            .read_file_utf8(&work_dir.join(".credentials.json"))
            .unwrap()
            .unwrap();
        let other_dir = identities_dir.join("other");
        fs.mkdir_private(&other_dir).unwrap();
        fs.write_file_private(&rec_path, unnamed).unwrap();
        for (in_other, in_work, holders) in [(held.as_str(), held.as_str(), 2), ("{}", "{}", 0)] {
            fs.write_file_private(&other_dir.join(".credentials.json"), in_other)
                .unwrap();
            fs.write_file_private(&work_dir.join(".credentials.json"), in_work)
                .unwrap();
            assert_eq!(
                rc_self_host_mint_facts(fs.as_ref(), &identities_dir, &frontdoor_dir),
                Some(RcSelfHostMintFacts {
                    attributable: false,
                    holders: Some(holders)
                })
            );
            assert_eq!(
                backfill_rc_self_host_identity(fs.as_ref(), &identities_dir, &frontdoor_dir),
                RcSelfHostBackfill::Unmatched { holders }
            );
            assert_eq!(
                fs.read_file_utf8(&rec_path).unwrap().as_deref(),
                Some(unnamed)
            );
        }

        // Its own earlier mint is replaced without force, in the directory the identity keeps when it is renamed.
        fs.write_file_private(&work_dir.join(".credentials.json"), &held)
            .unwrap();
        fs.write_file_private(&work_dir.join("identity.json"), r#"{"name":"renamed"}"#)
            .unwrap();
        let again = |identity: &str, token: &'static str, force: bool| {
            mint_rc_self_host_credential(&RcSelfHostMintDeps {
                fs: Arc::clone(&fs) as Arc<dyn DoorFs>,
                identities_dir: identities_dir.to_string_lossy().into_owned(),
                frontdoor_dir: frontdoor_dir.to_string_lossy().into_owned(),
                identity: identity.to_owned(),
                new_uuid: Arc::new(|| "uuid-3".to_owned()),
                random_token: Arc::new(move || token.to_owned()),
                force,
                now_ms: Arc::new(|| 1_700_000_000_000),
            })
        };
        assert!(again("renamed", "tok-3", false).unwrap().replaced);
        let record = read_rc_self_host_record(fs.as_ref(), &frontdoor_dir).unwrap();
        assert_eq!(record.identity_id.as_deref(), Some("work"));
        fs.write_file_private(&work_dir.join("identity.json"), r#"{"name":"work"}"#)
            .unwrap();

        // Foreign OAuth credential blocks non-force mint.
        fs.write_file_private(
            &work_dir.join(".credentials.json"),
            concat!(
                r#"{"claudeAiOauth":{"accessToken":"sk-"#,
                r#"ant-oat-foreign"}}"#
            ),
        )
        .unwrap();
        let err = mint_rc_self_host_credential(&RcSelfHostMintDeps {
            fs: Arc::clone(&fs) as Arc<dyn DoorFs>,
            identities_dir: identities_dir.to_string_lossy().into_owned(),
            frontdoor_dir: frontdoor_dir.to_string_lossy().into_owned(),
            identity: "work".to_owned(),
            new_uuid: Arc::new(|| "uuid-2".to_owned()),
            random_token: Arc::new(|| "tok-2".to_owned()),
            force: false,
            now_ms: Arc::new(|| 1_700_000_000_000),
        })
        .unwrap_err();
        assert!(err.contains("--force"));
        assert!(!again("work", "tok-4", true).unwrap().replaced);
    }

    #[tokio::test]
    async fn presentation_refusal_and_local_surface_enforce_auth_shapes_and_passthrough() {
        let mut h = HeaderMap::new();
        assert_eq!(presentation_refusal(&h), PresentationRefusal::Absent);
        h.insert(AUTHORIZATION, "Basic xyz".parse().unwrap());
        assert_eq!(presentation_refusal(&h), PresentationRefusal::NotABearer);
        h.insert(AUTHORIZATION, "Bearer Bearer abc".parse().unwrap());
        assert_eq!(
            presentation_refusal(&h),
            PresentationRefusal::DoubledSchemeWord
        );
        h.insert(AUTHORIZATION, "Bearer validshape".parse().unwrap());
        assert_eq!(presentation_refusal(&h), PresentationRefusal::Unrecognised);

        let rec = RcSelfHostCredentialRecord {
            access_token: concat!("sk-", "ant-oat-minted").to_owned(),
            refresh_token: "ref-1".to_owned(),
            organization_uuid: "org-1".to_owned(),
            account_uuid: "acc-1".to_owned(),
            identity_id: Some("work".to_owned()),
        };
        let surface = create_rc_self_host_surface(RcSelfHostDeps {
            now_ms: Arc::new(|| 5_000),
            new_uuid: Arc::new(random_uuid_v4),
            random_token: Arc::new(default_random_token),
            credential_record: Arc::new(move || Some(rec.clone())),
            web_fetch: Arc::new(|_| {
                Box::pin(async {
                    RcWebFetchOutcome::Refused {
                        error_type: "none".to_owned(),
                        error_message: String::new(),
                    }
                })
            }),
            web_search: None,
            owns_launch: Arc::new(|_| true),
            owns_peer: Arc::new(|_| Box::pin(async { false })),
            launch_version_of: Arc::new(|_| None),
            log: None,
            observer: None,
        });

        assert_eq!(surface.local.mint_generation(), "identity:work");

        let oauth_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/oauth/token")
            .body(full_body(Bytes::from(r#"{"grant_type":"refresh_token"}"#)))
            .unwrap();
        match surface.local.serve("platform.claude.com", oauth_req).await {
            LocalServeOutcome::Handled(resp) => {
                assert_eq!(resp.status(), 200);
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                let v: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["access_token"], json!(concat!("sk-", "ant-oat-minted")));
                assert_eq!(v["expires_in"], json!(3_600));
            }
            LocalServeOutcome::PassThrough(_) => panic!("expected local oauth answer"),
        }

        let rc_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/code/sessions")
            .body(empty_body())
            .unwrap();
        assert!(matches!(
            surface.local.serve("api.anthropic.com", rc_req).await,
            LocalServeOutcome::PassThrough(_)
        ));

        let prov_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header(PROVIDER_HEADER, "codex")
            .body(empty_body())
            .unwrap();
        assert!(matches!(
            surface.local.serve("api.anthropic.com", prov_req).await,
            LocalServeOutcome::PassThrough(_)
        ));

        surface.close();
    }
}
