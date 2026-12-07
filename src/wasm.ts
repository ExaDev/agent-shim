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
