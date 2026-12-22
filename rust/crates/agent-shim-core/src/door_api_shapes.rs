//! Unified control-plane, Remote Control, configuration, lifecycle, launch,
//! agent-trees, and event-stream JSON shapes, OpenAPI 3.2.0 schema rendering,
//! and input/output validation for the front door API (`control_api`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use serde_json::{Map as PlainMap, Value};
use trilean_json_shape::{
    Definitions, Draft, Kind, Map, SchemaOptions, Shape, ShapeDef, Value as ShapeValue, check,
    json_schema,
};

use crate::config_shapes::{
    Agent, Anchor, CategoryMap, CodexConfig, CredentialCache, CredentialEnv, CredentialFile,
    CredentialKeychain, CredentialLiteral, CredentialOp, DirectoryRule, EntryValue, IdentityGrant,
    IdentityLabel, IdentityTarget, Launch, ModelsLayer, Pool, PoolPreference, ProviderTarget,
    StoredName, ToolLogins,
};
use crate::resolve::conditions::shape_value;
use crate::runtime_shapes::{
    AgentTask, AgentTreeProblem, AgentWorkflowRun, CheckClaudeVersionSource,
    CheckConfigProfileDecisionSource, CheckCredentialSummary, CheckIdentityDecisionSource,
    CheckReport, FrontDoorState, IsoUtcDateTime, LiveTask, MergedAgentNode, PoolPickReport,
    ResetSchedule, UsageSnapshot,
};
use crate::statusline_shape::StatuslineLayer;

/// Worst-case UTF-16 code units fitting in `CONTROL_BODY_CAP_BYTES` (`10_485_760 / 6`).
pub const RC_COMPACT_INSTRUCTIONS_MAX_CHARS: usize = 10_485_760 / 6;
/// Worst-case UTF-16 code units fitting in `CONTROL_BODY_CAP_BYTES` for `rc.turn`.
pub const RC_TURN_TEXT_MAX_CHARS: usize = 10_485_760 / 6;
/// Maximum UTF-16 code units accepted by Claude Code's `/goal` command.
pub const RC_GOAL_CONDITION_MAX_CHARS: usize = 4_000;
/// Maximum wait timer accepted (`2^31 - 1` ms).
pub const RC_SESSION_COMMAND_MAX_WAIT_MS: u64 = 2_147_483_647;
/// Maximum retained events per page / subscriber buffer.
pub const DOOR_EVENT_BUFFER_EVENTS: usize = 100;
/// Statusline extra group name refused on control-plane profile writes.
const STATUSLINE_EXTRA_GROUP: &str = "extra";

// ===========================================================================
// Reusable small helpers & primitive wrappers
// ===========================================================================

/// Non-empty string field.
#[derive(Shape)]
#[serde(untagged)]
pub enum DoorNonEmptyStr {
    Text(#[shape(min_length = 1)] String),
}

/// Optional `false` literal or non-empty string (`false` clears the field).
#[derive(Shape)]
#[serde(untagged)]
pub enum StringOrFalse {
    Text(#[shape(min_length = 1)] String),
    Clear(#[shape(constant = false)] bool),
}

/// Optional `false` literal or string (`false` clears `description`).
#[derive(Shape)]
#[serde(untagged)]
pub enum AnyStringOrFalse {
    Text(String),
    Clear(#[shape(constant = false)] bool),
}

/// `label: IdentityLabel | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum LabelOrFalse {
    Label(IdentityLabel),
    Clear(#[shape(constant = false)] bool),
}

/// `extends: string(min=1)[] | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum StringListOrFalse {
    List(Vec<DoorNonEmptyStr>),
    Clear(#[shape(constant = false)] bool),
}

/// `anchors: Anchor[] (minItems=1) | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum AnchorsOrFalse {
    Anchors(#[shape(min_items = 1)] Vec<Anchor>),
    Clear(#[shape(constant = false)] bool),
}

/// `cache: CredentialCache | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum CacheOrFalse {
    Cache(CredentialCache),
    Clear(#[shape(constant = false)] bool),
}

/// `preference: PoolPreference | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum PreferenceOrFalse {
    Preference(PoolPreference),
    Clear(#[shape(constant = false)] bool),
}

/// `compactAtUtilisation: u32 (1..=100) | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum CompactUtilOrFalse {
    Util(#[shape(min = 1, max = 100)] u32),
    Clear(#[shape(constant = false)] bool),
}

/// `delay: duration | false`.
#[derive(Shape)]
#[serde(untagged)]
pub enum DurationOrFalse {
    Duration(#[shape(pattern = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$")] String),
    Clear(#[shape(constant = false)] bool),
}

/// Tool login surface names (`TOOL_SURFACES`).
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum DoorToolSurface {
    Design,
    ClaudeTest,
    Pages,
    Triggers,
    WebSearch,
    WebFetch,
}

// ===========================================================================
// Remote Control schemas (rcSchemas.ts & rcSlashCommandSchemas.ts)
// ===========================================================================

/// SDK `set_permission_mode` values.
#[derive(Shape)]
pub enum RcPermissionMode {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "acceptEdits")]
    AcceptEdits,
    #[serde(rename = "bypassPermissions")]
    BypassPermissions,
    #[serde(rename = "plan")]
    Plan,
    #[serde(rename = "dontAsk")]
    DontAsk,
    #[serde(rename = "auto")]
    Auto,
}

/// SDK `get_context_usage` detail levels.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum RcContextUsageDetail {
    Summary,
    Full,
}

/// SDK `read_file` encodings.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum RcReadFileEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    Base64,
}

/// Session-filtered query (`{ session? }`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionQuery {
    #[shape(min_length = 1)]
    pub session: Option<String>,
}

/// `rc.list` summary item.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionSummaryShape {
    pub id: String,
    #[serde(rename = "createdAt")]
    pub created_at: f64,
    #[serde(rename = "lastSeenAt")]
    pub last_seen_at: f64,
}

/// `rc.list` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcListOutput {
    pub sessions: Vec<RcSessionSummaryShape>,
}

/// String worker fact with observation timestamp.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcWorkerStringFact {
    pub value: String,
    #[serde(rename = "observedAt")]
    pub observed_at: f64,
}

/// Numeric worker fact with observation timestamp.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcWorkerNumberFact {
    pub value: f64,
    #[serde(rename = "observedAt")]
    pub observed_at: f64,
}

/// Option inside a pending `AskUserQuestion`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcQuestionOption {
    pub label: String,
    pub description: Option<String>,
}

/// Question item inside a pending `AskUserQuestion`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcPendingQuestion {
    pub question: String,
    pub header: Option<String>,
    #[serde(rename = "multiSelect")]
    pub multi_select: bool,
    pub options: Vec<RcQuestionOption>,
}

/// Pending control request summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcPendingRequestSummaryShape {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "requestId")]
    pub request_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub summary: String,
    pub questions: Option<Vec<RcPendingQuestion>>,
    #[shape(constant = true)]
    pub oversized: Option<bool>,
    pub unanswerable: Option<String>,
    #[serde(rename = "observedAt")]
    pub observed_at: f64,
}

/// Dropped pending request count entry.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcDroppedPending {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[shape(min = 1)]
    pub count: u64,
}

/// `rc.pending` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcPendingOutput {
    pub pending: Vec<RcPendingRequestSummaryShape>,
    pub dropped: Option<Vec<RcDroppedPending>>,
}

/// Server-reported session state when reachable.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcServerStateRead {
    pub status: String,
    #[serde(rename = "workerStatus")]
    pub worker_status: Option<String>,
    #[serde(rename = "connectionStatus")]
    pub connection_status: Option<String>,
}

/// Server state when unreachable/unknown.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcServerStateUnknown {
    pub reason: String,
}

/// Server-reported state (`kind = "read" | "unknown"`).
#[derive(Shape)]
#[serde(tag = "kind")]
pub enum RcServerStateShape {
    #[serde(rename = "read")]
    Read(RcServerStateRead),
    #[serde(rename = "unknown")]
    Unknown(RcServerStateUnknown),
}

/// Route for RC session commands (`goal*`, `compact*`, `turn`).
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum RcSessionCommandRouteShape {
    Supervised,
    Launched,
    SelfHosted,
}

/// Resolved command route branch.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionRouteAvailable {
    pub route: RcSessionCommandRouteShape,
    #[shape(min_items = 1)]
    pub warnings: Option<Vec<String>>,
}

/// JSON `null` unit shape.
#[derive(Shape)]
#[serde(untagged)]
pub enum JsonNull {
    Null,
}

/// Refused command route branch (`route: null`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionRouteRefused {
    pub route: JsonNull,
    pub refused: String,
}

/// `RcSessionRoute` output union.
#[derive(Shape)]
#[serde(untagged)]
pub enum RcSessionRouteShape {
    Available(RcSessionRouteAvailable),
    Refused(RcSessionRouteRefused),
}

/// Entry in `rc.status` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionStatusWithRouteShape {
    pub id: String,
    #[serde(rename = "createdAt")]
    pub created_at: f64,
    #[serde(rename = "lastSeenAt")]
    pub last_seen_at: f64,
    #[serde(rename = "workerState")]
    pub worker_state: Option<RcWorkerStringFact>,
    #[serde(rename = "workerIdleSeconds")]
    pub worker_idle_seconds: Option<RcWorkerNumberFact>,
    pub pending: Vec<RcPendingRequestSummaryShape>,
    pub identity: Option<String>,
    pub model: Option<String>,
    pub name: Option<String>,
    pub pid: Option<f64>,
    pub cwd: Option<String>,
    #[serde(rename = "pendingDropped")]
    #[shape(min = 1)]
    pub pending_dropped: Option<u64>,
    pub route: RcSessionRouteShape,
    #[serde(rename = "serverState")]
    pub server_state: RcServerStateShape,
}

/// `rc.status` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcStatusOutput {
    pub statuses: Vec<RcSessionStatusWithRouteShape>,
}

/// Loose envelope from upstream CCR client read stream.
#[derive(Shape)]
pub struct RcStreamEnvelopeShape {
    pub event_id: Option<String>,
    pub event_type: String,
    pub sequence_num: i64,
    pub source: String,
    pub payload: Option<ShapeValue>,
    pub created_at: Option<ShapeValue>,
}

/// `rc.subscribe` SSE event payload.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcStreamEventShape {
    pub session: String,
    pub envelope: RcStreamEnvelopeShape,
}

/// Single subscription window in `rate_limit_info` (loose).
#[derive(Shape)]
pub struct RcRateLimitWindowShape {
    pub utilization: Option<f64>,
    #[serde(rename = "resetsAt")]
    pub resets_at: Option<f64>,
}

/// `unifiedWindows` inside `rate_limit_info` (loose).
#[derive(Shape)]
pub struct RcUnifiedWindowsShape {
    pub five_hour: Option<RcRateLimitWindowShape>,
    pub seven_day: Option<RcRateLimitWindowShape>,
    pub seven_day_overage_included: Option<RcRateLimitWindowShape>,
}

/// `rate_limit_info` from a worker's `rate_limit_event` (loose).
#[derive(Shape)]
pub struct RcRateLimitInfoShape {
    pub status: String,
    #[serde(rename = "resetsAt")]
    pub resets_at: Option<f64>,
    #[serde(rename = "rateLimitType")]
    pub rate_limit_type: Option<String>,
    pub utilization: Option<f64>,
    #[serde(rename = "isUsingOverage")]
    pub is_using_overage: Option<bool>,
    #[serde(rename = "overageStatus")]
    pub overage_status: Option<String>,
    #[serde(rename = "overageResetsAt")]
    pub overage_resets_at: Option<f64>,
    #[serde(rename = "unifiedWindows")]
    pub unified_windows: Option<RcUnifiedWindowsShape>,
}

/// Live rate-limit observation (`usage.live`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcLiveRateLimitShape {
    pub session: String,
    #[serde(rename = "observedAt")]
    pub observed_at: f64,
    #[serde(rename = "rateLimit")]
    pub rate_limit: RcRateLimitInfoShape,
}

/// `rc.send` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSendInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub text: String,
}

/// Free-text selection object for `rc.answer`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcQuestionTextSelection {
    pub text: String,
}

/// One selection for a question option.
#[derive(Shape)]
#[serde(untagged)]
pub enum RcQuestionSelection {
    Label(#[shape(min_length = 1)] String),
    Index(#[shape(min = 1)] u64),
    FreeText(RcQuestionTextSelection),
}

/// Non-empty selection list for one question.
#[derive(Shape)]
#[serde(untagged)]
pub enum RcQuestionChoiceList {
    Selections(#[shape(min_items = 1)] Vec<RcQuestionSelection>),
}

/// `rc.answer` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcAnswerInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub request: String,
    pub approve: bool,
    pub text: Option<String>,
    #[shape(min_items = 1)]
    pub choices: Option<Vec<RcQuestionChoiceList>>,
}

/// Single-session ID input (`rc.interrupt`, `rc.keepAlive`, `rc.mcpStatus`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionOnlyInput {
    #[shape(min_length = 1)]
    pub session: String,
}

/// `rc.setModel` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSetModelInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub model: String,
}

/// `rc.setPermissionMode` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSetPermissionModeInput {
    #[shape(min_length = 1)]
    pub session: String,
    pub mode: RcPermissionMode,
}

/// `rc.endSession` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcEndSessionInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub reason: Option<String>,
}

/// `rc.archive` & `rc.unarchive` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionLifecycleInput {
    #[shape(min_length = 1)]
    pub session: String,
    pub force: Option<bool>,
}

/// `rc.archive` & `rc.unarchive` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionLifecycleOutput {
    pub session: String,
    pub before: RcServerStateShape,
    pub after: RcServerStateShape,
}

/// `rc.rename` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcRenameSessionInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub title: String,
}

/// `rc.rename` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcRenameSessionOutput {
    pub session: String,
    pub title: String,
}

/// `rc.getUsage` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGetUsageInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[serde(rename = "skipBehaviors")]
    pub skip_behaviors: Option<bool>,
}

/// `rc.getContextUsage` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGetContextUsageInput {
    #[shape(min_length = 1)]
    pub session: String,
    pub detail: Option<RcContextUsageDetail>,
}

/// `rc.readFile` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcReadFileInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub path: String,
    #[serde(rename = "maxBytes")]
    #[shape(min = 1)]
    pub max_bytes: Option<u64>,
    pub encoding: Option<RcReadFileEncoding>,
}

/// `rc.fileSuggestions` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcFileSuggestionsInput {
    #[shape(min_length = 1)]
    pub session: String,
    pub query: String,
}

/// `rc.mcpReconnect` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcMcpReconnectInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[serde(rename = "serverName")]
    #[shape(min_length = 1)]
    pub server_name: String,
}

/// `rc.mcpAuthenticate` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcMcpAuthenticateInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[serde(rename = "serverName")]
    #[shape(min_length = 1)]
    pub server_name: String,
    #[serde(rename = "redirectUri")]
    #[shape(min_length = 1)]
    pub redirect_uri: String,
}

/// `rc.mcpOAuthCallbackUrl` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcMcpOAuthCallbackUrlInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[serde(rename = "serverName")]
    #[shape(min_length = 1)]
    pub server_name: String,
    #[serde(rename = "callbackUrl")]
    #[shape(min_length = 1)]
    pub callback_url: String,
}

/// `rc.teleport` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcTeleportInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub marker: String,
}

/// Write output (`rc.send`, `rc.keepAlive`, `rc.teleport`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcWriteOutput {
    pub session: String,
    #[serde(rename = "sequenceNums")]
    pub sequence_nums: Vec<f64>,
}

/// Control request output (`rc.interrupt`, `rc.setModel`, etc.).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcControlWriteOutput {
    pub session: String,
    pub request: String,
    #[serde(rename = "sequenceNums")]
    pub sequence_nums: Vec<f64>,
}

/// `rc.answer` output (identical structure, distinct schema ref).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcAnswerOutput {
    pub session: String,
    pub request: String,
    #[serde(rename = "sequenceNums")]
    pub sequence_nums: Vec<f64>,
}

/// `rc.goalGet`, `rc.goalClear`, `rc.compact` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGoalSessionInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[serde(rename = "waitMs")]
    #[shape(min = 1, max = 2147483647)]
    pub wait_ms: Option<u64>,
}

/// `rc.goalSet` input (trim/length/single-line enforced via validation refinement).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGoalSetInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub condition: String,
    #[serde(rename = "waitMs")]
    #[shape(min = 1, max = 2147483647)]
    pub wait_ms: Option<u64>,
}

/// `rc.compactWithInstructions` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcCompactWithInstructionsInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1)]
    pub instructions: String,
    #[serde(rename = "waitMs")]
    #[shape(min = 1, max = 2147483647)]
    pub wait_ms: Option<u64>,
}

/// `rc.turn` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcTurnInput {
    #[shape(min_length = 1)]
    pub session: String,
    #[shape(min_length = 1, max_length_utf16 = 1747626)]
    pub text: String,
    #[serde(rename = "waitMs")]
    #[shape(min = 1, max = 2147483647)]
    pub wait_ms: Option<u64>,
}

/// Transcript goal state object.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGoalValue {
    pub condition: String,
    #[shape(min = 0)]
    pub iterations: u64,
    #[serde(rename = "lastCheck")]
    pub last_check: Option<String>,
}

/// `RcGoalValue | null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum NullableRcGoalValue {
    Goal(RcGoalValue),
    Null,
}

/// `string | null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum DoorNullableString {
    Text(String),
    Null,
}

/// `rc.goalGet` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGoalGetOutput {
    pub session: String,
    pub route: RcSessionCommandRouteShape,
    #[shape(min_items = 1)]
    pub warnings: Option<Vec<String>>,
    pub goal: NullableRcGoalValue,
}

/// `rc.goalSet` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGoalSetOutput {
    pub session: String,
    pub route: RcSessionCommandRouteShape,
    #[shape(min_items = 1)]
    pub warnings: Option<Vec<String>>,
    pub condition: String,
    pub superseded: DoorNullableString,
}

/// `rc.goalClear` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcGoalClearOutput {
    pub session: String,
    pub route: RcSessionCommandRouteShape,
    #[shape(min_items = 1)]
    pub warnings: Option<Vec<String>>,
    pub cleared: DoorNullableString,
}

/// `rc.turn` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcTurnOutput {
    pub session: String,
    pub route: RcSessionCommandRouteShape,
    #[shape(min_items = 1)]
    pub warnings: Option<Vec<String>>,
    pub uuid: String,
}

/// `rc.compact` & `rc.compactWithInstructions` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcCompactOutput {
    pub session: String,
    pub route: RcSessionCommandRouteShape,
    #[shape(min_items = 1)]
    pub warnings: Option<Vec<String>>,
    pub trigger: String,
    #[serde(rename = "preTokens")]
    pub pre_tokens: Option<f64>,
    #[serde(rename = "postTokens")]
    pub post_tokens: Option<f64>,
}

// ===========================================================================
// RC session event log schemas (rcEventLog.ts)
// ===========================================================================

/// Reason a tracked session ended.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum RcSessionEndReason {
    Expired,
    Archived,
    Conflict,
}

/// Reason a pending control request retired.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum RcPendingRetireReason {
    Answered,
    Withdrawn,
    WorkerStopped,
    SessionEnded,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcEventSessionAppeared {
    pub cursor: String,
    #[shape(min = 1)]
    pub sequence: u64,
    pub session: String,
    pub at: f64,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcEventSessionEnded {
    pub cursor: String,
    #[shape(min = 1)]
    pub sequence: u64,
    pub reason: RcSessionEndReason,
    pub session: String,
    pub at: f64,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcEventWorkerState {
    pub cursor: String,
    #[shape(min = 1)]
    pub sequence: u64,
    pub state: String,
    pub previous: Option<String>,
    pub session: String,
    pub at: f64,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcEventPendingBorn {
    pub cursor: String,
    #[shape(min = 1)]
    pub sequence: u64,
    #[serde(rename = "requestId")]
    pub request_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub summary: String,
    pub session: String,
    pub at: f64,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcEventPendingRetired {
    pub cursor: String,
    #[shape(min = 1)]
    pub sequence: u64,
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub reason: RcPendingRetireReason,
    pub session: String,
    pub at: f64,
}

/// One stamped entry in the RC session event log.
#[derive(Shape)]
#[serde(tag = "kind")]
pub enum RcSessionEventShape {
    #[serde(rename = "session-appeared")]
    SessionAppeared(RcEventSessionAppeared),
    #[serde(rename = "session-ended")]
    SessionEnded(RcEventSessionEnded),
    #[serde(rename = "worker-state")]
    WorkerState(RcEventWorkerState),
    #[serde(rename = "pending-born")]
    PendingBorn(RcEventPendingBorn),
    #[serde(rename = "pending-retired")]
    PendingRetired(RcEventPendingRetired),
}

/// `rcSessions.events` query input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionEventsStreamInput {
    #[shape(min_length = 1)]
    pub since: Option<String>,
    #[shape(min_length = 1)]
    pub session: Option<String>,
}

/// `rcSessions.eventsPage` input (default `limit` 100, max 100).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionEventsPageInput {
    #[shape(min_length = 1)]
    pub since: Option<String>,
    #[shape(min_length = 1)]
    pub session: Option<String>,
    #[shape(default_value = 100, min = 1, max = 100)]
    pub limit: Option<u64>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionEventsOkBody {
    pub events: Vec<RcSessionEventShape>,
    pub cursor: String,
    pub more: bool,
    pub head: String,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RcSessionEventsExpiredBody {
    pub message: String,
    pub head: String,
}

/// `rcSessions.eventsPage` output.
#[derive(Shape)]
#[serde(tag = "status")]
pub enum RcSessionEventsReadOutput {
    #[serde(rename = "ok")]
    Ok(RcSessionEventsOkBody),
    #[serde(rename = "expired")]
    Expired(RcSessionEventsExpiredBody),
}

// ===========================================================================
// Control plane schemas (controlSchemas.ts, launchSchemas.ts, agentTreesApi.ts, eventSchemas.ts)
// ===========================================================================

/// `usage.list` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageListOutput {
    pub snapshots: Vec<UsageSnapshot>,
}

/// `usage.effectiveWindow` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageWindowsInput {
    #[shape(min_length = 1)]
    pub identity: String,
    #[shape(min_length = 1)]
    pub provider: Option<String>,
}

/// Effective window snapshot.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct EffectiveWindowShape {
    pub reset: bool,
    pub utilization: Option<f64>,
    #[serde(rename = "resetsAtMs")]
    pub resets_at_ms: Option<f64>,
    pub status: Option<String>,
}

/// `usage.effectiveWindow` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageWindowsOutput {
    pub identity: String,
    pub provider: String,
    #[serde(rename = "observedAt")]
    pub observed_at: Option<IsoUtcDateTime>,
    #[serde(rename = "fiveHour")]
    pub five_hour: Option<EffectiveWindowShape>,
    #[serde(rename = "sevenDay")]
    pub seven_day: Option<EffectiveWindowShape>,
}

/// `usage.live` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageLiveOutput {
    pub latest: Option<RcLiveRateLimitShape>,
    pub sessions: Vec<RcLiveRateLimitShape>,
}

/// `frontdoor` session status item.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FrontDoorSessionStatusShape {
    #[shape(min = 1)]
    pub pid: u64,
    #[serde(rename = "startedAt")]
    pub started_at: f64,
    pub alive: bool,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct HeadroomSocketOk {
    #[serde(rename = "socketPath")]
    pub socket_path: String,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct HeadroomSocketRefused {
    pub refused: String,
}

/// Verified or refused headroom UDS target.
#[derive(Shape)]
#[serde(untagged)]
pub enum HeadroomSocketTargetShape {
    Ok(HeadroomSocketOk),
    Refused(HeadroomSocketRefused),
}

/// `frontdoor.status` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FrontDoorStatusOutput {
    pub state: FrontDoorState,
    #[serde(rename = "supervisorAlive")]
    pub supervisor_alive: bool,
    pub draining: Vec<u64>,
    pub sessions: Vec<FrontDoorSessionStatusShape>,
    #[serde(rename = "headroomSocket")]
    pub headroom_socket: Option<HeadroomSocketTargetShape>,
    #[serde(rename = "logPath")]
    pub log_path: String,
    #[serde(rename = "logExists")]
    pub log_exists: bool,
}

/// `frontdoor.sessions` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FrontDoorSessionsOutput {
    pub sessions: Vec<FrontDoorSessionStatusShape>,
}

/// `frontdoor.refreshCatalogues` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FrontDoorRefreshCataloguesOutput {
    #[shape(constant = true)]
    pub requested: bool,
}

/// `frontdoor.restart` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FrontDoorRestartOutput {
    #[shape(constant = "restarting")]
    pub action: String,
    #[serde(rename = "previousPid")]
    #[shape(min = 1)]
    pub previous_pid: u64,
}

/// `check.run` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckRunInput {
    #[shape(min_length = 1)]
    pub path: String,
    #[shape(min_length = 1)]
    pub identity: Option<String>,
}

/// `pool.pick` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PoolPickInput {
    #[shape(min_length = 1)]
    pub pool: String,
    #[shape(min_length = 1)]
    pub path: String,
}

/// Doctor report section names (`DOCTOR_SECTIONS`).
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum DoorDoctorSection {
    AmbientCredential,
    BinaryDiscovery,
    ClaudeShim,
    PathResolution,
    LegacyName,
    ConfigProfile,
    Identity,
    SignIn,
    FarmLinks,
    Pool,
    Provider,
    Keychain,
    DirectoryRules,
    GlobalConfig,
    CategoriesLocal,
    ActiveIdentity,
    Headroom,
    Frontdoor,
    Models,
    RouteOverrides,
}

/// Doctor report finding severity (`DOCTOR_SEVERITIES`).
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum DoorDoctorSeverity {
    Pass,
    Warn,
    Fail,
}

/// Single doctor finding.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct DoorDoctorFinding {
    pub section: DoorDoctorSection,
    pub subject: Option<String>,
    pub severity: DoorDoctorSeverity,
    pub message: String,
}

/// `doctor.run` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct DoctorRunOutput {
    pub ok: bool,
    pub findings: Vec<DoorDoctorFinding>,
}

/// `update.check` action vocabulary.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum UpdateCheckAction {
    Current,
    Available,
    Updated,
}

/// `update.check` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UpdateCheckOutput {
    pub current: String,
    pub latest: String,
    pub action: UpdateCheckAction,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexSignInNone {}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexSignInSignedIn {
    pub email: Option<String>,
    #[serde(rename = "planScope")]
    pub plan_scope: bool,
    #[serde(rename = "accessTokenExpiresAt")]
    pub access_token_expires_at: f64,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexSignInUnreadable {
    pub message: String,
}

/// `codex.status` sign-in state union.
#[derive(Shape)]
#[serde(tag = "state")]
pub enum CodexSignInShape {
    #[serde(rename = "none")]
    None(CodexSignInNone),
    #[serde(rename = "signed-in")]
    SignedIn(CodexSignInSignedIn),
    #[serde(rename = "unreadable")]
    Unreadable(CodexSignInUnreadable),
}

/// `codex.status` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexStatusOutput {
    #[serde(rename = "signIn")]
    pub sign_in: CodexSignInShape,
    #[serde(rename = "codexProviders")]
    pub codex_providers: Vec<String>,
}

/// `codex.logout` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexLogoutOutput {
    #[serde(rename = "hadGrant")]
    pub had_grant: bool,
    pub revoked: bool,
}

/// `launch.resolve` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchResolveInput {
    #[shape(min_length = 1)]
    pub path: String,
    pub argv: Option<Vec<String>>,
    pub env: Option<Map<String>>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchMovedOff {
    pub identity: String,
    pub reason: String,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchPoolDecision {
    pub name: String,
    pub reasons: Vec<String>,
    pub provider: Option<String>,
    #[serde(rename = "movedOff")]
    pub moved_off: Option<LaunchMovedOff>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchDecision {
    pub identity: Option<String>,
    #[serde(rename = "identityId")]
    pub identity_id: Option<String>,
    #[serde(rename = "identitySource")]
    pub identity_source: CheckIdentityDecisionSource,
    pub pool: Option<LaunchPoolDecision>,
    #[serde(rename = "configDirEscapeHatch")]
    pub config_dir_escape_hatch: bool,
    #[serde(rename = "configDir")]
    pub config_dir: Option<String>,
    #[serde(rename = "configProfile")]
    pub config_profile: Option<String>,
    #[serde(rename = "configProfileSource")]
    pub config_profile_source: CheckConfigProfileDecisionSource,
    pub provider: Option<String>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchFlagsShape {
    #[serde(rename = "skipPermissions")]
    pub skip_permissions: bool,
    #[serde(rename = "remoteControl")]
    pub remote_control: bool,
    pub headroom: bool,
    #[serde(rename = "trackUsage")]
    pub track_usage: bool,
    pub pause: bool,
    pub explain: bool,
    #[serde(rename = "delayMs")]
    pub delay_ms: f64,
    #[serde(rename = "proxyBypass")]
    pub proxy_bypass: Vec<String>,
    pub statusline: Option<StatuslineLayer>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchClaudeVersion {
    pub version: String,
    pub source: CheckClaudeVersionSource,
}

#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum LaunchCredentialSubject {
    Provider,
    Identity,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchCredentialSummary {
    pub subject: LaunchCredentialSubject,
    pub name: String,
    pub summary: CheckCredentialSummary,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchRouting {
    #[serde(rename = "frontDoor")]
    pub front_door: bool,
    pub headroom: bool,
}

/// `launch.resolve` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchResolveOutput {
    pub decision: LaunchDecision,
    pub flags: LaunchFlagsShape,
    #[serde(rename = "claudeVersion")]
    pub claude_version: Option<LaunchClaudeVersion>,
    pub bin: String,
    pub args: Vec<String>,
    pub credential: Option<LaunchCredentialSummary>,
    pub routing: LaunchRouting,
    pub environment: Vec<String>,
    pub warnings: Vec<String>,
}

/// `agentTrees.list` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentTreesListInput {
    pub identity: Option<String>,
    pub all: Option<bool>,
}

/// Single session item returned by `agentTrees.list`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentSessionSummaryShape {
    pub project: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub superseded: bool,
    pub entry: String,
    #[serde(rename = "agentCount")]
    #[shape(min = 0)]
    pub agent_count: u64,
    #[serde(rename = "workflowRunCount")]
    #[shape(min = 0)]
    pub workflow_run_count: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: Option<IsoUtcDateTime>,
    pub identities: Vec<String>,
}

/// `agentTrees.show` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentTreesShowInput {
    #[shape(min_length = 1)]
    pub session: String,
    pub identity: Option<String>,
}

/// `agentTrees.show` output.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentTreesShowOutput {
    pub identities: Vec<String>,
    pub project: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub superseded: bool,
    pub agents: Vec<MergedAgentNode>,
    pub tasks: Vec<AgentTask>,
    #[serde(rename = "workflowRuns")]
    pub workflow_runs: Vec<AgentWorkflowRun>,
    pub problems: Vec<AgentTreeProblem>,
    #[serde(rename = "remoteSessions")]
    pub remote_sessions: Vec<String>,
    #[serde(rename = "liveOnly")]
    pub live_only: Vec<LiveTask>,
}

/// `events.subscribe` query input (`sources` optional; non-empty when present).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct DoorEventSourceQuery {
    #[shape(min_items = 1)]
    pub sources: Option<Vec<DoorNonEmptyStr>>,
}

/// `events.subscribe` SSE payload.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct DoorEventShape {
    #[shape(min_length = 1)]
    pub source: String,
    #[shape(min = 1)]
    pub sequence: u64,
    pub payload: ShapeValue,
}

// ===========================================================================
// Configuration API schemas (configSchemas.ts)
// ===========================================================================

/// Credential sources allowed over the remote control API (excludes `command`).
#[derive(Shape)]
#[serde(untagged)]
pub enum RemoteCredentialSource {
    Env(CredentialEnv),
    File(CredentialFile),
    Op(CredentialOp),
    Keychain(CredentialKeychain),
    Literal(CredentialLiteral),
}

/// Credential patch block (`identity.set` / `provider.set`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct IdentityCredentialWrite {
    #[shape(min_items = 1)]
    pub sources: Option<Vec<RemoteCredentialSource>>,
    pub target: Option<IdentityTarget>,
    pub cache: Option<CacheOrFalse>,
}

/// `identity.credential` replacement (`credential | false`).
#[derive(Shape)]
#[serde(untagged)]
pub enum IdentityCredentialOrFalse {
    Clear(#[shape(constant = false)] bool),
    Write(IdentityCredentialWrite),
}

/// Provider credential block with required `sources` (`provider.add`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ProviderCredentialAddWrite {
    #[shape(min_items = 1)]
    pub sources: Vec<RemoteCredentialSource>,
    pub target: Option<ProviderTarget>,
    pub cache: Option<CacheOrFalse>,
}

/// Provider credential patch block (`provider.set`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ProviderCredentialSetWrite {
    #[shape(min_items = 1)]
    pub sources: Option<Vec<RemoteCredentialSource>>,
    pub target: Option<ProviderTarget>,
    pub cache: Option<CacheOrFalse>,
}

/// Identity stored view returned by `config.identity.add` / `set`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigIdentityValue {
    pub agent: Option<Agent>,
    pub name: String,
    pub label: Option<String>,
    #[serde(rename = "defaultConfigProfile")]
    pub default_config_profile: Option<String>,
    pub provider: Option<String>,
    #[serde(rename = "allowAmbientCredential")]
    pub allow_ambient_credential: bool,
    pub credential: Option<CheckCredentialSummary>,
    pub anchors: Option<Vec<Anchor>>,
    pub grants: Option<Vec<IdentityGrant>>,
    #[serde(rename = "toolLogins")]
    pub tool_logins: Option<ToolLogins>,
}

/// Profile stored view without `$schema` returned by `config.profile.add` / `set`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProfileValue {
    pub categories: Option<CategoryMap>,
    pub entries: Option<Map<EntryValue>>,
    pub models: Option<ModelsLayer>,
    pub description: Option<String>,
    pub extends: Option<Vec<StoredName>>,
    pub launch: Option<Launch>,
}

/// Provider stored view returned by `config.provider.add` / `set`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProviderValue {
    pub name: String,
    pub kind: DoorProviderKind,
    #[serde(rename = "displayName")]
    pub display_name: String,
    #[serde(rename = "baseUrl")]
    pub base_url: Option<String>,
    pub codex: Option<CodexConfig>,
    pub credential: Option<CheckCredentialSummary>,
    pub env: Option<Map<String>>,
}

/// Provider kinds (`PROVIDER_KINDS`).
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum DoorProviderKind {
    Http,
    Codex,
    Antigravity,
    Router,
}

/// Simple `{ name: string(min=1) }` input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigNameInput {
    #[shape(min_length = 1)]
    pub name: String,
}

/// `{ name: string(min=1), confirm: bool }` removal input.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigNameConfirmInput {
    #[shape(min_length = 1)]
    pub name: String,
    pub confirm: bool,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigIdentityAddInput {
    #[shape(min_length = 1)]
    pub name: String,
    #[serde(rename = "keepKeychainLogin")]
    pub keep_keychain_login: Option<bool>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigToolLoginEntry {
    pub surface: DoorToolSurface,
    #[shape(min_length = 1)]
    pub lender: String,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigIdentitySetInput {
    #[shape(min_length = 1)]
    pub name: String,
    pub label: Option<LabelOrFalse>,
    #[serde(rename = "defaultConfigProfile")]
    pub default_config_profile: Option<StringOrFalse>,
    pub provider: Option<StringOrFalse>,
    #[serde(rename = "allowAmbientCredential")]
    pub allow_ambient_credential: Option<bool>,
    pub credential: Option<IdentityCredentialOrFalse>,
    pub anchors: Option<AnchorsOrFalse>,
    #[serde(rename = "toolLogin")]
    pub tool_login: Option<Vec<ConfigToolLoginEntry>>,
    #[serde(rename = "clearToolLogin")]
    pub clear_tool_login: Option<Vec<DoorToolSurface>>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProfileAddInput {
    #[shape(min_length = 1)]
    pub name: String,
    pub extends: Option<Vec<DoorNonEmptyStr>>,
    pub description: Option<String>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigStatuslinePatch {
    pub set: Option<Map<ShapeValue>>,
    pub unset: Option<Vec<String>>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProfileLaunchPatch {
    #[serde(rename = "skipPermissions")]
    pub skip_permissions: Option<bool>,
    #[serde(rename = "remoteControl")]
    pub remote_control: Option<bool>,
    pub headroom: Option<bool>,
    #[serde(rename = "trackUsage")]
    pub track_usage: Option<bool>,
    pub provider: Option<StringOrFalse>,
    #[serde(rename = "claudeVersion")]
    pub claude_version: Option<StringOrFalse>,
    pub delay: Option<DurationOrFalse>,
    pub pause: Option<bool>,
    pub explain: Option<bool>,
    #[serde(rename = "proxyBypass")]
    pub proxy_bypass: Option<StringListOrFalse>,
    pub statusline: Option<ConfigStatuslinePatch>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProfileSetInput {
    #[shape(min_length = 1)]
    pub name: String,
    pub category: Option<Map<bool>>,
    pub entry: Option<Map<bool>>,
    pub extends: Option<StringListOrFalse>,
    pub description: Option<AnyStringOrFalse>,
    pub launch: Option<ConfigProfileLaunchPatch>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigPoolAddInput {
    #[shape(min_length = 1)]
    pub name: String,
    #[shape(min_items = 1)]
    pub identities: Vec<DoorNonEmptyStr>,
    pub preference: Option<PoolPreference>,
    #[serde(rename = "resumeOnLimit")]
    pub resume_on_limit: Option<bool>,
    #[serde(rename = "compactBeforeLimit")]
    pub compact_before_limit: Option<bool>,
    #[serde(rename = "compactAtUtilisation")]
    #[shape(min = 1, max = 100)]
    pub compact_at_utilisation: Option<u32>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigPoolSetInput {
    #[shape(min_length = 1)]
    pub name: String,
    #[shape(min_items = 1)]
    pub identities: Option<Vec<DoorNonEmptyStr>>,
    pub preference: Option<PreferenceOrFalse>,
    #[serde(rename = "resumeOnLimit")]
    pub resume_on_limit: Option<bool>,
    #[serde(rename = "compactBeforeLimit")]
    pub compact_before_limit: Option<bool>,
    #[serde(rename = "compactAtUtilisation")]
    pub compact_at_utilisation: Option<CompactUtilOrFalse>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProviderAddInput {
    #[shape(min_length = 1)]
    pub name: String,
    pub kind: Option<DoorProviderKind>,
    #[serde(rename = "displayName")]
    #[shape(min_length = 1)]
    pub display_name: String,
    #[serde(rename = "baseUrl")]
    #[shape(min_length = 1)]
    pub base_url: Option<String>,
    pub credential: ProviderCredentialAddWrite,
    pub codex: Option<CodexConfig>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProviderSetInput {
    #[shape(min_length = 1)]
    pub name: String,
    #[serde(rename = "displayName")]
    #[shape(min_length = 1)]
    pub display_name: Option<String>,
    #[serde(rename = "baseUrl")]
    #[shape(min_length = 1)]
    pub base_url: Option<String>,
    pub credential: Option<ProviderCredentialSetWrite>,
    pub codex: Option<CodexConfig>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRuleAddInput {
    #[shape(min_length = 1)]
    pub path: String,
    #[serde(rename = "configProfile")]
    #[shape(min_length = 1)]
    pub config_profile: Option<String>,
    #[shape(min_length = 1)]
    pub identity: Option<String>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRuleSetInput {
    #[shape(min_length = 1)]
    pub path: String,
    #[serde(rename = "configProfile")]
    pub config_profile: Option<StringOrFalse>,
    pub identity: Option<StringOrFalse>,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRuleRemoveInput {
    #[shape(min_length = 1)]
    pub path: String,
    pub confirm: bool,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RouteScopeGlobal {
    #[shape(constant = "global")]
    pub kind: String,
}

#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum RouteNamedScopeKind {
    Session,
    Identity,
    Provider,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RouteScopeNamed {
    pub kind: RouteNamedScopeKind,
    #[shape(min_length = 1)]
    pub name: String,
}

#[derive(Shape)]
#[serde(untagged)]
pub enum RouteScopeInput {
    Global(RouteScopeGlobal),
    Named(RouteScopeNamed),
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRouteSetInput {
    pub scope: RouteScopeInput,
    #[shape(min_length = 1)]
    pub model: String,
    #[shape(min_length = 1)]
    pub target: String,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRouteValue {
    pub scope: String,
    pub model: String,
    pub target: String,
}

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRouteRemoveInput {
    pub scope: RouteScopeInput,
    #[shape(min_length = 1)]
    pub model: String,
    pub confirm: bool,
}

// Config mutation outputs
macro_rules! config_outputs {
    ($(($struct_name:ident, $action:literal, $kind:literal, $value_ty:ty)),* $(,)?) => {
        $(
            #[derive(Shape)]
            #[serde(deny_unknown_fields)]
            pub struct $struct_name {
                #[shape(constant = $action)]
                pub action: String,
                #[shape(constant = $kind)]
                pub kind: String,
                pub name: String,
                pub value: $value_ty,
            }
        )*
    };
}

macro_rules! config_unit_outputs {
    ($(($struct_name:ident, $action:literal, $kind:literal)),* $(,)?) => {
        $(
            #[derive(Shape)]
            #[serde(deny_unknown_fields)]
            pub struct $struct_name {
                #[shape(constant = $action)]
                pub action: String,
                #[shape(constant = $kind)]
                pub kind: String,
                pub name: String,
            }
        )*
    };
}

config_outputs!(
    (
        ConfigIdentityAddOutput,
        "created",
        "identity",
        ConfigIdentityValue
    ),
    (
        ConfigIdentitySetOutput,
        "updated",
        "identity",
        ConfigIdentityValue
    ),
    (
        ConfigProfileAddOutput,
        "created",
        "profile",
        ConfigProfileValue
    ),
    (
        ConfigProfileSetOutput,
        "updated",
        "profile",
        ConfigProfileValue
    ),
    (ConfigPoolAddOutput, "created", "pool", Pool),
    (ConfigPoolSetOutput, "updated", "pool", Pool),
    (
        ConfigProviderAddOutput,
        "created",
        "provider",
        ConfigProviderValue
    ),
    (
        ConfigProviderSetOutput,
        "updated",
        "provider",
        ConfigProviderValue
    ),
    (ConfigRuleAddOutput, "created", "rule", DirectoryRule),
    (ConfigRuleSetOutput, "updated", "rule", DirectoryRule),
    (ConfigRouteSetOutput, "updated", "route", ConfigRouteValue),
);

config_unit_outputs!(
    (ConfigIdentityRemoveOutput, "removed", "identity"),
    (ConfigIdentityUseOutput, "selected", "identity"),
    (ConfigProfileRemoveOutput, "removed", "profile"),
    (ConfigProfileUseOutput, "selected", "profile"),
    (ConfigPoolRemoveOutput, "removed", "pool"),
    (ConfigPoolUseOutput, "selected", "pool"),
    (ConfigProviderRemoveOutput, "removed", "provider"),
    (ConfigRuleRemoveOutput, "removed", "rule"),
);

#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigRouteRemoveOutput {
    #[shape(constant = "removed")]
    pub action: String,
    #[shape(constant = "route")]
    pub kind: String,
    pub name: String,
    pub removed: Vec<String>,
}

// ===========================================================================
// Registry of all door API shapes
// ===========================================================================

/// Identifier for every input, output, and stream schema in the front door API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DoorApiShapeId {
    // Inputs
    RcSessionQuery,
    RcSendInput,
    RcAnswerInput,
    RcSessionOnlyInput,
    RcSetModelInput,
    RcSetPermissionModeInput,
    RcEndSessionInput,
    RcSessionLifecycleInput,
    RcRenameSessionInput,
    RcGetUsageInput,
    RcGetContextUsageInput,
    RcReadFileInput,
    RcFileSuggestionsInput,
    RcMcpReconnectInput,
    RcMcpAuthenticateInput,
    RcMcpOAuthCallbackUrlInput,
    RcTeleportInput,
    RcGoalSessionInput,
    RcGoalSetInput,
    RcCompactWithInstructionsInput,
    RcTurnInput,
    RcSessionEventsStreamInput,
    RcSessionEventsPageInput,
    UsageWindowsInput,
    CheckRunInput,
    PoolPickInput,
    LaunchResolveInput,
    AgentTreesListInput,
    AgentTreesShowInput,
    DoorEventSourceQuery,
    ConfigNameInput,
    ConfigNameConfirmInput,
    ConfigIdentityAddInput,
    ConfigIdentitySetInput,
    ConfigProfileAddInput,
    ConfigProfileSetInput,
    ConfigPoolAddInput,
    ConfigPoolSetInput,
    ConfigProviderAddInput,
    ConfigProviderSetInput,
    ConfigRuleAddInput,
    ConfigRuleSetInput,
    ConfigRuleRemoveInput,
    ConfigRouteSetInput,
    ConfigRouteRemoveInput,

    // Outputs & SSE events
    RcListOutput,
    RcStatusOutput,
    RcPendingOutput,
    RcWriteOutput,
    RcControlWriteOutput,
    RcAnswerOutput,
    RcSessionLifecycleOutput,
    RcRenameSessionOutput,
    RcGoalGetOutput,
    RcGoalSetOutput,
    RcGoalClearOutput,
    RcCompactOutput,
    RcTurnOutput,
    RcStreamEvent,
    RcSessionEvent,
    RcSessionEventsReadOutput,
    UsageListOutput,
    ResetSchedule,
    UsageWindowsOutput,
    UsageLiveOutput,
    FrontDoorStatusOutput,
    FrontDoorSessionsOutput,
    FrontDoorRefreshCataloguesOutput,
    FrontDoorRestartOutput,
    CheckReport,
    DoctorRunOutput,
    PoolPickReport,
    UpdateCheckOutput,
    CodexStatusOutput,
    CodexLogoutOutput,
    LaunchResolveOutput,
    AgentTreesListOutput,
    AgentTreesShowOutput,
    DoorEvent,
    ConfigIdentityAddOutput,
    ConfigIdentitySetOutput,
    ConfigIdentityRemoveOutput,
    ConfigIdentityUseOutput,
    ConfigProfileAddOutput,
    ConfigProfileSetOutput,
    ConfigProfileRemoveOutput,
    ConfigProfileUseOutput,
    ConfigPoolAddOutput,
    ConfigPoolSetOutput,
    ConfigPoolRemoveOutput,
    ConfigPoolUseOutput,
    ConfigProviderAddOutput,
    ConfigProviderSetOutput,
    ConfigProviderRemoveOutput,
    ConfigRuleAddOutput,
    ConfigRuleSetOutput,
    ConfigRuleRemoveOutput,
    ConfigRouteSetOutput,
    ConfigRouteRemoveOutput,
}

struct CompiledShape {
    definitions: Definitions,
    root: ShapeDef,
    root_name: &'static str,
    openapi_schema: Value,
}

fn compile_shape<T: Shape>(root_name: &'static str) -> CompiledShape {
    let definitions = Definitions::of::<T>();
    let root = T::definition();
    let openapi_schema = render_openapi_schema(&root, root_name, &definitions);
    CompiledShape {
        definitions,
        root,
        root_name,
        openapi_schema,
    }
}

fn compile_agent_trees_list_output() -> CompiledShape {
    let definitions = Definitions::of::<AgentSessionSummaryShape>();
    let root = ShapeDef::new(Kind::Array {
        prefix: Vec::new(),
        items: Box::new(AgentSessionSummaryShape::reference()),
        min_items: None,
        max_items: None,
        unique: false,
    });
    let openapi_schema = render_openapi_schema(&root, "AgentTreesListOutput", &definitions);
    CompiledShape {
        definitions,
        root,
        root_name: "AgentTreesListOutput",
        openapi_schema,
    }
}

fn compiled(id: DoorApiShapeId) -> &'static CompiledShape {
    macro_rules! lazy_shape {
        ($ty:ty, $name:expr) => {{
            static CACHE: LazyLock<CompiledShape> = LazyLock::new(|| compile_shape::<$ty>($name));
            &*CACHE
        }};
    }
    match id {
        DoorApiShapeId::RcSessionQuery => lazy_shape!(RcSessionQuery, "RcSessionQuery"),
        DoorApiShapeId::RcSendInput => lazy_shape!(RcSendInput, "RcSendInput"),
        DoorApiShapeId::RcAnswerInput => lazy_shape!(RcAnswerInput, "RcAnswerInput"),
        DoorApiShapeId::RcSessionOnlyInput => lazy_shape!(RcSessionOnlyInput, "RcSessionOnlyInput"),
        DoorApiShapeId::RcSetModelInput => lazy_shape!(RcSetModelInput, "RcSetModelInput"),
        DoorApiShapeId::RcSetPermissionModeInput => {
            lazy_shape!(RcSetPermissionModeInput, "RcSetPermissionModeInput")
        }
        DoorApiShapeId::RcEndSessionInput => lazy_shape!(RcEndSessionInput, "RcEndSessionInput"),
        DoorApiShapeId::RcSessionLifecycleInput => {
            lazy_shape!(RcSessionLifecycleInput, "RcSessionLifecycleInput")
        }
        DoorApiShapeId::RcRenameSessionInput => {
            lazy_shape!(RcRenameSessionInput, "RcRenameSessionInput")
        }
        DoorApiShapeId::RcGetUsageInput => lazy_shape!(RcGetUsageInput, "RcGetUsageInput"),
        DoorApiShapeId::RcGetContextUsageInput => {
            lazy_shape!(RcGetContextUsageInput, "RcGetContextUsageInput")
        }
        DoorApiShapeId::RcReadFileInput => lazy_shape!(RcReadFileInput, "RcReadFileInput"),
        DoorApiShapeId::RcFileSuggestionsInput => {
            lazy_shape!(RcFileSuggestionsInput, "RcFileSuggestionsInput")
        }
        DoorApiShapeId::RcMcpReconnectInput => {
            lazy_shape!(RcMcpReconnectInput, "RcMcpReconnectInput")
        }
        DoorApiShapeId::RcMcpAuthenticateInput => {
            lazy_shape!(RcMcpAuthenticateInput, "RcMcpAuthenticateInput")
        }
        DoorApiShapeId::RcMcpOAuthCallbackUrlInput => {
            lazy_shape!(RcMcpOAuthCallbackUrlInput, "RcMcpOAuthCallbackUrlInput")
        }
        DoorApiShapeId::RcTeleportInput => lazy_shape!(RcTeleportInput, "RcTeleportInput"),
        DoorApiShapeId::RcGoalSessionInput => lazy_shape!(RcGoalSessionInput, "RcGoalSessionInput"),
        DoorApiShapeId::RcGoalSetInput => lazy_shape!(RcGoalSetInput, "RcGoalSetInput"),
        DoorApiShapeId::RcCompactWithInstructionsInput => {
            lazy_shape!(
                RcCompactWithInstructionsInput,
                "RcCompactWithInstructionsInput"
            )
        }
        DoorApiShapeId::RcTurnInput => lazy_shape!(RcTurnInput, "RcTurnInput"),
        DoorApiShapeId::RcSessionEventsStreamInput => {
            lazy_shape!(RcSessionEventsStreamInput, "RcSessionEventsStreamInput")
        }
        DoorApiShapeId::RcSessionEventsPageInput => {
            lazy_shape!(RcSessionEventsPageInput, "RcSessionEventsPageInput")
        }
        DoorApiShapeId::UsageWindowsInput => lazy_shape!(UsageWindowsInput, "UsageWindowsInput"),
        DoorApiShapeId::CheckRunInput => lazy_shape!(CheckRunInput, "CheckRunInput"),
        DoorApiShapeId::PoolPickInput => lazy_shape!(PoolPickInput, "PoolPickInput"),
        DoorApiShapeId::LaunchResolveInput => lazy_shape!(LaunchResolveInput, "LaunchResolveInput"),
        DoorApiShapeId::AgentTreesListInput => {
            lazy_shape!(AgentTreesListInput, "AgentTreesListInput")
        }
        DoorApiShapeId::AgentTreesShowInput => {
            lazy_shape!(AgentTreesShowInput, "AgentTreesShowInput")
        }
        DoorApiShapeId::DoorEventSourceQuery => {
            lazy_shape!(DoorEventSourceQuery, "DoorEventSourceQuery")
        }
        DoorApiShapeId::ConfigNameInput => lazy_shape!(ConfigNameInput, "ConfigNameInput"),
        DoorApiShapeId::ConfigNameConfirmInput => {
            lazy_shape!(ConfigNameConfirmInput, "ConfigNameConfirmInput")
        }
        DoorApiShapeId::ConfigIdentityAddInput => {
            lazy_shape!(ConfigIdentityAddInput, "ConfigIdentityAddInput")
        }
        DoorApiShapeId::ConfigIdentitySetInput => {
            lazy_shape!(ConfigIdentitySetInput, "ConfigIdentitySetInput")
        }
        DoorApiShapeId::ConfigProfileAddInput => {
            lazy_shape!(ConfigProfileAddInput, "ConfigProfileAddInput")
        }
        DoorApiShapeId::ConfigProfileSetInput => {
            lazy_shape!(ConfigProfileSetInput, "ConfigProfileSetInput")
        }
        DoorApiShapeId::ConfigPoolAddInput => lazy_shape!(ConfigPoolAddInput, "ConfigPoolAddInput"),
        DoorApiShapeId::ConfigPoolSetInput => lazy_shape!(ConfigPoolSetInput, "ConfigPoolSetInput"),
        DoorApiShapeId::ConfigProviderAddInput => {
            lazy_shape!(ConfigProviderAddInput, "ConfigProviderAddInput")
        }
        DoorApiShapeId::ConfigProviderSetInput => {
            lazy_shape!(ConfigProviderSetInput, "ConfigProviderSetInput")
        }
        DoorApiShapeId::ConfigRuleAddInput => lazy_shape!(ConfigRuleAddInput, "ConfigRuleAddInput"),
        DoorApiShapeId::ConfigRuleSetInput => lazy_shape!(ConfigRuleSetInput, "ConfigRuleSetInput"),
        DoorApiShapeId::ConfigRuleRemoveInput => {
            lazy_shape!(ConfigRuleRemoveInput, "ConfigRuleRemoveInput")
        }
        DoorApiShapeId::ConfigRouteSetInput => {
            lazy_shape!(ConfigRouteSetInput, "ConfigRouteSetInput")
        }
        DoorApiShapeId::ConfigRouteRemoveInput => {
            lazy_shape!(ConfigRouteRemoveInput, "ConfigRouteRemoveInput")
        }
        DoorApiShapeId::RcListOutput => lazy_shape!(RcListOutput, "RcListOutput"),
        DoorApiShapeId::RcStatusOutput => lazy_shape!(RcStatusOutput, "RcStatusOutput"),
        DoorApiShapeId::RcPendingOutput => lazy_shape!(RcPendingOutput, "RcPendingOutput"),
        DoorApiShapeId::RcWriteOutput => lazy_shape!(RcWriteOutput, "RcWriteOutput"),
        DoorApiShapeId::RcControlWriteOutput => {
            lazy_shape!(RcControlWriteOutput, "RcControlWriteOutput")
        }
        DoorApiShapeId::RcAnswerOutput => lazy_shape!(RcAnswerOutput, "RcAnswerOutput"),
        DoorApiShapeId::RcSessionLifecycleOutput => {
            lazy_shape!(RcSessionLifecycleOutput, "RcSessionLifecycleOutput")
        }
        DoorApiShapeId::RcRenameSessionOutput => {
            lazy_shape!(RcRenameSessionOutput, "RcRenameSessionOutput")
        }
        DoorApiShapeId::RcGoalGetOutput => lazy_shape!(RcGoalGetOutput, "RcGoalGetOutput"),
        DoorApiShapeId::RcGoalSetOutput => lazy_shape!(RcGoalSetOutput, "RcGoalSetOutput"),
        DoorApiShapeId::RcGoalClearOutput => lazy_shape!(RcGoalClearOutput, "RcGoalClearOutput"),
        DoorApiShapeId::RcCompactOutput => lazy_shape!(RcCompactOutput, "RcCompactOutput"),
        DoorApiShapeId::RcTurnOutput => lazy_shape!(RcTurnOutput, "RcTurnOutput"),
        DoorApiShapeId::RcStreamEvent => lazy_shape!(RcStreamEventShape, "RcStreamEvent"),
        DoorApiShapeId::RcSessionEvent => lazy_shape!(RcSessionEventShape, "RcSessionEvent"),
        DoorApiShapeId::RcSessionEventsReadOutput => {
            lazy_shape!(RcSessionEventsReadOutput, "RcSessionEventsReadOutput")
        }
        DoorApiShapeId::UsageListOutput => lazy_shape!(UsageListOutput, "UsageListOutput"),
        DoorApiShapeId::ResetSchedule => lazy_shape!(ResetSchedule, "ResetSchedule"),
        DoorApiShapeId::UsageWindowsOutput => lazy_shape!(UsageWindowsOutput, "UsageWindowsOutput"),
        DoorApiShapeId::UsageLiveOutput => lazy_shape!(UsageLiveOutput, "UsageLiveOutput"),
        DoorApiShapeId::FrontDoorStatusOutput => {
            lazy_shape!(FrontDoorStatusOutput, "FrontDoorStatusOutput")
        }
        DoorApiShapeId::FrontDoorSessionsOutput => {
            lazy_shape!(FrontDoorSessionsOutput, "FrontDoorSessionsOutput")
        }
        DoorApiShapeId::FrontDoorRefreshCataloguesOutput => {
            lazy_shape!(
                FrontDoorRefreshCataloguesOutput,
                "FrontDoorRefreshCataloguesOutput"
            )
        }
        DoorApiShapeId::FrontDoorRestartOutput => {
            lazy_shape!(FrontDoorRestartOutput, "FrontDoorRestartOutput")
        }
        DoorApiShapeId::CheckReport => lazy_shape!(CheckReport, "CheckReport"),
        DoorApiShapeId::DoctorRunOutput => lazy_shape!(DoctorRunOutput, "DoctorRunOutput"),
        DoorApiShapeId::PoolPickReport => lazy_shape!(PoolPickReport, "PoolPickReport"),
        DoorApiShapeId::UpdateCheckOutput => lazy_shape!(UpdateCheckOutput, "UpdateCheckOutput"),
        DoorApiShapeId::CodexStatusOutput => lazy_shape!(CodexStatusOutput, "CodexStatusOutput"),
        DoorApiShapeId::CodexLogoutOutput => lazy_shape!(CodexLogoutOutput, "CodexLogoutOutput"),
        DoorApiShapeId::LaunchResolveOutput => {
            lazy_shape!(LaunchResolveOutput, "LaunchResolveOutput")
        }
        DoorApiShapeId::AgentTreesListOutput => {
            static CACHE: LazyLock<CompiledShape> = LazyLock::new(compile_agent_trees_list_output);
            &CACHE
        }
        DoorApiShapeId::AgentTreesShowOutput => {
            lazy_shape!(AgentTreesShowOutput, "AgentTreesShowOutput")
        }
        DoorApiShapeId::DoorEvent => lazy_shape!(DoorEventShape, "DoorEvent"),
        DoorApiShapeId::ConfigIdentityAddOutput => {
            lazy_shape!(ConfigIdentityAddOutput, "ConfigIdentityAddOutput")
        }
        DoorApiShapeId::ConfigIdentitySetOutput => {
            lazy_shape!(ConfigIdentitySetOutput, "ConfigIdentitySetOutput")
        }
        DoorApiShapeId::ConfigIdentityRemoveOutput => {
            lazy_shape!(ConfigIdentityRemoveOutput, "ConfigIdentityRemoveOutput")
        }
        DoorApiShapeId::ConfigIdentityUseOutput => {
            lazy_shape!(ConfigIdentityUseOutput, "ConfigIdentityUseOutput")
        }
        DoorApiShapeId::ConfigProfileAddOutput => {
            lazy_shape!(ConfigProfileAddOutput, "ConfigProfileAddOutput")
        }
        DoorApiShapeId::ConfigProfileSetOutput => {
            lazy_shape!(ConfigProfileSetOutput, "ConfigProfileSetOutput")
        }
        DoorApiShapeId::ConfigProfileRemoveOutput => {
            lazy_shape!(ConfigProfileRemoveOutput, "ConfigProfileRemoveOutput")
        }
        DoorApiShapeId::ConfigProfileUseOutput => {
            lazy_shape!(ConfigProfileUseOutput, "ConfigProfileUseOutput")
        }
        DoorApiShapeId::ConfigPoolAddOutput => {
            lazy_shape!(ConfigPoolAddOutput, "ConfigPoolAddOutput")
        }
        DoorApiShapeId::ConfigPoolSetOutput => {
            lazy_shape!(ConfigPoolSetOutput, "ConfigPoolSetOutput")
        }
        DoorApiShapeId::ConfigPoolRemoveOutput => {
            lazy_shape!(ConfigPoolRemoveOutput, "ConfigPoolRemoveOutput")
        }
        DoorApiShapeId::ConfigPoolUseOutput => {
            lazy_shape!(ConfigPoolUseOutput, "ConfigPoolUseOutput")
        }
        DoorApiShapeId::ConfigProviderAddOutput => {
            lazy_shape!(ConfigProviderAddOutput, "ConfigProviderAddOutput")
        }
        DoorApiShapeId::ConfigProviderSetOutput => {
            lazy_shape!(ConfigProviderSetOutput, "ConfigProviderSetOutput")
        }
        DoorApiShapeId::ConfigProviderRemoveOutput => {
            lazy_shape!(ConfigProviderRemoveOutput, "ConfigProviderRemoveOutput")
        }
        DoorApiShapeId::ConfigRuleAddOutput => {
            lazy_shape!(ConfigRuleAddOutput, "ConfigRuleAddOutput")
        }
        DoorApiShapeId::ConfigRuleSetOutput => {
            lazy_shape!(ConfigRuleSetOutput, "ConfigRuleSetOutput")
        }
        DoorApiShapeId::ConfigRuleRemoveOutput => {
            lazy_shape!(ConfigRuleRemoveOutput, "ConfigRuleRemoveOutput")
        }
        DoorApiShapeId::ConfigRouteSetOutput => {
            lazy_shape!(ConfigRouteSetOutput, "ConfigRouteSetOutput")
        }
        DoorApiShapeId::ConfigRouteRemoveOutput => {
            lazy_shape!(ConfigRouteRemoveOutput, "ConfigRouteRemoveOutput")
        }
    }
}

// ===========================================================================
// Standalone OpenAPI JSON Schema rendering
// ===========================================================================

fn shape_val_to_serde(val: trilean_json_shape::Value) -> Value {
    match val {
        trilean_json_shape::Value::Null => Value::Null,
        trilean_json_shape::Value::Bool(b) => Value::Bool(b),
        trilean_json_shape::Value::Number(n) => {
            let i = n as i64;
            if n.fract() == 0.0 && (i as f64) == n {
                Value::Number(serde_json::Number::from(i))
            } else if let Some(num) = serde_json::Number::from_f64(n) {
                Value::Number(num)
            } else {
                Value::Null
            }
        }
        trilean_json_shape::Value::String(s) => Value::String(s),
        trilean_json_shape::Value::Array(items) => {
            Value::Array(items.into_iter().map(shape_val_to_serde).collect())
        }
        trilean_json_shape::Value::Object(pairs) => {
            let mut map = PlainMap::new();
            for (k, v) in pairs {
                map.insert(k, shape_val_to_serde(v));
            }
            Value::Object(map)
        }
    }
}

fn collect_refs(node: &Value, out: &mut BTreeSet<String>) {
    match node {
        Value::Object(map) => {
            if let Some(name) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|r| r.strip_prefix("#/$defs/"))
            {
                out.insert(name.to_owned());
            }
            for v in map.values() {
                collect_refs(v, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

fn is_cyclic_def(
    target: &str,
    defs: &PlainMap<String, Value>,
    visiting: &mut BTreeSet<String>,
) -> bool {
    let Some(def) = defs.get(target) else {
        return false;
    };
    let mut direct = BTreeSet::new();
    collect_refs(def, &mut direct);
    for dep in direct {
        if dep == target || visiting.contains(&dep) {
            return true;
        }
        visiting.insert(dep.clone());
        if is_cyclic_def(&dep, defs, visiting) {
            return true;
        }
        visiting.remove(&dep);
    }
    false
}

fn inline_non_cyclic(
    node: Value,
    defs: &PlainMap<String, Value>,
    cyclic: &BTreeSet<String>,
    kept_defs: &mut BTreeSet<String>,
    stack: &mut Vec<String>,
) -> Value {
    match node {
        Value::Object(mut map) => {
            if let Some(ref_str) = map.get("$ref").and_then(Value::as_str).map(str::to_owned)
                && let Some(def_name) = ref_str.strip_prefix("#/$defs/")
            {
                if !cyclic.contains(def_name)
                    && !stack.iter().any(|s| s == def_name)
                    && let Some(target) = defs.get(def_name)
                {
                    map.shift_remove("$ref");
                    stack.push(def_name.to_owned());
                    let expanded =
                        inline_non_cyclic(target.clone(), defs, cyclic, kept_defs, stack);
                    stack.pop();
                    if let Value::Object(mut target_map) = expanded {
                        for (k, v) in map {
                            target_map.insert(k, v);
                        }
                        return Value::Object(target_map);
                    }
                    return expanded;
                }
                kept_defs.insert(def_name.to_owned());
            }
            let mut out = PlainMap::new();
            for (k, v) in map {
                out.insert(k, inline_non_cyclic(v, defs, cyclic, kept_defs, stack));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| inline_non_cyclic(v, defs, cyclic, kept_defs, stack))
                .collect(),
        ),
        other => other,
    }
}

fn render_openapi_schema(root: &ShapeDef, root_name: &str, defs: &Definitions) -> Value {
    let raw = shape_val_to_serde(json_schema(
        root,
        root_name,
        defs,
        &SchemaOptions {
            draft: Draft::Draft2020_12,
            id: None,
            title: None,
        },
    ));
    let Value::Object(mut top) = raw else {
        return raw;
    };
    top.shift_remove("$schema");
    let raw_defs = match top.shift_remove("$defs") {
        Some(Value::Object(map)) => map,
        _ => PlainMap::new(),
    };

    let mut cyclic = BTreeSet::new();
    for name in raw_defs.keys() {
        let mut visiting = BTreeSet::from([name.clone()]);
        if is_cyclic_def(name, &raw_defs, &mut visiting) {
            cyclic.insert(name.clone());
        }
    }

    let mut kept_names = BTreeSet::new();
    let Value::Object(mut resolved_top) = inline_non_cyclic(
        Value::Object(top),
        &raw_defs,
        &cyclic,
        &mut kept_names,
        &mut Vec::new(),
    ) else {
        unreachable!("object maps to object");
    };

    if !kept_names.is_empty() {
        let mut out_defs = PlainMap::new();
        let mut processed = BTreeSet::new();
        while let Some(name) = kept_names.difference(&processed).next().cloned() {
            processed.insert(name.clone());
            if let Some(def) = raw_defs.get(&name) {
                let mut stack = vec![name.clone()];
                let resolved_def =
                    inline_non_cyclic(def.clone(), &raw_defs, &cyclic, &mut kept_names, &mut stack);
                out_defs.insert(name, resolved_def);
            }
        }
        if !out_defs.is_empty() {
            resolved_top.insert("$defs".to_owned(), Value::Object(out_defs));
        }
    }
    Value::Object(resolved_top)
}

/// Returns the standalone OpenAPI 3.2.0 JSON Schema object for `id`.
#[must_use]
pub fn door_api_schema_json(id: DoorApiShapeId) -> Value {
    compiled(id).openapi_schema.clone()
}

// ===========================================================================
// Validation & Zod Refinements
// ===========================================================================

/// Platform-independent absolute path check aligned with POSIX and Windows paths.
#[must_use]
pub fn is_absolute_path(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with("\\\\") {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn validate_structural(id: DoorApiShapeId, value: &Value) -> Result<(), Vec<String>> {
    let spec = compiled(id);
    let _ = spec.root_name;
    let issues = check(&spec.definitions, &spec.root, &shape_value(value));
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues
            .into_iter()
            .map(|issue| issue.to_string())
            .collect::<Vec<_>>())
    }
}

fn check_rc_answer_refinements(value: &Value, errors: &mut Vec<String>) {
    let Some(obj) = value.as_object() else {
        return;
    };
    let approve = obj.get("approve").and_then(Value::as_bool);
    let text = obj.get("text").and_then(Value::as_str);
    let has_choices = obj.contains_key("choices");

    if approve == Some(true) && text.is_some_and(|t| !t.is_empty()) {
        errors.push(
            "an approval carries no text (the protocol's allow result has no message field); text is the denial message"
                .to_owned(),
        );
    }
    if approve == Some(false) && has_choices {
        errors.push(
            "choices answer a question, so they come with approve: true; a denial dismisses the question"
                .to_owned(),
        );
    }
    if let Some(choices) = obj.get("choices").and_then(Value::as_array) {
        for question_choices in choices {
            let Some(list) = question_choices.as_array() else {
                continue;
            };
            for sel in list {
                if let Some(sel_obj) = sel.as_object()
                    && let Some(free) = sel_obj.get("text").and_then(Value::as_str)
                    && free.trim().is_empty()
                {
                    errors.push("free text must not be blank".to_owned());
                }
            }
        }
    }
}

fn check_config_profile_set_refinements(value: &Value, errors: &mut Vec<String>) {
    let Some(obj) = value.as_object() else {
        return;
    };
    if let Some(set_map) = obj
        .get("launch")
        .and_then(Value::as_object)
        .and_then(|l| l.get("statusline"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("set"))
        .and_then(Value::as_object)
    {
        for key in set_map.keys() {
            if key == STATUSLINE_EXTRA_GROUP || key.starts_with("extra.") {
                errors.push(format!(
                    "a config write through the API cannot set \"{key}\": the extra segment's command runs a program, so only your own configuration (the global config, a profile you edit yourself, a directory rule or a command-line assignment) may set it"
                ));
            }
        }
    }
}

fn validate_refinements(id: DoorApiShapeId, value: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    match id {
        DoorApiShapeId::CheckRunInput
        | DoorApiShapeId::PoolPickInput
        | DoorApiShapeId::LaunchResolveInput
        | DoorApiShapeId::ConfigRuleAddInput
        | DoorApiShapeId::ConfigRuleSetInput
        | DoorApiShapeId::ConfigRuleRemoveInput => {
            if let Some(path) = value.get("path").and_then(Value::as_str)
                && !is_absolute_path(path)
            {
                errors.push(
                    "path must be absolute: the door cannot resolve a relative path against the caller's working directory"
                        .to_owned(),
                );
            }
        }
        DoorApiShapeId::RcAnswerInput => check_rc_answer_refinements(value, &mut errors),
        DoorApiShapeId::RcGoalSetInput => {
            if let Some(cond) = value.get("condition").and_then(Value::as_str) {
                let trimmed = cond.trim();
                if trimmed.is_empty() {
                    errors.push("a goal set needs a non-empty condition".to_owned());
                } else if trimmed.contains('\r') || trimmed.contains('\n') {
                    errors.push("a goal condition is one line".to_owned());
                } else if trimmed.encode_utf16().count() > RC_GOAL_CONDITION_MAX_CHARS {
                    errors.push(format!(
                        "a goal condition is limited to {RC_GOAL_CONDITION_MAX_CHARS} characters"
                    ));
                }
            }
        }
        DoorApiShapeId::RcCompactWithInstructionsInput => {
            if let Some(instr) = value.get("instructions").and_then(Value::as_str) {
                let trimmed = instr.trim();
                if trimmed.is_empty() {
                    errors.push("compaction instructions must not be blank".to_owned());
                } else if trimmed.encode_utf16().count() > RC_COMPACT_INSTRUCTIONS_MAX_CHARS {
                    errors.push(format!(
                        "compaction instructions are limited to {RC_COMPACT_INSTRUCTIONS_MAX_CHARS} UTF-16 code units"
                    ));
                }
            }
        }
        DoorApiShapeId::ConfigProfileSetInput => {
            check_config_profile_set_refinements(value, &mut errors);
        }
        _ => {}
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Validates a control-plane procedure input against its structural shape and Zod refinements.
///
/// # Errors
///
/// Returns human-readable validation issues when invalid.
pub fn validate_door_api_input(id: DoorApiShapeId, value: &Value) -> Result<(), Vec<String>> {
    validate_structural(id, value)?;
    validate_refinements(id, value)
}

/// Validates a control-plane procedure output against its closed shape.
///
/// # Errors
///
/// Returns human-readable validation issues when invalid.
pub fn validate_door_api_output(id: DoorApiShapeId, value: &Value) -> Result<(), Vec<String>> {
    validate_structural(id, value)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ALL_SHAPE_IDS: &[DoorApiShapeId] = &[
        DoorApiShapeId::RcSessionQuery,
        DoorApiShapeId::RcSendInput,
        DoorApiShapeId::RcAnswerInput,
        DoorApiShapeId::RcSessionOnlyInput,
        DoorApiShapeId::RcSetModelInput,
        DoorApiShapeId::RcSetPermissionModeInput,
        DoorApiShapeId::RcEndSessionInput,
        DoorApiShapeId::RcSessionLifecycleInput,
        DoorApiShapeId::RcRenameSessionInput,
        DoorApiShapeId::RcGetUsageInput,
        DoorApiShapeId::RcGetContextUsageInput,
        DoorApiShapeId::RcReadFileInput,
        DoorApiShapeId::RcFileSuggestionsInput,
        DoorApiShapeId::RcMcpReconnectInput,
        DoorApiShapeId::RcMcpAuthenticateInput,
        DoorApiShapeId::RcMcpOAuthCallbackUrlInput,
        DoorApiShapeId::RcTeleportInput,
        DoorApiShapeId::RcGoalSessionInput,
        DoorApiShapeId::RcGoalSetInput,
        DoorApiShapeId::RcCompactWithInstructionsInput,
        DoorApiShapeId::RcTurnInput,
        DoorApiShapeId::RcSessionEventsStreamInput,
        DoorApiShapeId::RcSessionEventsPageInput,
        DoorApiShapeId::UsageWindowsInput,
        DoorApiShapeId::CheckRunInput,
        DoorApiShapeId::PoolPickInput,
        DoorApiShapeId::LaunchResolveInput,
        DoorApiShapeId::AgentTreesListInput,
        DoorApiShapeId::AgentTreesShowInput,
        DoorApiShapeId::DoorEventSourceQuery,
        DoorApiShapeId::ConfigNameInput,
        DoorApiShapeId::ConfigNameConfirmInput,
        DoorApiShapeId::ConfigIdentityAddInput,
        DoorApiShapeId::ConfigIdentitySetInput,
        DoorApiShapeId::ConfigProfileAddInput,
        DoorApiShapeId::ConfigProfileSetInput,
        DoorApiShapeId::ConfigPoolAddInput,
        DoorApiShapeId::ConfigPoolSetInput,
        DoorApiShapeId::ConfigProviderAddInput,
        DoorApiShapeId::ConfigProviderSetInput,
        DoorApiShapeId::ConfigRuleAddInput,
        DoorApiShapeId::ConfigRuleSetInput,
        DoorApiShapeId::ConfigRuleRemoveInput,
        DoorApiShapeId::ConfigRouteSetInput,
        DoorApiShapeId::ConfigRouteRemoveInput,
        DoorApiShapeId::RcListOutput,
        DoorApiShapeId::RcStatusOutput,
        DoorApiShapeId::RcPendingOutput,
        DoorApiShapeId::RcWriteOutput,
        DoorApiShapeId::RcControlWriteOutput,
        DoorApiShapeId::RcAnswerOutput,
        DoorApiShapeId::RcSessionLifecycleOutput,
        DoorApiShapeId::RcRenameSessionOutput,
        DoorApiShapeId::RcGoalGetOutput,
        DoorApiShapeId::RcGoalSetOutput,
        DoorApiShapeId::RcGoalClearOutput,
        DoorApiShapeId::RcCompactOutput,
        DoorApiShapeId::RcTurnOutput,
        DoorApiShapeId::RcStreamEvent,
        DoorApiShapeId::RcSessionEvent,
        DoorApiShapeId::RcSessionEventsReadOutput,
        DoorApiShapeId::UsageListOutput,
        DoorApiShapeId::ResetSchedule,
        DoorApiShapeId::UsageWindowsOutput,
        DoorApiShapeId::UsageLiveOutput,
        DoorApiShapeId::FrontDoorStatusOutput,
        DoorApiShapeId::FrontDoorSessionsOutput,
        DoorApiShapeId::FrontDoorRefreshCataloguesOutput,
        DoorApiShapeId::FrontDoorRestartOutput,
        DoorApiShapeId::CheckReport,
        DoorApiShapeId::DoctorRunOutput,
        DoorApiShapeId::PoolPickReport,
        DoorApiShapeId::UpdateCheckOutput,
        DoorApiShapeId::CodexStatusOutput,
        DoorApiShapeId::CodexLogoutOutput,
        DoorApiShapeId::LaunchResolveOutput,
        DoorApiShapeId::AgentTreesListOutput,
        DoorApiShapeId::AgentTreesShowOutput,
        DoorApiShapeId::DoorEvent,
        DoorApiShapeId::ConfigIdentityAddOutput,
        DoorApiShapeId::ConfigIdentitySetOutput,
        DoorApiShapeId::ConfigIdentityRemoveOutput,
        DoorApiShapeId::ConfigIdentityUseOutput,
        DoorApiShapeId::ConfigProfileAddOutput,
        DoorApiShapeId::ConfigProfileSetOutput,
        DoorApiShapeId::ConfigProfileRemoveOutput,
        DoorApiShapeId::ConfigProfileUseOutput,
        DoorApiShapeId::ConfigPoolAddOutput,
        DoorApiShapeId::ConfigPoolSetOutput,
        DoorApiShapeId::ConfigPoolRemoveOutput,
        DoorApiShapeId::ConfigPoolUseOutput,
        DoorApiShapeId::ConfigProviderAddOutput,
        DoorApiShapeId::ConfigProviderSetOutput,
        DoorApiShapeId::ConfigProviderRemoveOutput,
        DoorApiShapeId::ConfigRuleAddOutput,
        DoorApiShapeId::ConfigRuleSetOutput,
        DoorApiShapeId::ConfigRuleRemoveOutput,
        DoorApiShapeId::ConfigRouteSetOutput,
        DoorApiShapeId::ConfigRouteRemoveOutput,
    ];

    fn is_unconstrained(schema: &Value) -> bool {
        let Value::Object(map) = schema else {
            return true;
        };
        if let Some(members) = map
            .get("anyOf")
            .or_else(|| map.get("oneOf"))
            .and_then(Value::as_array)
        {
            return members.is_empty() || members.iter().any(is_unconstrained);
        }
        !(map.contains_key("type")
            || map.contains_key("properties")
            || map.contains_key("$ref")
            || map.contains_key("items")
            || map.contains_key("enum")
            || map.contains_key("const"))
    }

    #[test]
    fn every_door_shape_renders_constrained_openapi_schema_without_collision() {
        for &id in ALL_SHAPE_IDS {
            let schema = door_api_schema_json(id);
            assert!(
                !is_unconstrained(&schema),
                "{id:?} rendered unconstrained schema: {schema}"
            );
            assert!(
                schema.get("$schema").is_none(),
                "{id:?} leaked top-level $schema: {schema}"
            );
        }

        let send = door_api_schema_json(DoorApiShapeId::RcSendInput);
        assert_eq!(send["type"], "object");
        assert_eq!(send["properties"]["session"]["minLength"], 1);
        assert_eq!(send["properties"]["text"]["minLength"], 1);

        let resolve = door_api_schema_json(DoorApiShapeId::LaunchResolveInput);
        assert_eq!(resolve["type"], "object");
        assert_eq!(resolve["required"], json!(["path"]));
        assert_eq!(resolve["properties"]["argv"]["type"], "array");
        assert_eq!(resolve["properties"]["env"]["type"], "object");

        let pending = door_api_schema_json(DoorApiShapeId::RcPendingOutput);
        let pending_text = serde_json::to_string(&pending).expect("serialize");
        assert!(pending_text.contains("\"multiSelect\""));
        assert!(pending_text.contains("\"unanswerable\""));

        let answer_in = door_api_schema_json(DoorApiShapeId::RcAnswerInput);
        assert!(
            serde_json::to_string(&answer_in)
                .expect("serialize")
                .contains("\"choices\"")
        );
    }

    #[test]
    fn input_refinements_enforce_absolute_paths_and_security_boundaries() {
        assert!(
            validate_door_api_input(
                DoorApiShapeId::CheckRunInput,
                &json!({ "path": "/home/user/repo" })
            )
            .is_ok()
        );
        let rel = validate_door_api_input(
            DoorApiShapeId::CheckRunInput,
            &json!({ "path": "work/acme" }),
        )
        .expect_err("relative path refused");
        assert!(rel.join("; ").contains("path must be absolute"));

        assert!(
            validate_door_api_input(
                DoorApiShapeId::RcAnswerInput,
                &json!({
                    "session": "cse_1",
                    "request": "req_1",
                    "approve": true,
                    "text": "nope"
                })
            )
            .is_err()
        );

        assert!(
            validate_door_api_input(
                DoorApiShapeId::RcAnswerInput,
                &json!({
                    "session": "cse_1",
                    "request": "req_1",
                    "approve": false,
                    "choices": [["Postgres"]]
                })
            )
            .is_err()
        );

        assert!(
            validate_door_api_input(
                DoorApiShapeId::ConfigIdentitySetInput,
                &json!({
                    "name": "work",
                    "credential": { "sources": [{ "command": ["sh", "-c", "echo x"] }] }
                })
            )
            .is_err()
        );

        assert!(
            validate_door_api_input(
                DoorApiShapeId::ConfigProfileSetInput,
                &json!({
                    "name": "client",
                    "launch": { "statusline": { "set": { "extra.command": ["git"] } } }
                })
            )
            .is_err()
        );
        assert!(
            validate_door_api_input(
                DoorApiShapeId::ConfigProfileSetInput,
                &json!({
                    "name": "client",
                    "launch": { "statusline": { "unset": ["extra.command"] } }
                })
            )
            .is_ok()
        );

        assert!(
            validate_door_api_input(
                DoorApiShapeId::RcGoalSetInput,
                &json!({ "session": "cse_1", "condition": "   " })
            )
            .is_err()
        );
        assert!(
            validate_door_api_input(
                DoorApiShapeId::RcGoalSetInput,
                &json!({ "session": "cse_1", "condition": "line1\nline2" })
            )
            .is_err()
        );
        let padded_4000 = format!("  {}  ", "a".repeat(RC_GOAL_CONDITION_MAX_CHARS));
        assert!(
            validate_door_api_input(
                DoorApiShapeId::RcGoalSetInput,
                &json!({ "session": "cse_1", "condition": padded_4000 })
            )
            .is_ok()
        );

        assert!(
            validate_door_api_input(
                DoorApiShapeId::DoorEventSourceQuery,
                &json!({ "sources": [] })
            )
            .is_err()
        );
    }
}
