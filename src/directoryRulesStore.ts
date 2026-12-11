import { readJson, writeJsonAtomic } from "./config/store";
import { ConfigValidationError } from "./config/load";
import { POOL_SELECTOR_PREFIX } from "./config/schema";
import { DirectoryRulesSchema, type DirectoryRule, type DirectoryRules } from "../wasm/schemas.js";
import { CliError } from "./cliError";
import { readIdentity, identityNotFound } from "./identityStore";
import { PoolNotFoundError, readPools } from "./poolStore";
import { renameAccountModelRefs } from "./modelRefs";
import type { LayoutPaths } from "./paths";
import { ownEntry } from "./ownEntry";

/** Raised by `removeDirectoryRule`, `updateDirectoryRule` and `rule show` when no rule matches the given path exactly. */
export class DirectoryRuleNotFoundError extends CliError {
  constructor(readonly rulePath: string) {
    super(`No directory rule found for path "${rulePath}".`);
    this.name = "DirectoryRuleNotFoundError";
  }
}

/** Raised by `addDirectoryRule` when neither `--config-profile` nor `--identity` is given, and by `updateDirectoryRule` when an update would leave a rule that sets nothing at all: a rule that pins and overrides nothing would do nothing. */
export class DirectoryRuleMissingTargetError extends CliError {
  constructor() {
    super("A directory rule must set at least one of --config-profile or --identity.");
    this.name = "DirectoryRuleMissingTargetError";
  }
}

/** Raised by `addDirectoryRule` when a rule for the exact path already exists: `rule add` creates, `rule set` updates. */
export class DirectoryRuleAlreadyExistsError extends CliError {
  constructor(readonly rulePath: string) {
    super(`A directory rule for path "${rulePath}" already exists. Use \`agent-shim rule set\` to change it.`);
    this.name = "DirectoryRuleAlreadyExistsError";
  }
}

/** Reads `~/.agent-shim/directory-rules.json`, or an empty rule set when the file does not exist yet. */
export function readDirectoryRules(paths: LayoutPaths): DirectoryRules {
  return readJson(paths.directoryRulesFile, DirectoryRulesSchema) ?? { rules: [] };
}

/** Validates and writes the whole `~/.agent-shim/directory-rules.json` file. Exported so `src/configure.ts` can update a single rule's `categories`/`entries` in place without duplicating this validate-then-write step. Throws `ConfigValidationError` when `rules` fails `DirectoryRulesSchema`, rather than letting the underlying `ZodError` escape as an unhandled crash. */
export function writeDirectoryRules(paths: LayoutPaths, rules: DirectoryRules): void {
  const parsed = DirectoryRulesSchema.safeParse(rules);
  if (!parsed.success) {
    throw new ConfigValidationError(paths.directoryRulesFile, parsed.error.issues);
  }
  writeJsonAtomic(paths.directoryRulesFile, parsed.data);
}

/** Lists every directory rule, in file order. */
export function listDirectoryRules(paths: LayoutPaths): readonly DirectoryRule[] {
  return readDirectoryRules(paths).rules;
}

/** Inputs to `addDirectoryRule` beyond the path itself. */
export interface AddDirectoryRuleOptions {
  readonly configProfile?: string;
  readonly identity?: string;
}

/**
 * Adds a new directory rule for `rulePath`. Throws `DirectoryRuleAlreadyExistsError` when a rule for that exact path already exists (`updateDirectoryRule` changes one), and `DirectoryRuleMissingTargetError` when neither `configProfile` nor `identity` is given, since a rule that pins neither would do nothing.
 */
export function addDirectoryRule(paths: LayoutPaths, rulePath: string, options: AddDirectoryRuleOptions): DirectoryRule {
  const { rules, rule } = withAddedRule(readDirectoryRules(paths), rulePath, options);
  writeDirectoryRules(paths, rules);
  return rule;
}

/** The rules with a new rule for `rulePath` added at the end, and that rule: `addDirectoryRule` without the files. */
export function withAddedRule(current: DirectoryRules, rulePath: string, options: AddDirectoryRuleOptions): { readonly rules: DirectoryRules; readonly rule: DirectoryRule } {
  if (options.configProfile === undefined && options.identity === undefined) {
    throw new DirectoryRuleMissingTargetError();
  }
  if (current.rules.some((rule) => rule.path === rulePath)) {
    throw new DirectoryRuleAlreadyExistsError(rulePath);
  }
  const created = buildNewRule(rulePath, options);
  return { rules: { ...current, rules: [...current.rules, created] }, rule: created };
}

/** The fields `updateDirectoryRule` changes. A value of `false` removes that field from the rule. */
export interface UpdateDirectoryRuleOptions {
  readonly configProfile?: string | false;
  readonly identity?: string | false;
}

/** Whether `rule` still does anything: pins a profile or identity, or carries its own categories, entries or launch settings (which `agent-shim configure` writes). */
function ruleHasEffect(rule: DirectoryRule): boolean {
  return (
    rule.configProfile !== undefined ||
    rule.identity !== undefined ||
    rule.categories !== undefined ||
    rule.entries !== undefined ||
    rule.launch !== undefined
  );
}

/**
 * Updates the existing directory rule for `rulePath` in place, keeping its position in the file and every field not named. Throws `DirectoryRuleNotFoundError` when no rule matches that exact path, and `DirectoryRuleMissingTargetError` when the update would leave a rule that does nothing (remove it with `removeDirectoryRule` instead).
 */
export function updateDirectoryRule(paths: LayoutPaths, rulePath: string, options: UpdateDirectoryRuleOptions): DirectoryRule {
  const { rules, rule } = withUpdatedRule(readDirectoryRules(paths), rulePath, options);
  writeDirectoryRules(paths, rules);
  return rule;
}

/** The rules with the rule for `rulePath` updated in place, and that rule: `updateDirectoryRule` without the files. */
export function withUpdatedRule(current: DirectoryRules, rulePath: string, options: UpdateDirectoryRuleOptions): { readonly rules: DirectoryRules; readonly rule: DirectoryRule } {
  const index = current.rules.findIndex((rule) => rule.path === rulePath);
  const existing = index === -1 ? undefined : current.rules[index];
  if (existing === undefined) {
    throw new DirectoryRuleNotFoundError(rulePath);
  }
  const { configProfile, identity, ...rest } = existing;
  const nextConfigProfile = options.configProfile === undefined ? configProfile : options.configProfile === false ? undefined : options.configProfile;
  const nextIdentity = options.identity === undefined ? identity : options.identity === false ? undefined : options.identity;
  const updated: DirectoryRule = {
    ...rest,
    ...(nextConfigProfile === undefined ? {} : { configProfile: nextConfigProfile }),
    ...(nextIdentity === undefined ? {} : { identity: nextIdentity }),
  };
  if (!ruleHasEffect(updated)) {
    throw new DirectoryRuleMissingTargetError();
  }
  const nextRules = [...current.rules];
  nextRules[index] = updated;
  return { rules: { ...current, rules: nextRules }, rule: updated };
}

function buildNewRule(rulePath: string, options: AddDirectoryRuleOptions): DirectoryRule {
  return {
    path: rulePath,
    ...(options.configProfile !== undefined ? { configProfile: options.configProfile } : {}),
    ...(options.identity !== undefined ? { identity: options.identity } : {}),
  };
}

/** Removes the directory rule for `rulePath`. Throws `DirectoryRuleNotFoundError` when no rule matches that exact path. */
export function removeDirectoryRule(paths: LayoutPaths, rulePath: string): void {
  writeDirectoryRules(paths, withoutRule(readDirectoryRules(paths), rulePath));
}

/** The rules without the rule for `rulePath`: `removeDirectoryRule` without the files. */
export function withoutRule(current: DirectoryRules, rulePath: string): DirectoryRules {
  const nextRules = current.rules.filter((rule) => rule.path !== rulePath);
  if (nextRules.length === current.rules.length) {
    throw new DirectoryRuleNotFoundError(rulePath);
  }
  return { ...current, rules: nextRules };
}

/** Throws when `selector` names an identity or pool that does not exist, since pinning a path to a selector nothing can load would only fail at the next launch there. A `pool:<name>` selector is checked against the pool table, anything else against the identities. */
export function requireRuleSelector(paths: LayoutPaths, selector: string): void {
  if (selector.startsWith(POOL_SELECTOR_PREFIX)) {
    const poolName = selector.slice(POOL_SELECTOR_PREFIX.length);
    if (ownEntry(readPools(paths), poolName) === undefined) {
      throw new PoolNotFoundError(poolName);
    }
  } else if (readIdentity(paths, selector) === undefined) {
    throw identityNotFound(paths, selector);
  }
}

/**
 * The rules with every pin to identity `from` pinned to `to` instead and every `acct:<from>/...` model ref in a rule's `models` block requalified, and the paths of the rules that changed. Undefined when no rule names `from`.
 */
export function renameIdentityInRules(rules: DirectoryRules, from: string, to: string): { readonly rules: DirectoryRules; readonly renamedAt: readonly string[] } | undefined {
  const renamedAt: string[] = [];
  const next = rules.rules.map((rule) => {
    const models = rule.models === undefined ? undefined : renameAccountModelRefs(rule.models, from, to);
    if (rule.identity !== from && models === undefined) {
      return rule;
    }
    renamedAt.push(rule.path);
    return { ...rule, ...(rule.identity === from ? { identity: to } : {}), ...(models === undefined ? {} : { models }) };
  });
  return renamedAt.length === 0 ? undefined : { rules: { ...rules, rules: next }, renamedAt };
}
