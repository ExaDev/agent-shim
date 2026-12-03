import { drawsNothing } from "../statusline/blank";
import { truncateToColumns, truncateWithEllipsis, visibleLength } from "../statusline/ansi";
import { graphemesOf } from "../statusline/graphemes";
import { formatBytes, memoryUseFromMeminfo, usedBytesFromVmStat } from "../statusline/memoryUse";
import { writtenPercent } from "../statusline/percent";
import { hidesSubscriptionWindows, isBedrockModelId, modelPlatformOf } from "../statusline/platform";
import { addedDirNames, formatProjectPath } from "../statusline/projectPath";
import { blendRgb, rgbOfHex, type Rgb } from "../statusline/colour";
import { sanitiseDisplayText, stripEscapeSequences } from "../statusline/sanitise";
import { speedBetween, type SpeedSample } from "../statusline/speed";
import { mergeStatuslineSettings, resolveStatusline, STATUSLINE_PATH_LEVELS, StatuslineSchema } from "../config/statusline";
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
  checkStatuslineLayer: (settings) => StatuslineSchema.parse(settings),
  resolveStatusline: (settings) => resolveStatusline(settings === null ? undefined : StatuslineSchema.parse(settings)),
  mergeStatuslineSettings: (base, over) => mergeStatuslineSettings(base === null ? undefined : base, over),
  sanitiseDisplayText: (value) => sanitiseDisplayText(text(value)),
  stripEscapeSequences: (value) => stripEscapeSequences(text(value)),
};
