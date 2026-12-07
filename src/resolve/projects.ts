/**
 * Forward-only encoding of a real working directory into the single directory name Claude Code gives it under `~/.claude/projects/`.
 *
 * The encoding collapses the *entire* non-alphanumeric character class to `-`, not just the path separator: `.`, `_`, ` `, `@`, and `/` all become `-`, while letters and digits pass through with their case preserved. This was confirmed against a real installation's project directories, not assumed from the one `/`-becomes-`-` sample the README quotes.
 *
 * The encoding is therefore many-to-one: `~/work/clients/acme`, `~/work/clients-acme`, and `~/work-clients/acme` all produce the identical name. That makes it impossible to invert, so this module never tries: there is no decode function here, and `projects.test.ts` asserts the module's export list to keep it that way. Only the forward direction — real path to encoded name — is ever computed, and `detectEncodingAmbiguity` reports when a pattern's encoded form could plausibly correspond to more than one real path rather than resolving it silently.
 */

import { CliError } from "../cliError";
import { encodeProjectPath as encodedPath, encodeProjectPattern as encodedPattern, expandHome as expandedHome, splitOnWildcards as splitPattern, detectEncodingAmbiguity as detectedAmbiguities } from "../wasm";

/** Encodes one real, fully-literal path into the directory name Claude Code would give it under `~/.claude/projects/`. */
export function encodeProjectPath(realPath: string): string {
  return encodedPath(realPath);
}

/** One piece of a pattern split on its wildcard tokens: either a literal run to encode, or a wildcard to leave alone. */
export interface PatternFragment {
  readonly kind: "literal" | "wildcard";
  readonly text: string;
}

/**
 * Splits a pattern into alternating literal runs and wildcard tokens. Encoding the whole pattern string in one pass would turn `*` into `-` along with everything else, silently converting a glob into a literal that matches nothing.
 */
export function splitOnWildcards(pattern: string): PatternFragment[] {
  return splitPattern(pattern);
}

/** Raised when a `history/projects/` pattern's path fragment is neither `~`-rooted nor absolute, so there is no real path to encode. */
export class UnrootedProjectPathError extends CliError {
  constructor(readonly fragment: string) {
    super(
      `"${fragment}" is not a rooted path. Everything written after the "history/projects/" prefix is a real ` +
        `absolute working directory (optionally globbed), so it must start with "/" or "~/" — a bare relative ` +
        `path has nothing to encode against.`,
    );
    this.name = "UnrootedProjectPathError";
  }
}

/** Expands a leading `~` to the given home directory. A `~` anywhere else in the path is an ordinary character. */
export function expandHome(fragment: string, home: string): string {
  return expandedHome(fragment, home);
}

/**
 * Encodes a possibly-globbed real path into a pattern that matches Claude Code's own `~/.claude/projects/` directory names.
 *
 * Order matters and is fixed: expand `~` to the real home first (encoding `~` would turn it into `-` and lose the reference), reject anything not home-or-root-rooted, then split on wildcard tokens and encode only the literal runs.
 */
export function encodeProjectPattern(fragment: string, options: Readonly<{ home: string }>): string {
  try {
    return encodedPattern(fragment, options.home);
  } catch (error) {
    if (error instanceof Error && error.name === "UnrootedProjectPathError") {
      throw new UnrootedProjectPathError(fragment);
    }
    throw error;
  }
}

/** Why a pattern's encoded form might not identify the real path its author had in mind. */
export const ENCODING_AMBIGUITY_REASONS = [
  /** The literal portion contains a character other than `/` that encodes to `-`, so a sibling path differing only in that character encodes identically. */
  "lossy-characters",
  /** Two different patterns in the same configuration encode to the identical form. */
  "collides-with-sibling-pattern",
] as const;
type EncodingAmbiguityReason = (typeof ENCODING_AMBIGUITY_REASONS)[number];

/** One reported ambiguity in a `history/projects/` pattern. */
export interface EncodingAmbiguity {
  readonly fragment: string;
  readonly encoded: string;
  readonly reason: EncodingAmbiguityReason;
  readonly detail: string;
}

/**
 * Reports, for a set of `history/projects/` path fragments, every case where the encoded form could plausibly correspond to more than one real path.
 *
 * Two signals, both actionable:
 *
 * - `lossy-characters` — the fragment's literal portion contains a character besides `/` that encodes to `-`. Because encoding is many-to-one, a sibling path with that character replaced by a separator (or vice versa) produces the identical name, so this pattern may match a directory belonging to a different real path.
 * - `collides-with-sibling-pattern` — two distinct fragments in the same configuration encode identically, which proves a collision outright rather than merely suggesting one.
 *
 * When `existingNames` is supplied, `detail` also names how many real project directories the encoded form currently matches, so the report says what actually happened rather than only what could.
 */
export function detectEncodingAmbiguity(
  fragments: readonly string[],
  options: { home: string; existingNames?: readonly string[] },
): EncodingAmbiguity[] {
  return detectedAmbiguities(fragments, options.home, options.existingNames);
}
