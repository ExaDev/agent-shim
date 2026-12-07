import path from "node:path";

import {
  CategoryMapSchema,
  EntriesSchema,
  LaunchSchema,
  ModelsLayerSchema,
  type DirectoryRule,
  type GlobalConfig,
  type PortableConfig,
} from "../config/schema";
import { assembleCascade as assembleCascadeInRust } from "../wasm";
import type { ProfileLoader } from "./extends";
import { DIAGNOSTIC_CODES, DIAGNOSTIC_SEVERITIES, LAYER_KINDS, type Diagnostic, type Layer } from "./types";

/** Injected predicate answering whether a directory can be read, so the walk stays pure. */
export type ReadablePredicate = (dir: string) => boolean;

/** Options for the upward directory walk. */
export interface WalkOptions {
  /** The user's home directory, the walk's default stopping point. */
  readonly home: string;
  /** Where to stop walking upward, inclusive. Defaults to `home`, and is what `walkUpLimit` in the global config sets. */
  readonly limit?: string;
  /** Answers whether a directory is readable. A directory that is not stops the walk there rather than failing the launch. */
  readonly isReadable?: ReadablePredicate;
}

/**
 * Collects `cwd` and every ancestor of it, shallowest-first, the way Claude Code itself resolves nested `CLAUDE.md` files.
 *
 * The walk stops at (and includes) the limit directory — `$HOME` by default — or at the filesystem root when `cwd` is not beneath the limit at all. An ancestor that cannot be read stops the walk there rather than failing the launch: a directory you cannot read cannot carry a config file you were meant to obey.
 *
 * `cwd` is expected to already be a real path; resolving symlinks is the caller's job, so this stays free of filesystem access.
 */
export function walkDirectoryAncestors(cwd: string, options: WalkOptions): string[] {
  const limit = path.resolve(options.limit ?? options.home);
  const isReadable = options.isReadable ?? (() => true);
  const collected: string[] = [];

  let current = path.resolve(cwd);
  for (;;) {
    if (!isReadable(current)) {
      break;
    }
    collected.push(current);
    if (current === limit) {
      break;
    }
    const parent = path.dirname(current);
    if (parent === current) {
      break;
    }
    current = parent;
  }

  return collected.reverse();
}

/** The up-to-three configuration sources that can apply at one directory level. */
export interface DirectoryLevelSources {
  readonly dir: string;
  /** The committed, team-shared `.agent-shim.json` at this level. */
  readonly portable?: { readonly config: PortableConfig; readonly entryOrder?: readonly string[]; readonly filepath: string };
  /** Every rule in this user's own `~/.agent-shim/directory-rules.json` whose path is exactly this level, in file order. */
  readonly rules?: readonly { readonly rule: DirectoryRule; readonly entryOrder?: readonly string[]; readonly filepath: string }[];
  /** The gitignored `.agent-shim.local.json` at this level. */
  readonly portableLocal?: { readonly config: PortableConfig; readonly entryOrder?: readonly string[]; readonly filepath: string };
}

/** Everything needed to assemble the full ordered layer sequence, all of it already loaded by the caller. */
export interface CascadeInput {
  /** The user-global `~/.agent-shim/config.json`, the least-specific layer above the shipped defaults. */
  readonly globalConfig?: { readonly config: GlobalConfig; readonly entryOrder?: readonly string[]; readonly filepath: string };
  /** The configuration profile chosen by the caller's own precedence rules: explicit flag, then the active identity's default, then the global default. */
  readonly baseConfigProfile?: string;
  readonly loadProfile: ProfileLoader;
  /** Directory levels, shallowest-first, as produced by `walkDirectoryAncestors`. */
  readonly levels?: readonly DirectoryLevelSources[];
  /** One-off overrides from the command line or environment, composed last so they beat everything. */
  readonly cliOverride?: {
    readonly categories?: Layer["categories"];
    readonly entries?: Layer["entries"];
    readonly entryOrder?: readonly string[];
    readonly launch?: Layer["launch"];
    readonly models?: Layer["models"];
  };
}

/** The assembled cascade: an ordered layer sequence plus what the walk itself decided. */
export interface AssembledCascade {
  readonly layers: readonly Layer[];
  readonly diagnostics: readonly Diagnostic[];
  /** The deepest directory-level `identity` pin encountered, which the launcher uses as a safety net beneath an explicit `@name`. */
  readonly identityPin?: string;
  /** The deepest directory-level `configProfile` selection encountered, which is what `agent-shim configure` treats as the active profile for a path. */
  readonly directoryConfigProfile?: string;
}

const isRecord = (value: unknown): value is object => typeof value === "object" && value !== null && !Array.isArray(value);

/** A member of an object read as `unknown`, so a guard narrows it before anything relies on it. */
const member = (value: object, key: string): unknown => Reflect.get(value, key);

const isText = (value: unknown): value is string => typeof value === "string";

const absentOr = (value: unknown, holds: (candidate: unknown) => boolean): boolean => value === undefined || holds(value);

const isTextList = (value: unknown): boolean => Array.isArray(value) && value.every(isText);

const isCategories = (value: unknown): boolean => CategoryMapSchema.safeParse(value).success;
const isEntries = (value: unknown): boolean => EntriesSchema.safeParse(value).success;
const isLaunch = (value: unknown): boolean => LaunchSchema.safeParse(value).success;
const isModels = (value: unknown): boolean => ModelsLayerSchema.safeParse(value).success;

const isLayer = (value: unknown): value is Layer =>
  isRecord(value) &&
  typeof member(value, "id") === "number" &&
  LAYER_KINDS.some((kind) => kind === member(value, "kind")) &&
  isText(member(value, "source")) &&
  absentOr(member(value, "categories"), isCategories) &&
  absentOr(member(value, "entries"), isEntries) &&
  absentOr(member(value, "entryOrder"), isTextList) &&
  absentOr(member(value, "launch"), isLaunch) &&
  absentOr(member(value, "models"), isModels);

const isDiagnostic = (value: unknown): value is Diagnostic =>
  isRecord(value) &&
  DIAGNOSTIC_CODES.some((code) => code === member(value, "code")) &&
  DIAGNOSTIC_SEVERITIES.some((severity) => severity === member(value, "severity")) &&
  isText(member(value, "message")) &&
  absentOr(member(value, "subject"), isText) &&
  absentOr(member(value, "layer"), (layer) => typeof layer === "number");

const isAssembledCascade = (value: unknown): value is AssembledCascade => {
  if (!isRecord(value)) {
    return false;
  }
  const layers = member(value, "layers");
  const diagnostics = member(value, "diagnostics");
  return (
    Array.isArray(layers) &&
    layers.every(isLayer) &&
    Array.isArray(diagnostics) &&
    diagnostics.every(isDiagnostic) &&
    absentOr(member(value, "identityPin"), isText) &&
    absentOr(member(value, "directoryConfigProfile"), isText)
  );
};

/**
 * Assembles the full ordered layer sequence.
 *
 * Order is: the user-global config, then the base configuration profile's own `extends` chain, then every directory level shallowest-to-deepest, then one-off command-line overrides.
 *
 * Within one directory level, up to three sources fold most-personal-last: the committed `.agent-shim.json` (team-shared), then this user's own `directory-rules.json` entries for that exact path, then `.agent-shim.local.json` (this clone, this user, never committed). That three-source fold happens once per level, and the whole shallowest-to-deepest walk is one continuous sequence through those folded levels — a deeper level's three-source result composes on top of a shallower level's, never gathered per-source across the whole tree first.
 *
 * A level source that names a `configProfile` composes that profile's whole chain in *before* its own inline overrides, so the source reads as "everything that profile says, plus what is additionally true this far down the tree" rather than swapping the base profile out wholesale.
 */
export function assembleCascade(input: CascadeInput): AssembledCascade {
  const spec = JSON.stringify({
    globalConfig: input.globalConfig,
    baseConfigProfile: input.baseConfigProfile,
    levels: input.levels,
    cliOverride: input.cliOverride,
  });
  const assembled: unknown = assembleCascadeInRust(spec, (name) => {
    const source = input.loadProfile(name);
    return source === undefined ? undefined : { profile: source.profile, entryOrder: source.entryOrder, filepath: source.filepath };
  });
  if (!isAssembledCascade(assembled)) {
    throw new Error("the wasm binding returned an assembled cascade of an unexpected shape");
  }
  return assembled;
}
