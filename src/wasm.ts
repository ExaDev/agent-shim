// The wasm binding of the Rust crates, started before any of its functions is called. `#init` is the module that loads the wasm for the runtime the package runs in (see `imports` in package.json), and its import has to come first.
import "#init";

import * as binding from "../wasm/agent_shim_wasm.js";

/**
 * Whether `name` has the shape a project file may use, and a new profile, provider or identity may be given: it starts with a letter or digit, holds only letters, digits, dots, dashes, underscores and at signs, and is at most `MAX_NAME_BYTES` bytes.
 *
 * The rule is Rust's, and the conformance corpus pins it to the cases the TypeScript rule it replaced was written against.
 */
export function isFileName(name: string): boolean {
  return binding.isFileName(name);
}

/**
 * Whether `name`, as a person's own configuration or a file already stored writes it, names one file inside the directory it is looked up in: non-empty, not `.` or `..`, no path separator and no NUL, at most `MAX_NAME_BYTES` bytes. It is wider than `isFileName`, so that a name written before the stricter rule keeps working.
 *
 * The rule is Rust's, pinned by the same corpus.
 */
export function isStoredName(name: string): boolean {
  return binding.isStoredName(name);
}

/** The table, read once: it is a constant of the binary, so it is read when the module starts and handed out as it is. */
const LAYOUT_SEGMENTS = readLayoutSegments();

function readLayoutSegments(): Readonly<Record<string, readonly string[] | undefined>> {
  const table: unknown = binding.layoutSegments();
  if (typeof table !== "object" || table === null) {
    throw new Error("the wasm binding returned no layout table");
  }
  const segments: Record<string, readonly string[]> = {};
  for (const [field, parts] of Object.entries(table)) {
    if (!Array.isArray(parts) || !parts.every((part): part is string => typeof part === "string")) {
      throw new Error(`the wasm binding returned a layout entry for ${field} that is not a list of segments`);
    }
    segments[field] = parts;
  }
  return segments;
}

/**
 * Where each path of the state root's layout sits under the root: for each field of the layout, the path segments between the root and it. The host joins them with its own separators.
 *
 * The table is Rust's, and the corpus pins the layout built from it to the paths the TypeScript wrote.
 */
export function layoutSegments(): Readonly<Record<string, readonly string[] | undefined>> {
  return LAYOUT_SEGMENTS;
}

/** The two directory names the state root can have under the home directory, the current one first and the older one second, which the host joins to the home directory with its own separators. */
export function homeDirnames(): readonly [string, string] {
  const names: unknown = binding.homeDirnames();
  if (!Array.isArray(names) || names.length !== 2 || !names.every((name): name is string => typeof name === "string")) {
    throw new Error("the wasm binding returned no pair of home directory names");
  }
  const [current, legacy] = names;
  if (current === undefined || legacy === undefined) {
    throw new Error("the wasm binding returned no pair of home directory names");
  }
  return [current, legacy];
}

/**
 * Which state root applies: `fromEnv` (`AGENT_SHIM_HOME`) when set and not empty, else `legacy` when only that one exists as a directory, else `current`. The host passes the two candidates, joined with its own separators, and whether each is a directory.
 *
 * The former root is used where it stands, never moved: macOS Claude Code names each identity's Keychain entry after a hash of its exact configuration directory, so a relocation would sign every identity out. The rule is Rust's, pinned by the same corpus.
 */
export function chooseAgentShimHome(fromEnv: string | undefined, current: string, legacy: string, currentIsDirectory: boolean, legacyIsDirectory: boolean): string {
  return binding.chooseAgentShimHome(fromEnv, current, legacy, currentIsDirectory, legacyIsDirectory);
}

/** What `aliasLegacyEnv` makes of an environment: the legacy names that supplied a value, in sorted order, and the environment with the copies added. */
export interface AliasedEnvironment {
  readonly aliased: readonly string[];
  readonly env: Readonly<Record<string, string>>;
}

/** Whether `value` is an object whose members are all of the kind `ofKind` accepts. */
function isRecordOf<T>(value: unknown, ofKind: (member: unknown) => member is T): value is Record<string, T> {
  return typeof value === "object" && value !== null && !Array.isArray(value) && Object.values(value).every(ofKind);
}

const isText = (member: unknown): member is string => typeof member === "string";
const isTextOrTexts = (member: unknown): member is string | string[] => isText(member) || (Array.isArray(member) && member.every(isText));

/**
 * `CLAUDE_USE_*` variables copied to their `AGENT_SHIM_*` names where that name is not set (an empty value counts as set): the legacy names that supplied a value, in sorted order, and the environment with the copies added. `env` is not changed, and a member that is `undefined` is read as absent. Throws if `env` is not an object of strings.
 */
export function aliasLegacyEnv(env: Readonly<Record<string, string | undefined>>): AliasedEnvironment {
  const result: unknown = binding.aliasLegacyEnv(env);
  if (typeof result !== "object" || result === null || !("aliased" in result) || !("env" in result) || !Array.isArray(result.aliased) || !result.aliased.every(isText) || !isRecordOf(result.env, isText)) {
    throw new Error("the wasm binding returned an environment of an unexpected shape");
  }
  return { aliased: result.aliased, env: result.env };
}

/**
 * The headers with each `x-claude-use-*` name written as its `x-agent-shim-*` name and no legacy name left; a header present under the current name wins over its legacy copy. Throws if `headers` is not an object.
 */
export function aliasLegacyWireHeaders(headers: Readonly<Record<string, string | string[] | undefined>>): Record<string, string | string[]> {
  const result: unknown = binding.aliasLegacyWireHeaders(headers);
  if (!isRecordOf(result, isTextOrTexts)) {
    throw new Error("the wasm binding returned headers of an unexpected shape");
  }
  return result;
}

/** Whether the name a binary was invoked under is one `shim enable` creates for the client's own command: `claude`, or `claude.exe` in any case. */
export function isInvokedAsClaude(invokedName: string): boolean {
  return binding.isInvokedAsClaude(invokedName);
}

/** A duration literal such as `90d` or `500ms` in milliseconds. Throws an `Error` naming the text when it is none. */
export function parseDuration(value: string): number {
  return binding.parseDuration(value);
}

/** Whether `value` is a duration literal: a count without a leading zero, then `ms`, `s`, `m`, `h`, `d` or `w`. */
export function isDuration(value: string): boolean {
  return binding.isDuration(value);
}

/** Whether `branch` matches the glob `pattern`; a detached head, an empty name or no branch never matches. */
export function matchBranch(pattern: string, branch?: string, detached?: boolean): boolean {
  return binding.matchBranch(pattern, branch, detached);
}

/** A real working directory written the way Claude Code names its project directory: every character that is not a letter or digit becomes a dash, and a character outside the basic plane becomes two. */
export function encodeProjectPath(realPath: string): string {
  return binding.encodeProjectPath(realPath);
}

/** A leading `~` written as the home directory; a `~` anywhere else is an ordinary character. */
export function expandHome(fragment: string, home: string): string {
  return binding.expandHome(fragment, home);
}

/** A `history/projects/` path fragment, `~` expanded and the wildcards kept, as the directory name Claude Code uses. Throws an `Error` named `UnrootedProjectPathError`, with the `fragment`, when it is neither `~`-rooted nor absolute. */
export function encodeProjectPattern(fragment: string, home: string): string {
  return binding.encodeProjectPattern(fragment, home);
}

/** One piece of a pattern split on its wildcard tokens: a literal run to encode, or a wildcard to leave alone. */
export interface PatternPiece {
  readonly kind: "literal" | "wildcard";
  readonly text: string;
}

const isPatternPiece = (piece: unknown): piece is PatternPiece =>
  typeof piece === "object" && piece !== null && "kind" in piece && "text" in piece && (piece.kind === "literal" || piece.kind === "wildcard") && typeof piece.text === "string";

/** A pattern split into alternating literal runs and wildcard tokens, so encoding it never turns a glob into a literal. */
export function splitOnWildcards(pattern: string): PatternPiece[] {
  const pieces: unknown = binding.splitOnWildcards(pattern);
  if (!Array.isArray(pieces) || !pieces.every(isPatternPiece)) {
    throw new Error("the wasm binding returned pattern pieces of an unexpected shape");
  }
  return pieces;
}

/** A path fragment with its separators and dots normalised the way the resolver compares them. */
export function normaliseRelative(fragment: string): string {
  return binding.normaliseRelative(fragment);
}

/** Whether `pattern` has no wildcard, so it names exactly one path. */
export function isExactPattern(pattern: string): boolean {
  return binding.isExactPattern(pattern);
}

/** The literal path a pattern starts with, before its first wildcard. */
export function literalPrefixOf(pattern: string): string {
  return binding.literalPrefixOf(pattern);
}

/** Whether a path under `dir` could match `pattern`, so a walk knows whether to descend into it. */
export function patternCouldReachUnder(pattern: string, dir: string): boolean {
  return binding.patternCouldReachUnder(pattern, dir);
}

/** An entries key as a pattern over paths relative to `~/.claude`. */
export interface CanonicalKeyFields {
  readonly declaredCategory: string;
  readonly canonicalPattern: string;
  readonly projectFragment?: string;
}

/**
 * An entries key as a pattern over paths relative to `~/.claude`. Throws an `Error` named `EntryKeyError`, with the `key` and a `reason` of `malformed` or `unrooted-project-path`, when the key cannot be canonicalised.
 */
export function canonicaliseEntryKey(key: string, home: string): CanonicalKeyFields {
  const canonical: unknown = binding.canonicaliseEntryKey(key, home);
  if (typeof canonical !== "object" || canonical === null || !("declaredCategory" in canonical) || !("canonicalPattern" in canonical) || typeof canonical.declaredCategory !== "string" || typeof canonical.canonicalPattern !== "string") {
    throw new Error("the wasm binding returned a canonical key of an unexpected shape");
  }
  const projectFragment = "projectFragment" in canonical && typeof canonical.projectFragment === "string" ? canonical.projectFragment : undefined;
  return projectFragment === undefined ? { declaredCategory: canonical.declaredCategory, canonicalPattern: canonical.canonicalPattern } : { declaredCategory: canonical.declaredCategory, canonicalPattern: canonical.canonicalPattern, projectFragment };
}

/** One reported ambiguity in a `history/projects/` pattern. */
export interface EncodingAmbiguityRecord {
  readonly fragment: string;
  readonly encoded: string;
  readonly reason: "lossy-characters" | "collides-with-sibling-pattern";
  readonly detail: string;
}

const isAmbiguityRecord = (record: unknown): record is EncodingAmbiguityRecord =>
  typeof record === "object" &&
  record !== null &&
  "fragment" in record &&
  "encoded" in record &&
  "reason" in record &&
  "detail" in record &&
  typeof record.fragment === "string" &&
  typeof record.encoded === "string" &&
  typeof record.detail === "string" &&
  (record.reason === "lossy-characters" || record.reason === "collides-with-sibling-pattern");

/**
 * Each case where the encoded form of a `history/projects/` fragment could correspond to more than one real path: a literal character the encoding collapses to a dash, and two fragments that encode identically. When `existingNames` is given, the detail also says how many existing project directories a form matches.
 */
export function detectEncodingAmbiguity(fragments: readonly string[], home: string, existingNames?: readonly string[]): EncodingAmbiguityRecord[] {
  const found: unknown = binding.detectEncodingAmbiguity([...fragments], home, existingNames === undefined ? undefined : [...existingNames]);
  if (!Array.isArray(found) || !found.every(isAmbiguityRecord)) {
    throw new Error("the wasm binding returned ambiguity records of an unexpected shape");
  }
  return found;
}

/**
 * The ordered layers of a launch's configuration cascade, as the Rust resolver assembles them: `{ layers, diagnostics, identityPin?, directoryConfigProfile? }`. `spec` is `{ globalConfig?, baseConfigProfile?, levels?, cliOverride?, profiles? }`; the profiles an `extends` chain visits come from `spec.profiles` or from `loadProfile`, which answers a profile's name with `{ profile, entryOrder?, filepath? }`, or `undefined` when there is none (giving both throws). An exception `loadProfile` throws reaches the caller unchanged.
 *
 * The result is returned as the binding gives it, for the caller to check against the config schemas, which this module cannot import without a cycle through `config/names`.
 */
export function assembleCascade(spec: object, loadProfile?: (name: string) => unknown): unknown {
  return binding.assembleCascade(spec, loadProfile);
}

/**
 * The cascade's layers folded into what a launch reads: `{ categories, rules, launch, models?, diagnostics }`, the categories and the rules as lists of `[name, value]` pairs in the order they were first set, each rule without its matcher. Throws what the statusline settings raise: an `Error` named `ZodError` for settings that are not valid, a `RangeError` for settings that cannot be drawn together.
 *
 * The result is returned as the binding gives it, for the caller to check.
 */
export function flattenLayers(layers: readonly object[], home: string): unknown {
  return binding.flattenLayers(layers, home);
}

/**
 * Everything one launch needs resolved: `{ assembled, flattened, decisions, farm, diagnostics }`, with the decisions as `[relPath, decision]` pairs. `spec` is the cascade as for `assembleCascade`, `facts` the entry facts with the `claudeHome` the farm links into, and `classification` the `{ defaults, overlay? }` the entries are classified against, the shipped map when absent. An exception `loadProfile` throws reaches the caller unchanged.
 *
 * The result is returned as the binding gives it, for the caller to check.
 */
export function resolveDecisions(spec: object, facts: object, classification: object | undefined, loadProfile?: (name: string) => unknown): unknown {
  return binding.resolveDecisions(spec, facts, classification, loadProfile);
}

/**
 * A canonical pattern compiled once, as a predicate over paths relative to `~/.claude` that holds for the pattern itself *and* everything beneath it, so a rule written as `knowledge/skills` decides `skills/commit/SKILL.md` too. Matching is case-sensitive whatever the host filesystem does, so the same configuration behaves identically on a case-insensitive volume. The compiled pattern lives in the wasm module until the predicate is collected.
 */
export function patternMatcher(canonicalPattern: string): (relPath: string) => boolean {
  const matcher = new binding.PatternMatcher(canonicalPattern);
  return (relPath) => matcher.matches(relPath);
}

/**
 * The `extends` chain of the profile `root`, base first: `{ order, diagnostics }`. `profiles` is a map from a profile's name to `{ profile, entryOrder?, filepath? }`, or a function that answers a profile's name with the same, or `undefined` when there is none. An exception the function throws reaches the caller unchanged.
 *
 * The result is returned as the binding gives it, for the caller to check.
 */
export function lineariseProfile(root: string, profiles: object | ((name: string) => unknown)): unknown {
  return binding.lineariseProfile(root, profiles);
}

/**
 * What the previous resync's farm holds that the new one must adopt, skip or report: `{ actions, diagnostics, conservative }`. `given` is `{ manifest?, farmListing, canonicalListing }`, each listing a list of `{ rel, kind, contentHash? }`.
 *
 * The result is returned as the binding gives it, for the caller to check.
 */
export function planReconciliation(given: object): unknown {
  return binding.planReconciliation(given);
}

/**
 * Whether a `when` holds against what is known: `{ status: "definite", passed, checked, failed }`, or `{ status: "indeterminate", reason, checked }` when a fact it needs is missing. `when` is the object form or a predicate tree, or `undefined` for no condition; `context` is `{ nowMs, env, fact?, branch?, branchDetached?, pool?, request?, providerQuota? }`. A `matches` pattern is tested with this runtime's own `RegExp`.
 *
 * The result is returned as the binding gives it, for the caller to check.
 */
export function evaluateWhen(when: object | undefined, context: object): unknown {
  return binding.evaluateWhen(when, context);
}

/** Whether a predicate-tree `when` names the reference `key`; the object form and no condition name none. */
export function referencesFact(when: object | undefined, key: string): boolean {
  return binding.referencesFact(when, key);
}

/** The walk policy of one cascade, kept in the wasm module: whether the walk that builds the entry facts must enter a directory. */
export interface WalkPolicy {
  readonly enters: (dirRel: string) => boolean;
}

/**
 * The walk policy of the cascade `spec` describes, with `home` the real home directory. `spec` is `{ globalConfig?, baseConfigProfile?, levels?, cliOverride?, profiles? }` and the profiles come from `spec.profiles` or `loadProfile`, which answers a profile's name with `{ profile, entryOrder?, filepath? }`, or `undefined` when there is none. Throws what the statusline settings raise: an `Error` named `ZodError` for settings that are not valid, a `RangeError` for settings that cannot be drawn together.
 */
export function descendPolicyFor(spec: object, home: string, loadProfile?: (name: string) => unknown): WalkPolicy {
  const policy = binding.descendPolicyFor(spec, home, loadProfile);
  return { enters: (dirRel) => policy.enters(dirRel) };
}

/**
 * The category of each top-level `~/.claude` entry name: `{ classification, unclassified }`, the classification as `[name, category or null]` pairs in the order the names were given, a name nothing recognises being `null` and listed in `unclassified`. `options` is `{ defaults?, overlay? }`: the category map the names are classified against, the shipped one when absent, and a local overlay of the user's own answers.
 *
 * The result is returned as the binding gives it, for the caller to check.
 */
export function classifyEntries(names: readonly string[], options: object): unknown {
  return binding.classifyEntries([...names], options);
}

/** How a statusline setting's value is written: `boolean` is `true` or `false`, `choice` is one of a closed set, `list` an ordered list of such choices, `groups` a list of such lists, `textList` an ordered list of free text, and `colour` a colour name, a palette index or a hex triplet. */
type StatuslineKeyKind = "integer" | "boolean" | "text" | "choice" | "list" | "groups" | "textList" | "colour";

/** One statusline setting, as the schemas declare it. */
export interface StatuslineKeyRecord {
  /** The dotted path of the setting inside `launch.statusline` (`bands.warnAt`). */
  readonly path: string;
  readonly kind: StatuslineKeyKind;
  /** The allowed values of a `choice`, or of each member of a `list`. */
  readonly choices: readonly string[];
  readonly description: string;
  /** The value the statusline uses when no layer sets the key; undefined for an optional key, which has none. */
  readonly defaultValue: unknown;
  /** Whether the key may stay unset with no default value, the statusline then behaving as its description says. */
  readonly optional: boolean;
  /** Whether a layer may write null for the key, which returns it, for the layers it is merged over, to its default, or to unset when it has none. */
  readonly unsettable: boolean;
}

const STATUSLINE_KEY_KINDS: readonly StatuslineKeyKind[] = ["integer", "boolean", "text", "choice", "list", "groups", "textList", "colour"];

function isKeyKind(value: unknown): value is StatuslineKeyKind {
  return STATUSLINE_KEY_KINDS.some((kind) => kind === value);
}

function keyRecordOf(entry: unknown): StatuslineKeyRecord {
  if (typeof entry !== "object" || entry === null) {
    throw new Error("the wasm binding returned a statusline key that is not an object");
  }
  const member = (name: string): unknown => {
    const value: unknown = Reflect.get(entry, name);
    return value;
  };
  const path = member("path");
  const kind = member("kind");
  const choices = member("choices");
  const description = member("description");
  const defaultValue = member("defaultValue");
  const optional = member("optional");
  const unsettable = member("unsettable");
  if (typeof path !== "string" || !isKeyKind(kind) || typeof description !== "string" || typeof optional !== "boolean" || typeof unsettable !== "boolean") {
    throw new Error("the wasm binding returned a statusline key of a shape the listing does not know");
  }
  if (!Array.isArray(choices) || !choices.every((choice): choice is string => typeof choice === "string")) {
    throw new Error(`the wasm binding returned choices for ${path} that are not a list of text`);
  }
  return { path, kind, choices, description, defaultValue: defaultValue === null ? undefined : defaultValue, optional, unsettable };
}

/**
 * Every statusline setting in declaration order, derived in Rust from the schemas of a layer and of a resolved statusline and the defaults, so the listing, the command line and the typed API cannot disagree with what the configuration files accept.
 *
 * The table is a constant of the binary, so it is read when first asked for and handed out as it is.
 */
export function statuslineKeyRecords(): readonly StatuslineKeyRecord[] {
  const table: unknown = binding.statuslineKeys();
  if (!Array.isArray(table)) {
    throw new Error("the wasm binding returned no statusline key table");
  }
  return table.map(keyRecordOf);
}

/**
 * A function of the selection engine, called by name with its arguments and answered as the binding gives it, for the caller to check: `selectMember`, `candidateOf`, `observationOf` or `blendedPricePerMTok`.
 *
 * The functions are Rust's, pinned by the conformance corpus to the answers the TypeScript they replaced gave.
 */
export function selectionCall(name: string, args: readonly unknown[]): unknown {
  return binding.selectionCall(name, [...args]);
}

/**
 * A model-name function, called by name with its arguments and answered as the binding gives it, for the caller to check: the identity and relation of model names, the tier of a Claude name, and the families a catalogue's targets fall into.
 *
 * The functions are Rust's, pinned by the conformance corpus to the answers the TypeScript they replaced gave.
 */
export function modelsCall(name: string, args: readonly unknown[]): unknown {
  return binding.modelsCall(name, [...args]);
}
