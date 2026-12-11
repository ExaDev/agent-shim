import type { AntigravityProvider, CodexProvider, ConfigProfile, HttpProvider, Provider, RouterProvider } from "../../wasm/schemas.js";

/**
 * Every category a `~/.claude` entry can be classified into. `secret` is deliberately part of this list — it is a real classification the resolver acts on — but it is NOT part of `CategoryMapSchema`'s shape, because no configuration layer may ever toggle it. See OVERRIDABLE_CATEGORIES.
 */
export const CATEGORY_NAMES = ["secret", "runtime", "history", "knowledge", "settings"] as const;
export type CategoryName = (typeof CATEGORY_NAMES)[number];

/** The four categories a configuration layer is allowed to toggle. `secret` is absent by design. */
export const OVERRIDABLE_CATEGORIES = ["runtime", "history", "knowledge", "settings"] as const;
export type OverridableCategory = (typeof OVERRIDABLE_CATEGORIES)[number];

/** True when `name` is one of the four categories a configuration layer may toggle. */
export function isOverridableCategory(name: string): name is OverridableCategory {
  return OVERRIDABLE_CATEGORIES.some((category) => category === name);
}

/** True when `name` is any of the five classification categories, including `secret`. */
export function isCategoryName(name: string): name is CategoryName {
  return CATEGORY_NAMES.some((category) => category === name);
}

/**
 * The category toggle map's resolved shape — always exactly the four overridable categories, never the `all` pseudo-key `CategoryMapSchema` also accepts on input. Derived directly from `OverridableCategory` rather than `z.infer`red from a schema, since `CategoryMapSchema` itself carries a `.transform()` (whose inferred type follows the transform's *output*, so it can't be used to define its own output type without circularity) and a schema built solely to be `typeof`'d, never actually parsed with, would be dead weight at runtime for no benefit over a plain mapped type.
 */
export type CategoryMap = Partial<Record<OverridableCategory, boolean>>;

/**
 * Expands the `all` pseudo-category key, dropping `all` itself from the result. `all: true` opens every category meant to be shared across identities, which is every overridable category except `runtime`: `runtime` holds live per-process and per-machine state (daemon locks and auth status, PIDs, IDE and shell snapshots) that must never be pooled across running identities, so it opens only when named explicitly. `all: false` closes every overridable category, `runtime` included, so it also closes a `runtime` an earlier layer opened. An explicit named category always wins over the `all` expansion regardless of where it appears relative to `all` in the input: `{ all: true, runtime: true }` opens `runtime` too, and `{ all: true, history: false }` means "share everything except history", not "history is false, then immediately overwritten back to true".
 *
 * This is the one shared implementation `CategoryMapSchema`'s own transform, `launcher/cliOverride.ts`'s `--category`/`AGENT_SHIM_CATEGORY_OVERRIDE` handling, and `configProfiles.ts`'s `agent-shim profile set --category` all call, so `all` means the same thing regardless of which of those three input paths it arrived through.
 */
export function expandAllCategoryKey(pairs: Readonly<Record<string, boolean>>): Record<string, boolean> {
  const { all, ...rest } = pairs;
  if (all === undefined) {
    return { ...rest };
  }
  const expanded = Object.fromEntries(OVERRIDABLE_CATEGORIES.filter((category) => !all || category !== "runtime").map((category) => [category, all]));
  return { ...expanded, ...rest };
}

/** A duration literal: a positive integer count followed by a unit. Used by `newerThan`/`olderThan`. */
export const DURATION_RE = /^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$/;

/**
 * Every entries key is `<category>/<real-relative-path>`, always — never a bare path. The prefix is what makes a key unambiguous when two categories happen to share a top-level name, and it is what lets the resolver cross-check a key's *declared* category against the *real* classification of the path it names, catching an entry that tries to launder a secret path through a `runtime/...` key.
 */
export const ENTRY_KEY_RE = /^(?:secret|runtime|history|knowledge|settings)\/(?!\/)\S(?:.*\S)?$/;

/**
 * Where a resolved credential lands in the child's environment. `bearer` exports it as `ANTHROPIC_AUTH_TOKEN` (what relays and aggregators expect, and the default), `apiKey` as `ANTHROPIC_API_KEY` (sent as `x-api-key`, what a regular Anthropic API key needs), and `oauthToken` as `CLAUDE_CODE_OAUTH_TOKEN` (a long-lived subscription token from `claude setup-token`). `oauthToken` authenticates a login, not an endpoint, so only an identity may use it; see `PROVIDER_CREDENTIAL_TARGETS`.
 */
export const CREDENTIAL_TARGETS = ["bearer", "apiKey", "oauthToken"] as const;
export type CredentialTarget = (typeof CREDENTIAL_TARGETS)[number];

/** The targets a provider's credential may use: every target except `oauthToken`, which only an identity can carry. */
export const PROVIDER_CREDENTIAL_TARGETS = ["bearer", "apiKey"] as const;

/** The environment variable each credential target exports the token as. These are also the variables no provider `env` block may set, since agent-shim sets and clears them itself. */
export const CREDENTIAL_TARGET_VARS = {
  bearer: "ANTHROPIC_AUTH_TOKEN",
  apiKey: "ANTHROPIC_API_KEY",
  oauthToken: "CLAUDE_CODE_OAUTH_TOKEN",
} as const satisfies Record<CredentialTarget, string>;
export type CredentialTargetVar = (typeof CREDENTIAL_TARGET_VARS)[CredentialTarget];

/** Where a cached credential is kept: the macOS login Keychain, or a mode-0600 file under the agent-shim home. */
export const CREDENTIAL_CACHE_STORES = ["keychain", "file"] as const;
export type CredentialCacheStore = (typeof CREDENTIAL_CACHE_STORES)[number];

/** The env variables an http provider's `env` names the model of a tier with, in the order a bare provider name takes the first set one: Sonnet is the tier Claude Code's default model is, then the larger and the smaller. */
export const TIER_MODEL_ENV_VARIABLES = ["ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL"] as const;

/** The other variables an http provider's `env` names a model with: names the provider serves for a session launched on it, though they are not a tier a bare provider name defaults to. */
export const OTHER_MODEL_ENV_VARIABLES = ["ANTHROPIC_MODEL", "ANTHROPIC_SMALL_FAST_MODEL", "ANTHROPIC_DEFAULT_FABLE_MODEL"] as const;

/** Every env variable whose value names a model: the one list the blank-value rule of the schema and the reads of the door both go by. */
export const MODEL_ENV_VARIABLES: readonly string[] = [...OTHER_MODEL_ENV_VARIABLES, ...TIER_MODEL_ENV_VARIABLES];

/** The kinds of provider: `http` is an Anthropic Messages endpoint at a fixed `baseUrl` (the default when `kind` is absent), and `codex` is ChatGPT's Codex backend reached through agent-shim's own supervised translation daemon. */
export const PROVIDER_KINDS = ["http", "codex", "antigravity", "router"] as const;

/**
 * The operational modes for an Antigravity provider: `cloud` makes direct HTTPS calls to Google Gemini API or Vertex AI; `local` communicates with an Agent Client Protocol (ACP) server or local daemon.
 */
export const ANTIGRAVITY_MODES = ["cloud", "local"] as const;
export type AntigravityMode = (typeof ANTIGRAVITY_MODES)[number];

/** The Claude model tiers a provider maps onto its own models, highest first. */
export const CLAUDE_TIERS = ["fable", "opus", "sonnet", "haiku"] as const;
export type ClaudeTier = (typeof CLAUDE_TIERS)[number];

export const ANTIGRAVITY_EFFORTS = ["none", "low", "medium", "high", "xhigh", "max"] as const;
export type AntigravityEffort = (typeof ANTIGRAVITY_EFFORTS)[number];

export const ANTIGRAVITY_DEFAULT_MODE: AntigravityMode = "cloud";
export const ANTIGRAVITY_DEFAULT_MODEL = "gemini-3.8-flash-high";
/**
 * Each tier's shipped candidates in preference order, over the families the backend serves (the third-party Claude models, Gemini 4 Argon and Gemini Flash), whose quota windows are separate, so a request whose first choice is spent is served from a family that still has quota. Fable leads with Gemini 4 Argon, the backend's own default agent model and first in its recommended order; opus and sonnet lead with the Claude model of their name; haiku leads with Gemini Flash, which has no Claude counterpart. Every candidate holds a context window of a million tokens: the backend's open GPT-OSS model holds a ninth of that, too little for a Claude Code conversation to fall back to. Every name is one the backend lists as served.
 */
export const ANTIGRAVITY_DEFAULT_TIER_MODELS: Readonly<Record<ClaudeTier, readonly string[]>> = Object.freeze({
  fable: ["gemini-4-argon-high", "claude-opus-5-5-high", "gemini-3.8-flash-high"],
  opus: ["claude-opus-5-5-high", "gemini-4-argon-high", "gemini-3.8-flash-high"],
  sonnet: ["claude-sonnet-5-5-medium", "gemini-4-argon-medium", "gemini-3.8-flash-medium"],
  haiku: ["gemini-3.8-flash-low", "gemini-4-argon-low", "claude-sonnet-5-5-low"],
});
export const ANTIGRAVITY_DEFAULT_EFFORT: AntigravityEffort = "low";

/**
 * The Claude model tiers the codex translator maps, in the order they are matched: the first tier whose name is a substring of the requested model (case-insensitive) decides the codex model. `fable` comes before `opus` because a fable model name is the most specific.
 */

/** The reasoning efforts the codex backend accepts, plus `none`, which omits the reasoning block from the upstream request entirely. */
export const CODEX_EFFORTS = ["none", "low", "medium", "high"] as const;
export type CodexEffort = (typeof CODEX_EFFORTS)[number];

/**
 * Where a codex provider's upstream credential comes from. `codex-cli` replays the Codex CLI's own login (`~/.codex/auth.json`) against ChatGPT's Codex backend; `chatgpt-sign-in` uses the Sign in with ChatGPT grant that `agent-shim codex login` creates, spent against OpenAI's public Responses API.
 */
export const CODEX_LOGINS = ["codex-cli", "chatgpt-sign-in"] as const;
export type CodexLogin = (typeof CODEX_LOGINS)[number];

/** The login a codex provider uses when its `codex` block names none. */
export const CODEX_DEFAULT_LOGIN: CodexLogin = "codex-cli";

/** The codex model every tier maps to when neither its own tier entry nor `defaultModel` says otherwise. */
export const CODEX_DEFAULT_MODEL = "gpt-5.6-sol";

/** The shipped tier mapping: the flagship model for fable and opus, the mid-size one for sonnet, the small one for haiku. */
export const CODEX_DEFAULT_TIER_MODELS: Readonly<Record<ClaudeTier, string>> = Object.freeze({
  fable: "gpt-5.6-sol",
  opus: "gpt-5.6-sol",
  sonnet: "gpt-5.6-terra",
  haiku: "gpt-5.6-luna",
});

/** The shipped reasoning effort for a request that does not ask for one the backend accepts. */
export const CODEX_DEFAULT_EFFORT: CodexEffort = "low";

/** The longest delay a Node timer holds: `setTimeout` takes a signed 32-bit millisecond count (2^31 - 1 at most) and runs anything longer after 1 ms instead, so a bound past it would fire at once. */
export const MAX_TIMER_DELAY_MS = 2_147_483_647;

/** What the door does with tools that carry a `type` and no `input_schema` (such as web search, which Anthropic runs for a native session) when it forwards a request to an `http` provider: `forward` sends them as they are, `drop` removes them. */
export const SERVER_TOOLS_MODES = ["forward", "drop"] as const;
export type ServerToolsMode = (typeof SERVER_TOOLS_MODES)[number];

/** What the door does with `tool_reference` content items (the result of a ToolSearch, kept in a session's history) in a request it forwards to an `http` provider: `forward` sends them as they are, `text` replaces each with a text item naming the tool. */
export const TOOL_REFERENCES_MODES = ["forward", "text"] as const;
export type ToolReferencesMode = (typeof TOOL_REFERENCES_MODES)[number];

/** True when `provider` is an http provider. */
export function isHttpProvider(provider: Provider): provider is HttpProvider {
  return provider.kind === undefined || provider.kind === "http";
}

/** True when `provider` is a codex provider. `kind` is the tag, since a codex provider's own distinguishing block is optional. */
export function isCodexProvider(provider: Provider): provider is CodexProvider {
  return provider.kind === "codex";
}

/** True when `provider` is an antigravity provider. */
export function isRouterProvider(provider: Provider): provider is RouterProvider {
  return provider.kind === "router";
}

export function isAntigravityProvider(provider: Provider): provider is AntigravityProvider {
  return provider.kind === "antigravity";
}

/**
 * A named, reusable configuration profile at `~/.agent-shim/config-profiles/<name>.json`.
 *
 * `extends` is a flat array of other profiles' *names*, deliberately not a self-referential `z.lazy()` schema: nothing in this shape points back at a profile object, so each file validates in isolation and the extends graph is walked at resolve time. That also means Zod cannot detect a circular `extends` definition — the walker in `src/resolve/extends.ts` carries its own cycle guard.
 */
export const SELECTION_MODES = ["ordered", "most-allowance", "soonest-reset", "spread", "adaptive", "lowest-latency", "highest-success", "cheapest"] as const;
export type SelectionModeName = (typeof SELECTION_MODES)[number];

/** The prefix that turns a pool name into an identity selector. `:` is outside an identity name's character set, so a selector can never be mistaken for an identity. */
export const POOL_SELECTOR_PREFIX = "pool:";

/** The identity a member entry names, whichever form the entry takes. */
export function poolMemberIdentity(member: string | { readonly identity: string }): string {
  return typeof member === "string" ? member : member.identity;
}

/** The preference modes a pool may choose among its members with. */
export const POOL_PREFERENCES = ["score", "listed"] as const;
export type PoolPreference = (typeof POOL_PREFERENCES)[number];

/** The weekdays an anchor can name, Monday first, as the lowercase three-letter names `--anchor` takes. */
export const WEEKDAYS = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"] as const;
export type Weekday = (typeof WEEKDAYS)[number];

/** The quota windows a job can be timed against. */
export const JOB_WINDOWS = ["fiveHour", "sevenDay"] as const;
export type JobWindow = (typeof JOB_WINDOWS)[number];

/**
 * The user-global headroom daemon block: how agent-shim installs and supervises the local headroom proxy when a launch routes through it. Deliberately global-only: the daemon is one per machine (one per AGENT_SHIM_HOME), so a per-directory or per-profile setting would be a claim about the same singleton from several places at once.
 */
/** `cache` freezes earlier turns for provider prefix-cache hits; `token` may rewrite them for more compression. */
export const HEADROOM_MODES = ["cache", "token"] as const;

/** `default` keeps headroom's retrieval markers and `headroom_retrieve` tool; `lossless` compacts tool output with no markers; `none` drops both the markers and the tool, so an original cannot be recovered. */
export const HEADROOM_CCR_MODES = ["default", "lossless", "none"] as const;

/** The release channels headroom gates its experimental features behind. `beta` unlocks read maturation, `canary` the tool-result interceptors, and `dev` both. */
export const HEADROOM_ROLLOUT_CHANNELS = ["beta", "canary", "dev"] as const;

/**
 * The default `headroom.source` install spec: the ExaDev headroom repository, with the `proxy` extra that provides the `headroom proxy` entry point. Pinned to a full commit SHA on the fork's `main`, because a branch name can be rebased or deleted and would change or break every fresh install. The pinned commit must carry every capability the supervisor starts the daemon with: the per-session savings work, `headroom proxy --uds` (the unix-socket listener) and `headroom proxy --allowed-base-urls-file` (the allowlist file the daemon re-reads on change); bump it deliberately when the fork changes any of them, and never to a commit that lacks one. Kept here rather than in the supervisor because it is the schema's own documented default, referenced by `HeadroomGlobalConfigSchema`'s field docs.
 */
export const HEADROOM_DEFAULT_SOURCE = "headroom-ai[proxy] @ git+https://github.com/ExaDev/headroom@77d2522aff4b2f6772980511af811a755602dc02";

/**
 * The default `headroom.idleShutdownMinutes`: long enough that back-to-back sessions keep the daemon warm through a coffee break, short enough that an abandoned daemon frees its memory the same working day rather than squatting until reboot.
 */
export const HEADROOM_DEFAULT_IDLE_SHUTDOWN_MINUTES = 15;

/**
 * The default `frontdoor.idleShutdownMinutes`, the same trade-off as headroom's: warm through a break, gone the same working day once abandoned.
 */
export const FRONTDOOR_DEFAULT_IDLE_SHUTDOWN_MINUTES = 15;

/**
 * The launch-time update modes. `off` never touches the network at launch; `notify` checks for a newer release on a cooldown and prints one line naming it and the command to apply it; `auto` additionally applies the update in the background.
 */
export const UPDATE_MODES = ["off", "notify", "auto"] as const;
export type UpdateMode = (typeof UPDATE_MODES)[number];

/**
 * Whether a category is shared when no configuration layer says otherwise. This is the final fallback beneath every layer of the cascade, matching the README's category table: every identity shares the same `knowledge`, `settings`, and `history` out of the box — only `runtime` (live per-process/machine state that cannot be meaningfully shared) stays closed by default, and `secret` can never be shared at all. Identities differ in credentials, not in the data they see.
 */
export const SHIPPED_CATEGORY_DEFAULTS: Readonly<Record<CategoryName, boolean>> = Object.freeze({
  secret: false,
  runtime: false,
  history: true,
  knowledge: true,
  settings: true,
});

/** The entries of a file: each key `<category>/<path>` with a boolean or a guarded boolean. */
export type Entries = NonNullable<ConfigProfile["entries"]>;
