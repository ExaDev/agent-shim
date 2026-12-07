import picomatch from "picomatch";

import { isCategoryName, type CategoryName } from "../config/schema";
import { CliError } from "../cliError";
import { canonicaliseEntryKey as canonicalisedKey, isExactPattern as exactPattern, literalPrefixOf as literalPrefix, normaliseRelative as normalisedRelative, patternCouldReachUnder as patternReaches } from "../wasm";
import type { CompiledRule } from "./types";

/** True when `pattern` contains no glob metacharacter, so it can only ever match one literal path. */
export function isExactPattern(pattern: string): boolean {
  return exactPattern(pattern);
}

/** The pattern's leading run of characters before the first glob metacharacter — the part that is definitely literal. */
export function literalPrefixOf(pattern: string): string {
  return literalPrefix(pattern);
}

/** Normalises a relative path fragment: collapses repeated slashes, drops `./` segments, and strips a trailing slash. Deliberately case-preserving and case-sensitive. */
export function normaliseRelative(fragment: string): string {
  return normalisedRelative(fragment);
}

/** The outcome of canonicalising one entries key. */
export interface CanonicalKey {
  readonly declaredCategory: CategoryName;
  /** The pattern with its category prefix stripped, relative to `~/.claude`, with any `history/projects/` path fragment already encoded. */
  readonly canonicalPattern: string;
  /** The `history/projects/` path fragment as written, before encoding — retained so ambiguity reporting can name what the author actually typed. */
  readonly projectFragment?: string;
}

/** Raised when an entries key cannot be canonicalised. Carries the offending key so the diagnostic can name it. */
export class EntryKeyError extends CliError {
  constructor(
    readonly key: string,
    message: string,
    readonly reason: "unrooted-project-path" | "malformed",
  ) {
    super(message);
    this.name = "EntryKeyError";
  }
}

/**
 * Canonicalises one entries key into a pattern over paths relative to `~/.claude`.
 *
 * Every key is `<category>/<real-relative-path>`, so the category prefix is stripped and the remainder kept as written — with one deliberately narrow exception. Anything written after the literal `history/projects/` prefix is a real absolute working directory (optionally globbed), not a literal child directory name, because that directory's only real children are Claude Code's own encoded names and there is nothing else meaningful to reference there. Those fragments get `~`-expanded and forward-encoded; every other key in the whole design is a plain literal path or an ordinary glob over one, matched exactly as written.
 */
export function canonicaliseEntryKey(key: string, options: Readonly<{ home: string }>): CanonicalKey {
  let canonical;
  try {
    canonical = canonicalisedKey(key, options.home);
  } catch (error) {
    if (error instanceof Error && error.name === "EntryKeyError" && "reason" in error && (error.reason === "malformed" || error.reason === "unrooted-project-path")) {
      throw new EntryKeyError(key, error.message, error.reason);
    }
    throw error;
  }
  if (!isCategoryName(canonical.declaredCategory)) {
    throw new Error(`the wasm binding returned "${canonical.declaredCategory}", which is not a category name`);
  }
  return canonical.projectFragment === undefined
    ? { declaredCategory: canonical.declaredCategory, canonicalPattern: canonical.canonicalPattern }
    : { declaredCategory: canonical.declaredCategory, canonicalPattern: canonical.canonicalPattern, projectFragment: canonical.projectFragment };
}

/**
 * Compiles a canonical pattern into a matcher that covers the pattern itself *and* everything beneath it, so a rule written as `knowledge/skills` decides `skills/commit/SKILL.md` too. Two picomatch matchers are needed rather than one: `skills/**` alone covers the subtree but `projects/*` does not match `projects/x/y`, and `projects/*` alone does not cover the files inside a matched project directory.
 *
 * Matching is deliberately case-sensitive (`nocase: false`) whatever the host filesystem does, so the same config behaves identically on a case-insensitive APFS volume and a case-sensitive one. `dot: true` so a glob can match a leading-dot entry.
 */
export function compileMatcher(canonicalPattern: string): (relPath: string) => boolean {
  const options = { dot: true, nocase: false } as const;
  const self = picomatch(canonicalPattern, options);
  const subtree = picomatch(`${canonicalPattern}/**`, options);
  return (relPath: string) => self(relPath) || subtree(relPath);
}

/**
 * True when some path *underneath* `dir` could match `canonicalPattern`, whether or not such a path exists today.
 *
 * This is what makes a conditional rule force materialisation: a directory Claude Code will write new children into cannot be symlinked wholesale if a rule might have something to say about those not-yet-existing children. Answering that from the pattern's structure rather than from the current file listing is the whole point — asking "does any existing child match" would pass the obvious test and fail the real one.
 */
export function patternCouldReachUnder(canonicalPattern: string, dir: string): boolean {
  return patternReaches(canonicalPattern, dir);
}

/**
 * Ranks two compiled rules that both match the same path. A positive result means `a` wins.
 *
 * The order, exactly:
 *
 * 1. **Different layers — the later layer wins, period.** This rank sits deliberately *above* exactness. Ranking exactness first would let an untrusted committed `.agent-shim.json`'s exact key beat your own later, personal glob override, breaking the design's stated trust property that a directory-scoped local rule can only ever tighten what a committed file opened, never the reverse. Nothing in the design asserts that an earlier exact key beats a later glob, so nothing is lost by closing that hole.
 * 2. Same layer: an exact literal beats a glob.
 * 3. Same layer: the longer literal prefix wins.
 * 4. Same layer: more path segments wins, which separates a one-wildcard pattern from a two-wildcard one at the same depth.
 * 5. Same layer: the later ordinal — source order within the file — wins.
 * 6. Canonical pattern, compared as a string, as a last-resort determinism guarantee.
 *
 * The order must be **total**: returning 0 for two distinct rules would make the winner depend on iteration order, which tests would only catch intermittently.
 */
export function compareSpecificity(a: CompiledRule, b: CompiledRule): number {
  if (a.layer !== b.layer) {
    return a.layer - b.layer;
  }
  if (a.isExact !== b.isExact) {
    return a.isExact ? 1 : -1;
  }
  if (a.literalPrefix.length !== b.literalPrefix.length) {
    return a.literalPrefix.length - b.literalPrefix.length;
  }
  if (a.segmentCount !== b.segmentCount) {
    return a.segmentCount - b.segmentCount;
  }
  if (a.ordinal !== b.ordinal) {
    return a.ordinal - b.ordinal;
  }
  if (a.canonicalPattern === b.canonicalPattern) {
    return 0;
  }
  return a.canonicalPattern < b.canonicalPattern ? -1 : 1;
}
