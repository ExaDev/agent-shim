//! Runtime, telemetry, reporting, and coordination shapes defined via `trilean-json-shape`.
//!
//! Covers the 7 published runtime schemas (`AgentTree`, `MergedAgentTree`, `PoolPickReport`,
//! `ResetSchedule`, `RouteOverrides`, `UsageRecord`, `UsageSnapshot`) registered in
//! [`crate::config_schemas`], plus the 7 internal runtime-only state/report schemas (`CheckReport`,
//! `ClaudeShimState`, `FarmManifest`, `IdentityRenameJournal`, `FrontDoorState`, `HeadroomState`,
//! `McpPermissions`).

use trilean_json_shape::{Map, Shape, Value as ShapeValue};

use crate::config_shapes::{
    CacheStore, CredentialCache, GrantFeature, GrantSessions, IdentityTarget, NonEmptyText,
};

/// A UTC ISO-8601 timestamp with leap-year validation and `Z` suffix.
#[derive(Shape)]
#[serde(untagged)]
pub enum IsoUtcDateTime {
    /// Strict UTC ISO-8601 date-time string.
    Text(
        #[shape(
            pattern = r"^(?:(?:[0-9][0-9][2468][048]|[0-9][0-9][13579][26]|[0-9][0-9]0[48]|[02468][048]00|[13579][26]00)-02-29|[0-9]{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12][0-9]|3[01])|(?:0[469]|11)-(?:0[1-9]|[12][0-9]|30)|(?:02)-(?:0[1-9]|1[0-9]|2[0-8])))T(?:(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](?:\.[0-9]+)?(?:Z))$"
        )]
        String,
    ),
}

// ---------------------------------------------------------------------------
// 1. RouteOverrides
// ---------------------------------------------------------------------------

/// A per-scope table mapping requested model names to replacement model names.
#[derive(Shape)]
#[serde(untagged)]
pub enum OverrideGroup {
    /// Non-empty model key mapped to a non-empty target model string.
    Entries(#[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")] Map<NonEmptyText>),
}

/// Persisted live routing overrides (`route-overrides.json`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RouteOverrides {
    /// Optional editor schema pointer.
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    /// Schema format version (always `1`).
    #[serde(rename = "schemaVersion")]
    #[shape(min = 1, max = 1)]
    pub schema_version: u64,
    /// Global model overrides applying unless narrowed by a more specific scope.
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub global: Option<Map<NonEmptyText>>,
    /// Per-provider overrides, keyed by provider name.
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub providers: Option<Map<OverrideGroup>>,
    /// Per-identity overrides, keyed by identity name.
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub identities: Option<Map<OverrideGroup>>,
    /// Per-session overrides, keyed by client session ID.
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub sessions: Option<Map<OverrideGroup>>,
}

// ---------------------------------------------------------------------------
// 2. ResetSchedule
// ---------------------------------------------------------------------------

/// One quota window's observed usage and reset status for an identity and provider.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ResetEntry {
    /// Identity name.
    pub identity: String,
    /// Provider name.
    pub provider: String,
    /// Quota window label (e.g. `"fiveHour"`, `"sevenDay"`).
    pub window: String,
    /// When the observation was recorded (UTC ISO-8601).
    #[serde(rename = "observedAt")]
    pub observed_at: IsoUtcDateTime,
    /// When the window resets, if known (UTC ISO-8601).
    #[serde(rename = "resetsAt")]
    pub resets_at: Option<IsoUtcDateTime>,
    /// Whether the reset boundary has already passed as of inspection.
    pub reset: bool,
    /// Utilization fraction reported for this window.
    pub utilization: Option<f64>,
    /// Status string reported alongside the window.
    pub status: Option<String>,
}

/// JSON report printed by `agent-shim usage --resets --json` and returned by `usage.resets`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ResetSchedule {
    /// Reset status entries across inspected identities and providers.
    pub resets: Vec<ResetEntry>,
}

// ---------------------------------------------------------------------------
// 3. PoolPickReport
// ---------------------------------------------------------------------------

/// Eligibility classification of a pool member during selection.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum PoolCandidateClass {
    /// Candidate has finite quota score and is eligible.
    Scored,
    /// Candidate has no recent quota reading.
    Unknown,
    /// Candidate bills pay-per-use rather than a fixed subscription window.
    PayPerUse,
    /// Candidate cannot currently serve.
    Ineligible,
}

/// Limiting quota window used to score a pool candidate.
#[derive(Shape)]
#[serde(rename_all = "camelCase")]
pub enum PoolScoreWindow {
    /// Seven-day rolling quota window.
    SevenDay,
    /// Five-hour rolling quota window.
    FiveHour,
}

/// Subscription plan capacity descriptor for a candidate identity.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionPlan {
    /// Positive capacity multiplier representing subscription size.
    #[shape(exclusive_min = 0)]
    pub capacity: f64,
    /// Whether the plan tier string was recognized cleanly.
    pub recognised: bool,
    /// Optional raw subscription tier name.
    pub tier: Option<String>,
}

/// Pay-per-use plan descriptor for a candidate identity.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PayPerUsePlan {
    /// Optional tier or billing label.
    pub tier: Option<String>,
}

/// Candidate plan descriptor discriminated on `kind`.
#[derive(Shape)]
#[serde(tag = "kind")]
pub enum CandidatePlan {
    /// Fixed subscription plan with rolling quota windows.
    #[serde(rename = "subscription")]
    Subscription(SubscriptionPlan),
    /// Usage-based / API-key billing plan.
    #[serde(rename = "pay-per-use")]
    PayPerUse(PayPerUsePlan),
}

/// Evaluation details for one candidate identity considered in pool ranking.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PoolCandidateReport {
    /// Candidate identity name.
    pub identity: String,
    /// Selection bucket (`scored`, `unknown`, `pay-per-use`, `ineligible`).
    pub class: PoolCandidateClass,
    /// Numeric priority score when in `scored`.
    pub score: Option<f64>,
    /// Window determining `score`.
    #[serde(rename = "scoreWindow")]
    pub score_window: Option<PoolScoreWindow>,
    /// Whether this candidate could immediately take traffic.
    pub feasible: bool,
    /// Earliest time this candidate unblocks, if currently blocked (UTC ISO-8601).
    #[serde(rename = "blockedUntil")]
    pub blocked_until: Option<IsoUtcDateTime>,
    /// Capacity / billing plan used in ranking.
    pub plan: CandidatePlan,
    /// Effective provider serving this candidate, if configured.
    pub provider: Option<String>,
    /// Human-readable rationale strings explaining candidate placement.
    pub reasons: Vec<String>,
}

/// Earliest blocked candidate recovery info.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct EarliestReturn {
    /// Identity expected to unblock first.
    pub identity: String,
    /// Expected recovery timestamp (UTC ISO-8601).
    pub at: IsoUtcDateTime,
}

/// Sticky-member displacement metadata.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct MovedOff {
    /// Previously sticky identity moved away from.
    pub identity: String,
    /// Why the sticky member was replaced.
    pub reason: String,
}

/// Output of `agent-shim pool pick --json` and `collectPoolPick`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PoolPickReport {
    /// Selected pool selector/name.
    pub pool: String,
    /// Working directory inspected.
    pub directory: String,
    /// Chosen identity name, if one was feasible.
    pub pick: Option<String>,
    /// Detailed per-candidate ranking outcomes.
    pub candidates: Vec<PoolCandidateReport>,
    /// Configured pool members whose identity files were absent.
    pub missing: Vec<String>,
    /// Soonest returning blocked member when relevant.
    #[serde(rename = "earliestReturn")]
    pub earliest_return: Option<EarliestReturn>,
    /// Information when a sticky assignment was moved off.
    #[serde(rename = "movedOff")]
    pub moved_off: Option<MovedOff>,
    /// Diagnostic when sticky state could not be read cleanly.
    #[serde(rename = "stickyProblem")]
    pub sticky_problem: Option<String>,
}

// ---------------------------------------------------------------------------
// 4 & 5. AgentTree and MergedAgentTree
// ---------------------------------------------------------------------------

/// Child agent invocation kind recorded in Claude Code transcripts.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum AgentKind {
    /// Standard subagent launched via the Agent/Task tool.
    Subagent,
    /// Session fork.
    Fork,
    /// Structured workflow phase agent.
    WorkflowAgent,
    /// Coordinator/swarm teammate.
    Teammate,
}

/// One node in a session's on-disk agent tree.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentNode {
    /// Agent identifier.
    pub id: String,
    /// Invocation kind.
    pub kind: AgentKind,
    /// Agent type / role name.
    #[serde(rename = "agentType")]
    pub agent_type: String,
    /// Optional short description.
    pub description: Option<String>,
    /// Optional display name.
    pub name: Option<String>,
    /// Originating `tool_use` block ID, when known.
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<String>,
    /// Nesting depth (`0` for direct children).
    #[serde(rename = "spawnDepth")]
    #[shape(min = 0, max = 9007199254740991)]
    pub spawn_depth: Option<u64>,
    /// Model used by this child agent.
    pub model: Option<String>,
    /// Whether the agent ran in the background.
    pub background: Option<bool>,
    /// Associated workflow run ID.
    #[serde(rename = "workflowRunId")]
    pub workflow_run_id: Option<String>,
    /// Associated workflow phase.
    #[serde(rename = "workflowPhase")]
    pub workflow_phase: Option<String>,
    /// Swarm / team name.
    #[serde(rename = "teamName")]
    pub team_name: Option<String>,
    /// Whether the user interrupted this agent.
    #[serde(rename = "stoppedByUser")]
    pub stopped_by_user: Option<bool>,
    /// Path to the agent's transcript file.
    pub transcript: String,
    /// Nested child agents.
    pub children: Vec<AgentNode>,
}

/// Recorded Claude Code task entry associated with a session.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentTask {
    /// Task identifier.
    pub id: String,
    /// Task subject line.
    pub subject: String,
    /// Optional detailed task description.
    pub description: Option<String>,
    /// Current task status.
    pub status: String,
    /// Present-continuous form shown while active.
    #[serde(rename = "activeForm")]
    pub active_form: Option<String>,
    /// Owner identifier.
    pub owner: Option<String>,
    /// Arbitrary metadata bag.
    pub metadata: Option<Map<ShapeValue>>,
    /// Downstream task IDs blocked by this task.
    pub blocks: Vec<String>,
    /// Upstream task IDs blocking this task.
    #[serde(rename = "blockedBy")]
    pub blocked_by: Vec<String>,
    /// Optional task-list identifier.
    #[serde(rename = "taskList")]
    pub task_list: Option<String>,
}

/// Recorded workflow execution run in a session.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentWorkflowRun {
    /// Workflow run identifier.
    #[serde(rename = "runId")]
    pub run_id: String,
    /// Workflow name.
    #[serde(rename = "workflowName")]
    pub workflow_name: Option<String>,
    /// Run status.
    pub status: Option<String>,
    /// Unix epoch start timestamp.
    #[serde(rename = "startTime")]
    pub start_time: Option<f64>,
    /// Ordered workflow phases observed.
    pub phases: Vec<String>,
    /// Optional completion summary.
    pub summary: Option<String>,
}

/// Problem encountered while reading transcript/agent metadata from disk.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentTreeProblem {
    /// File or directory path involved.
    pub path: String,
    /// Explanation of why it could not be read cleanly.
    pub reason: String,
}

/// Strict on-disk agent tree returned for one Claude Code session.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AgentTree {
    /// Project directory or encoded project path.
    pub project: String,
    /// Session identifier.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Whether this session was superseded (e.g., compacted/continued).
    pub superseded: bool,
    /// Top-level child agents in the session.
    pub agents: Vec<AgentNode>,
    /// Session task entries.
    pub tasks: Vec<AgentTask>,
    /// Workflow runs in the session.
    #[serde(rename = "workflowRuns")]
    pub workflow_runs: Vec<AgentWorkflowRun>,
    /// Non-fatal problems hit while scanning disk state.
    pub problems: Vec<AgentTreeProblem>,
}

/// Live task resource metrics streamed over Remote Control / SSE.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LiveTaskUsage {
    /// Total tokens consumed by the live task.
    #[serde(rename = "totalTokens")]
    pub total_tokens: Option<f64>,
    /// Number of tool calls completed.
    #[serde(rename = "toolUses")]
    pub tool_uses: Option<f64>,
    /// Wall-clock duration in milliseconds.
    #[serde(rename = "durationMs")]
    pub duration_ms: Option<f64>,
}

/// Live subagent/background task telemetry event.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LiveTask {
    /// Live task ID.
    #[serde(rename = "taskId")]
    pub task_id: String,
    /// Remote session ID associated with the task.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Optional workflow run ID.
    #[serde(rename = "runId")]
    pub run_id: Option<String>,
    /// Originating `tool_use` ID.
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<String>,
    /// Task type string.
    #[serde(rename = "taskType")]
    pub task_type: Option<String>,
    /// Task description.
    pub description: Option<String>,
    /// Subagent type string.
    #[serde(rename = "subagentType")]
    pub subagent_type: Option<String>,
    /// Nesting depth.
    #[serde(rename = "spawnDepth")]
    #[shape(min = 0, max = 9007199254740991)]
    pub spawn_depth: Option<u64>,
    /// Parent live task ID.
    #[serde(rename = "parentTaskId")]
    pub parent_task_id: Option<String>,
    /// Whether the task was backgrounded.
    pub backgrounded: Option<bool>,
    /// Current status string.
    pub status: String,
    /// Output log path reported by Claude Code.
    #[serde(rename = "outputFile")]
    pub output_file: Option<String>,
    /// Live summary string.
    pub summary: Option<String>,
    /// Most recent tool invoked by this task.
    #[serde(rename = "lastToolName")]
    pub last_tool_name: Option<String>,
    /// Cumulative live resource usage.
    pub usage: Option<LiveTaskUsage>,
    /// Observation time in epoch milliseconds.
    #[serde(rename = "observedAt")]
    pub observed_at: f64,
}

/// Source provenance of a merged agent node.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum AgentProvenance {
    /// Observed only in on-disk transcripts.
    Disk,
    /// Matched across both on-disk transcripts and live SSE task events.
    Both,
}

/// Node in a [`MergedAgentTree`] combining disk metadata and optional live state.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct MergedAgentNode {
    /// Agent identifier.
    pub id: String,
    /// Invocation kind.
    pub kind: AgentKind,
    /// Agent type / role name.
    #[serde(rename = "agentType")]
    pub agent_type: String,
    /// Optional short description.
    pub description: Option<String>,
    /// Optional display name.
    pub name: Option<String>,
    /// Originating `tool_use` block ID, when known.
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<String>,
    /// Nesting depth.
    #[serde(rename = "spawnDepth")]
    #[shape(min = 0, max = 9007199254740991)]
    pub spawn_depth: Option<u64>,
    /// Model used by this agent.
    pub model: Option<String>,
    /// Whether the agent ran in the background.
    pub background: Option<bool>,
    /// Associated workflow run ID.
    #[serde(rename = "workflowRunId")]
    pub workflow_run_id: Option<String>,
    /// Associated workflow phase.
    #[serde(rename = "workflowPhase")]
    pub workflow_phase: Option<String>,
    /// Swarm / team name.
    #[serde(rename = "teamName")]
    pub team_name: Option<String>,
    /// Whether the user interrupted this agent.
    #[serde(rename = "stoppedByUser")]
    pub stopped_by_user: Option<bool>,
    /// Path to the agent's transcript file.
    pub transcript: String,
    /// Whether live state enriched this node.
    pub provenance: AgentProvenance,
    /// Matched live task snapshot, if any.
    pub live: Option<LiveTask>,
    /// Nested merged child agents.
    pub children: Vec<MergedAgentNode>,
}

/// Session agent tree merged with live task stream telemetry.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct MergedAgentTree {
    /// Project directory or encoded project path.
    pub project: String,
    /// Local session identifier.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Whether this session was superseded.
    pub superseded: bool,
    /// Top-level merged child agents.
    pub agents: Vec<MergedAgentNode>,
    /// Session task entries.
    pub tasks: Vec<AgentTask>,
    /// Workflow runs in the session.
    #[serde(rename = "workflowRuns")]
    pub workflow_runs: Vec<AgentWorkflowRun>,
    /// Non-fatal problems hit while scanning disk state.
    pub problems: Vec<AgentTreeProblem>,
    /// Remote RC session IDs observed alongside live tasks.
    #[serde(rename = "remoteSessions")]
    pub remote_sessions: Vec<String>,
    /// Live tasks matched to this session that have no corresponding disk agent node.
    #[serde(rename = "liveOnly")]
    pub live_only: Vec<LiveTask>,
}

// ---------------------------------------------------------------------------
// 6 & 7. UsageRecord and UsageSnapshot
// ---------------------------------------------------------------------------

/// Frontdoor request classification recorded per API turn.
#[derive(Shape)]
#[serde(rename_all = "snake_case")]
pub enum UsageRequestClass {
    /// Main interactive user loop turn.
    Main,
    /// Subagent turn.
    Subagent,
    /// Workflow step turn.
    Workflow,
    /// Context compaction request.
    Compaction,
    /// Auxiliary background call.
    Auxiliary,
    /// Side-reply helper call.
    SideReply,
    /// Unclassified request shape.
    Unknown,
}

/// Completion outcome of an upstream request.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum UsageOutcome {
    /// Request completed normally or with an HTTP status response.
    Completed,
    /// Client/transport aborted before response completion.
    Aborted,
}

/// Token accounting reported in one request's telemetry.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageTokens {
    /// Prompt input tokens.
    #[serde(rename = "inputTokens")]
    #[shape(min = 0, max = 9007199254740991)]
    pub input_tokens: Option<u64>,
    /// Completion output tokens.
    #[serde(rename = "outputTokens")]
    #[shape(min = 0, max = 9007199254740991)]
    pub output_tokens: Option<u64>,
    /// Prompt cache write tokens.
    #[serde(rename = "cacheCreationInputTokens")]
    #[shape(min = 0, max = 9007199254740991)]
    pub cache_creation_input_tokens: Option<u64>,
    /// Prompt cache read tokens.
    #[serde(rename = "cacheReadInputTokens")]
    #[shape(min = 0, max = 9007199254740991)]
    pub cache_read_input_tokens: Option<u64>,
}

/// Rate-limit / quota-exhaustion classification.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum UsageLimitKind {
    /// Temporary rate limit (`retry-after` / sliding window).
    RateLimited,
    /// Quota or balance exhausted.
    QuotaExhausted,
}

/// Structured rate-limit classification recorded with a request.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageLimit {
    /// Limit kind (`rate-limited` vs `quota-exhausted`).
    pub kind: UsageLimitKind,
    /// Parsed `retry-after` delay in seconds.
    #[serde(rename = "retryAfterSeconds")]
    #[shape(min = 0)]
    pub retry_after_seconds: Option<f64>,
    /// Parsed reset timestamp (UTC ISO-8601).
    #[serde(rename = "resetAt")]
    pub reset_at: Option<IsoUtcDateTime>,
    /// Affected quota window name, if known.
    pub window: Option<String>,
    /// Diagnostic evidence strings justifying classification.
    pub evidence: Vec<String>,
}

/// Single JSONL usage telemetry record appended by the front door.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageRecord {
    /// Schema format version (`1`).
    #[serde(rename = "schemaVersion")]
    #[shape(min = 1, max = 1)]
    pub schema_version: u64,
    /// Timestamp when the request finished (UTC ISO-8601).
    pub at: IsoUtcDateTime,
    /// Identity name owning the launch/credential, if applicable.
    pub identity: Option<String>,
    /// Provider serving the request.
    pub provider: String,
    /// Front door session key, if associated with a launch.
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
    /// Client session identifier extracted from request metadata/headers.
    #[serde(rename = "clientSessionId")]
    #[shape(pattern = "^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")]
    pub client_session_id: Option<String>,
    /// Project directory path, when known.
    pub project: Option<String>,
    /// Whether the request passed through the Headroom hop.
    #[serde(rename = "viaHeadroom")]
    pub via_headroom: Option<bool>,
    /// Route kind handling the request (`http`, `anthropic`, `codex`, `antigravity`, etc.).
    pub route: String,
    /// HTTP method (`POST`, `GET`, etc.).
    pub method: String,
    /// Normalized request path.
    pub endpoint: String,
    /// Model served upstream, if rewritten or selected.
    pub model: Option<String>,
    /// Model originally requested by the client.
    #[serde(rename = "requestedModel")]
    pub requested_model: Option<String>,
    /// Classified request role.
    #[serde(rename = "requestClass")]
    pub request_class: Option<UsageRequestClass>,
    /// Candidate providers considered for router selection.
    #[serde(rename = "candidateProviders")]
    pub candidate_providers: Option<Vec<String>>,
    /// HTTP status code (or synthetic status on error).
    #[shape(min = -9007199254740991, max = 9007199254740991)]
    pub status: i64,
    /// Time to first response byte/header in milliseconds.
    #[serde(rename = "latencyMs")]
    #[shape(min = 0, max = 9007199254740991)]
    pub latency_ms: u64,
    /// Total request duration in milliseconds.
    #[serde(rename = "durationMs")]
    #[shape(min = 0, max = 9007199254740991)]
    pub duration_ms: u64,
    /// Whether the stream completed or aborted.
    pub outcome: UsageOutcome,
    /// Token breakdown extracted from response/SSE.
    pub usage: Option<UsageTokens>,
    /// Normalized quota/rate-limit headers retained from the response.
    #[serde(rename = "rateLimitHeaders")]
    pub rate_limit_headers: Option<Map<String>>,
    /// Rate-limit / exhaustion classification if triggered.
    pub limit: Option<UsageLimit>,
    /// Upstream request identifier header, if present.
    #[serde(rename = "requestId")]
    pub request_id: Option<String>,
}

/// Cached OAuth/account metadata persisted inside an identity's [`UsageSnapshot`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageAccountMetadata {
    /// Account UUID.
    #[serde(rename = "accountUuid")]
    pub account_uuid: Option<String>,
    /// Primary email address.
    #[serde(rename = "emailAddress")]
    pub email_address: Option<String>,
    /// Display name.
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    /// Organization UUID.
    #[serde(rename = "organizationUuid")]
    pub organization_uuid: Option<String>,
    /// Organization name.
    #[serde(rename = "organizationName")]
    pub organization_name: Option<String>,
    /// Organization type string.
    #[serde(rename = "organizationType")]
    pub organization_type: Option<String>,
    /// Role within organization.
    #[serde(rename = "organizationRole")]
    pub organization_role: Option<String>,
    /// Role within workspace.
    #[serde(rename = "workspaceRole")]
    pub workspace_role: Option<String>,
    /// Account billing type.
    #[serde(rename = "billingType")]
    pub billing_type: Option<String>,
    /// Seat tier name.
    #[serde(rename = "seatTier")]
    pub seat_tier: Option<String>,
    /// Organization rate limit tier string (used to infer subscription plan capacity).
    #[serde(rename = "organizationRateLimitTier")]
    pub organization_rate_limit_tier: Option<String>,
    /// Per-user rate limit tier string.
    #[serde(rename = "userRateLimitTier")]
    pub user_rate_limit_tier: Option<String>,
    /// Whether extra/overage usage is enabled.
    #[serde(rename = "hasExtraUsageEnabled")]
    pub has_extra_usage_enabled: Option<bool>,
    /// Subscription creation time.
    #[serde(rename = "subscriptionCreatedAt")]
    pub subscription_created_at: Option<String>,
    /// Account creation time.
    #[serde(rename = "accountCreatedAt")]
    pub account_created_at: Option<String>,
}

/// One Anthropic unified rate-limit window snapshot.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UnifiedRateLimitWindow {
    /// Normalized utilization ratio (`>= 0`).
    #[shape(min = 0)]
    pub utilization: Option<f64>,
    /// Window reset timestamp (UTC ISO-8601).
    #[serde(rename = "resetsAt")]
    pub resets_at: Option<IsoUtcDateTime>,
    /// Window status (`allowed`, `allowed_warning`, `rejected`, etc.).
    pub status: Option<String>,
    /// Effective utilization including any grace allowance.
    #[serde(rename = "graceUtilization")]
    #[shape(min = 0)]
    pub grace_utilization: Option<f64>,
}

/// Extra-usage spend metrics reported by Anthropic.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ExtraUsageSpend {
    /// Spend in minor currency units (e.g. cents).
    #[serde(rename = "usedMinor")]
    #[shape(min = 0)]
    pub used_minor: f64,
    /// Monthly spend cap in minor currency units.
    #[serde(rename = "limitMinor")]
    #[shape(min = 0)]
    pub limit_minor: Option<f64>,
    /// Currency code (`"USD"`, etc.).
    pub currency: String,
}

/// Normalized Anthropic `anthropic-ratelimit-unified-*` snapshot.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UnifiedRateLimitState {
    /// Overall unified limit status.
    pub status: Option<String>,
    /// Five-hour window snapshot.
    #[serde(rename = "fiveHour")]
    pub five_hour: Option<UnifiedRateLimitWindow>,
    /// Seven-day window snapshot.
    #[serde(rename = "sevenDay")]
    pub seven_day: Option<UnifiedRateLimitWindow>,
    /// Seven-day overage-included window snapshot.
    #[serde(rename = "sevenDayOverageIncluded")]
    pub seven_day_overage_included: Option<UnifiedRateLimitWindow>,
    /// Claim identifying which window is representative.
    #[serde(rename = "representativeClaim")]
    pub representative_claim: Option<String>,
    /// Earliest reset time (UTC ISO-8601).
    #[serde(rename = "resetAt")]
    pub reset_at: Option<IsoUtcDateTime>,
    /// Overage limit status.
    #[serde(rename = "overageStatus")]
    pub overage_status: Option<String>,
    /// Overage utilization ratio.
    #[serde(rename = "overageUtilization")]
    #[shape(min = 0)]
    pub overage_utilization: Option<f64>,
    /// Overage reset time (UTC ISO-8601).
    #[serde(rename = "overageResetsAt")]
    pub overage_resets_at: Option<IsoUtcDateTime>,
    /// Reason overage is disabled, if applicable.
    #[serde(rename = "overageDisabledReason")]
    pub overage_disabled_reason: Option<String>,
    /// Whether overage credits are currently being drawn.
    #[serde(rename = "overageInUse")]
    pub overage_in_use: Option<bool>,
    /// Extra usage spend totals.
    #[serde(rename = "extraUsageSpend")]
    pub extra_usage_spend: Option<ExtraUsageSpend>,
    /// Whether fallback allowance is available.
    #[serde(rename = "fallbackAvailable")]
    pub fallback_available: Option<bool>,
}

/// Rate-limit observation stored per provider in [`UsageSnapshot`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageRateLimitState {
    /// When these headers/probe metrics were observed (UTC ISO-8601).
    #[serde(rename = "observedAt")]
    pub observed_at: IsoUtcDateTime,
    /// Filtered rate-limit HTTP headers.
    pub headers: Map<String>,
    /// Parsed Anthropic unified rate-limit summary.
    pub unified: Option<UnifiedRateLimitState>,
    /// Timestamp when Anthropic stopped reporting plan windows for this identity.
    #[serde(rename = "planWindowsUnavailableAt")]
    pub plan_windows_unavailable_at: Option<IsoUtcDateTime>,
}

/// Latest limit-rejection event folded into a provider state.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageObservedLimit {
    /// Limit kind (`rate-limited` vs `quota-exhausted`).
    pub kind: UsageLimitKind,
    /// Parsed `retry-after` seconds.
    #[serde(rename = "retryAfterSeconds")]
    #[shape(min = 0)]
    pub retry_after_seconds: Option<f64>,
    /// Parsed reset timestamp (UTC ISO-8601).
    #[serde(rename = "resetAt")]
    pub reset_at: Option<IsoUtcDateTime>,
    /// Limiting window name, if known.
    pub window: Option<String>,
    /// Evidence strings behind classification.
    pub evidence: Vec<String>,
    /// When this limit was observed (UTC ISO-8601).
    #[serde(rename = "observedAt")]
    pub observed_at: IsoUtcDateTime,
    /// HTTP status code that triggered the limit.
    #[shape(min = -9007199254740991, max = 9007199254740991)]
    pub status: i64,
}

/// Account info attached to a third-party/provider quota probe.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageQuotaAccount {
    /// Account email.
    pub email: Option<String>,
    /// Account identifier.
    #[serde(rename = "accountId")]
    pub account_id: Option<String>,
}

/// Single normalized quota window inside a provider quota probe response.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageQuotaWindow {
    /// What dimension is measured (e.g. `"requests"`, `"tokens"`, `"spend"`).
    pub measures: String,
    /// Window period duration in milliseconds (`> 0`).
    #[serde(rename = "periodMs")]
    #[shape(exclusive_min = 0, max = 9007199254740991)]
    pub period_ms: Option<u64>,
    /// Window period label.
    pub period: Option<String>,
    /// Normalized utilization (`0..`).
    #[shape(min = 0)]
    pub utilization: f64,
    /// Window reset timestamp (UTC ISO-8601).
    #[serde(rename = "resetsAt")]
    pub resets_at: Option<IsoUtcDateTime>,
    /// Numeric cap for the window, if known.
    #[shape(min = 0)]
    pub limit: Option<f64>,
    /// Amount consumed in the window.
    #[shape(min = 0)]
    pub used: Option<f64>,
    /// Remaining amount in the window.
    #[shape(min = 0)]
    pub remaining: Option<f64>,
}

/// Provider quota probe result persisted inside [`UsageSnapshot`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageQuotaState {
    /// When the quota probe completed (UTC ISO-8601).
    #[serde(rename = "observedAt")]
    pub observed_at: IsoUtcDateTime,
    /// Quota source identifier (`codex-quota`, `antigravity-quota`, etc.).
    pub source: String,
    /// Plan/tier level string reported by the quota source.
    pub level: Option<String>,
    /// Account identifiers reported by the probe.
    pub account: Option<UsageQuotaAccount>,
    /// Measured quota windows.
    pub windows: Vec<UsageQuotaWindow>,
}

/// Folded telemetry state for a single provider within an identity's snapshot.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsageState {
    /// Timestamp of the last completed request (UTC ISO-8601).
    #[serde(rename = "lastRequestAt")]
    pub last_request_at: Option<IsoUtcDateTime>,
    /// Last HTTP status returned.
    #[serde(rename = "lastStatus")]
    #[shape(min = -9007199254740991, max = 9007199254740991)]
    pub last_status: Option<i64>,
    /// Model served on the last request.
    #[serde(rename = "lastModel")]
    pub last_model: Option<String>,
    /// Latest rate-limit headers / unified observation.
    #[serde(rename = "rateLimit")]
    pub rate_limit: Option<UsageRateLimitState>,
    /// Latest rejection/exhaustion limit observation.
    #[serde(rename = "lastLimit")]
    pub last_limit: Option<UsageObservedLimit>,
    /// Latest queried quota probe snapshot.
    pub quota: Option<UsageQuotaState>,
}

/// Per-identity folded usage snapshot stored on disk.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct UsageSnapshot {
    /// Schema format version (`1`).
    #[serde(rename = "schemaVersion")]
    #[shape(min = 1, max = 1)]
    pub schema_version: u64,
    /// Identity name this snapshot belongs to.
    pub identity: String,
    /// Timestamp of last update (UTC ISO-8601).
    #[serde(rename = "updatedAt")]
    pub updated_at: IsoUtcDateTime,
    /// Cached account / tier metadata.
    pub account: Option<UsageAccountMetadata>,
    /// Per-provider latest telemetry state.
    pub providers: Map<ProviderUsageState>,
}

// ---------------------------------------------------------------------------
// Internal runtime shapes (not published under schema/)
// ---------------------------------------------------------------------------

/// A string value or `null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum NullableString {
    /// Present string value.
    Text(String),
    /// Null.
    Null,
}

/// A category name or `null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum NullableCategory {
    /// Known sharing category.
    Category(CheckCategoryName),
    /// Unclassified (`null`).
    Null,
}

/// Sharing category names including `secret`.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum CheckCategoryName {
    /// Secret credentials (never shared).
    Secret,
    /// Ephemeral runtime state.
    Runtime,
    /// Session transcripts & project history.
    History,
    /// Skills, memories, and knowledge bases.
    Knowledge,
    /// User configuration settings.
    Settings,
}

/// Which credential source block applies to a launch.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CheckCredentialApplies {
    /// External provider credential.
    Provider,
    /// Managed identity credential.
    Identity,
    /// Ambient / stored Claude Code login.
    StoredLogin,
}

/// Source kind of an identity selection decision.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CheckIdentityDecisionSource {
    /// Pre-set `CLAUDE_CONFIG_DIR` escape hatch.
    ConfigDirEscapeHatch,
    /// Explicit CLI flag / `@name`.
    Argv,
    /// `AGENT_SHIM_IDENTITY` env var.
    Env,
    /// Directory rule pin.
    DirectoryPin,
    /// Active identity file.
    ActiveIdentityFile,
    /// No identity resolved.
    None,
}

/// Source kind of a config-profile selection decision.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CheckConfigProfileDecisionSource {
    /// `--config-profile` CLI flag.
    CliFlag,
    /// `AGENT_SHIM_CONFIG_PROFILE` env var.
    Env,
    /// Directory rule selection.
    DirectoryRule,
    /// Identity default profile.
    IdentityDefault,
    /// User-global `config.json` default profile.
    GlobalDefault,
    /// No profile resolved.
    None,
}

/// Source kind of a Claude Code version pin decision.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum CheckClaudeVersionSource {
    /// CLI flag override.
    Flag,
    /// Environment variable pin.
    Environment,
    /// Profile/global config cascade pin.
    Cascade,
}

/// Project path encoding ambiguity reason.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CheckEncodingAmbiguityReason {
    /// Non-`/` characters collapse to `-`.
    LossyCharacters,
    /// Distinct patterns encode identically.
    CollidesWithSiblingPattern,
}

/// Configuration cascade layer origin.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CheckLayerKind {
    /// Global `config.json`.
    GlobalConfig,
    /// Named profile JSON.
    ConfigProfile,
    /// Directory rules match.
    DirectoryRule,
    /// Project `.agent-shim.json`.
    Portable,
    /// Local `.agent-shim.local.json`.
    PortableLocal,
    /// Command-line category/entry override.
    CliOverride,
}

/// How an entry's sharing decision was settled.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CheckDecisionVia {
    /// Forced unshared by `secret` floor.
    SecretFloor,
    /// Unknown top-level entry.
    Unclassified,
    /// Matched `entries` pattern.
    EntryRule,
    /// Decided by layer category toggle.
    CategoryOverride,
    /// Fell back to shipped category default.
    CategoryDefault,
}

/// Stable resolver diagnostic codes.
#[derive(Shape)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CheckDiagnosticCode {
    /// Profile `extends` cycle.
    ExtendsCycle,
    /// Missing referenced profile.
    MissingProfile,
    /// Illegal `secret/` entry override.
    SecretEntryKey,
    /// Rule matched a path classified as `secret`.
    SecretPathNeutralised,
    /// Declared category disagrees with real classification.
    CategoryPrefixMismatch,
    /// Entry key lacks `<category>/`.
    MalformedEntryKey,
    /// Earlier exact key beaten by later glob.
    ExactEntryOverriddenByLaterGlob,
    /// Ambiguous project encoding.
    AmbiguousProjectEncoding,
    /// Unrooted project path pattern.
    UnrootedProjectPath,
    /// Unclassified `~/.claude` entry.
    UnclassifiedEntry,
    /// Vacuous `when: {}` object.
    EmptyWhen,
    /// Missing farm manifest.
    FarmManifestMissing,
    /// Reconciliation file conflict.
    ReconcileConflict,
    /// Reconciliation refused secret adoption.
    ReconcileSecretBlocked,
    /// Recovered interrupted farm swap.
    FarmSwapRecovered,
    /// Retained superseded farm.
    FarmPreviousRetained,
    /// Dangling shared symlink.
    SharedEntryDangling,
}

/// Resolver diagnostic severity level.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum CheckDiagnosticSeverity {
    /// Hard refusal error.
    Error,
    /// Advisory warning.
    Warning,
    /// Informational notice.
    Info,
}

/// Borrowed login grant summary inside [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckBorrowedLogin {
    /// Lending identity name.
    pub from: String,
    /// Features lent.
    pub features: Vec<GrantFeature>,
    /// Remote-control session scope, if `remote-control` is granted.
    pub sessions: Option<GrantSessions>,
}

/// Selected identity decision in [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckIdentitySummary {
    /// Resolved identity name, or `null`.
    pub name: NullableString,
    /// How it was selected.
    pub source: CheckIdentityDecisionSource,
}

/// Selected config profile decision in [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckConfigProfileSummary {
    /// Resolved profile name, or `null`.
    pub name: NullableString,
    /// How it was selected.
    pub source: CheckConfigProfileDecisionSource,
}

/// Cascade layer summary in [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckLayerView {
    /// Numeric layer index.
    pub id: i64,
    /// Layer kind.
    pub kind: CheckLayerKind,
    /// Origin file path or label.
    pub source: String,
}

/// Winning rule summary inside [`CheckEntryView`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckEntryRule {
    /// Matching rule key.
    pub key: String,
    /// Winning layer ID.
    pub layer: i64,
}

/// Rule eliminated due to failing `when` condition.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckEliminatedRule {
    /// Rule key.
    pub key: String,
    /// Failing condition descriptions.
    pub failed: Vec<String>,
}

/// Per-entry resolution view in [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckEntryView {
    /// Relative path inside Claude home.
    pub path: String,
    /// Whether the entry is shared across farms.
    pub shared: bool,
    /// Decision mechanism.
    pub via: CheckDecisionVia,
    /// Real classification category, or `null`.
    pub category: NullableCategory,
    /// Winning entry rule, if any.
    pub rule: Option<CheckEntryRule>,
    /// Eliminated rules, if any.
    pub eliminated: Option<Vec<CheckEliminatedRule>>,
}

/// Diagnostic item in [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckDiagnostic {
    /// Stable diagnostic code.
    pub code: CheckDiagnosticCode,
    /// Severity.
    pub severity: CheckDiagnosticSeverity,
    /// Message text.
    pub message: String,
    /// Optional subject path/name.
    pub subject: Option<String>,
    /// Optional layer ID.
    pub layer: Option<i64>,
}

/// Ambient credential check result when passing.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckAmbientOk {
    /// Always `true`.
    #[shape(constant = true)]
    pub ok: bool,
}

/// Ambient credential check result when blocked by leaking env vars.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckAmbientBlocked {
    /// Always `false`.
    #[shape(constant = false)]
    pub ok: bool,
    /// Offending environment variable name.
    pub variable: String,
    /// Diagnostic explanation.
    pub message: String,
}

/// Ambient credential guard verdict.
#[derive(Shape)]
#[serde(untagged)]
pub enum CheckAmbientCredential {
    /// Clean ambient environment.
    Ok(CheckAmbientOk),
    /// Blocked ambient credential variable.
    Blocked(CheckAmbientBlocked),
}

/// macOS Keychain check summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckKeychain {
    /// Always `true` when inspected.
    #[shape(constant = true)]
    pub checked: bool,
    /// Whether an item existed in Keychain.
    pub found: bool,
    /// Keychain service name, if found.
    #[serde(rename = "serviceName")]
    pub service_name: Option<String>,
    /// Human-readable status note.
    pub note: String,
}

/// Secret exposure audit of one settings file (names/counts only).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSettingsExposure {
    /// Settings file path.
    pub file: String,
    /// Env variable names defined in settings.
    #[serde(rename = "envKeyNames")]
    pub env_key_names: Vec<String>,
    /// Hook event names present.
    #[serde(rename = "hookEventNames")]
    pub hook_event_names: Vec<String>,
    /// Number of hook command entries.
    #[serde(rename = "hookCommandCount")]
    #[shape(min = 0)]
    pub hook_command_count: u64,
}

/// Env credential source summary (no secret value).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSourceEnv {
    /// Environment variable name.
    pub variable: String,
}

/// File credential source summary (no secret value).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSourceFile {
    /// Path to credential file.
    pub path: String,
}

/// Command credential source summary (no secret value).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSourceCommand {
    /// Program executable name.
    pub program: String,
}

/// 1Password CLI credential source summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSourceOp {
    /// Secret reference URI (`op://...`).
    pub reference: String,
}

/// Keychain credential source summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSourceKeychain {
    /// Keychain service name.
    pub service: String,
    /// Optional Keychain account name.
    pub account: Option<String>,
}

/// Literal inline credential source summary (secret redacted).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckSourceLiteral {}

/// Summary of one credential source inside [`CheckReport`].
#[derive(Shape)]
#[serde(tag = "kind")]
pub enum CheckCredentialSourceSummary {
    /// From an environment variable.
    #[serde(rename = "env")]
    Env(CheckSourceEnv),
    /// From a file.
    #[serde(rename = "file")]
    File(CheckSourceFile),
    /// From an external command.
    #[serde(rename = "command")]
    Command(CheckSourceCommand),
    /// From 1Password `op`.
    #[serde(rename = "op")]
    Op(CheckSourceOp),
    /// From OS keychain.
    #[serde(rename = "keychain")]
    Keychain(CheckSourceKeychain),
    /// Literal token configured inline.
    #[serde(rename = "literal")]
    Literal(CheckSourceLiteral),
}

/// Secret-free credential block summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckCredentialSummary {
    /// Injection target (`bearer`, `apiKey`, `oauthToken`).
    pub target: IdentityTarget,
    /// Ordered list of configured sources.
    pub sources: Vec<CheckCredentialSourceSummary>,
    /// Cache configuration, if enabled.
    pub cache: Option<CredentialCache>,
}

/// Empty cached credential state.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CachedCredentialEmpty {
    /// Store backend (`keychain` or `file`).
    pub store: CacheStore,
    /// Always `"empty"`.
    #[shape(constant = "empty")]
    pub status: String,
}

/// Unreadable cached credential state.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CachedCredentialUnreadable {
    /// Store backend.
    pub store: CacheStore,
    /// Always `"unreadable"`.
    #[shape(constant = "unreadable")]
    pub status: String,
    /// Parse/read error message.
    pub reason: String,
}

/// Cached freshness status.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum CachedFreshStatus {
    /// Entry is still valid.
    Fresh,
    /// Entry TTL elapsed.
    Expired,
}

/// Present cached credential metadata.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CachedCredentialTimed {
    /// Store backend.
    pub store: CacheStore,
    /// `"fresh"` or `"expired"`.
    pub status: CachedFreshStatus,
    /// Age of cached entry in milliseconds.
    #[serde(rename = "ageMs")]
    pub age_ms: f64,
    /// Remaining validity window in milliseconds, if fresh.
    #[serde(rename = "expiresInMs")]
    pub expires_in_ms: Option<f64>,
}

/// Non-secret state of a credential cache store.
#[derive(Shape)]
#[serde(untagged)]
pub enum CheckCachedCredentialState {
    /// Absent cache entry.
    Empty(CachedCredentialEmpty),
    /// Corrupt or unreadable cache entry.
    Unreadable(CachedCredentialUnreadable),
    /// Fresh or expired cache entry.
    Timed(CachedCredentialTimed),
}

/// Valid provider credential report summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckCredentialProviderValid {
    /// Provider name.
    pub name: String,
    /// Credential summary, if configured.
    pub credential: Option<CheckCredentialSummary>,
    /// Cache status, if enabled.
    pub cached: Option<CheckCachedCredentialState>,
}

/// Provider credential error summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckCredentialProviderProblem {
    /// Provider name.
    pub name: String,
    /// Description of configuration problem.
    pub problem: String,
}

/// Selected provider credential status in [`CheckReport`].
#[derive(Shape)]
#[serde(untagged)]
pub enum CheckCredentialProvider {
    /// Usable or missing provider credential.
    Valid(CheckCredentialProviderValid),
    /// Problem reading provider credential.
    Problem(CheckCredentialProviderProblem),
}

/// Reachable provider probe verdict.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckReachableProvider {
    /// Provider name.
    pub name: String,
    /// Provider base URL.
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    /// Always `true`.
    #[shape(constant = true)]
    pub ok: bool,
}

/// Unreachable provider probe verdict.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckUnreachableProvider {
    /// Provider name.
    pub name: String,
    /// Provider base URL.
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    /// Always `false`.
    #[shape(constant = false)]
    pub ok: bool,
    /// Failure description.
    pub message: String,
}

/// Selected provider HTTP reachability summary.
#[derive(Shape)]
#[serde(untagged)]
pub enum CheckProviderReachability {
    /// Connection succeeded.
    Ok(CheckReachableProvider),
    /// Connection failed.
    Failed(CheckUnreachableProvider),
}

/// Credential resolution summary block in [`CheckReport`].
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckCredential {
    /// Which credential applies.
    pub applies: CheckCredentialApplies,
    /// Selected provider credential state.
    pub provider: Option<CheckCredentialProvider>,
    /// Identity credential summary.
    pub identity: Option<CheckCredentialSummary>,
    /// Identity credential cache state.
    #[serde(rename = "identityCached")]
    pub identity_cached: Option<CheckCachedCredentialState>,
}

/// Pinned Claude Code version detail.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckClaudePinnedVersion {
    /// Pinned semver string.
    pub version: String,
    /// Source of the pin (`flag`, `environment`, `cascade`).
    pub source: CheckClaudeVersionSource,
    /// Whether the pinned version is installed locally.
    pub installed: bool,
}

/// Installed Claude Code versions summary.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckClaudeVersion {
    /// Active pin, if set.
    pub pinned: Option<CheckClaudePinnedVersion>,
    /// Highest discovered version, if any.
    #[serde(rename = "highestInstalled")]
    pub highest_installed: Option<String>,
    /// All installed versions discovered.
    pub installed: Vec<String>,
}

/// Ambiguous `history/projects/` pattern note.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckProjectAmbiguity {
    /// Raw path pattern fragment.
    pub fragment: String,
    /// Encoded Claude directory name.
    pub encoded: String,
    /// Why it is ambiguous.
    pub reason: CheckEncodingAmbiguityReason,
    /// Human-readable explanation.
    pub detail: String,
}

/// Lower-precedence route override eclipsed by an applying override.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckOutrankedOverride {
    /// Scope label.
    pub scope: String,
    /// Shadowed target model.
    pub target: String,
}

/// Applying route override view.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckApplyingOverride {
    /// Requested model key.
    pub model: String,
    /// Replacement model target.
    pub target: String,
    /// Winning scope label.
    pub scope: String,
    /// Outranked lower-priority overrides.
    pub outranks: Vec<CheckOutrankedOverride>,
}

/// Applying route overrides list.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckRouteOverridesApplying {
    /// Active overrides sorted/annotated with what they outrank.
    pub applying: Vec<CheckApplyingOverride>,
}

/// Damaged route-overrides file report.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckRouteOverridesFault {
    /// Error message explaining why route overrides could not be read.
    pub fault: String,
}

/// Route overrides section in [`CheckReport`].
#[derive(Shape)]
#[serde(untagged)]
pub enum CheckRouteOverrides {
    /// Parsed active overrides.
    Applying(CheckRouteOverridesApplying),
    /// Parse/validation fault.
    Fault(CheckRouteOverridesFault),
}

/// Internal runtime shape matching `agent-shim check --json` / `check.run`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CheckReport {
    /// Resolved identity and source.
    pub identity: CheckIdentitySummary,
    /// Logins lent to this identity by other identities.
    #[serde(rename = "borrowedLogins")]
    pub borrowed_logins: Option<Vec<CheckBorrowedLogin>>,
    /// Pool ranking report when inspecting a pool selector.
    pub pool: Option<PoolPickReport>,
    /// Resolved configuration profile.
    #[serde(rename = "configProfile")]
    pub config_profile: CheckConfigProfileSummary,
    /// Participating cascade layers.
    pub layers: Vec<CheckLayerView>,
    /// Per-entry sharing verdicts.
    pub entries: Vec<CheckEntryView>,
    /// Project pattern encoding ambiguities.
    #[serde(rename = "projectEncodingAmbiguities")]
    pub project_encoding_ambiguities: Vec<CheckProjectAmbiguity>,
    /// Resolver diagnostics.
    pub diagnostics: Vec<CheckDiagnostic>,
    /// Ambient credential variable check.
    #[serde(rename = "ambientCredential")]
    pub ambient_credential: CheckAmbientCredential,
    /// Optional OS Keychain probe.
    pub keychain: Option<CheckKeychain>,
    /// Exposed settings keys/hook summaries.
    #[serde(rename = "settingsExposure")]
    pub settings_exposure: Vec<CheckSettingsExposure>,
    /// Credential selection report.
    pub credential: CheckCredential,
    /// Claude Code version status.
    #[serde(rename = "claudeVersion")]
    pub claude_version: Option<CheckClaudeVersion>,
    /// Provider base URL reachability check.
    #[serde(rename = "providerReachability")]
    pub provider_reachability: Option<CheckProviderReachability>,
    /// Applicable live route overrides or fault.
    #[serde(rename = "routeOverrides")]
    pub route_overrides: Option<CheckRouteOverrides>,
}

/// Installation method recorded in `claude-shim.json`.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum ShimInstallMethod {
    /// Created by hardlink to own executable.
    Hardlink,
    /// Copied executable with `0755`.
    Copy,
}

/// Internal marker file `claude-shim.json` schema.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ClaudeShimState {
    /// Target path of installed `claude` shim executable.
    #[serde(rename = "targetPath")]
    #[shape(min_length = 1)]
    pub target_path: String,
    /// Installation mechanism.
    pub method: ShimInstallMethod,
    /// Epoch milliseconds when shim was created.
    #[serde(rename = "installedAtMs")]
    pub installed_at_ms: f64,
}

/// Recorded symlink inside a materialized `~/.claude` farm.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FarmLink {
    /// Relative path inside the farm.
    pub rel: String,
    /// Target symlink destination.
    pub target: String,
}

/// Internal farm manifest (`.agent-shim-farm.json`) schema.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FarmManifest {
    /// Format version (`1`).
    #[shape(min = 1, max = 1)]
    pub version: u64,
    /// Epoch milliseconds when farm was constructed.
    #[serde(rename = "builtAtMs")]
    pub built_at_ms: f64,
    /// Owning identity name.
    pub identity: String,
    /// Active config profile name, if any.
    #[serde(rename = "configProfile")]
    pub config_profile: Option<String>,
    /// Working directory when farm was built.
    pub cwd: String,
    /// Canonical `~/.claude` home path linked against.
    #[serde(rename = "claudeHome")]
    pub claude_home: String,
    /// Relative directory paths materialized inside this farm.
    pub materialised: Vec<String>,
    /// Symlinks written by resync.
    pub links: Vec<FarmLink>,
}

/// One step in a resumable identity rename journal.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RenameJournalStep {
    /// Human-readable step description.
    #[shape(min_length = 1)]
    pub description: String,
    /// Whether the step has completed.
    pub done: bool,
    /// Whether the step was marked begun ahead of execution.
    pub started: bool,
}

/// Resumable journal written during transactional identity rename.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct IdentityRenameJournal {
    /// Format version (`1`).
    #[shape(min = 1, max = 1)]
    pub version: u64,
    /// Source identity name.
    #[shape(min_length = 1)]
    pub from: String,
    /// Target identity name.
    #[shape(min_length = 1)]
    pub to: String,
    /// Start timestamp (UTC ISO-8601).
    #[serde(rename = "startedAt")]
    pub started_at: IsoUtcDateTime,
    /// PID of originating process (informational only).
    #[shape(min = 1)]
    pub pid: u64,
    /// Ordered transactional steps.
    pub steps: Vec<RenameJournalStep>,
}

/// Coordination state file (`frontdoor/state.json`) schema.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FrontDoorState {
    /// Wire protocol version (`FRONT_DOOR_PROTOCOL`).
    #[shape(min = 0)]
    pub protocol: Option<u64>,
    /// PID of running frontdoor supervisor process.
    #[serde(rename = "supervisorPid")]
    #[shape(min = 1)]
    pub supervisor_pid: Option<u64>,
    /// Active HTTPS/HTTP provider listener port.
    #[shape(min = 1, max = 65535)]
    pub port: Option<u64>,
    /// Sticky provider port preference across restarts.
    #[serde(rename = "lastPort")]
    #[shape(min = 1, max = 65535)]
    pub last_port: Option<u64>,
    /// Active HTTPS CONNECT proxy listener port.
    #[serde(rename = "connectPort")]
    #[shape(min = 1, max = 65535)]
    pub connect_port: Option<u64>,
    /// Sticky CONNECT port preference across restarts.
    #[serde(rename = "lastConnectPort")]
    #[shape(min = 1, max = 65535)]
    pub last_connect_port: Option<u64>,
    /// Active direct loopback listener port for headroom return hops.
    #[serde(rename = "directPort")]
    #[shape(min = 1, max = 65535)]
    pub direct_port: Option<u64>,
    /// Sticky direct listener port preference across restarts.
    #[serde(rename = "lastDirectPort")]
    #[shape(min = 1, max = 65535)]
    pub last_direct_port: Option<u64>,
    /// Last fatal supervisor error message across shutdowns.
    #[serde(rename = "lastError")]
    pub last_error: Option<String>,
}

/// Coordination state file (`headroom/state.json`) schema.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct HeadroomState {
    /// PID of headroom supervisor process.
    #[serde(rename = "supervisorPid")]
    #[shape(min = 1)]
    pub supervisor_pid: Option<u64>,
    /// PID of spawned headroom proxy daemon.
    #[serde(rename = "headroomPid")]
    #[shape(min = 1)]
    pub headroom_pid: Option<u64>,
    /// Owner-only Unix domain socket path once proxy is ready.
    #[serde(rename = "socketPath")]
    #[shape(min_length = 1)]
    pub socket_path: Option<String>,
    /// `headroom --version` string reported by running binary.
    pub version: Option<String>,
    /// SHA-256 hash of active allowlist entries.
    #[serde(rename = "allowlistHash")]
    pub allowlist_hash: Option<String>,
    /// SHA-256 hash of active headroom settings.
    #[serde(rename = "settingsHash")]
    pub settings_hash: Option<String>,
    /// Install spec string currently installed.
    #[serde(rename = "installedSource")]
    pub installed_source: Option<String>,
    /// Install spec currently being installed via `uv tool install`.
    pub installing: Option<String>,
    /// Last fatal supervisor error message across shutdowns.
    #[serde(rename = "lastError")]
    pub last_error: Option<String>,
}

/// Persistent MCP tool permissions file (`mcp-permissions.json`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct McpPermissions {
    /// Grant state-mutating write tools.
    pub writes: bool,
    /// Grant remote-control session tools.
    #[serde(rename = "remoteControl")]
    pub remote_control: bool,
    /// Grant history/transcript read tools (absent in older files -> `false`).
    pub history: Option<bool>,
    /// Grant steering directive tools (absent in older files -> `false`).
    pub directives: Option<bool>,
}

/// One routing choice of `headroom/routing.json`: whether the sessions it covers go through headroom, and the token of a `--now` request.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RoutingChoice {
    /// Whether the sessions this choice covers go through headroom.
    #[serde(rename = "viaHeadroom")]
    pub via_headroom: bool,
    /// The moment the person asked for the choice to apply at once, which a session applies once.
    pub force: Option<f64>,
}

/// The live headroom routing setting (`headroom/routing.json`).
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RoutingSetting {
    /// Schema format version (always `1`).
    #[serde(rename = "schemaVersion")]
    #[shape(min = 1, max = 1)]
    pub schema_version: u64,
    /// Every session with no setting of its own.
    pub global: Option<RoutingChoice>,
    /// One session's own setting, by launch session id.
    pub sessions: Map<RoutingChoice>,
}

/// A repairable route-overrides table where keys and targets may be empty strings so a broken file can still be repaired.
#[derive(Shape)]
#[serde(untagged)]
#[allow(dead_code, reason = "shape schema description only")]
enum RepairableOverrideGroup {
    Entries(Map<String>),
}

/// Persisted route overrides shape relaxed for repair removals.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "shape schema description only")]
struct RepairableRouteOverrides {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    #[serde(rename = "schemaVersion")]
    #[shape(min = 1, max = 1)]
    pub schema_version: u64,
    pub global: Option<Map<String>>,
    pub providers: Option<Map<RepairableOverrideGroup>>,
    pub identities: Option<Map<RepairableOverrideGroup>>,
    pub sessions: Option<Map<RepairableOverrideGroup>>,
}

static ROUTE_OVERRIDES: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<RouteOverrides>(),
        RouteOverrides::definition(),
    )
});

static REPAIRABLE_ROUTE_OVERRIDES: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<RepairableRouteOverrides>(),
        RepairableRouteOverrides::definition(),
    )
});

static ROUTING_SETTING: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<RoutingSetting>(),
        RoutingSetting::definition(),
    )
});

static MCP_PERMISSIONS: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<McpPermissions>(),
        McpPermissions::definition(),
    )
});

static IDENTITY_RENAME_JOURNAL: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<IdentityRenameJournal>(),
        IdentityRenameJournal::definition(),
    )
});

static FARM_MANIFEST: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<FarmManifest>(),
        FarmManifest::definition(),
    )
});

static USAGE_SNAPSHOT: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<UsageSnapshot>(),
        UsageSnapshot::definition(),
    )
});

static PROVIDER_ALIASES: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<NonEmptyText>(),
        trilean_json_shape::ShapeDef::new(trilean_json_shape::Kind::Map {
            values: Box::new(NonEmptyText::reference()),
            min_properties: None,
            key_pattern: Some("^(?:.|[\n\r\u{2028}\u{2029}])+$".to_owned()),
        }),
    )
});

static CLAUDE_SHIM_STATE: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<ClaudeShimState>(),
        ClaudeShimState::definition(),
    )
});

static HEADROOM_STATE: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<HeadroomState>(),
        HeadroomState::definition(),
    )
});

static FRONT_DOOR_STATE: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<FrontDoorState>(),
        FrontDoorState::definition(),
    )
});

static CHECK_REPORT: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<CheckReport>(),
        CheckReport::definition(),
    )
});

static AGENT_TREE: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<AgentTree>(),
        AgentTree::definition(),
    )
});

static MERGED_AGENT_TREE: std::sync::LazyLock<(
    trilean_json_shape::Definitions,
    trilean_json_shape::ShapeDef,
)> = std::sync::LazyLock::new(|| {
    (
        trilean_json_shape::Definitions::of::<MergedAgentTree>(),
        MergedAgentTree::definition(),
    )
});

/// A refusal of the wrong kind of value in the words zod uses for it, which the TypeScript reports for the runtime files it reads with zod; every other refusal keeps the shape check's own words.
fn zod_wording(message: &str) -> String {
    if let Some((expected, found)) = message
        .strip_prefix("expected ")
        .and_then(|rest| rest.split_once(", found "))
    {
        let kind = expected
            .strip_prefix("an ")
            .or_else(|| expected.strip_prefix("a "))
            .unwrap_or(expected);
        if matches!(kind, "boolean" | "string" | "number" | "object" | "array") {
            return format!("Invalid input: expected {kind}, received {found}");
        }
    }
    message.to_owned()
}

fn read_runtime_shape(
    shape: &(
        trilean_json_shape::Definitions,
        trilean_json_shape::ShapeDef,
    ),
    value: &serde_json::Value,
) -> crate::config_parse::Parsed {
    let (definitions, root) = shape;
    let given = crate::resolve::conditions::shape_value(value);
    let issues = trilean_json_shape::check(definitions, root, &given);
    if !issues.is_empty() {
        return Err(issues
            .into_iter()
            .map(|issue| {
                let path = issue
                    .path
                    .iter()
                    .map(|segment| match segment {
                        trilean_json_shape::PathSegment::Key(key) => key.clone(),
                        trilean_json_shape::PathSegment::Index(index) => index.to_string(),
                    })
                    .collect();
                crate::config_parse::Issue {
                    path,
                    aborts: true,
                    message: zod_wording(&issue.message),
                    kind: issue.kind,
                }
            })
            .collect());
    }
    let normalised = trilean_json_shape::normalise(definitions, root, &given);
    serde_json::to_string(&normalised)
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .ok_or_else(|| {
            vec![crate::config_parse::Issue::new(
                Vec::new(),
                true,
                "cannot be read as JSON",
            )]
        })
}

/// Validates and normalises a `route-overrides.json` value.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn route_overrides_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&ROUTE_OVERRIDES, value)
}

/// Validates a `route-overrides.json` value in repairable mode (allowing empty keys/values).
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn repairable_route_overrides_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&REPAIRABLE_ROUTE_OVERRIDES, value)
}

/// Validates a `headroom/routing.json` value.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn routing_setting_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&ROUTING_SETTING, value)
}

/// Validates a `mcp/permissions.json` value.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn mcp_permissions_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    // Both required settings are booleans, which zod words a missing one by.
    read_runtime_shape(&MCP_PERMISSIONS, value).map_err(|issues| {
        issues
            .into_iter()
            .map(|mut issue| {
                if issue.message == "missing the required property" {
                    "Invalid input: expected boolean, received undefined"
                        .clone_into(&mut issue.message);
                }
                issue
            })
            .collect()
    })
}

/// Validates an [`IdentityRenameJournal`] value.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn identity_rename_journal_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&IDENTITY_RENAME_JOURNAL, value)
}

/// Validates a [`FarmManifest`] value.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn farm_manifest_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&FARM_MANIFEST, value)
}

/// Validates a [`UsageSnapshot`] value.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn usage_snapshot_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&USAGE_SNAPSHOT, value)
}

/// Validates a `provider-aliases.json` object (non-empty keys mapped to non-empty strings).
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn provider_aliases_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&PROVIDER_ALIASES, value)
}

/// Validates a `claude-shim.json` state record.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn claude_shim_state_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    // zod words a missing setting by the type it should have had.
    read_runtime_shape(&CLAUDE_SHIM_STATE, value).map_err(|issues| {
        issues
            .into_iter()
            .map(|mut issue| {
                if issue.message == "missing the required property" {
                    let wording = match issue.path.last().map(String::as_str) {
                        Some("targetPath") => "Invalid input: expected string, received undefined",
                        Some("method") => r#"Invalid option: expected one of "hardlink"|"copy""#,
                        _ => "Invalid input: expected number, received undefined",
                    };
                    wording.clone_into(&mut issue.message);
                }
                issue
            })
            .collect()
    })
}

/// Validates a `headroom/state.json` record.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn headroom_state_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&HEADROOM_STATE, value)
}

/// Validates a `frontdoor/state.json` record.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn front_door_state_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&FRONT_DOOR_STATE, value)
}

/// Validates a `CheckReport` JSON payload.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn check_report_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&CHECK_REPORT, value)
}

/// Validates an [`AgentTree`] JSON payload.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn agent_tree_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&AGENT_TREE, value)
}

/// Validates a [`MergedAgentTree`] JSON payload.
///
/// # Errors
///
/// The schema issues found in `value`.
pub fn merged_agent_tree_result(value: &serde_json::Value) -> crate::config_parse::Parsed {
    read_runtime_shape(&MERGED_AGENT_TREE, value)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use trilean_json_shape::{Definitions, Value as ShapeValue, check};

    use super::*;
    use crate::resolve::conditions::shape_value;

    #[test]
    fn a_wrong_kind_of_value_in_a_zod_read_file_is_worded_as_zod_words_it() {
        let wrong = mcp_permissions_result(&json!({ "writes": "yes", "remoteControl": false }))
            .expect_err("a string is not a boolean");
        assert_eq!(wrong[0].path, ["writes"]);
        assert_eq!(
            wrong[0].message,
            "Invalid input: expected boolean, received string"
        );
        let missing = mcp_permissions_result(&json!({ "writes": true }))
            .expect_err("remoteControl is required");
        assert_eq!(
            missing[0].message,
            "Invalid input: expected boolean, received undefined"
        );
        assert!(mcp_permissions_result(&json!({ "writes": true, "remoteControl": false })).is_ok());
    }

    #[test]
    fn a_routing_setting_needs_its_version_and_sessions() {
        assert!(routing_setting_result(&json!({ "schemaVersion": 1, "sessions": {} })).is_ok());
        assert!(routing_setting_result(&json!({ "schemaVersion": 1 })).is_err());
        assert!(routing_setting_result(&json!({ "schemaVersion": 2, "sessions": {} })).is_err());
    }

    #[derive(Shape)]
    #[allow(
        dead_code,
        reason = "internal test holder reaching internal runtime shapes"
    )]
    struct InternalHolder {
        check_report: CheckReport,
        claude_shim_state: ClaudeShimState,
        farm_manifest: FarmManifest,
        identity_rename_journal: IdentityRenameJournal,
        front_door_state: FrontDoorState,
        headroom_state: HeadroomState,
        mcp_permissions: McpPermissions,
        pool_pick_report: PoolPickReport,
        reset_schedule: ResetSchedule,
        route_overrides: RouteOverrides,
        agent_tree: AgentTree,
        merged_agent_tree: MergedAgentTree,
        usage_record: UsageRecord,
        usage_snapshot: UsageSnapshot,
    }

    fn assert_valid(definitions: &Definitions, name: &str, doc: &serde_json::Value) {
        let shape = definitions.get(name).expect("shape defined");
        let issues = check(definitions, shape, &shape_value(doc));
        assert!(issues.is_empty(), "{name}: unexpected issues: {issues:?}");
    }

    fn assert_invalid(definitions: &Definitions, name: &str, doc: &serde_json::Value) {
        let shape = definitions.get(name).expect("shape defined");
        let issues = check(definitions, shape, &shape_value(doc));
        assert!(!issues.is_empty(), "{name}: expected refusal for {doc}");
    }

    #[test]
    fn runtime_shapes_validate_and_reject_invalid_fields() {
        let defs = Definitions::of::<InternalHolder>();

        assert_valid(
            &defs,
            "RouteOverrides",
            &json!({ "schemaVersion": 1, "global": { "opus": "z/glm" }, "providers": { "z": { "sonnet": "z/a" } } }),
        );
        assert_invalid(
            &defs,
            "RouteOverrides",
            &json!({ "schemaVersion": 1, "global": { "": "z/glm" } }),
        );

        assert_valid(
            &defs,
            "ResetSchedule",
            &json!({ "resets": [{ "identity": "work", "provider": "anthropic", "window": "fiveHour", "observedAt": "2026-12-16T10:00:00Z", "reset": false, "utilization": 0.25 }] }),
        );
        assert_invalid(
            &defs,
            "ResetSchedule",
            &json!({ "resets": [{ "identity": "work", "provider": "anthropic", "window": "fiveHour", "observedAt": "not-a-date", "reset": false }] }),
        );

        assert_valid(
            &defs,
            "PoolPickReport",
            &json!({
                "pool": "default",
                "directory": "/work",
                "pick": "work",
                "candidates": [{
                    "identity": "work",
                    "class": "scored",
                    "score": 0.8,
                    "scoreWindow": "fiveHour",
                    "feasible": true,
                    "plan": { "kind": "subscription", "capacity": 5, "recognised": true, "tier": "max" },
                    "reasons": []
                }],
                "missing": []
            }),
        );

        assert_valid(
            &defs,
            "AgentTree",
            &json!({
                "project": "p",
                "sessionId": "s1",
                "superseded": false,
                "agents": [{ "id": "a1", "kind": "subagent", "agentType": "Explore", "transcript": "t.jsonl", "children": [] }],
                "tasks": [],
                "workflowRuns": [],
                "problems": []
            }),
        );

        assert_valid(
            &defs,
            "UsageRecord",
            &json!({
                "schemaVersion": 1,
                "at": "2026-12-16T10:00:00Z",
                "provider": "anthropic",
                "route": "anthropic",
                "method": "POST",
                "endpoint": "/v1/messages",
                "status": 200,
                "latencyMs": 120,
                "durationMs": 450,
                "outcome": "completed"
            }),
        );

        assert_valid(
            &defs,
            "UsageSnapshot",
            &json!({
                "schemaVersion": 1,
                "identity": "work",
                "updatedAt": "2026-12-16T10:00:00Z",
                "providers": {
                    "anthropic": {
                        "lastStatus": 200,
                        "quota": {
                            "observedAt": "2026-12-16T10:00:00Z",
                            "source": "anthropic-probe",
                            "windows": [{ "measures": "utilization", "utilization": 0.2, "periodMs": 18000000 }]
                        }
                    }
                }
            }),
        );

        assert_valid(
            &defs,
            "ClaudeShimState",
            &json!({ "targetPath": "/usr/local/bin/claude", "method": "hardlink", "installedAtMs": 123456 }),
        );
        assert_invalid(
            &defs,
            "ClaudeShimState",
            &json!({ "targetPath": "", "method": "hardlink", "installedAtMs": 1 }),
        );

        assert_valid(
            &defs,
            "FarmManifest",
            &json!({
                "version": 1,
                "builtAtMs": 1000,
                "identity": "work",
                "cwd": "/repo",
                "claudeHome": "/home/user/.claude",
                "materialised": ["projects"],
                "links": [{ "rel": "settings.json", "target": "/home/user/.claude/settings.json" }]
            }),
        );
        assert_invalid(&defs, "FarmManifest", &json!({ "version": 2 }));

        assert_valid(
            &defs,
            "IdentityRenameJournal",
            &json!({
                "version": 1,
                "from": "old",
                "to": "new",
                "startedAt": "2026-12-16T10:00:00Z",
                "pid": 42,
                "steps": [{ "description": "step 1", "done": false, "started": true }]
            }),
        );

        assert_valid(
            &defs,
            "FrontDoorState",
            &json!({ "protocol": 12, "supervisorPid": 99, "port": 8080, "connectPort": 8081, "directPort": 8082 }),
        );
        assert_valid(
            &defs,
            "HeadroomState",
            &json!({ "supervisorPid": 99, "socketPath": "/tmp/hr.sock", "version": "0.1.0" }),
        );
        assert_valid(
            &defs,
            "McpPermissions",
            &json!({ "writes": false, "remoteControl": false }),
        );

        let check_doc = json!({
            "identity": { "name": null, "source": "none" },
            "configProfile": { "name": "default", "source": "identity-default" },
            "layers": [{ "id": 0, "kind": "global-config", "source": "/cfg/config.json" }],
            "entries": [{ "path": "settings.json", "shared": true, "via": "category-default", "category": "settings" }],
            "projectEncodingAmbiguities": [],
            "diagnostics": [],
            "ambientCredential": { "ok": true },
            "settingsExposure": [],
            "credential": { "applies": "stored-login" }
        });
        let _ = ShapeValue::Null;
        assert_valid(&defs, "CheckReport", &check_doc);
    }

    #[test]
    fn runtime_shape_validators_accept_and_reject_shapes() {
        assert!(
            route_overrides_result(&json!({ "schemaVersion": 1, "global": { "opus": "z/a" } }))
                .is_ok()
        );
        assert!(route_overrides_result(&json!({ "schemaVersion": 2 })).is_err());

        assert!(
            repairable_route_overrides_result(
                &json!({ "schemaVersion": 1, "identities": { "": { "": "" } } })
            )
            .is_ok()
        );
        assert!(
            repairable_route_overrides_result(&json!({ "schemaVersion": 1, "unknown": {} }))
                .is_err()
        );

        assert!(provider_aliases_result(&json!({ "z": "zai" })).is_ok());
        assert!(provider_aliases_result(&json!({ "": "zai" })).is_err());

        assert!(
            identity_rename_journal_result(&json!({
                "version": 1,
                "from": "old",
                "to": "new",
                "startedAt": "2026-12-16T10:00:00Z",
                "pid": 1,
                "steps": []
            }))
            .is_ok()
        );
        assert!(
            farm_manifest_result(&json!({
                "version": 1,
                "builtAtMs": 1,
                "identity": "work",
                "cwd": "/repo",
                "claudeHome": "/c",
                "materialised": [],
                "links": []
            }))
            .is_ok()
        );
        assert!(
            usage_snapshot_result(&json!({
                "schemaVersion": 1,
                "identity": "work",
                "updatedAt": "2026-12-16T10:00:00Z",
                "providers": {}
            }))
            .is_ok()
        );
    }
}
