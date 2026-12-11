import { StatuslineResolvedSchema, type StatuslineLayer, type StatuslineResolved } from "../../wasm/schemas.js";
import { ownEntry } from "../ownEntry";

/** The segments of the statusline's header, in the order they are drawn unless a setting reorders them. */
export const STATUSLINE_HEADER_SEGMENTS = ["model", "provider", "route", "account", "identity", "headroom", "project", "vcs", "effort", "advisor", "version", "outputStyle", "cost", "dailyCost", "sessionName", "duration", "speed", "extra"] as const;

/** The rows below the header, in the order they are drawn unless a setting reorders them: the context window's bar, the quota windows' bars, the added directories, the files the working tree has changed, the machine's memory bar, and the line of configuration counts, then the lines of text about the session read from its transcript: when it started and last answered, its prompt cache, its compactions and tokens, and what it is doing (its tool calls, the skills and MCP servers it has used, its agents and its todo list). */
export const STATUSLINE_ROWS = ["context", "quota", "addedDirs", "gitFiles", "memory", "environment", "sessionTime", "promptCache", "compactions", "tokens", "tools", "skills", "mcp", "agents", "todos"] as const;

/** The parts of the session-time row, in the order the row draws them. */
const STATUSLINE_SESSION_TIME_PARTS = ["started", "lastReply"] as const;

/** The lifetimes of Anthropic's prompt cache: the five minutes a cache write lives unless it asked for more, and the one-hour tier a request can opt into (https://docs.claude.com/en/docs/build-with-claude/prompt-caching). */
export const PROMPT_CACHE_TTL_SECONDS = { fiveMinutes: 300, oneHour: 3600 } as const;

/** The orange of the 256-colour palette, which no colour name stands for and the custom line is drawn in by default, as claude-hud draws its own. */
const ORANGE_PALETTE_INDEX = 208;

/** The named colours, as the terminal's own palette: `default` leaves the text in the terminal's colour, and `dim` is the faint attribute rather than a colour. */
export const STATUSLINE_COLOUR_NAMES = [
  "default",
  "dim",
  "black",
  "red",
  "green",
  "yellow",
  "blue",
  "magenta",
  "cyan",
  "white",
  "brightBlack",
  "brightRed",
  "brightGreen",
  "brightYellow",
  "brightBlue",
  "brightMagenta",
  "brightCyan",
  "brightWhite",
] as const;

/**
 * The segments and rows drawn when no layer sets `layout`: every element stock claude-hud draws under its own default configuration, then agent-shim's own. claude-hud's default draws the model with the platform label beside it, the project path with its added directories inline and its git status, the extra label once a command is given, and the context and usage bars (its `DEFAULT_CONFIG` and `DEFAULT_ELEMENT_ORDER` in `src/config.ts`, at the commit `src/statusline/parity/inventory.ts` names); here that is the model segment (whose platform `model.platform` draws, on by default), the project and vcs segments, the extra segment (which draws nothing until `extra.command` is set) and the context and quota rows. The `addedDirs` row is listed because claude-hud's default element order holds its added directories line, which it draws once `addedDirsLayout` is `line`; it draws nothing while `project.addedDirsLayout` is `inline`. The provider, route, account, identity and headroom segments are agent-shim's own and sit between the version control and the extra segment, in the order they have always had. A segment or row added later stays hidden until a layer lists it.
 */
const DEFAULT_HEADER_SEGMENTS: readonly (typeof STATUSLINE_HEADER_SEGMENTS)[number][] = ["model", "project", "vcs", "provider", "route", "account", "identity", "headroom", "extra"];
const DEFAULT_ROWS: readonly (typeof STATUSLINE_ROWS)[number][] = ["context", "quota", "addedDirs"];

/**
 * The defaults that follow stock claude-hud's own, so the default shows at least what claude-hud's default does (each is a value of claude-hud's `DEFAULT_CONFIG.display`, at the commit `src/statusline/parity/inventory.ts` names): the reset label is `showResetLabel: true`, the per-model windows are `showModelScopedUsage: true`, the weekly window's threshold is `sevenDayThreshold: 80`, the estimate when the client reports no percentage (or a negative one), or zero while tokens are held, is `autocompactBuffer: 'enabled'`, which adds the reserve, the breakdown is `showTokenBreakdown: true`, and the context bar's thresholds are `contextWarningThreshold: 70` and `contextCriticalThreshold: 85`, the latter also where claude-hud's breakdown starts (its `src/render/session-line.ts` and `src/render/lines/identity.ts` draw the breakdown from that same threshold). The platform label beside the model is drawn because claude-hud's `formatModelDisplay` (`src/render/model-display.ts`) appends the label `getProviderLabel` detects whatever its configuration says, so no value of its own turns it off.
 */
const CLAUDE_HUD_DEFAULTS = {
  model: { platform: true },
  usage: { resetLabel: true, modelScoped: true, sevenDayThreshold: 80 },
  context: { estimate: "buffered", breakdown: "critical", warnAt: 70, criticalAt: 85 },
} as const;

/** The named bundles of settings a layer can choose with `preset`: `standard` is what the statusline draws with no settings at all (claude-hud's default display and agent-shim's own segments), and the rest are claude-hud's presets. */
export const STATUSLINE_PRESETS = ["standard", "full", "essential", "minimal"] as const;

/** The keys every preset sets, and no others, so that choosing a preset in a deeper layer leaves nothing of a shallower layer's preset behind. They are the keys claude-hud's presets are written in terms of. */
interface PresetBundle {
  readonly layout: { readonly header: readonly (typeof STATUSLINE_HEADER_SEGMENTS)[number][]; readonly rows: readonly (typeof STATUSLINE_ROWS)[number][] };
  readonly git: { readonly enabled: boolean; readonly showDirty: boolean; readonly showAheadBehind: boolean; readonly showLineDiff: boolean };
  readonly jj: { readonly enabled: boolean; readonly showDirty: boolean; readonly showConflicts: boolean };
  readonly usage: { readonly resetLabel: boolean };
  readonly context: { readonly breakdown: "never" | "critical" };
}

/** claude-hud's version control style for all of its presets: git on, with the dirty marker, without ahead and behind and without file statistics. */
const GIT_WITH_DIRTY_MARKER = { enabled: true, showDirty: true, showAheadBehind: false, showLineDiff: false } as const;

/** Jujutsu off, with the markers it shows once opted in left at claude-hud's defaults. */
const JJ_OFF = { enabled: false, showDirty: true, showConflicts: true } as const;

/**
 * What each preset sets. `standard` is the default: everything claude-hud's own default configuration draws (the model, project, version control and extra segments over the context, quota and added directories rows, with the reset label and the token breakdown from its threshold), and agent-shim's provider, route, account, identity and headroom segments. All the others are claude-hud's presets as its guided configuration (`commands/configure.md`) defines them, for the elements the statusline has: each is a claude-hud configuration with that preset applied, so a toggle the preset does not list stays at claude-hud's default (the reset label on, the added directories on, usage on). `full` is the model, project, version control, effort, advisor, version, output style, cost, session name and duration, over the context, quota, added directories, memory, environment, tools, skills, mcp, agents, todos, prompt cache, compactions and session tokens rows, with the token breakdown on the context row from its threshold and Jujutsu on. `essential` is the model, project, version control and duration over the context, added directories, tools, agents and todos rows, and `minimal` is the same without the duration; neither adds the token breakdown. The segments and rows that are agent-shim's own (provider, route, account, identity, headroom, daily cost, speed, the changed files and the session times) are in none of claude-hud's three, because claude-hud's presets never turn them on.
 */
const PRESET_BUNDLES: Readonly<Record<(typeof STATUSLINE_PRESETS)[number], PresetBundle>> = {
  standard: { layout: { header: DEFAULT_HEADER_SEGMENTS, rows: DEFAULT_ROWS }, git: GIT_WITH_DIRTY_MARKER, jj: JJ_OFF, usage: { resetLabel: CLAUDE_HUD_DEFAULTS.usage.resetLabel }, context: { breakdown: CLAUDE_HUD_DEFAULTS.context.breakdown } },
  full: {
    layout: { header: ["model", "project", "vcs", "effort", "advisor", "version", "extra", "outputStyle", "cost", "sessionName", "duration"], rows: ["context", "quota", "addedDirs", "memory", "environment", "tools", "skills", "mcp", "agents", "todos", "promptCache", "compactions", "tokens"] },
    git: GIT_WITH_DIRTY_MARKER,
    jj: { enabled: true, showDirty: true, showConflicts: true },
    usage: { resetLabel: true },
    context: { breakdown: "critical" },
  },
  essential: { layout: { header: ["model", "project", "vcs", "extra", "duration"], rows: ["context", "addedDirs", "tools", "agents", "todos"] }, git: GIT_WITH_DIRTY_MARKER, jj: JJ_OFF, usage: { resetLabel: true }, context: { breakdown: "never" } },
  minimal: { layout: { header: ["model", "project", "vcs", "extra"], rows: ["context", "addedDirs"] }, git: GIT_WITH_DIRTY_MARKER, jj: JJ_OFF, usage: { resetLabel: true }, context: { breakdown: "never" } },
};

/** How many directory levels the project path shows: one to three, or the whole path. Written as text so that every value of a setting is one of a closed set of choices. */
export const STATUSLINE_PATH_LEVELS = ["1", "2", "3", "full"] as const;
/** The highest index of the 256-colour palette. */
export const MAX_STATUSLINE_PALETTE_INDEX = 255;

/** The most terminal columns a window label may take (a wide character takes two): a label is padded into a column beside its bar, so a wider one crowds the bar out at narrow widths. */
export const MAX_STATUSLINE_LABEL_COLUMNS = 12;

/** The fewest columns a line is drawn to: narrower than this a bar has no room beside its label and figures, so a line is never drawn to less, and a width set for the statusline is at least this. */
export const MIN_STATUSLINE_COLUMNS = 20;

/** The widest a terminal is taken to be: no terminal is wider, and a limit beyond it would only let a typing slip make every line unreadable. */
export const MAX_STATUSLINE_COLUMNS = 1000;

/** The longest an email address may be (RFC 5321's path limit less its angle brackets), so a cut at or beyond it never shortens an account. */
export const MAX_ACCOUNT_USER_CHARS = 254;

/** The most characters of text that comes from outside the statusline (a model name, an output style, an advisor) or that a setting replaces one with: longer than any real identifier of those kinds, and short enough to leave the header line room for its other segments. */
export const MAX_DISPLAY_TEXT_CHARS = 80;

/** The most arguments (the program included) the extra segment's command may have: a command that prints a label is a program and a few flags, and a longer list is a script that belongs in a file. */
export const MAX_EXTRA_COMMAND_ARGUMENTS = 16;

/** The longest one argument of the extra segment's command may be, in characters: well above any path or flag, and short enough that a settings file cannot be made to carry a payload as an argument. */
export const MAX_EXTRA_COMMAND_ARGUMENT_CHARS = 1024;

/** The settings group of the extra segment, whose `command` is the one statusline setting that runs a program the configuration chooses. Only the person's own layers may set it, which the project-file schema and the door's config API both enforce. */
export const STATUSLINE_EXTRA_GROUP = "extra" as const;

/** The share of the context window Claude Code reserves for compaction, as `/context` reports it. It is measured from Claude Code's output, not documented by Anthropic, and is a share of whatever window the client reports. */
export const AUTOCOMPACT_RESERVE_FRACTION = 0.165;

/** The share of the window held below which no reserve is added: compaction does not start early in a session, so the reserve would overstate a window that was just cleared. */
export const AUTOCOMPACT_RESERVE_RAMP_START = 0.05;

/** The share of the window held from which the whole reserve is added; between the ramp's start and this the reserve rises in a straight line. */
export const AUTOCOMPACT_RESERVE_RAMP_END = 0.5;

/** What a configuration layer may set: every group and every key optional, so a layer names only what it changes. The shape is the Rust type, and the layer is read by the generated schema. */
export type StatuslineSettings = StatuslineLayer;
/** The statusline with every setting decided, except the optional ones (`context.breakdownAt` and `context.autoCompactWindow`), which stay absent until a layer sets them. */
export type ResolvedStatusline = StatuslineResolved;

/** What the statusline draws when no layer sets a key. */
export const STATUSLINE_DEFAULTS: ResolvedStatusline = {
  language: "en",
  preset: "standard",
  layout: { header: [...DEFAULT_HEADER_SEGMENTS], rows: [...DEFAULT_ROWS], mode: "expanded", rule: "none", mergeBars: true, merge: [], rightAlign: [], maxWidth: 0, forceMaxWidth: false },
  model: { format: "full", override: "", source: "client", platform: CLAUDE_HUD_DEFAULTS.model.platform },
  provider: { name: "" },
  account: { parts: ["user", "organisation", "plan"], userLength: 0 },
  effort: { format: "full" },
  advisor: { override: "" },
  context: { bar: "shown", value: "both", warnAt: CLAUDE_HUD_DEFAULTS.context.warnAt, criticalAt: CLAUDE_HUD_DEFAULTS.context.criticalAt, estimate: CLAUDE_HUD_DEFAULTS.context.estimate, breakdown: CLAUDE_HUD_DEFAULTS.context.breakdown },
  customLine: { text: "", position: "last" },
  extra: { command: [] },
  bands: { warnAt: 70, criticalAt: 90 },
  labels: { fiveHour: "", sevenDay: "" },
  bar: { width: 10, gradient: "off", filled: "\u2588", empty: "\u2591" },
  usage: { value: "used", bar: true, compact: false, resetLabel: CLAUDE_HUD_DEFAULTS.usage.resetLabel, modelScoped: CLAUDE_HUD_DEFAULTS.usage.modelScoped, timeFormat: "relative", threshold: 0, sevenDayThreshold: CLAUDE_HUD_DEFAULTS.usage.sevenDayThreshold },
  clock: { hourCycle: "auto", seconds: false },
  cost: { routed: false },
  environment: { threshold: 0 },
  sessionTime: { parts: [...STATUSLINE_SESSION_TIME_PARTS] },
  promptCache: { ttlSeconds: PROMPT_CACHE_TTL_SECONDS.fiveMinutes },
  tools: { nameMaxLength: 0, maxVisible: 4 },
  colours: {
    context: "green",
    usage: "green",
    warning: "yellow",
    usageWarning: "yellow",
    critical: "red",
    model: "default",
    label: "default",
    empty: "brightBlack",
    project: "yellow",
    git: "magenta",
    gitBranch: "cyan",
    activity: "cyan",
    agent: "magenta",
    custom: ORANGE_PALETTE_INDEX,
  },
  project: { pathLevels: "1", addedDirsLayout: "inline" },
  git: { enabled: true, showDirty: true, showAheadBehind: false, showLineDiff: false, branchOverflow: "truncate", pushWarnAt: 0, pushCriticalAt: 0 },
  jj: { enabled: false, showDirty: true, showConflicts: true },
};

/** A plain JSON object, narrowed so its keys can be read without an assertion. */
export function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** `over` laid on `base`, key by key: objects merge, anything else (a scalar, a list) in `over` replaces what `base` has, and a null in `over` removes the key, which is how a layer unsets an optional setting a shallower layer set, or returns one with a default to that default. The result holds no null, whatever `base` was. Neither argument is changed. */
function mergeKeys(base: unknown, over: unknown): unknown {
  if (!isPlainObject(over)) {
    return over === undefined ? base : over;
  }
  const merged: Record<string, unknown> = isPlainObject(base) ? { ...base } : {};
  for (const [key, value] of Object.entries(over)) {
    if (value === null) {
      Reflect.deleteProperty(merged, key);
    } else {
      merged[key] = mergeKeys(ownEntry(merged, key), value);
    }
  }
  return merged;
}

/** The percentage of the context window from which the context row adds the token breakdown (with `context.breakdown` set to `critical`): `context.breakdownAt` where a layer sets it, the context bar's critical threshold while none does. */
export function contextBreakdownAt({ context }: Readonly<ResolvedStatusline>): number {
  return context.breakdownAt ?? context.criticalAt;
}

function isPresetName(value: unknown): value is (typeof STATUSLINE_PRESETS)[number] {
  return STATUSLINE_PRESETS.some((name) => name === value);
}

/**
 * `over` laid on `base`, key by key: objects merge, and anything else (a scalar, a list) in `over` replaces what `base` has. A null in `over` removes the key it names, which is how a layer unsets an optional setting, or returns one with a default to that default. A `preset` in `over` first lays its bundle on `base`, so the layer's own keys sit above the preset and the preset above every shallower layer; the result keeps the preset's name and the keys it set, which makes laying it again on the defaults change nothing. Neither argument is changed.
 */
export function mergeStatuslineSettings(base: unknown, over: unknown): unknown {
  const preset = isPlainObject(over) ? over.preset : undefined;
  return mergeKeys(isPresetName(preset) ? mergeKeys(base, PRESET_BUNDLES[preset]) : base, over);
}

/** The statusline's settings with the defaults filled in, or a message naming what is wrong when the combination is not drawable (a warning threshold must sit below its critical one, a right-aligned row must be in a merge group, and a forced width needs a width to force, which a per-key cascade cannot check layer by layer). */
export function resolveStatusline(settings: Readonly<StatuslineSettings> | undefined): ResolvedStatusline {
  // The nulls in the settings are removed before they are laid on the defaults, so a null returns a key with a default to that default, as merging the layers does, and leaves an optional key absent.
  const resolved = StatuslineResolvedSchema.parse(mergeStatuslineSettings(STATUSLINE_DEFAULTS, mergeKeys(undefined, settings)));
  if (resolved.bands.warnAt >= resolved.bands.criticalAt) {
    throw new RangeError(`statusline bands.warnAt (${String(resolved.bands.warnAt)}) must be below bands.criticalAt (${String(resolved.bands.criticalAt)})`);
  }
  if (resolved.context.warnAt >= resolved.context.criticalAt) {
    throw new RangeError(`statusline context.warnAt (${String(resolved.context.warnAt)}) must be below context.criticalAt (${String(resolved.context.criticalAt)}); set both when moving one`);
  }
  const merged = new Set(resolved.layout.merge.flat());
  const unmerged = resolved.layout.rightAlign.filter((row) => !merged.has(row));
  if (unmerged.length > 0) {
    throw new RangeError(`statusline layout.rightAlign names ${unmerged.join(", ")}, which no group in layout.merge contains`);
  }
  if (resolved.layout.forceMaxWidth && resolved.layout.maxWidth === 0) {
    throw new RangeError("statusline layout.forceMaxWidth needs layout.maxWidth to be set");
  }
  return resolved;
}

/** The environment variable that carries a launch's statusline settings (a JSON object of `StatuslineLayer`) to the statusline command the launched session runs. */
export const STATUSLINE_ENV = "AGENT_SHIM_STATUSLINE";
