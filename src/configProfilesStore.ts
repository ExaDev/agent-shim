import fs from "node:fs";
import { applyPatch, readJson, writeJsonAtomic } from "./config/store";
import { expandAllCategoryKey, isOverridableCategory, type CategoryMap, type Entries } from "./config/schema";
import { ConfigProfileSchema, GlobalConfigSchema, type ConfigProfile, type GlobalConfig, type Launch as LaunchFlags } from "../wasm/schemas.js";
import { CliError } from "./cliError";
import { applyStatuslineChange, type StatuslineChange } from "./statusline/change";
import { ConfigValidationError } from "./config/load";
import type { LayoutPaths } from "./paths";
import { FILE_NAME_RULE, profileFilePath, UnsafeNameError } from "./config/names";
import { isFileName, isStoredName } from "./wasm";

/** Raised by any operation that requires a configuration profile to already exist, when it does not. */
export class ProfileNotFoundError extends CliError {
  constructor(readonly profileName: string) {
    super(`No configuration profile named "${profileName}". Run \`agent-shim profile add ${profileName}\` first.`);
    this.name = "ProfileNotFoundError";
  }
}

/** Raised by `createProfile` (`profile add`) when a profile with the given name already has a file. */
export class ProfileAlreadyExistsError extends CliError {
  constructor(readonly profileName: string) {
    super(`A configuration profile named "${profileName}" already exists.`);
    this.name = "ProfileAlreadyExistsError";
  }
}

/** Raised when a `--category` patch names something other than one of the four overridable categories (e.g. `secret`, or a typo). */
export class InvalidCategoryNameError extends CliError {
  constructor(readonly categoryName: string) {
    super(`"${categoryName}" is not a category a configuration profile may toggle (runtime, history, knowledge, settings).`);
    this.name = "InvalidCategoryNameError";
  }
}

function profileJsonPath(paths: LayoutPaths, name: string): string {
  return profileFilePath(paths.configProfilesDir, name);
}

/** True when a profile file exists for `name`, regardless of whether it validates. */
export function profileExists(paths: LayoutPaths, name: string): boolean {
  return fs.existsSync(profileJsonPath(paths, name));
}

export function requireProfileExists(paths: LayoutPaths, name: string): void {
  if (!profileExists(paths, name)) {
    throw new ProfileNotFoundError(name);
  }
}

/** Reads and validates one configuration profile, or undefined when it does not exist. */
export function readProfile(paths: LayoutPaths, name: string): ConfigProfile | undefined {
  return readJson(profileJsonPath(paths, name), ConfigProfileSchema);
}

/**
 * Creates a new configuration profile, empty apart from the optional `extends` list and description. Throws `ProfileAlreadyExistsError` if a profile with this name already has a file, and `ConfigValidationError` when the result fails `ConfigProfileSchema` (e.g. an empty `--extends ""` name), rather than letting the underlying `ZodError` escape as an unhandled crash.
 */
export function createProfile(
  paths: LayoutPaths,
  name: string,
  extendsList?: readonly string[],
  description?: string,
): ConfigProfile {
  if (!isFileName(name)) {
    throw new UnsafeNameError(name, "configuration profile", FILE_NAME_RULE);
  }
  if (profileExists(paths, name)) {
    throw new ProfileAlreadyExistsError(name);
  }
  const filePath = profileJsonPath(paths, name);
  const parsed = ConfigProfileSchema.safeParse({
    ...(description === undefined ? {} : { description }),
    ...(extendsList !== undefined && extendsList.length > 0 ? { extends: [...extendsList] } : {}),
  });
  if (!parsed.success) {
    throw new ConfigValidationError(filePath, parsed.error.issues);
  }
  writeJsonAtomic(filePath, parsed.data);
  return parsed.data;
}

/** One profile as reported by `listProfiles`. */
export interface ProfileListEntry {
  readonly name: string;
  readonly profile: ConfigProfile;
}

/** Reports a profile file `listProfiles` skipped because its name cannot be used, on standard error. */
function reportUnusableProfileName(name: string, message: string): void {
  console.error(`agent-shim: config-profiles/${name}.json is skipped: ${message}`);
}

/** Lists every configuration profile under `configProfilesDir` that has a valid `<name>.json`. A file whose name cannot be used (one called just `.json`, one with a backslash in its name on a system where that is an ordinary character, or one longer than a name may now be) is skipped and reported through `onUnusable` (standard error by default). */
export function listProfiles(paths: LayoutPaths, onUnusable: (name: string, message: string) => void = reportUnusableProfileName): readonly ProfileListEntry[] {
  if (!fs.existsSync(paths.configProfilesDir)) {
    return [];
  }
  const names = fs
    .readdirSync(paths.configProfilesDir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith(".json"))
    .map((entry) => entry.name.slice(0, -".json".length))
    .sort();

  const result: ProfileListEntry[] = [];
  for (const name of names) {
    if (!isStoredName(name)) {
      onUnusable(name, `its name ${JSON.stringify(name)} is not usable, so the file is ignored. Rename or remove it.`);
      continue;
    }
    const profile = readProfile(paths, name);
    if (profile !== undefined) {
      result.push({ name, profile });
    }
  }
  return result;
}

function globalConfigPath(paths: LayoutPaths): string {
  return paths.globalConfigFile;
}

/** Reads the user-global `~/.agent-shim/config.json`, or undefined when it does not exist. */
export function readGlobalConfig(paths: LayoutPaths): GlobalConfig | undefined {
  return readJson(globalConfigPath(paths), GlobalConfigSchema);
}

/** Sets the user-global default configuration profile in `~/.agent-shim/config.json`, creating the file if it doesn't exist yet. Whether the profile exists is the caller's concern: `profile use` checks it first. */
export function setGlobalDefaultProfile(paths: LayoutPaths, name: string): GlobalConfig {
  return applyPatch(
    globalConfigPath(paths),
    GlobalConfigSchema,
    { defaultConfigProfile: name },
    { defaults: {} },
  );
}

function validateCategoryNames(patch: Readonly<Record<string, boolean>>): void {
  for (const key of Object.keys(patch)) {
    if (!isOverridableCategory(key)) {
      throw new InvalidCategoryNameError(key);
    }
  }
}

/**
 * Merges `patch` (from one or more `--category cat=bool` flags) into `profile`'s own `categories` object and writes it back.
 *
 * Throws `InvalidCategoryNameError` for any key that isn't one of the four overridable categories — `secret` can never be toggled by any configuration layer, this included.
 */
export function setProfileCategories(
  paths: LayoutPaths,
  name: string,
  patch: Readonly<Record<string, boolean>>,
): ConfigProfile {
  requireProfileExists(paths, name);
  return applyPatch(profileJsonPath(paths, name), ConfigProfileSchema, categoriesPatch(readProfile(paths, name) ?? {}, patch));
}

/** The `categories` change `setProfileCategories` applies to `existing`: the profile's own toggles with `patch` merged over them. Throws `InvalidCategoryNameError` for a key that is not an overridable category. */
export function categoriesPatch(existing: Readonly<ConfigProfile>, patch: Readonly<Record<string, boolean>>): { readonly categories: CategoryMap } {
  const expandedPatch = expandAllCategoryKey(patch);
  validateCategoryNames(expandedPatch);
  return { categories: { ...existing.categories, ...expandedPatch } };
}

/**
 * Merges `patch` (from one or more `--entry "path"=bool` flags) into `profile`'s own `entries` object and writes it back.
 *
 * Key validity (the `<category>/<real-relative-path>` prefix requirement) is enforced by `ConfigProfileSchema`'s own `EntriesSchema` at write time — an invalid key surfaces as the usual `ConfigValidationError`.
 */
export function setProfileEntries(paths: LayoutPaths, name: string, patch: Readonly<Record<string, boolean>>): ConfigProfile {
  requireProfileExists(paths, name);
  return applyPatch(profileJsonPath(paths, name), ConfigProfileSchema, entriesPatch(readProfile(paths, name) ?? {}, patch));
}

/** The `entries` change `setProfileEntries` applies to `existing`: the profile's own entries with `patch` merged over them. */
export function entriesPatch(existing: Readonly<ConfigProfile>, patch: Readonly<Record<string, boolean>>): { readonly entries: Entries } {
  return { entries: { ...existing.entries, ...patch } };
}

/**
 * Merges `patch` into `profile`'s own `launch` object and writes it back. A key present in `patch` with the value `undefined` removes that setting outright (a `--no-launch-provider`, say) rather than overwriting it, and a `launch` object left with no settings is removed too.
 */
export function setProfileLaunchFlags(paths: LayoutPaths, name: string, patch: Readonly<LaunchFlags>): ConfigProfile {
  requireProfileExists(paths, name);
  return applyPatch(profileJsonPath(paths, name), ConfigProfileSchema, launchPatch(readProfile(paths, name) ?? {}, patch));
}

/** The `launch` change `setProfileLaunchFlags` applies to `existing`: its own `launch` with `patch` merged over it, and no `launch` at all when every setting is cleared. */
export function launchPatch(existing: Readonly<ConfigProfile>, patch: Readonly<LaunchFlags>): { readonly launch: LaunchFlags | undefined } {
  const mergedLaunch: LaunchFlags = { ...existing.launch, ...patch };
  // Read as `unknown` so the check sees the `undefined` a cleared key holds, which LaunchFlags' optional properties hide from the value type.
  return { launch: Object.values<unknown>(mergedLaunch).every((value) => value === undefined) ? undefined : mergedLaunch };
}

/** Replaces `profile`'s own `extends` list and/or description; an empty list or an undefined description removes the field. */
export function setProfileMetadata(
  paths: LayoutPaths,
  name: string,
  patch: Readonly<{ extends?: readonly string[]; description?: string | false }>,
): ConfigProfile {
  requireProfileExists(paths, name);
  return applyPatch(profileJsonPath(paths, name), ConfigProfileSchema, metadataPatch(patch));
}

/** The `extends` and `description` change `setProfileMetadata` applies: a field left out is kept, an empty list or `false` removes its field. */
export function metadataPatch(patch: Readonly<{ extends?: readonly string[]; description?: string | false }>): { readonly extends?: string[] | undefined; readonly description?: string | undefined } {
  return {
    ...(patch.extends === undefined ? {} : { extends: patch.extends.length === 0 ? undefined : [...patch.extends] }),
    ...(patch.description === undefined ? {} : { description: patch.description === false ? undefined : patch.description }),
  };
}

/** Deletes a configuration profile's file. Throws `ProfileNotFoundError` when it does not exist. Nothing that references it by name is rewritten; `agent-shim doctor` reports any identity default, directory rule or `extends` left pointing at it. */
export function removeProfile(paths: LayoutPaths, name: string): void {
  requireProfileExists(paths, name);
  fs.rmSync(profileJsonPath(paths, name));
}

/** What one `profile set` applies: category and entry toggles, the extends list, the description and the launch settings. Each `launch*` value, `extends` and `description` is `false` to clear it. */
export interface ProfileChange {
  readonly category?: Record<string, boolean>;
  readonly entry?: Record<string, boolean>;
  readonly extends?: readonly string[] | false;
  readonly description?: string | false;
  readonly launchSkipPermissions?: boolean;
  readonly launchRemoteControl?: boolean;
  readonly launchHeadroom?: boolean;
  readonly launchTrackUsage?: boolean;
  readonly launchProvider?: string | false;
  /** The hosts to keep off the front door, replacing the profile's list; `false` clears it. */
  readonly launchProxyBypass?: readonly string[] | false;
  readonly launchClaudeVersion?: string | false;
  readonly launchDelay?: string | false;
  readonly launchPause?: boolean;
  readonly launchExplain?: boolean;
  /** Settings to set and to remove in the profile's `launch.statusline`; a setting left out is untouched. */
  readonly launchStatusline?: StatuslineChange;
}

/** Applies every field `change` names to profile `name`, returning whether any was given. The one implementation `profile set` and the typed API's `config.profile.set` share. */
export function applyProfileChange(paths: LayoutPaths, name: string, change: ProfileChange): boolean {
  let touched = false;
  if (change.category !== undefined) {
    setProfileCategories(paths, name, change.category);
    touched = true;
  }
  if (change.entry !== undefined) {
    setProfileEntries(paths, name, change.entry);
    touched = true;
  }
  if (change.extends !== undefined || change.description !== undefined) {
    setProfileMetadata(paths, name, {
      ...(change.extends === undefined ? {} : { extends: change.extends === false ? [] : change.extends }),
      ...(change.description === undefined ? {} : { description: change.description }),
    });
    touched = true;
  }
  const launchChanges: LaunchFlags = {};
  if (change.launchSkipPermissions !== undefined) {
    launchChanges.skipPermissions = change.launchSkipPermissions;
  }
  if (change.launchRemoteControl !== undefined) {
    launchChanges.remoteControl = change.launchRemoteControl;
  }
  if (change.launchHeadroom !== undefined) {
    launchChanges.headroom = change.launchHeadroom;
  }
  if (change.launchTrackUsage !== undefined) {
    launchChanges.trackUsage = change.launchTrackUsage;
  }
  if (change.launchProxyBypass !== undefined) {
    launchChanges.proxyBypass = change.launchProxyBypass === false ? undefined : [...change.launchProxyBypass];
  }
  if (change.launchProvider !== undefined) {
    launchChanges.provider = change.launchProvider === false ? undefined : change.launchProvider;
  }
  if (change.launchClaudeVersion !== undefined) {
    launchChanges.claudeVersion = change.launchClaudeVersion === false ? undefined : change.launchClaudeVersion;
  }
  if (change.launchDelay !== undefined) {
    launchChanges.delay = change.launchDelay === false ? undefined : change.launchDelay;
  }
  if (change.launchPause !== undefined) {
    launchChanges.pause = change.launchPause;
  }
  if (change.launchExplain !== undefined) {
    launchChanges.explain = change.launchExplain;
  }
  if (change.launchStatusline !== undefined) {
    launchChanges.statusline = applyStatuslineChange(readProfile(paths, name)?.launch?.statusline, change.launchStatusline);
  }
  if (Object.keys(launchChanges).length > 0) {
    setProfileLaunchFlags(paths, name, launchChanges);
    touched = true;
  }
  return touched;
}

