import { InvalidArgumentError } from "commander";
import { CompactAtUtilisationSchema, type Anchor } from "../config/fragments";
import { TOOL_SURFACES, type ToolSurface } from "../toolLogins";
import { GRANT_FEATURES, type GrantFeature } from "../identityGrants";
import { parseAnchor } from "../usage/anchor";
import { parseDuration } from "../resolve/conditions";
import { parsePair, parseBool } from "./pairs";

/**
 * Parsing helpers shared by every agent-shim flag and environment variable.
 *
 * Flags that take a list are repeated, one value per occurrence (`--category history=true --category knowledge=false`); no flag splits its value on commas. Environment variables cannot be repeated, so the two list-valued ones (`AGENT_SHIM_CATEGORY_OVERRIDE`, `AGENT_SHIM_ENTRY_OVERRIDE`) are the one place a comma-separated list is parsed, via `parseBoolPairList`. No escaping syntax is defined for a comma inside one of their values.
 */

/** Re-raises a plain parse failure as Commander's `InvalidArgumentError`, so Commander reports it as a usage error naming the offending option instead of it escaping as a crash. */
function asInvalidArgument<T>(parse: () => T): T {
  try {
    return parse();
  } catch (error) {
    if (error instanceof Error && !(error instanceof InvalidArgumentError)) {
      throw new InvalidArgumentError(error.message);
    }
    throw error;
  }
}

/**
 * Commander repeatable-option collector for one `--flag <key>=<bool>` occurrence: parses `value` and merges it over `previous`, so `--category history=true --category knowledge=false` accumulates into one object, the later occurrence winning on key collision.
 */
export function collectBoolPair(value: string, previous: Readonly<Record<string, boolean>> = {}): Record<string, boolean> {
  return asInvalidArgument(() => {
    const { key, value: raw } = parsePair(value);
    return { ...previous, [key]: parseBool(raw) };
  });
}

/** Commander repeatable-option collector for one `--flag <KEY>=<VALUE>` occurrence with a free-text value, merged over `previous` the same way `collectBoolPair` merges. */
export function collectStringPair(value: string, previous: Readonly<Record<string, string>> = {}): Record<string, string> {
  return asInvalidArgument(() => {
    const { key, value: raw } = parsePair(value);
    return { ...previous, [key]: raw };
  });
}

/** Commander repeatable-option collector for a plain repeated value (`--extends a --extends b`), preserving the order given. */
export function collectRepeated(value: string, previous: readonly string[] = []): string[] {
  return [...previous, value];
}

/** Commander repeatable-option collector for `--anchor <days>@<HH:MM>[/<zone>]`: each occurrence appends one anchor, and a malformed one is a usage error naming what is wrong. */
export function collectAnchor(value: string, previous: readonly Anchor[] = []): Anchor[] {
  return [...previous, asInvalidArgument(() => parseAnchor(value))];
}

/** Commander repeatable-option collector for `--tool-login <surface>=<lender>`: each occurrence appends one assignment, and a surface outside the documented list is a usage error naming it. */
export function collectToolLoginAssignment(value: string, previous: readonly { readonly surface: ToolSurface; readonly lender: string }[] = []): { readonly surface: ToolSurface; readonly lender: string }[] {
  return [...previous, asInvalidArgument(() => {
    const { key, value: lender } = parsePair(value);
    const surface = TOOL_SURFACES.find((candidate) => candidate === key);
    if (surface === undefined) {
      throw new Error(`"${key}" is not one of ${TOOL_SURFACES.join(", ")}`);
    }
    return { surface, lender };
  })];
}

/** Commander repeatable-option collector for `--no-tool-login <surface>`: each occurrence appends one surface to clear, and a surface outside the documented list is a usage error naming it. */
export function collectToolLoginSurface(value: string, previous: readonly ToolSurface[] = []): ToolSurface[] {
  return [...previous, asInvalidArgument(() => {
    const surface = TOOL_SURFACES.find((candidate) => candidate === value);
    if (surface === undefined) {
      throw new Error(`"${value}" is not one of ${TOOL_SURFACES.join(", ")}`);
    }
    return surface;
  })];
}

/** Commander repeatable-option collector for `--feature <name>`: each occurrence appends one grant feature, and a name that is not one is a usage error listing them. */
export function collectGrantFeature(value: string, previous: readonly GrantFeature[] = []): GrantFeature[] {
  return [...previous, asInvalidArgument(() => {
    const feature = GRANT_FEATURES.find((candidate) => candidate === value);
    if (feature === undefined) {
      throw new Error(`"${value}" is not one of ${GRANT_FEATURES.join(", ")}`);
    }
    return feature;
  })];
}

/** Commander repeatable-option collector for `--session <id>`: each occurrence appends one Remote Control session id as `frontdoor rc list` shows it, and a value that is not a plain id is a usage error. */
export function collectSessionId(value: string, previous: readonly string[] = []): string[] {
  return [...previous, asInvalidArgument(() => {
    if (!/^[A-Za-z0-9_-]+$/.test(value)) {
      throw new Error(`"${value}" is not a session id (the cse_... ids \`agent-shim frontdoor rc list\` shows)`);
    }
    return value;
  })];
}

/** Commander option parser for a share of a quota window in whole percent, 1 to 100. A malformed or out-of-range value is a usage error naming the option. */
export function parseUtilisationPercent(value: string): number {
  return asInvalidArgument(() => {
    const percent = CompactAtUtilisationSchema.safeParse(Number(value));
    if (!percent.success) {
      throw new Error(`"${value}" is not a whole percent from 1 to 100`);
    }
    return percent.data;
  });
}

/** Commander option parser for a duration kept as its literal (`30m`, `2h`), for a setting stored in configuration as written. A malformed value is a usage error naming the option. */
export function parseDurationLiteral(value: string): string {
  return asInvalidArgument(() => {
    parseDuration(value);
    return value;
  });
}

/** Commander option parser for a duration such as `30m`, `5h` or `7d` (a count followed by ms, s, m, h, d or w), returning milliseconds. A malformed value is a usage error naming the option. */
export function parseDurationOption(value: string): number {
  return asInvalidArgument(() => parseDuration(value));
}
