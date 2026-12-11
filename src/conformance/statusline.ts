import { drawsNothing } from "../statusline/blank";
import { truncateToColumns, truncateWithEllipsis, visibleLength } from "../statusline/ansi";
import { graphemesOf } from "../statusline/graphemes";
import { formatBytes, memoryUseFromMeminfo, usedBytesFromVmStat } from "../statusline/memoryUse";
import { writtenPercent } from "../statusline/percent";
import { hidesSubscriptionWindows, isBedrockModelId, modelPlatformOf } from "../statusline/platform";
import { addedDirNames, formatProjectPath } from "../statusline/projectPath";
import { blendRgb, rgbOfHex, rgbOfSetting, type Rgb } from "../statusline/colour";
import { parseClientPayload, viewOf } from "../statusline/payload";
import { costSegment } from "../statusline/elements/header/cost";
import { effortSegment } from "../statusline/elements/header/effort";
import { identitySegment } from "../statusline/elements/header/identity";
import { projectSegment } from "../statusline/elements/header/project";
import { providerSegment } from "../statusline/elements/header/provider";
import { versionSegment } from "../statusline/elements/header/version";
import { accountSegment } from "../statusline/elements/header/account";
import { durationSegment } from "../statusline/elements/header/duration";
import { sessionNameSegment } from "../statusline/elements/header/sessionName";
import { addedDirsRow } from "../statusline/elements/rows/addedDirs";
import { compactionsRow } from "../statusline/elements/rows/compactions";
import { memoryRow } from "../statusline/elements/rows/memory";
import { tokensRow } from "../statusline/elements/rows/tokens";
import { parseTranscriptRecord, type TranscriptRecord } from "../statusline/transcript/record";
import { EMPTY_LATEST_STATE, EMPTY_SESSION_STATE, foldLatest, foldSession, sessionFactsOf } from "../statusline/transcript/session";
import { EMPTY_TOKEN_STATE, foldTokens, type TokenState } from "../statusline/transcript/tokens";
import { formatAgo, formatElapsed, formatSpan } from "../statusline/elements/sessionFormat";
import { CALL_DIGEST_CHARS, EMPTY_ACTIVITY_LATEST, EMPTY_ACTIVITY_STATE, MAX_COUNTED_NAMES, MAX_REMEMBERED_CALLS, MAX_SKIPPED_CALLS, activityFactsOf, bashLiveLimitMs, foldActivity, foldActivityLatest, replayMemoryOf } from "../statusline/transcript/activity";
import type { RowOutput } from "../statusline/elements/context";
import { advisorSegment } from "../statusline/elements/header/advisor";
import { renderStatuslineBlock } from "../statusline/render";
import { widthsOf } from "../statusline/width";
import { enrichStatuslinePayload, lastMainLoopRecord } from "../statusline/enrich";
import { readAccountMetadata } from "../usage/account";
import { headroomSessionIdOf, headroomSessionPath, headroomStatsOf, headroomTargetOf } from "../statusline/headroom";
import { IdentitySchema } from "../../wasm/schemas.js";
import { readJson } from "../config/store";
import { isStoredName } from "../wasm";
import { buildLayoutPaths } from "../paths";
import { verifyHeadroomSocket, type SocketPathStat } from "../headroom/socket";
import { headroomSocketTarget } from "../frontdoor/status";
import type { HeadroomFs } from "../headroom/state";
import { readUsageLog, readUsageSnapshot } from "../usage/read";
import { AccountMetadataSchema, UsageSnapshotSchema } from "../usage/schema";
import { speedSegment } from "../statusline/elements/header/speed";
import { dailyCostSegment } from "../statusline/elements/header/cost";
import { recordDailySpend } from "../statusline/dailyLedger";
import { outputStyleSegment } from "../statusline/elements/header/outputStyle";
import { environmentRow } from "../statusline/elements/rows/environment";
import { extraSegment } from "../statusline/elements/header/extra";
import { contextFrameOf } from "../statusline/contextFrame";
import { readTranscriptIdentity } from "../statusline/identityTranscript";
import { customLineOf } from "../statusline/elements/customLine";
import { readTranscript } from "../statusline/transcript/reader";
import { fakeRenderContext, fakeStatuslineFilesystem, fakeStatuslinePorts } from "../statusline/testing";
import { vcsSegment } from "../statusline/elements/header/vcs";
import { gitFilesRow } from "../statusline/elements/rows/gitFiles";
import { quotaRow } from "../statusline/elements/rows/quota";
import { promptCacheRow } from "../statusline/elements/rows/promptCache";
import { sessionTimeRow } from "../statusline/elements/rows/sessionTime";
import { contextRow } from "../statusline/elements/rows/context";
import { agentsRow } from "../statusline/elements/rows/agents";
import { toolsRow } from "../statusline/elements/rows/tools";
import { mcpRow } from "../statusline/elements/rows/mcp";
import { skillsRow } from "../statusline/elements/rows/skills";
import { todosRow } from "../statusline/elements/rows/todos";
import { formatWallClock } from "../statusline/wallClock";
import { headroomSegment } from "../statusline/elements/header/headroom";
import { modelSegment } from "../statusline/elements/header/model";
import { routeSegment } from "../statusline/elements/header/route";
import { parseClaudeModelId } from "../statusline/modelId";
import type { RenderContext } from "../statusline/elements/context";
import type { StatuslineSummary } from "../statusline/enrich";
import { formatStatuslineKeys, statuslineKeys } from "../statusline/keys";
import { doorCostUsdOf, formatUsd } from "../statusline/cost";
import { layoutBarGrid, type BarGroup, type BarUnit } from "../statusline/barGrid";
import { headerUnits, layoutHeader, packLines } from "../statusline/headerLayout";
import { compactUnits, layoutRows, type DrawnRow } from "../statusline/rowsLayout";
import { colourEnabled, createPalette } from "../statusline/palette";
import { barCell, formatDuration, formatTokens, statusColor, type BarStyle } from "../statusline/style";
import { CATALOGUES, fillPlaceholders, translatorFor } from "../statusline/messages/catalogues";
import { aroundValue, AROUND_VALUE_IDS, paintCore, writeAround } from "../statusline/messages/around";
import { STATUSLINE_LANGUAGES } from "../statusline/messages/languages";
import { boundedVisibleWords, sanitiseDisplayText, stripEscapeSequences, visibleDisplayText } from "../statusline/sanitise";
import { speedBetween, type SpeedSample } from "../statusline/speed";
import { mergeStatuslineSettings, resolveStatusline, type ResolvedStatusline, STATUSLINE_DEFAULTS, STATUSLINE_HEADER_SEGMENTS, STATUSLINE_PATH_LEVELS, STATUSLINE_ROWS } from "../config/statusline";
import { StatuslineLayerSchema, StatuslineResolvedSchema } from "../../wasm/schemas.js";
import { z } from "zod";

import { ownEntry } from "../ownEntry";
import { environment, numeric, text } from "./args";
import type { CaseTable } from "../../conformance/runner/run.mjs";

/** An argument that is text, or `null` for none. */
function nullableText(value: unknown): string | undefined {
  return value === null ? undefined : text(value);
}

/** The channels of a colour. */
const CHANNELS = 3;

/** An argument that is three channels. */
function rgb(value: unknown): Rgb {
  if (!Array.isArray(value) || value.length !== CHANNELS) {
    throw new TypeError(`expected three channels, got ${JSON.stringify(value)}`);
  }
  return [numeric(value[0]), numeric(value[1]), numeric(value[2])];
}

/** An argument that is a speed sample (`at`, and optionally `outputTokens` and `transcriptBytes`), or `null` for none. */
function speedSample(value: unknown): SpeedSample | undefined {
  if (value === null) {
    return undefined;
  }
  if (typeof value !== "object" || Array.isArray(value)) {
    throw new TypeError(`expected a sample, got ${JSON.stringify(value)}`);
  }
  const fields: Readonly<Record<string, unknown>> = { ...value };
  const optional = (name: string): number | undefined => {
    const field = ownEntry(fields, name);
    return field === undefined ? undefined : numeric(field);
  };
  return { at: numeric(ownEntry(fields, "at")), outputTokens: optional("outputTokens"), transcriptBytes: optional("transcriptBytes") };
}

/** The colours of a case, every role, read as a resolved statusline holds them: placed in the resolved statusline of the defaults, read by the generated schema, and picked back out, with its issues raised as a schema's own. */
const ColoursSchema = z.unknown().transform((value, context) => {
  const read = StatuslineResolvedSchema.safeParse({ ...STATUSLINE_DEFAULTS, colours: value });
  if (read.success) {
    return read.data.colours;
  }
  for (const issue of read.error.issues) {
    context.addIssue({ code: "custom", message: issue.message, path: issue.path.slice(1) });
  }
  return z.NEVER;
});

/** The colours of a case: every role, as a resolved statusline holds them. */
function colours(value: unknown): ResolvedStatusline["colours"] {
  return ColoursSchema.parse(value);
}

/** A colour as a layer writes one for the context role, read by the generated schema of a layer. */
function colourSetting(value: unknown): NonNullable<NonNullable<ReturnType<typeof StatuslineLayerSchema.parse>["colours"]>["context"]> {
  const colour = StatuslineLayerSchema.parse({ colours: { context: value } }).colours?.context;
  if (colour === undefined) {
    throw new TypeError("a colour setting is given");
  }
  return colour;
}

/** The role a case names. */
function role(value: unknown): keyof ResolvedStatusline["colours"] {
  return z.custom<keyof ResolvedStatusline["colours"]>((name) => typeof name === "string" && Object.hasOwn(STATUSLINE_DEFAULTS.colours, name)).parse(value);
}

/** The way a case describes a bar's look: the colours, whether colour is on, the bands and the bar's own choices. */
function barStyle(value: unknown): BarStyle {
  const schema = z.strictObject({
    colours: ColoursSchema,
    enabled: z.boolean(),
    bands: z.strictObject({ warnAt: z.number(), criticalAt: z.number() }),
    okRole: z.enum(["context", "usage"]),
    gradient: z.enum(["off", "use", "width"]),
    bandFraction: z.number().nullable(),
    filled: z.string(),
    empty: z.string(),
  });
  const style = schema.parse(value);
  return {
    bands: style.bands,
    palette: createPalette(style.colours, style.enabled),
    okRole: style.okRole,
    gradient: style.gradient,
    ...(style.bandFraction === null ? {} : { bandFraction: style.bandFraction }),
    filled: style.filled,
    empty: style.empty,
  };
}

/** The groups of units a case lays out: every bar a prefix and a suffix, drawn as a row of hashes the width asked for. */
function barUnits(value: unknown): readonly BarUnit[] {
  const cell = z.strictObject({ prefix: z.string(), suffix: z.string() });
  const units = z.array(z.array(z.array(cell))).parse(value);
  return units.map((unit) => unit.map((group): BarGroup => group.map((entry) => ({ ...entry, draw: (cells: number) => `[${"#".repeat(cells)}]` }))));
}

/** The bar cells of a case, each drawn as a row of hashes the width asked for. */
/** The columns a row has in a case that does not say, and the columns the terminal holds beyond them. */
const DEFAULT_CASE_WIDTH = 76;
const TERMINAL_MARGIN = 4;

const providerQuotaWindow = z.strictObject({ measures: z.string(), utilization: z.number(), resetsAt: z.string().optional(), periodMs: z.number().optional() });

/** A window as the summary holds it: the reset and the length are present only when given. */
function quotaWindowsOf(windows: readonly z.infer<typeof providerQuotaWindow>[] | undefined): { measures: string; utilization: number; resetsAt: string | undefined; periodMs?: number }[] {
  return (windows ?? []).map((window) => ({ measures: window.measures, utilization: window.utilization, resetsAt: window.resetsAt, ...(window.periodMs === undefined ? {} : { periodMs: window.periodMs }) }));
}
const namesFact = z.strictObject({ names: z.array(z.string()), total: z.number(), exact: z.boolean() });
const cellSchema = z.strictObject({ prefix: z.string(), suffix: z.string() });

function drawnCell(entry: z.infer<typeof cellSchema>): BarGroup[number] {
  return { ...entry, draw: (cells: number) => `[${"#".repeat(cells)}]` };
}

/** The rows a case lays out: each named and either bars or lines of text. */
function drawnRows(value: unknown): readonly DrawnRow[] {
  const output = z.union([z.strictObject({ kind: z.literal("bars"), cells: z.array(cellSchema) }), z.strictObject({ kind: z.literal("lines"), lines: z.array(z.string()) })]);
  return z.array(z.strictObject({ name: z.enum(STATUSLINE_ROWS), output })).parse(value).map(({ name, output: drawn }) => ({ name, output: drawn.kind === "bars" ? { kind: "bars", cells: drawn.cells.map(drawnCell) } : { kind: "text", lines: drawn.lines } }));
}

/** What stands in for a painter in a case: it wraps what it is given in angle brackets, so what was painted shows. */
const angle = (value: string): string => `<${value}>`;

/** The values of a message's placeholders as a case writes them: text and numbers. */
function messageValues(value: unknown): Readonly<Record<string, string | number>> {
  return z.record(z.string(), z.union([z.string(), z.number()])).parse(value);
}

/** `value` as JSON holds it: members that are undefined are left out. */
function plain(value: unknown): unknown {
  const kept: unknown = JSON.parse(JSON.stringify(value));
  return kept;
}

/** What a case says of the session for an element: the payload, the facts the door knows, the settings a layer sets and whether colour is on. Nothing the element could read from the machine is available. */
function renderContext(value: unknown): RenderContext {
  const spec = z
    .strictObject({
      payload: z.unknown(),
      summary: z
        .strictObject({
          identity: z.string(),
          identityLabel: z.string(),
          provider: z.string(),
          providerAccountEmail: z.string(),
          providerPlan: z.string(),
          loginAccountEmail: z.string(),
          loginRateLimitTier: z.string(),
          loginOrganizationName: z.string(),
          loginOrganizationType: z.string(),
          loginSeatTier: z.string(),
          loginPlan: z.string(),
          doorCostUsd: z.number(),
          fiveHourUsed: z.number(),
          fiveHourResetAt: z.string(),
          sevenDayUsed: z.number(),
          sevenDayResetAt: z.string(),
          providerQuotaWindows: z.array(providerQuotaWindow),
          quotaFamilies: z.array(providerQuotaWindow),
          headroom: z.strictObject({ tokensSaved: z.number().optional(), savingsPercent: z.number().optional(), savingsUsd: z.number().optional() }),
          routedTarget: z.string(),
          modelChoice: z.strictObject({ requested: z.string(), served: z.string(), provider: z.string(), providers: z.array(z.string()) }),
        })
        .partial(),
      settings: z.unknown(),
      colour: z.boolean(),
      env: z.record(z.string(), z.string()).default({}),
      transcriptIdentity: z.strictObject({ model: z.string().optional(), advisor: z.string().optional() }).default({}),
      now: z.number().default(0),
      terminalWidth: z.number().optional(),
      lineWidth: z.number().optional(),
      stackedUnderDefault: z.boolean().default(false),
      commands: z.array(z.strictObject({ file: z.string(), args: z.array(z.string()), cwd: z.string(), output: z.string(), leading: z.boolean().optional() })).default([]),
      entries: z.record(z.string(), z.enum(["directory", "file", "other"])).default({}),
      files: z.record(z.string(), z.string()).default({}),
      links: z.record(z.string(), z.string()).default({}),
      modified: z.record(z.string(), z.number()).default({}),
      clock: z.strictObject({ locale: z.string(), timeZone: z.string() }).default({ locale: "en-GB", timeZone: "UTC" }),
      width: z.number().default(DEFAULT_CASE_WIDTH),
      memoryUse: z.strictObject({ usedBytes: z.number(), totalBytes: z.number() }).optional(),
      transcript: z
        .strictObject({
          complete: z.boolean(),
          session: z.strictObject({ title: z.string(), startedAtMs: z.number(), lastResponseAtMs: z.number(), compactions: z.number(), promptCache: z.strictObject({ anchorAtMs: z.number(), ttlSeconds: z.number().optional() }) }).partial().default({}),
          tokens: z.strictObject({ inputTokens: z.number(), outputTokens: z.number(), cacheCreationTokens: z.number(), cacheReadTokens: z.number() }).partial().default({}),
          tools: z.array(z.strictObject({ name: z.string(), target: z.string().optional(), status: z.enum(["running", "completed", "error"]) })).default([]),
          agents: z.array(z.strictObject({ type: z.string().optional(), model: z.string().optional(), description: z.string().optional(), status: z.enum(["running", "completed"]), startedAtMs: z.number().optional(), endedAtMs: z.number().optional() })).default([]),
          skills: namesFact.optional(),
          mcpServers: namesFact.optional(),
          todos: z.array(z.strictObject({ content: z.string().optional(), status: z.enum(["pending", "in_progress", "completed"]) })).default([]),
        })
        .optional(),
    })
    .parse(value);
  const payload = parseClientPayload(spec.payload);
  const settings = resolveStatusline(spec.settings === null ? undefined : StatuslineLayerSchema.parse(spec.settings));
  const { headroom, ...given } = spec.summary;
  const summary: StatuslineSummary = { identity: undefined, provider: undefined, providerAccountEmail: undefined, providerAccountSub: undefined, providerPlan: undefined, loginAccountEmail: undefined, loginRateLimitTier: undefined, loginOrganizationName: undefined, loginOrganizationType: undefined, loginSeatTier: undefined, loginPlan: undefined, fiveHourUsed: undefined, fiveHourResetAt: undefined, sevenDayUsed: undefined, sevenDayResetAt: undefined, ...given, providerQuotaWindows: quotaWindowsOf(given.providerQuotaWindows), quotaFamilies: quotaWindowsOf(given.quotaFamilies), headroom: headroom === undefined ? undefined : { tokensSaved: headroom.tokensSaved, savingsPercent: headroom.savingsPercent, savingsUsd: headroom.savingsUsd } };
  const nothing = (): undefined => undefined;
  const files = fakeStatuslineFilesystem(spec.files, spec.links).ports;
  return {
    summary,
    view: viewOf(payload),
    payload,
    nowMs: spec.now,
    terminalWidth: spec.terminalWidth ?? spec.width + TERMINAL_MARGIN,
    width: spec.width,
    settings,
    t: translatorFor(settings.language),
    palette: createPalette(settings.colours, spec.colour),
    ports: { env: spec.env, homeDirectory: "/srv/home", stateDirectory: "/srv/state", clock: spec.clock, readText: files.readText, readRange: files.readRange, listDirectory: files.listDirectory, writeText: nothing, removePath: nothing, run: (file, args, cwd) => spec.commands.find((command) => command.file === file && command.cwd === cwd && (command.leading === true ? args.length >= command.args.length : command.args.length === args.length) && command.args.every((arg, at) => arg === args[at]))?.output, entryKind: (path) => files.entryKind(path) ?? ownEntry(spec.entries, path), realPath: (path) => files.realPath(path) ?? (ownEntry(spec.entries, path) === undefined ? undefined : path), modifiedAtMs: (path) => ownEntry(spec.modified, path), fileSize: files.fileSize, absolutePath: (path) => path, memoryUse: () => spec.memoryUse },
    transcriptIdentity: () => ({ model: spec.transcriptIdentity.model, advisor: spec.transcriptIdentity.advisor }),
    transcript: () =>
      spec.transcript === undefined
        ? undefined
        : {
            bytes: 0,
            complete: spec.transcript.complete,
            session: { ...sessionFactsOf(EMPTY_SESSION_STATE), ...spec.transcript.session, promptCache: spec.transcript.session.promptCache === undefined ? undefined : { anchorAtMs: spec.transcript.session.promptCache.anchorAtMs, ttlSeconds: spec.transcript.session.promptCache.ttlSeconds } },
            tokens: { ...EMPTY_TOKEN_STATE.totals, ...spec.transcript.tokens },
            activity: { ...activityFactsOf(EMPTY_ACTIVITY_STATE, spec.now, { bashMs: 0 }), tools: spec.transcript.tools.map((tool) => ({ name: tool.name, target: tool.target, status: tool.status })), agents: spec.transcript.agents.map((agent) => ({ type: agent.type, model: agent.model, description: agent.description, status: agent.status, startedAtMs: agent.startedAtMs, endedAtMs: agent.endedAtMs })), ...(spec.transcript.skills === undefined ? {} : { skills: spec.transcript.skills }), ...(spec.transcript.mcpServers === undefined ? {} : { mcpServers: spec.transcript.mcpServers }), todos: spec.transcript.todos.map((todo) => ({ content: todo.content, status: todo.status })) },
          },
    contextFrame: () => payload.context_window,
  };
}

/** The cells a bar of a row is drawn at in a case. */
const CASE_BAR_CELLS = 10;

/** A run of generated transcript lines, so a case that needs thousands of calls holds a few words: `repeat` assistant records, each making one call whose id is `idPrefix` and its number (counting from `from`), of the kind `tool` (`read`, `skill` or `mcp`), each `stepMs` after the one before from `startMs` (or with no time when `timed` is false), and each followed by a block of `padBytes` letters, so a few lines fill the bytes of a window. */
const DEFAULT_STEP_MS = 1000;
const DEFAULT_RENDER_COLUMNS = 80;

/** What a port a case does not give is: a call to it is a mistake in the case. */
function neverCalled(): never {
  throw new Error("a port the case does not provide was called");
}

/** A usage-store filesystem over the files a case holds: each is read whole, and a directory lists the names directly beneath it. */
function usageFs(files: unknown): { readonly readFileUtf8: (file: string) => string | undefined; readonly readdir: (directory: string) => readonly string[] } {
  const held = z.record(z.string(), z.string()).parse(files);
  return {
    readFileUtf8: (file) => ownEntry(held, file),
    readdir: (directory) => [...new Set(Object.keys(held).filter((file) => file.startsWith(`${directory}/`)).map((file) => file.slice(directory.length + 1).split("/")[0] ?? ""))],
  };
}
const generatedRun = z.strictObject({ repeat: z.number().int().nonnegative(), idPrefix: z.string(), tool: z.enum(["read", "skill", "mcp"]), from: z.number().int().default(0), startMs: z.number().default(0), stepMs: z.number().default(DEFAULT_STEP_MS), timed: z.boolean().default(true), padBytes: z.number().int().nonnegative().default(0) });

/** The lines a case gives for the activity facts: each is a line of text, or a run of generated ones. */
function activityLines(items: unknown): string[] {
  return z
    .array(z.union([z.string(), generatedRun]))
    .parse(items)
    .flatMap((item) => {
      if (typeof item === "string") {
        return [item];
      }
      return Array.from({ length: item.repeat }, (_, at) => {
        const number = item.from + at;
        const id = `${item.idPrefix}${String(number)}`;
        const call = item.tool === "read" ? { type: "tool_use", id, name: "Read", input: { file_path: `/srv/${id}` } } : item.tool === "skill" ? { type: "tool_use", id, name: "Skill", input: { skill: id } } : { type: "tool_use", id, name: `mcp__${id}__tool` };
        return JSON.stringify({ type: "assistant", ...(item.timed ? { timestamp: new Date(item.startMs + at * item.stepMs).toISOString() } : {}), message: { id: `m-${id}`, content: item.padBytes === 0 ? [call] : [call, { type: "text", text: "x".repeat(item.padBytes) }] } });
      });
    });
}

/** A part of a transcript's text a case writes: a line (the newline is added), `raw` text with none (a record still being written), a run of generated lines, or a line of `filler` bytes holding nothing the statusline reads. */
const transcriptPart = z.union([z.string(), z.strictObject({ raw: z.string() }), generatedRun, z.strictObject({ filler: z.number().int().positive() })]);

function transcriptText(parts: readonly z.infer<typeof transcriptPart>[]): string {
  return parts
    .map((part) => {
      if (typeof part === "string") {
        return `${part}\n`;
      }
      if ("raw" in part) {
        return part.raw;
      }
      if ("filler" in part) {
        return `${JSON.stringify({ type: "user", message: { content: "x".repeat(part.filler) } })}\n`;
      }
      return activityLines([part]).map((line) => `${line}\n`).join("");
    })
    .join("");
}

const TRANSCRIPT_PATH = "/work/test/transcript.jsonl";

/** The digits of a seeded record's number in its file name, and the digits of a cache file's digest a case keeps in its name. */
const SEED_NAME_DIGITS = 4;
const KEPT_DIGEST_DIGITS = 8;

/** A cache file's path with the 64 hexadecimal digits of the digest in its name cut to the first eight, so that a case names a file without holding something that looks like an identifier. */
function shortDigestName(file: string): string {
  return file.replace(/-([0-9a-f]{64})\.json$/u, (_match, digest: string) => `-${digest.slice(0, KEPT_DIGEST_DIGITS)}.json`);
}

/** The records of the transcript lines a case gives, in order, skipping the lines that are not records. */
function recordsOf(lines: unknown): TranscriptRecord[] {
  return z
    .array(z.string())
    .parse(lines)
    .flatMap((line): TranscriptRecord[] => {
      const record = parseTranscriptRecord(line);
      return record === undefined ? [] : [record];
    });
}

/** What a row drew, as a case compares it: lines of text, or bars each drawn at `CASE_BAR_CELLS` cells. */
function drawnRow(output: RowOutput): unknown {
  return output.kind === "text" ? { kind: "text", lines: [...output.lines] } : { kind: "bars", cells: output.cells.map((cell) => ({ prefix: cell.prefix, suffix: cell.suffix, bar: cell.draw(CASE_BAR_CELLS) })) };
}

/** The path levels a case names. */
function pathLevels(value: unknown): (typeof STATUSLINE_PATH_LEVELS)[number] {
  const level = STATUSLINE_PATH_LEVELS.find((candidate) => candidate === value);
  if (level === undefined) {
    throw new TypeError(`expected one of ${STATUSLINE_PATH_LEVELS.join(", ")}, got ${JSON.stringify(value)}`);
  }
  return level;
}

/** The functions of the statusline's text measurement (display width, grapheme cutting and truncation), by the name a `function` case gives. */
export const statuslineTable: CaseTable = {
  visibleLength: (value) => visibleLength(text(value)),
  truncateToColumns: (value, columns) => truncateToColumns(text(value), numeric(columns)),
  truncateWithEllipsis: (value, columns, ellipsis) => truncateWithEllipsis(text(value), numeric(columns), text(ellipsis)),
  drawsNothing: (value) => drawsNothing(text(value)),
  graphemesOf: (value) => graphemesOf(text(value)),
  writtenPercent: (value) => writtenPercent(numeric(value)),
  formatBytes: (value) => formatBytes(numeric(value)),
  usedBytesFromVmStat: (value) => usedBytesFromVmStat(text(value)) ?? null,
  memoryUseFromMeminfo: (value) => memoryUseFromMeminfo(text(value)) ?? null,
  modelPlatformOf: (env, modelId) => modelPlatformOf(environment(env), nullableText(modelId)) ?? null,
  isBedrockModelId: (modelId) => isBedrockModelId(nullableText(modelId)),
  hidesSubscriptionWindows: (env, modelId) => hidesSubscriptionWindows(environment(env), nullableText(modelId)),
  rgbOfHex: (value) => rgbOfHex(text(value)),
  blendRgb: (from, to, at) => blendRgb(rgb(from), rgb(to), numeric(at)),
  speedBetween: (previous, current) => {
    const sample = speedSample(current);
    if (sample === undefined) {
      throw new TypeError("a current sample is required");
    }
    const result = speedBetween(speedSample(previous), sample);
    return { remember: result.remember, tokensPerSecond: result.tokensPerSecond ?? null };
  },
  formatProjectPath: (cwd, levels) => formatProjectPath(text(cwd), pathLevels(levels)),
  addedDirNames: (dirs) => {
    const result = addedDirNames(Array.isArray(dirs) ? dirs.map(text) : undefined);
    return { more: result.more, names: [...result.names] };
  },
  checkStatuslineLayer: (settings) => StatuslineLayerSchema.parse(settings),
  resolveStatusline: (settings) => resolveStatusline(settings === null ? undefined : StatuslineLayerSchema.parse(settings)),
  mergeStatuslineSettings: (base, over) => mergeStatuslineSettings(base === null ? undefined : base, over),
  colourEnabled: (env) => colourEnabled(environment(env)),
  rgbOfSetting: (value) => rgbOfSetting(colourSetting(value)) ?? null,
  paletteAnsi: (settings, enabled, name) => createPalette(colours(settings), enabled === true).ansi(role(name)),
  palettePaint: (settings, enabled, name, value) => createPalette(colours(settings), enabled === true).paint(role(name), text(value)),
  paletteRgb: (enabled, channels) => createPalette(STATUSLINE_DEFAULTS.colours, enabled === true).rgb(rgb(channels)),
  paletteRgbOf: (settings, name) => createPalette(colours(settings), true).rgbOf(role(name)) ?? null,
  formatTokens: (value) => formatTokens(numeric(value)),
  formatDuration: (seconds) => formatDuration(seconds === null ? undefined : numeric(seconds), translatorFor("en")),
  statusColor: (fraction, isUsedMetric, style) => statusColor(numeric(fraction), isUsedMetric === true, barStyle(style)),
  drawBar: (fraction, cells, style) => barCell("", "", numeric(fraction), barStyle(style)).draw(numeric(cells)),
  layoutBarGrid: (units, maxWidth, separator, baseBarCells) => layoutBarGrid(barUnits(units), numeric(maxWidth), text(separator), numeric(baseBarCells)),
  headerUnits: (parts, overflow) => headerUnits(z.array(z.strictObject({ name: z.enum(STATUSLINE_HEADER_SEGMENTS), text: z.string() })).parse(parts), z.enum(["truncate", "wrap"]).parse(overflow)),
  layoutHeader: (texts, maxWidth, separator) => layoutHeader(z.array(z.string()).parse(texts), numeric(maxWidth), text(separator)),
  packLines: (texts, maxWidth, separator) => packLines(z.array(z.string()).parse(texts), numeric(maxWidth), text(separator)),
  layoutRows: (rows, settings, width) => layoutRows(drawnRows(rows), z.strictObject({ mergeBars: z.boolean(), merge: z.array(z.array(z.enum(STATUSLINE_ROWS))), rightAlign: z.array(z.enum(STATUSLINE_ROWS)), barCells: z.number() }).parse(settings), numeric(width)),
  compactUnits: (rows, barCells) => compactUnits(drawnRows(rows), numeric(barCells)),
  translate: (language, id, values) => {
    const pattern = ownEntry(CATALOGUES[z.enum(STATUSLINE_LANGUAGES).parse(language)], text(id));
    if (pattern === undefined) {
      throw new RangeError(`no message ${text(id)}`);
    }
    return fillPlaceholders(pattern, messageValues(values));
  },
  paintCore: (value) => paintCore(text(value), angle),
  aroundValue: (message, value) => aroundValue(text(message), text(value), angle),
  writeAround: (language, id, value, count) => writeAround(translatorFor(z.enum(STATUSLINE_LANGUAGES).parse(language)), z.enum(AROUND_VALUE_IDS).parse(id), text(value), angle, count === null ? undefined : z.union([z.string(), z.number()]).parse(count)),
  formatUsd: (value) => formatUsd(numeric(value)),
  doorCostUsdOf: (records, prices) => {
    const tokens = z.strictObject({ inputTokens: z.number().optional(), outputTokens: z.number().optional(), cacheCreationInputTokens: z.number().optional(), cacheReadInputTokens: z.number().optional() });
    const parsed = z.array(z.strictObject({ provider: z.string(), model: z.string().optional(), usage: tokens.optional() })).parse(records);
    const priced = z.record(z.string(), z.strictObject({ input: z.number(), output: z.number() })).parse(prices);
    return doorCostUsdOf(parsed, priced) ?? null;
  },
  formatStatuslineKeys: (paths) => {
    const wanted = paths === null ? undefined : z.array(z.string()).parse(paths);
    return formatStatuslineKeys(statuslineKeys().filter((key) => wanted === undefined || wanted.includes(key.path)));
  },
  parseClientPayload: (raw) => plain(parseClientPayload(raw)),
  viewOf: (raw) => plain(viewOf(parseClientPayload(raw))),
  durationSegment: (spec) => durationSegment(renderContext(spec)) ?? null,
  sessionNameSegment: (spec) => sessionNameSegment(renderContext(spec)) ?? null,
  addedDirsRow: (spec) => drawnRow(addedDirsRow(renderContext(spec))),
  compactionsRow: (spec) => drawnRow(compactionsRow(renderContext(spec))),
  memoryRow: (spec) => drawnRow(memoryRow(renderContext(spec))),
  tokensRow: (spec) => drawnRow(tokensRow(renderContext(spec))),
  parseIsoMs: (timestamp) => {
    const ms = Date.parse(z.string().parse(timestamp));
    return Number.isNaN(ms) ? null : ms;
  },
  contextFrameScript: (script) => {
    const parsed = z
      .strictObject({
        seeds: z.array(z.strictObject({ count: z.number().int().positive(), startMs: z.number() })).default([]),
        steps: z.array(z.strictObject({ nowMs: z.number(), transcriptPath: z.string().optional(), frame: z.unknown(), drawsPercent: z.boolean(), compaction: z.strictObject({ atMs: z.number(), postTokens: z.number().optional() }).optional() })),
      })
      .parse(script);
    const filesystem = fakeStatuslineFilesystem({});
    const modified = new Map<string, number>();
    let clock = 0;
    for (const seed of parsed.seeds) {
      for (let at = 0; at < seed.count; at += 1) {
        const file = `/state/test/session/context-seed${String(at).padStart(SEED_NAME_DIGITS, "0")}.json`;
        filesystem.files.set(file, "{}");
        modified.set(file, seed.startMs + at);
      }
    }
    const ports = fakeStatuslinePorts({
      ...filesystem.ports,
      modifiedAtMs: (file) => modified.get(file),
      writeText: (file, contents) => {
        filesystem.ports.writeText(file, contents);
        modified.set(file, clock);
      },
      removePath: (file) => {
        filesystem.ports.removePath(file);
        modified.delete(file);
      },
    });
    return parsed.steps.map((step) => {
      clock = step.nowMs;
      const frame = parseClientPayload({ context_window: step.frame }).context_window;
      const drawn = contextFrameOf({ ports, transcriptPath: step.transcriptPath, frame, drawsPercent: step.drawsPercent, nowMs: step.nowMs, compaction: () => step.compaction === undefined ? undefined : { atMs: step.compaction.atMs, ...(step.compaction.postTokens === undefined ? {} : { postTokens: step.compaction.postTokens }) } });
      const files = [...filesystem.files.entries()].filter(([file]) => !file.includes("context-seed")).sort(([left], [right]) => (left < right ? -1 : 1)).map(([file, contents]) => [shortDigestName(file), z.unknown().parse(JSON.parse(contents))]);
      const seeded = [...filesystem.files.keys()].filter((file) => file.includes("context-seed")).length;
      return plain({ drawn: drawn ?? null, files, seeded });
    });
  },
  customLine: (spec) => customLineOf(renderContext(spec)) ?? null,
  readIdentityScript: (script) => {
    const parsed = z.strictObject({ parts: z.array(transcriptPart), missing: z.boolean().default(false) }).parse(script);
    const filesystem = fakeStatuslineFilesystem(parsed.missing ? {} : { [TRANSCRIPT_PATH]: transcriptText(parsed.parts) });
    const reads: [number, number][] = [];
    const ports = fakeStatuslinePorts({ ...filesystem.ports, readRange: (file, start, length) => {
      reads.push([start, length]);
      return filesystem.ports.readRange(file, start, length);
    } });
    const identity = readTranscriptIdentity(ports, TRANSCRIPT_PATH);
    return plain({ reads, identity });
  },
  readTranscriptScript: (script) => {
    const parsed = z
      .strictObject({
        env: z.record(z.string(), z.string()).default({}),
        steps: z.array(z.strictObject({ nowMs: z.number(), append: z.array(transcriptPart).optional(), replace: z.array(transcriptPart).optional(), missing: z.literal(true).optional() })),
      })
      .parse(script);
    const filesystem = fakeStatuslineFilesystem({});
    const reads: [number, number][] = [];
    const ports = fakeStatuslinePorts({ ...filesystem.ports, env: parsed.env, readRange: (file, start, length) => {
      reads.push([start, length]);
      return filesystem.ports.readRange(file, start, length);
    } });
    let contents = "";
    return parsed.steps.map((step) => {
      if (step.replace !== undefined) {
        contents = transcriptText(step.replace);
      } else if (step.append !== undefined) {
        contents += transcriptText(step.append);
      }
      if (step.missing === true) {
        filesystem.files.delete(TRANSCRIPT_PATH);
      } else {
        filesystem.files.set(TRANSCRIPT_PATH, contents);
      }
      reads.length = 0;
      const facts = readTranscript(ports, TRANSCRIPT_PATH, step.nowMs);
      return plain({ reads: [...reads], facts: facts === undefined ? null : { bytes: facts.bytes, complete: facts.complete, session: facts.session, tokens: facts.tokens, activity: facts.activity } });
    });
  },
  activityLimits: () => ({ callDigestChars: CALL_DIGEST_CHARS, maxRememberedCalls: MAX_REMEMBERED_CALLS, maxSkippedCalls: MAX_SKIPPED_CALLS, maxCountedNames: MAX_COUNTED_NAMES }),
  bashLiveLimitMs: (env) => bashLiveLimitMs(z.record(z.string(), z.string()).parse(env)),
  foldActivityLines: (lines) => plain(recordsOf(activityLines(lines)).reduce(foldActivity, EMPTY_ACTIVITY_STATE)),
  foldActivityAfter: (lines, earlierLines) => plain(recordsOf(activityLines(lines)).reduce(foldActivityLatest, replayMemoryOf(recordsOf(activityLines(earlierLines)).reduce(foldActivity, EMPTY_ACTIVITY_STATE).latest))),
  activityFacts: (lines, nowMs, bashMs, newerLines) => {
    const state = recordsOf(activityLines(lines)).reduce(foldActivity, EMPTY_ACTIVITY_STATE);
    const newer = newerLines === null ? undefined : recordsOf(activityLines(newerLines)).reduce(foldActivityLatest, EMPTY_ACTIVITY_LATEST);
    return plain(activityFactsOf(state, numeric(nowMs), { bashMs: numeric(bashMs) }, newer));
  },
  foldSessionLines: (lines) => plain(recordsOf(lines).reduce(foldSession, EMPTY_SESSION_STATE)),
  sessionTiming: (lines, newerLines) => {
    const state = recordsOf(lines).reduce(foldSession, EMPTY_SESSION_STATE);
    const newer = newerLines === null ? undefined : recordsOf(newerLines).reduce(foldLatest, EMPTY_LATEST_STATE);
    const facts = sessionFactsOf(state, newer);
    return plain({ startedAtMs: facts.startedAtMs, lastResponseAtMs: facts.lastResponseAtMs, compactions: facts.compactions, lastCompaction: facts.lastCompaction, promptCache: facts.promptCache });
  },
  foldTranscriptTokens: (lines) => {
    let state: TokenState = EMPTY_TOKEN_STATE;
    for (const line of z.array(z.string()).parse(lines)) {
      const record = parseTranscriptRecord(line);
      if (record !== undefined) {
        state = foldTokens(state, record);
      }
    }
    return plain(state);
  },
  formatElapsed: (ms) => formatElapsed(numeric(ms)),
  formatSpan: (ms) => formatSpan(numeric(ms)),
  formatAgo: (ms, language) => formatAgo(numeric(ms), translatorFor(z.enum(STATUSLINE_LANGUAGES).parse(language))),
  formatWallClock: (atMs, nowMs, locale, timeZone, seconds, hourCycle) =>
    formatWallClock(numeric(atMs), numeric(nowMs), { locale: z.string().parse(locale), timeZone: z.string().parse(timeZone) }, { seconds: z.boolean().parse(seconds), hourCycle: z.enum(["auto", "h11", "h12", "h23", "h24"]).parse(hourCycle) }),
  sessionTimeRow: (spec) => drawnRow(sessionTimeRow(renderContext(spec))),
  promptCacheRow: (spec) => drawnRow(promptCacheRow(renderContext(spec))),
  boundedVisibleWords: (value) => boundedVisibleWords(text(value)),
  extraSegment: (spec) => extraSegment(renderContext(spec)) ?? null,
  dailyLedgerScript: (script) => {
    const parsed = z
      .strictObject({
        timeZone: z.string(),
        files: z.record(z.string(), z.string()).default({}),
        steps: z.array(z.strictObject({ nowMs: z.number(), sessionId: z.string().optional(), cost: z.strictObject({ usd: z.number(), source: z.enum(["native", "estimate"]) }).optional() })),
      })
      .parse(script);
    const filesystem = fakeStatuslineFilesystem(parsed.files);
    const ports = fakeStatuslinePorts({ ...filesystem.ports, stateDirectory: "/srv/state" });
    const previousZone = process.env.TZ;
    process.env.TZ = parsed.timeZone;
    try {
      return parsed.steps.map((step) => {
        const spend = recordDailySpend(ports, step.nowMs, step.sessionId, step.cost);
        const files = [...filesystem.files.entries()].sort(([left], [right]) => (left < right ? -1 : 1)).map(([file, contents]) => [file, contents]);
        return plain({ spend: spend ?? null, files });
      });
    } finally {
      if (previousZone === undefined) {
        delete process.env.TZ;
      } else {
        process.env.TZ = previousZone;
      }
    }
  },
  dailyCostSegment: (spec) => {
    const previousZone = process.env.TZ;
    const context = renderContext(spec);
    process.env.TZ = context.ports.clock.timeZone;
    try {
      return dailyCostSegment(context) ?? null;
    } finally {
      if (previousZone === undefined) {
        delete process.env.TZ;
      } else {
        process.env.TZ = previousZone;
      }
    }
  },
  identityNameAndLabel: (files, identitiesDir, id) => {
    try {
      const held = z.record(z.string(), z.string()).parse(files);
      if (!isStoredName(text(id))) {
        return undefined;
      }
      const stored = readJson(`${text(identitiesDir)}/${text(id)}/identity.json`, IdentitySchema, { readFileUtf8: (file) => ownEntry(held, file), writeFileUtf8: neverCalled, renameSync: neverCalled, mkdirSync: neverCalled, unlinkSync: neverCalled });
      const found: unknown = stored === undefined ? undefined : JSON.parse(JSON.stringify({ name: stored.name, label: stored.label }));
      return found;
    } catch {
      return undefined;
    }
  },
  headroomSessionIdOf: (payload, env) => headroomSessionIdOf(payload, environment(env)),
  headroomTargetOf: (env, socketPath) => headroomTargetOf(environment(env), socketPath === null ? undefined : text(socketPath)),
  headroomSessionPath: (sessionId) => headroomSessionPath(text(sessionId)),
  headroomStatsOf: (status, body) => {
    const stats: unknown = JSON.parse(JSON.stringify(headroomStatsOf({ status: numeric(status), text: text(body) }) ?? null));
    return stats;
  },
  verifyHeadroomSocket: (socketPath, stats, uid, platform) => {
    const held = z.record(z.string(), z.strictObject({ kind: z.enum(["dir", "file", "socket", "symlink", "other"]), uid: z.number(), mode: z.number() })).parse(stats);
    const verdict = verifyHeadroomSocket(text(socketPath), { platform: text(platform), currentUid: () => numeric(uid), lstat: (target: string): SocketPathStat | undefined => ownEntry(held, target), readlink: neverCalled });
    return verdict.refused === undefined ? { socketPath: verdict.socketPath } : { refused: true };
  },
  headroomSocketTarget: (files, root, stats, uid) => {
    const held = z.record(z.string(), z.string()).parse(files);
    const statsHeld = z.record(z.string(), z.strictObject({ kind: z.enum(["dir", "file", "socket", "symlink", "other"]), uid: z.number(), mode: z.number() })).parse(stats);
    const fsPort: HeadroomFs = { readFileUtf8: (file: string) => ownEntry(held, file), lstat: neverCalled, mkdirp: neverCalled, mkdirPrivate: neverCalled, writeFileUtf8: neverCalled, writeFilePrivate: neverCalled, writeFileExclusive: neverCalled, readdir: neverCalled, removeRecursive: neverCalled };
    const verdict = headroomSocketTarget(fsPort, { platform: "darwin", currentUid: () => numeric(uid), lstat: (target: string): SocketPathStat | undefined => ownEntry(statsHeld, target), readlink: neverCalled }, buildLayoutPaths(text(root)));
    return verdict === undefined || verdict.refused !== undefined ? undefined : verdict.socketPath;
  },
  readUsageSnapshot: (files, snapshotsDir, identity) => {
    try {
      return readUsageSnapshot(usageFs(files), text(snapshotsDir), text(identity));
    } catch {
      return undefined;
    }
  },
  readAccountMetadata: (files, identitiesDir, identity) => {
    try {
      return readAccountMetadata(usageFs(files), text(identitiesDir), text(identity));
    } catch {
      return undefined;
    }
  },
  sessionRecordsSince: (files, logDir, sinceMs, sessionId) => readUsageLog(usageFs(files), text(logDir), { sinceMs: numeric(sinceMs) }).records.filter((record) => record.sessionId === text(sessionId)),
  lastMainLoopRecord: (files, logDir, sinceMs, sessionId) => lastMainLoopRecord(readUsageLog(usageFs(files), text(logDir), { sinceMs: numeric(sinceMs) }).records, text(sessionId)),
  widthsOf: (payload, env, maxWidth, forceMaxWidth) => {
    const parsed = z.object({ env: z.record(z.string(), z.string()), maxWidth: z.number(), forceMaxWidth: z.boolean() }).parse({ env, maxWidth, forceMaxWidth });
    return widthsOf(payload, parsed.env, { maxWidth: parsed.maxWidth, forceMaxWidth: parsed.forceMaxWidth });
  },
  enrichPayload: (spec) => {
    const parsed = z
      .strictObject({
        payload: z.unknown(),
        env: z.record(z.string(), z.string()).default({}),
        snapshot: UsageSnapshotSchema.optional(),
        identityName: z.string().optional(),
        identityLabel: z.string().optional(),
        account: AccountMetadataSchema.optional(),
        providerName: z.string().optional(),
        nowMs: z.number(),
        headroom: z.strictObject({ tokensSaved: z.number().optional(), savingsPercent: z.number().optional(), savingsUsd: z.number().optional() }).optional(),
        routedTarget: z.string().optional(),
        modelChoice: z.strictObject({ requested: z.string(), served: z.string(), provider: z.string(), providers: z.array(z.string()) }).optional(),
        doorCostUsd: z.number().optional(),
      })
      .parse(spec);
    // A summary leaves out a field it has no value for, which a JSON round trip does and the in-memory object does not.
    const enriched = enrichStatuslinePayload({
      payload: parsed.payload,
      env: parsed.env,
      snapshot: parsed.snapshot,
      identityName: parsed.identityName,
      identityLabel: parsed.identityLabel,
      account: parsed.account,
      providerName: parsed.providerName,
      nowMs: parsed.nowMs,
      headroom: parsed.headroom === undefined ? undefined : { tokensSaved: parsed.headroom.tokensSaved, savingsPercent: parsed.headroom.savingsPercent, savingsUsd: parsed.headroom.savingsUsd },
      routedTarget: parsed.routedTarget,
      ...(parsed.modelChoice === undefined ? {} : { modelChoice: parsed.modelChoice }),
      ...(parsed.doorCostUsd === undefined ? {} : { doorCostUsd: parsed.doorCostUsd }),
    });
    const withoutUndefined: unknown = JSON.parse(JSON.stringify(enriched));
    return withoutUndefined;
  },
  renderBlock: (spec) => {
    const context = renderContext(spec);
    const parsed = z.looseObject({ colour: z.boolean(), env: z.record(z.string(), z.string()).default({}), terminalWidth: z.number().optional(), lineWidth: z.number().optional(), now: z.number().default(0), stackedUnderDefault: z.boolean().default(false) }).parse(spec);
    return renderStatuslineBlock({
      summary: context.summary,
      view: parsed.stackedUnderDefault ? { ...context.view, clientModelName: undefined } : context.view,
      payload: context.payload,
      terminalWidth: parsed.terminalWidth ?? DEFAULT_RENDER_COLUMNS,
      ...(parsed.lineWidth === undefined ? {} : { lineWidth: parsed.lineWidth }),
      nowMs: parsed.now,
      settings: context.settings,
      ports: { ...context.ports, env: parsed.colour ? parsed.env : { ...parsed.env, NO_COLOR: "1" } },
    });
  },
  speedScript: (script) => {
    const parsed = z
      .strictObject({
        transcripts: z.record(z.string(), z.string()).default({}),
        steps: z.array(z.strictObject({ nowMs: z.number(), transcriptPath: z.string().optional(), transcript: z.string().optional(), frame: z.unknown() })),
      })
      .parse(script);
    const filesystem = fakeStatuslineFilesystem(parsed.transcripts);
    const modified = new Map<string, number>();
    let clock = 0;
    const ports = fakeStatuslinePorts({
      ...filesystem.ports,
      modifiedAtMs: (file) => modified.get(file),
      writeText: (file, contents) => {
        filesystem.ports.writeText(file, contents);
        modified.set(file, clock);
      },
      removePath: (file) => {
        filesystem.ports.removePath(file);
        modified.delete(file);
      },
    });
    return parsed.steps.map((step) => {
      clock = step.nowMs;
      if (step.transcriptPath !== undefined && step.transcript !== undefined) {
        filesystem.files.set(step.transcriptPath, step.transcript);
      }
      const context = fakeRenderContext({ nowMs: step.nowMs, ports, payload: { ...(step.transcriptPath === undefined ? {} : { transcript_path: step.transcriptPath }), context_window: step.frame } });
      const segment = speedSegment(context) ?? null;
      const files = [...filesystem.files.entries()].filter(([file]) => file.startsWith("/state/test/")).sort(([left], [right]) => (left < right ? -1 : 1)).map(([file, contents]) => [shortDigestName(file), z.unknown().parse(JSON.parse(contents))]);
      return plain({ segment, files });
    });
  },
  outputStyleSegment: (spec) => outputStyleSegment(renderContext(spec)) ?? null,
  environmentRow: (spec) => drawnRow(environmentRow(renderContext(spec))),
  vcsSegment: (spec) => vcsSegment(renderContext(spec)) ?? null,
  gitFilesRow: (spec) => drawnRow(gitFilesRow(renderContext(spec))),
  quotaRow: (spec) => drawnRow(quotaRow(renderContext(spec))),
  contextRow: (spec) => drawnRow(contextRow(renderContext(spec))),
  toolsRow: (spec) => drawnRow(toolsRow(renderContext(spec))),
  agentsRow: (spec) => drawnRow(agentsRow(renderContext(spec))),
  skillsRow: (spec) => drawnRow(skillsRow(renderContext(spec))),
  mcpRow: (spec) => drawnRow(mcpRow(renderContext(spec))),
  todosRow: (spec) => drawnRow(todosRow(renderContext(spec))),
  headroomSegment: (spec) => headroomSegment(renderContext(spec)) ?? null,
  accountSegment: (spec) => accountSegment(renderContext(spec)) ?? null,
  advisorSegment: (spec) => advisorSegment(renderContext(spec)) ?? null,
  modelSegment: (spec) => modelSegment(renderContext(spec)) ?? null,
  routeSegment: (spec) => routeSegment(renderContext(spec)) ?? null,
  parseClaudeModelId: (id) => plain(parseClaudeModelId(text(id)) ?? null),
  versionSegment: (spec) => versionSegment(renderContext(spec)) ?? null,
  effortSegment: (spec) => effortSegment(renderContext(spec)) ?? null,
  providerSegment: (spec) => providerSegment(renderContext(spec)) ?? null,
  identitySegment: (spec) => identitySegment(renderContext(spec)) ?? null,
  projectSegment: (spec) => projectSegment(renderContext(spec)) ?? null,
  costSegment: (spec) => costSegment(renderContext(spec)) ?? null,
  sanitiseDisplayText: (value) => sanitiseDisplayText(text(value)),
  visibleDisplayText: (value) => visibleDisplayText(text(value)),
  stripEscapeSequences: (value) => stripEscapeSequences(text(value)),
};
