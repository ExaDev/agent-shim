import { codexIdentityFindings } from "./codex/doctor";
import { ClaudeShimStateSchema, commandFilename, findPathShadow, resolveOwnBinaryCheck, type ClaudeShimState, type PathShadowStatus } from "./claudeShim";
import type { LayoutPaths } from "./paths";
import { readableOr } from "./readableConfig";
import { identityIdExists, identityRecords, listIdentityDirectories, type UnreachableIdentityEntry } from "./identityStore";
import { identityNameIn, type IdentityRecord } from "./identityRecords";
import { identityRecordFindings, type DisplacedIdentityRecord } from "./doctorIdentityRecords";
import { describeInterruptedNameRename, strayNameRenameRecordFiles, unfinishedNameRenames } from "./identityNameRenameRecord";
import { findExecutableInDir, realContentSourcePath, realFarmFs, realFsPort, realHeadroomSocketTrust, realInstalledClaudeVersions, realFrontDoorLiveness, realIsProcessRunning, realOwnExecutablePath, realProcessCommandLine, realResolveClaudeBinary, realRunPort } from "./realPorts";
import fs from "node:fs";
import { realpathOrSelf, resolveMiseDispatcher } from "./doctorPath";
import path from "node:path";
import { credentialsFilePath, decideSignIn, keychainHasItem } from "./usage/signIn";
import { describeAccountHolder, groupSharedLogins, joinNames, loginKeyOf, readIdentityAccount, summariseIdentityAccount } from "./identityAccounts";
import { readUsageSnapshot, UsageSnapshotError } from "./usage/read";
import type { AccountMetadata, UsageSnapshot } from "./usage/schema";
import { probeProviderReachabilities, realBaseUrlBatchProbe, type BaseUrlBatchProbe } from "./providerReachability";
import { pushNameFinding } from "./doctorNameFinding";
import { currentCatalogueSettings, pushCatalogueRedirectFinding } from "./doctorCatalogueRedirect";
import { pushKeychainFindings } from "./doctorKeychain";
import { grantScopeProblem } from "./identityGrants";
import { pushFarmLinkFindings, type DoctorFarmLinksInput } from "./doctorFarmLinks";
import { danglingFarmLinks } from "./launcher/farm";
import { providersWithRedirectedCatalogue } from "./frontdoor/catalogueFailures";
import { parseSiwcFile } from "./codex/siwcStore";
import { SIWC_PLAN_SCOPE } from "./codex/siwc";
import { readerOfZod, type ConfigReader } from "./config/configReader";
import { ConfigValidationError } from "./config/load";
import { describeIgnoredKeys, parseIgnoringUnrecognisedKeys } from "./config/unrecognisedKeys";
import { isCodexProvider, poolMemberIdentity, isRouterProvider } from "./config/schema";
import { CategoryClassificationOverlaySchema, ConfigProfileSchema, DirectoryRulesSchema, GlobalConfigSchema, IdentitySchema, ProviderSchema, type IdentityCredential as Credential, type Provider, type ModelsConfig } from "../wasm/schemas.js";
import { describeCredential, identityCacheKey, type CredentialCacheEnv } from "./credential";
import { describeCachedCredential, formatCachedCredentialState } from "./credentialCache";
import { realCredentialCacheEnv } from "./realCredentialCache";
import { isMovingGitSource } from "./headroom/source";
import { modelsFindings } from "./models/doctor";
import { targetRefs } from "./models/targets";
import { routeOverrideDoctorFindings } from "./routeOverrideChecks";
import { isAbsent, readForDoctor, unreadableMessage } from "./doctorFileReads";
import { isSystemReadError } from "./readableConfig";
import { routeTargetPorts } from "./models/selectorPorts";
import type { SelectorPorts } from "./models/selectors";
import { RouteOverridesSchema } from "./routeOverridesSchema";
import { readGlobalConfig } from "./configProfilesStore";
import { diagnoseAllowlistDrift } from "./headroom/allowlistDrift";
import { earlierReleaseDaemon } from "./headroom/earlierRelease";
import { reportableAllowlistFileProblem } from "./headroom/socket";
import { pushHeadroomAllowlist, pushRefusedAllowlistFile, type DoctorHeadroomAllowlist } from "./doctorHeadroomAllowlist";
import { HeadroomStateSchema, resolveServingHeadroomState } from "./headroom/state";
import { currentHeadroomAllowlistInputs, undeterminedFrontDoors } from "./headroom/supervisor";
import { rcSelfHostMintFacts, type RcSelfHostMintFacts } from "./frontdoor/rcSelfHostMint";
import { FrontDoorStateSchema, listDrainingFrontDoors, listFrontDoorSessions, readFrontDoorState, type FrontDoorSessionSummary } from "./frontdoor/state";
import { pushFrontDoor, pushFrontDoorReadings } from "./doctorFrontDoor";
import { readFrontDoorListeners, realFrontDoorListenerProbes, type FrontDoorListenerReading } from "./frontdoor/listenerReadings";
import { listFrontDoorSupervisors, type FrontDoorSupervisorListing } from "./frontdoor/supervisorProcesses";
import { ENV_PREFIX, LEGACY_ENV_PREFIX, LEGACY_HOME_DIRNAME } from "./legacy";
import { describeUnfinishedRename, finishabilityOf, listRenameJournals, type RenameJournalListing } from "./identityRenameJournal";
import { aliasFindings, ProviderAliasesSchema, type ProviderAliases } from "./providerAliases";
import { describeProviderEndpoint, legacyProviderConversion, LegacyProviderFileError } from "./providersStore";
import { ambientCredentialFinding } from "./launcher/guard";
import { poolNameOf } from "./launcher/identity";
import { poolCycleOf } from "./poolStore";
import { describeSharedLoginMembers, sharedLoginMembers } from "./poolSharedLogins";
import { jobWindowReadFindings, poolWindowReadFindings, receivedWindows } from "./poolWindowReads";
import type { RunPort } from "./launcher/ports";
import { lineariseProfile, type ProfileLoader, type ProfileSource } from "./resolve/extends";
import { claudeCodeVersionGate } from "./supervise/verifiedVersions";
import type { DiscoveredClaudeBinary } from "./versionDiscovery";
import { ownEntry } from "./ownEntry";

export const DOCTOR_SEVERITIES = ["pass", "warn", "fail"] as const;
export type DoctorSeverity = (typeof DOCTOR_SEVERITIES)[number];

export const DOCTOR_SECTIONS = [
  "ambient-credential",
  "binary-discovery",
  "claude-shim",
  "path-resolution",
  "legacy-name",
  "config-profile",
  "identity",
  "sign-in",
  "farm-links",
  "pool",
  "provider",
  "keychain",
  "directory-rules",
  "global-config",
  "categories-local",
  "active-identity",
  "headroom",
  "frontdoor",
  "models",
  "route-overrides",
] as const;
export type DoctorSection = (typeof DOCTOR_SECTIONS)[number];

/** One line of `agent-shim doctor`'s report. `subject` names the identity/profile/rule the finding is about, when the section has more than one of those. */
interface DoctorFinding {
  readonly section: DoctorSection;
  readonly subject?: string;
  readonly severity: DoctorSeverity;
  readonly message: string;
}

/** The full result of `runDoctor`. `ok` is false iff any finding is a `fail` — a `warn` never fails the report on its own. */
export interface DoctorReport {
  readonly findings: readonly DoctorFinding[];
  readonly ok: boolean;
}

/** One identity's raw `identity.json`, unparsed — `runDoctor` does its own JSON.parse/schema validation so one malformed file never aborts the rest of the report. */
export interface DoctorIdentityInput {
  /** The name its `identity.json` gives it when that much of the file can be read, and otherwise its id (the record of such a file claims no name). */
  readonly name: string;
  /** Its storage id: the directory under the identities directory it is stored in. */
  readonly id: string;
  readonly path: string;
  readonly raw: string | undefined;
  /** Set when the file exists and cannot be read (a directory in its place, no permission): the read failure's code. `raw` is then undefined, and the file is reported as unreadable, never as missing. */
  readonly unreadable?: string;
  /** The identity's own farm root (`identitiesDir/<id>`): the account name the Keychain lookup uses. */
  readonly farmRoot: string;
  /** Whether the identity's `.credentials.json` exists, pre-resolved by the wiring layer since it is a file-existence check. */
  readonly credentialsFilePresent: boolean;
  /** The account metadata of the identity's stored login, pre-resolved by the wiring layer since it is a read of the identity's `.claude.json`. Undefined when the identity has no stored login or its metadata cannot be read. */
  readonly account: AccountMetadata | undefined;
}

/** One configuration profile's raw `<name>.json`, unparsed. */
export interface DoctorConfigProfileInput {
  readonly name: string;
  readonly path: string;
  readonly raw: string | undefined;
  /** Set when the file exists and cannot be read (a directory in its place, no permission): the read failure's code. `raw` is then undefined, and the file is reported as unreadable, never as missing. */
  readonly unreadable?: string;
}

/** One provider's raw `<name>.json`, unparsed. */
export interface DoctorProviderInput {
  readonly name: string;
  readonly path: string;
  readonly raw: string | undefined;
  /** Set when the file exists and cannot be read (a directory in its place, no permission): the read failure's code. `raw` is then undefined, and the file is reported as unreadable, never as missing. */
  readonly unreadable?: string;
}

/** A single optional top-level file `runDoctor` validates against a schema when present — absent is a legitimate, unconfigured state, not a failure. */
interface DoctorFileInput {
  readonly path: string;
  readonly raw: string | undefined;
  /** Set when the file exists and cannot be read (a directory in its place, no permission): the read failure's code. `raw` is then undefined, and the file is reported as unreadable, never as missing. */
  readonly unreadable?: string;
}

/** The outcome of resolving the real Claude Code binary, pre-resolved by the wiring layer since `discoverClaudeBinary` is not itself a parse-shaped pure operation and already has its own dedicated test coverage. */
type DoctorBinaryDiscovery =
  | { readonly ok: true; readonly binary: DiscoveredClaudeBinary }
  | { readonly ok: false; readonly message: string };

/**
 * Where a bare command name resolves for the two names this tool owns.
 *
 * `ownExecutablePath` is this process's own PATH-visible location (`realOwnExecutablePath()`); `agentShim` is `findPathShadow`'s verdict for a bare `agent-shim` against the directory that executable lives in. `claude` is only populated when a shim is actually enabled — without one, a `claude` on PATH is Claude Code's own binary, which is not a shadow of anything.
 */
interface DoctorPathResolution {
  readonly ownExecutablePath: string;
  readonly agentShim: PathShadowStatus;
  readonly claude?: PathShadowStatus;
}

/**
 * Collapses a `shadowed` verdict to `ok` when the PATH entry or its resolved dispatcher reaches the running executable. `findPathShadow` compares directories, so a symlink or dispatcher can otherwise appear to shadow itself.
 *
 * `realpath` resolves symlinks and returns its input when it cannot resolve the path. `resolveDispatcher` returns the executable selected by a known dispatcher, or undefined when it cannot establish one; an unresolved or different target leaves the shadow verdict in place.
 */
export function refinePathShadow(
  status: PathShadowStatus,
  ownExecutablePath: string,
  realpath: (target: string) => string,
  resolveDispatcher?: (target: string) => string | undefined,
): PathShadowStatus {
  if (status.status !== "shadowed") {
    return status;
  }
  const resolved = resolveDispatcher?.(status.by) ?? status.by;
  return realpath(resolved) === realpath(ownExecutablePath) ? { status: "ok" } : status;
}

/** Everything `runDoctor` needs, all of it already loaded/injected — nothing in `runDoctor` itself reads a file, shells out, or touches the farm. */
export interface RunDoctorParams {
  readonly env: Readonly<Record<string, string | undefined>>;
  /** The Claude Code versions installed here, oldest first. Omit to skip checking that a pinned version (`launch.claudeVersion`) is installed; with it, a profile, directory rule or global config pinning a version that is not installed is a warning. */
  readonly installedClaudeVersions?: readonly string[];
  /** Where cached credentials live. Omit to leave a credential cache's age out of the identity and provider findings; with it, a block that caches reports whether it holds an entry, how old it is and whether it has expired, never the token. */
  readonly credentialCache?: CredentialCacheEnv;
  /** The Sign in with ChatGPT file. Omit to leave it out of the findings; with it, a codex provider whose `codex.login` is `chatgpt-sign-in` warns when there is no usable sign-in to spend. */
  readonly chatgptSignIn?: { readonly path: string; readonly raw: string | undefined; readonly unreadable?: string };
  readonly identities: readonly DoctorIdentityInput[];
  /** The links in each identity's farm that lead nowhere (`danglingFarmLinks`). Omit to leave the farm-links section out; with it, each such link warns, naming the identity, the entry and what brings the farm up to date. */
  readonly farmLinks?: readonly DoctorFarmLinksInput[];
  /** Each identity's last recorded usage snapshot, by identity name. Omit to skip checking that pools and jobs read only windows their identities receive; an identity missing from it has no readable snapshot, so what it receives is unknown and nothing is reported for it. */
  readonly usageSnapshots?: Readonly<Record<string, UsageSnapshot>>;
  readonly configProfiles: readonly DoctorConfigProfileInput[];
  readonly providers: readonly DoctorProviderInput[];
  /** `provider-aliases.json`, the recorded former names of renamed providers: absent when no provider was ever renamed. Omit to leave them out of the findings. */
  readonly providerAliases?: DoctorFileInput;
  /** Probes the base URLs of every valid http provider, up to `MAX_CONCURRENT_PROBES` distinct targets together and any more in rounds of that many, one connection each, each bounded by its provider's connect timeout. Omit to leave reachability out of the findings; with it, a valid http provider whose base URL accepts no connection fails, naming the URL. */
  readonly probeBaseUrls?: BaseUrlBatchProbe;
  /** The providers whose last catalogue refresh, as the serving front door recorded it, failed on a redirect it does not follow, each with the reason it recorded. Omit to leave the finding out. */
  readonly catalogueRedirects?: ReadonlyMap<string, string>;
  /** The journals of identity renames that were left unfinished, and the files in their directory that are not journals. Omit to leave renames out of the findings. */
  readonly renameJournals?: RenameJournalListing;
  /** The entries of the identities directory that cannot be reached (a symlink the filesystem would not follow, or a directory nobody can enter), which are not counted as identities. Omit to leave them out of the findings. */
  readonly unreachableIdentities?: readonly UnreachableIdentityEntry[];
  /** Every identity's record as the resolver reads it (`all`, see `readIdentityRecords`), which a name two of them claim is found in, and those whose directory is missing, or present without `identity.json`, while a superseded farm a resync left holds their `identity.json` (`displaced`), which the next launch puts back, and the renames of the name alone left half done, each with the sentence that says what it rewrote and how it is finished (`unfinishedNameRenames`), and the files under `identity-name-renames/` holding a record that no rename filed there (`strayNameRenameFiles`, see `strayNameRenameRecordFiles`). Omit to leave them out of the findings. */
  readonly identityRecords?: { readonly all: readonly IdentityRecord[]; readonly displaced: readonly DisplacedIdentityRecord[]; readonly nameRenames?: readonly { readonly from: string; readonly description: string }[]; readonly strayNameRenameFiles?: readonly string[] };
  readonly directoryRules: DoctorFileInput;
  readonly globalConfig: DoctorFileInput;
  /** The parsed `models` block of the global config, when one is defined. Omit to skip the models checks. */
  readonly models?: ModelsConfig;
  /** Every target the defined providers offer as `<provider>/<model>` refs, for checking a `family:` member against the families they form. Omit to skip that check. */
  readonly modelTargets?: readonly string[];
  /** The route overrides file. Omit to skip the route override checks; a missing file is a pass (nothing is overridden). */
  readonly routeOverrides?: DoctorFileInput;
  /** The configuration's selector ports a target is checked with, for a session on a provider or none, as `route set` checks it. Omit to check by the defined names alone. */
  readonly routeOverrideTargetPorts?: (routeProvider: string | undefined) => SelectorPorts;
  readonly categoriesLocal: DoctorFileInput;
  readonly activeIdentity: DoctorFileInput;
  readonly binaryDiscovery: DoctorBinaryDiscovery;
  /** Whether `agent-shim shim enable` has been run, and whether its recorded target still exists on disk — pre-resolved by the wiring layer, since checking a file's existence is real I/O, not a parse-shaped pure operation. */
  readonly claudeShim: { readonly state: ClaudeShimState | undefined; readonly targetExists: boolean; /** Why the shim record cannot be used, when it exists and cannot be read or parsed. */ readonly problem?: string };
  /** Which executables a bare `agent-shim` (and, when the shim is enabled, a bare `claude`) would actually run — pre-resolved by the wiring layer, since scanning PATH is real I/O. */
  readonly pathResolution: DoctorPathResolution;
  /** The resolved state root (`paths.root`), whose directory name says whether this installation still lives under the former `.claude-use` name. */
  readonly rootPath: string;
  /** Runs `security find-generic-password` for the per-identity Keychain check. Omit to skip that check entirely (e.g. off macOS). */
  readonly run?: RunPort;
  /** `process.platform` in real use; the Keychain check only ever runs when this is `"darwin"`. */
  readonly platform: string;
  /** The headroom daemon's state.json plus a zombie-aware liveness predicate for the pids it names (a defunct daemon serves nothing but still answers signal 0). Omit the raw text when the daemon has never run; that is a pass, not a failure. */
  readonly headroom: {
    readonly state: DoctorFileInput;
    readonly isRunning: (pid: number) => boolean;
    /** How the running daemon's allowlist file and recorded hash compare with the allowlist computed now. Omit to skip the allowlist check; with it, a file lacking an upstream the computed allowlist holds, or a recorded hash that lags it, fails (requests to that upstream are refused and provider launches wait at their gate), and a file still listing an upstream nothing routes to warns. */
    readonly allowlist?: DoctorHeadroomAllowlist;
  };
  /** The front door's state.json and the supervisor processes alive for this user. Omit to skip the front-door checks (the platform cannot list processes); with it, more than one supervisor alive at once is a failure naming each superseded one. */
  readonly frontDoor?: {
    readonly state: DoctorFileInput;
    readonly supervisors: FrontDoorSupervisorListing;
    /** The launches registered with the front door whose launcher is still running, each naming the door it was sent to: what tells a superseded door still serving its launches from one serving nothing. */
    readonly liveSessions: readonly FrontDoorSessionSummary[];
    /** The supervisors that released their addresses and are finishing the connections they carried: running by design, not duplicates. Omit when the platform cannot say. */
    readonly draining?: readonly number[];
    /** What probing the serving door's listeners found: empty when no door serves or the platform cannot say. Omit to skip the listener checks. */
    readonly listeners?: readonly FrontDoorListenerReading[];
    /** What is known of the self-hosted Remote Control mint, when one is minted: whether it can be attributed to one identity, since one that cannot makes a door in that mode refuse every launch's calls. Omit when nothing is minted. */
    readonly rcSelfHostMint?: RcSelfHostMintFacts;
  };
}

/** Parses and validates one optional JSON file's raw text against `schema`, without ever throwing — a missing file, invalid JSON, and a schema violation are each reported as their own failure message rather than aborting the caller. */
function validateJson<T>(
  schema: Readonly<ConfigReader<T>>,
  input: DoctorFileInput,
): { readonly ok: true; readonly data: T; readonly warning?: string } | { readonly ok: false; readonly message: string } {
  if (input.unreadable !== undefined) {
    return { ok: false, message: unreadableMessage(input.path, input.unreadable) };
  }
  if (input.raw === undefined) {
    return { ok: false, message: `${input.path} is missing.` };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(input.raw);
  } catch {
    // The parser's message quotes the text either side of the failure, which may be a secret.
    return { ok: false, message: `${input.path} is not valid JSON.` };
  }
  const result = parseIgnoringUnrecognisedKeys(schema, parsed);
  if (!result.success) {
    return { ok: false, message: new ConfigValidationError(input.path, result.issues).message };
  }
  return { ok: true, data: result.data, ...(result.ignored.length === 0 ? {} : { warning: describeIgnoredKeys(input.path, result.ignored) }) };
}

/** Whether `raw` is the TCP-port era's state record (a `port` or `lastPort` key and no `socketPath`): content this release cannot parse but deliberately treats as claimable, so the doctor reports it as expected rather than malformed. */
function tcpPortEraRecord(raw: string): boolean {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return false;
  }
  const has = (key: string): boolean => typeof parsed === "object" && parsed !== null && key in parsed;
  return (has("port") || has("lastPort")) && !has("socketPath");
}

/**
 * Reports which `agent-shim` a bare command name actually runs, and — when a `claude` shim is enabled — the same for `claude`.
 *
 * A shadowed `agent-shim` is a `fail`, not a `warn`, because it invalidates the rest of the report rather than merely sitting alongside it: every other finding here describes the binary that produced them, which by definition is not the binary the user's own commands reach. It is also a silent failure in every other respect, since the shadowing install keeps working, just at whatever version it was frozen at. Confirmed in the wild: a hand-written wrapper script from an earlier install channel sat ahead of `~/.local/bin` on PATH and kept re-execing a month-old binary, so a naming rule that had since widened kept rejecting an `identity.json` a current agent-shim had written — with nothing anywhere reporting that the running binary was not the installed one.
 *
 * `not-on-path` is a `warn` rather than a `fail`: invoking this tool by an absolute path, or through `npx`, is a legitimate one-off, and nothing about it is inconsistent.
 */
function pushPathResolution(
  push: (section: DoctorSection, severity: DoctorSeverity, message: string, subject?: string) => void,
  resolution: DoctorPathResolution,
): void {
  const ownDir = path.dirname(resolution.ownExecutablePath);
  switch (resolution.agentShim.status) {
    case "ok":
      push("path-resolution", "pass", `\`agent-shim\` on PATH resolves to this running executable, ${resolution.ownExecutablePath}.`, "agent-shim");
      break;
    case "not-on-path":
      push(
        "path-resolution",
        "warn",
        `${ownDir} is not on PATH, so a bare \`agent-shim\` does not reach ${resolution.ownExecutablePath}. ` +
          "Add it to PATH, or keep invoking this executable by its full path.",
        "agent-shim",
      );
      break;
    case "shadowed":
      push(
        "path-resolution",
        "fail",
        `\`agent-shim\` on PATH resolves to ${resolution.agentShim.by}, not this running executable, ${resolution.ownExecutablePath}. ` +
          "Every command you type runs that one instead, at whatever version it happens to be — including the checks in this report, which describe this executable. " +
          `Remove ${resolution.agentShim.by}, repoint it at ${resolution.ownExecutablePath}, or put ${ownDir} ahead of it on PATH.`,
        "agent-shim",
      );
      break;
  }

  if (resolution.claude === undefined) {
    return;
  }
  switch (resolution.claude.status) {
    case "ok":
      push("path-resolution", "pass", "`claude` on PATH resolves to the enabled shim.", "claude");
      break;
    case "not-on-path":
      push("path-resolution", "warn", "The enabled `claude` shim's directory is not on PATH — add it, or use `agent-shim run` instead.", "claude");
      break;
    case "shadowed":
      push(
        "path-resolution",
        "warn",
        `\`claude\` on PATH resolves to ${resolution.claude.by}, not the enabled shim. ` +
          "Put the shim's directory ahead of it on PATH, or run `agent-shim shim disable` if you meant to launch that one directly.",
        "claude",
      );
      break;
  }
}

/**
 * What a credential block's cache holds, as a clause for a finding and whether it should fail the check: a block that does not cache, or a run with no cache port, adds nothing, and a store this platform cannot read fails because every launch using the credential would fail the same way.
 */
function cacheClause(cacheEnv: CredentialCacheEnv | undefined, owner: string, block: Credential): { readonly text: string; readonly unreadable: boolean } {
  if (cacheEnv === undefined || block.cache === undefined) {
    return { text: "", unreadable: false };
  }
  const state = describeCachedCredential({ port: cacheEnv.port, platform: cacheEnv.platform, owner, cache: block.cache, nowMs: cacheEnv.now() });
  return { text: `; ${formatCachedCredentialState(state)}`, unreadable: state.status === "unreadable" };
}

/** Why the Sign in with ChatGPT file cannot serve a request, or undefined when it can. */
function signInProblem(signIn: NonNullable<RunDoctorParams["chatgptSignIn"]>): string | undefined {
  if (signIn.unreadable !== undefined) {
    return unreadableMessage(signIn.path, signIn.unreadable);
  }
  if (signIn.raw === undefined) {
    return "nobody is signed in: run `agent-shim codex login`.";
  }
  try {
    const grant = parseSiwcFile(signIn.raw, signIn.path).grant;
    if (grant === undefined) {
      return "nobody is signed in: run `agent-shim codex login`.";
    }
    return grant.scopes.includes(SIWC_PLAN_SCOPE) ? undefined : "the login was not given permission to use your ChatGPT plan: run `agent-shim codex login` again and allow it.";
  } catch (error) {
    return error instanceof Error ? error.message : String(error);
  }
}

/** One provider file's definition, when it is valid JSON in the current format: what is probed, while `pushProvider` reports every way a file can fail to be one. */
function validProviderOf(entry: DoctorProviderInput): readonly { readonly name: string; readonly provider: Provider }[] {
  if (entry.raw === undefined) {
    return [];
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(entry.raw);
  } catch {
    return [];
  }
  const validated = parseIgnoringUnrecognisedKeys(ProviderSchema, parsed);
  return validated.success && legacyProviderConversion(parsed) === undefined ? [{ name: entry.name, provider: validated.data }] : [];
}

/**
 * Reports one provider file: an old-format file (before the credential block) fails with the old fields named and the whole file rewritten in the current format, since that is the one change converting it needs; any other invalid file fails with its validation errors; a valid one passes with its credential described by source kind and target.
 */
function pushProvider(push: (section: DoctorSection, severity: DoctorSeverity, message: string, subject?: string) => void, entry: DoctorProviderInput, cacheEnv: CredentialCacheEnv | undefined, signIn: RunDoctorParams["chatgptSignIn"], unreachable: string | undefined): void {
  if (entry.unreadable !== undefined) {
    push("provider", "fail", unreadableMessage(entry.path, entry.unreadable), entry.name);
    return;
  }
  if (entry.raw === undefined) {
    push("provider", "fail", `${entry.path} is missing.`, entry.name);
    return;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(entry.raw);
  } catch {
    push("provider", "fail", `${entry.path} is not valid JSON.`, entry.name);
    return;
  }
  const conversion = legacyProviderConversion(parsed);
  if (conversion !== undefined) {
    push("provider", "fail", new LegacyProviderFileError(entry.path, conversion).message, entry.name);
    return;
  }
  const validated = parseIgnoringUnrecognisedKeys(ProviderSchema, parsed);
  if (!validated.success) {
    push("provider", "fail", new ConfigValidationError(entry.path, validated.issues).message, entry.name);
    return;
  }
  if (validated.ignored.length > 0) {
    push("provider", "warn", describeIgnoredKeys(entry.path, validated.ignored), entry.name);
  }
  const router = isRouterProvider(validated.data);
  const noCache = { unreadable: false, text: "" };
  const cache = router ? noCache : cacheClause(cacheEnv, `provider ${entry.name}`, validated.data.credential);
  push("provider", cache.unreadable ? "fail" : "pass", router ? `${entry.name} is valid (${describeProviderEndpoint(validated.data)})` : `${entry.name} is valid (${describeProviderEndpoint(validated.data)}, credential ${describeCredential(validated.data.credential)})${cache.text}.`, entry.name);
  // A provider session keeps the OAuth launch's shape (its base URL stays Claude Code's own API), so Claude Code defers MCP tool loading and the tool_reference payloads ride the door to the provider untouched. Naming the env-block lever here keeps the default visible; whether to pull it stays the reader's call, because turning it off only helps when the upstream backend cannot understand tool_reference itself.
  if (!router && validated.data.env?.ENABLE_TOOL_SEARCH === undefined) {
    push("provider", "warn", `${entry.name} does not set ENABLE_TOOL_SEARCH: a session on this provider keeps Claude Code's own API as its base URL, so it defers MCP tool loading and sends tool_reference payloads the upstream backend must understand. Set ENABLE_TOOL_SEARCH=false in the provider's env block to load tools upfront instead, when the backend does not support them.`, entry.name);
  }
  if (unreachable !== undefined) {
    push("provider", "fail", unreachable, entry.name);
  }
  if (signIn !== undefined && isCodexProvider(validated.data) && validated.data.codex?.login === "chatgpt-sign-in") {
    const problem = signInProblem(signIn);
    if (problem !== undefined) {
      push("provider", "warn", `${entry.name} uses the Sign in with ChatGPT login, but ${problem}`, entry.name);
    }
  }
}

/**
 * Reports what an installation still takes from the former `claude-use` name, each as a `warn` naming its replacement: a `CLAUDE_USE_*` variable (the process environment has already had it aliased to `AGENT_SHIM_*` by the time this runs, so the legacy name is still present beside it), and a state root still living at `~/.claude-use`.
 *
 * The root is a note, not something to move: macOS Claude Code names each identity's Keychain login after a hash of its exact `CLAUDE_CONFIG_DIR`, so relocating `~/.claude-use/identities/<id>` would sign that identity out.
 */
function pushLegacyName(
  push: (section: DoctorSection, severity: DoctorSeverity, message: string, subject?: string) => void,
  params: Pick<RunDoctorParams, "env" | "rootPath">,
): void {
  const legacyVariables = Object.keys(params.env).filter((name) => name.startsWith(LEGACY_ENV_PREFIX) && ownEntry(params.env, name) !== undefined).sort();
  if (legacyVariables.length === 0 && path.basename(params.rootPath) !== LEGACY_HOME_DIRNAME) {
    push("legacy-name", "pass", "Nothing here still uses the former `claude-use` name.");
    return;
  }
  for (const name of legacyVariables) {
    push("legacy-name", "warn", `${name} is the former name of ${name.replace(LEGACY_ENV_PREFIX, ENV_PREFIX)}. Rename it; the old name still works but is only a fallback.`, name);
  }
  if (path.basename(params.rootPath) === LEGACY_HOME_DIRNAME) {
    push(
      "legacy-name",
      "warn",
      `The state root is the former ${params.rootPath}, used in place. Leave it where it is: macOS Claude Code keys each identity's Keychain login on its exact configuration directory path, so moving it signs every identity out.`,
    );
  }
}

/**
 * Audits the whole `~/.agent-shim` config graph for internal consistency: every identity, every configuration profile's own `extends` chain, every provider, `directory-rules.json`, `config.json`, `categories.local.json`, `active-identity`, plus real Claude Code binary discoverability and ambient-credential exposure.
 *
 * Deliberately identity/directory-agnostic, unlike `runCheck` — there is no single cascade to resolve `doctor` against, so it never touches settings-exposure (which only means anything relative to one resolved cascade).
 *
 * Every check aggregates rather than throws: a malformed file becomes one `fail` finding for that file, not an aborted report. This is the one place in the codebase that deliberately breaks the "throw a validation error and let it propagate" convention every other command relies on — `doctor`'s whole purpose is to survive a broken file and keep auditing everything else.
 */

/** Whether the identity stored under `lenderId` currently grants `borrowerId` the `server-tools` feature, read tolerantly from its raw file: a lender that cannot be parsed is reported by its own findings elsewhere, so this reads as "not covered" rather than throwing. */
function grantsCoverServerTools(identities: readonly DoctorIdentityInput[], lenderId: string, borrowerId: string): boolean {
  const lender = identities.find((entry) => entry.id === lenderId);
  let parsed: unknown;
  try {
    parsed = JSON.parse(lender?.raw ?? "");
  } catch {
    return false;
  }
  const grants = typeof parsed === "object" && parsed !== null && "grants" in parsed ? Reflect.get(parsed, "grants") : undefined;
  return Array.isArray(grants) && grants.some((grant) => isServerToolsGrantTo(grant, borrowerId));
}

/** Whether `grant` is a grant naming `borrowerId` and covering the `server-tools` feature, read tolerantly from unvalidated JSON. */
function isServerToolsGrantTo(grant: unknown, borrowerId: string): boolean {
  if (typeof grant !== "object" || grant === null || Reflect.get(grant, "to") !== borrowerId) {
    return false;
  }
  const features: unknown = Reflect.get(grant, "features");
  return Array.isArray(features) && features.includes("server-tools");
}

export function runDoctor(params: RunDoctorParams): DoctorReport {
  const findings: DoctorFinding[] = [];
  const push = (section: DoctorSection, severity: DoctorSeverity, message: string, subject?: string): void => {
    findings.push({ section, severity, message, ...(subject === undefined ? {} : { subject }) });
  };
  /** Validates a user-editable file, reporting any setting this version does not know as a warning: it is ignored, never fatal. */
  const validate = <T>(schema: Readonly<ConfigReader<T>>, input: DoctorFileInput, section: DoctorSection, subject?: string): ReturnType<typeof validateJson<T>> => {
    const validated = validateJson(schema, input);
    if (validated.ok && validated.warning !== undefined) {
      push(section, "warn", validated.warning, subject);
    }
    return validated;
  };

  /** Warns when `version` is a pin that is not installed: a launch that resolves to it fails rather than falling back, so the pin is worth fixing before it is hit. */
  const checkPin = (section: DoctorSection, subject: string | undefined, where: string, version: string | undefined): void => {
    const installed = params.installedClaudeVersions;
    if (version === undefined || installed === undefined || installed.includes(version)) {
      return;
    }
    push(section, "warn", `${where} pins Claude Code ${version}, which is not installed (installed: ${installed.length === 0 ? "none" : installed.join(", ")}); a launch that resolves to it fails.`, subject);
  };

  const ambient = ambientCredentialFinding(params.env);
  push("ambient-credential", ambient.severity, ambient.message);

  if (params.binaryDiscovery.ok) {
    const { binary } = params.binaryDiscovery;
    const versionNote = binary.version === undefined ? "" : `, version ${binary.version}`;
    push("binary-discovery", "pass", `Found ${binary.path} (${binary.source}${versionNote}).`);
    const gate = claudeCodeVersionGate(binary.version);
    if (gate.kind === "unverified-patch") {
      push("binary-discovery", "warn", `${gate.warning}.`);
    }
  } else {
    push("binary-discovery", "fail", params.binaryDiscovery.message);
  }

  if (params.claudeShim.problem !== undefined) {
    push("claude-shim", "fail", params.claudeShim.problem);
  } else if (params.claudeShim.state === undefined) {
    push("claude-shim", "pass", "No `claude` command shim enabled (the default). Run `agent-shim shim enable` to add one.");
  } else if (!params.claudeShim.targetExists) {
    push(
      "claude-shim",
      "warn",
      `claude-shim.json records a \`claude\` shim at ${params.claudeShim.state.targetPath}, but nothing is there. ` +
        "Run `agent-shim shim enable` again, or `agent-shim shim disable` to clear the stale record.",
    );
  } else {
    push(
      "claude-shim",
      "pass",
      `\`claude\` is enabled at ${params.claudeShim.state.targetPath} (${params.claudeShim.state.method}). ` +
        "If you've upgraded agent-shim since, re-run `agent-shim shim enable` to refresh it.",
    );
  }

  pushPathResolution(push, params.pathResolution);
  pushLegacyName(push, params);

  const profileSources = new Map<string, ProfileSource>();
  for (const entry of params.configProfiles) {
    if (!pushNameFinding(push, "config-profile", "configuration profile", entry)) {
      continue;
    }
    const validated = validate(ConfigProfileSchema, entry, "config-profile", entry.name);
    if (!validated.ok) {
      push("config-profile", "fail", validated.message, entry.name);
      continue;
    }
    profileSources.set(entry.name, { name: entry.name, profile: validated.data });
    checkPin("config-profile", entry.name, `Configuration profile "${entry.name}"`, validated.data.launch?.claudeVersion);
  }
  const loadProfile: ProfileLoader = (name) => profileSources.get(name);
  for (const name of profileSources.keys()) {
    const linearised = lineariseProfile(name, loadProfile);
    if (linearised.diagnostics.length === 0) {
      push("config-profile", "pass", `${name} is valid and its extends chain resolves cleanly.`, name);
    } else {
      for (const diagnostic of linearised.diagnostics) {
        push("config-profile", "fail", diagnostic.message, name);
      }
    }
  }
  const validProfileNames = new Set(profileSources.keys());
  // The recorded former names: none when no provider was ever renamed, and none, with the failure, for a file that cannot be used.
  const providerAliases = ((): ProviderAliases => {
    const input = params.providerAliases;
    if (input === undefined || (input.raw === undefined && input.unreadable === undefined)) {
      return {};
    }
    const validated = validate(readerOfZod(ProviderAliasesSchema), input, "provider");
    if (!validated.ok) {
      push("provider", "fail", validated.message);
      return {};
    }
    return validated.data;
  })();
  // A recorded former name still resolves to the provider it became, so an identity may name a provider by either.
  const validProviderNames = new Set([...params.providers.map((entry) => entry.name), ...Object.keys(providerAliases)]);

  // An id is an identity's when its directory has an `identity.json`, the test `identityIdExists` makes, so that the hint below says what the rename will do. A directory without one is not.
  const identityIds = new Set(params.identities.filter((entry) => !isAbsent(entry)).map((entry) => entry.id));
  for (const journal of params.renameJournals?.journals ?? []) {
    push("identity", "fail", `There is ${describeUnfinishedRename(journal, finishabilityOf(journal, (name) => identityIds.has(name)))}`, journal.from);
  }
  for (const finding of identityRecordFindings(params.identityRecords?.all ?? [], params.identityRecords?.displaced ?? [], params.identityRecords?.nameRenames ?? [], params.identityRecords?.strayNameRenameFiles ?? [])) {
    push("identity", finding.severity, finding.message, finding.subject);
  }
  for (const { name, code } of params.unreachableIdentities ?? []) {
    push("identity", "warn", `identities/${name} cannot be reached (${code}), so it is not counted as an identity. Repair the permissions of the directory or of what a symlink points through, or remove the entry.`, name);
  }
  for (const { file, detail } of params.renameJournals?.unreadable ?? []) {
    push("identity", "fail", `${file} is not a rename journal this agent-shim can read (${detail}), so no identity can be renamed until it is fixed or removed, and it may be the trace of a rename that was left unfinished.`, path.basename(file));
  }
  const validIdentityAgents = new Map<string, "claude" | "codex">();
  /** Identities that authenticate with their stored login and have account metadata for it, in the order the loop below meets them. */
  const signedInAccounts: { readonly name: string; readonly account: AccountMetadata }[] = [];
  for (const entry of params.identities) {
    const validated = validate(IdentitySchema, entry, "identity", entry.name);
    if (!validated.ok) {
      push("identity", "fail", validated.message, entry.name);
      continue;
    }
    validIdentityAgents.set(entry.name, validated.data.agent ?? "claude");
    const defaultProfile = validated.data.defaultConfigProfile;
    let consistent = true;
    if (defaultProfile !== undefined && !validProfileNames.has(defaultProfile)) {
      consistent = false;
      push(
        "identity",
        "fail",
        `Identity "${entry.name}" names configuration profile "${defaultProfile}" as its default, but no such profile exists.`,
        entry.name,
      );
    }
    const identityProvider = validated.data.provider;
    if (identityProvider !== undefined && !validProviderNames.has(identityProvider)) {
      consistent = false;
      push("identity", "fail", `Identity "${entry.name}" names provider "${identityProvider}" as its provider, but no such provider exists.`, entry.name);
    }
    if (!consistent) {
      continue;
    }
    if (validated.data.agent === "codex") {
      findings.push(...codexIdentityFindings(entry, validated.data));
      continue;
    }
    const credential = validated.data.credential;
    const cache = credential === undefined ? { text: "", unreadable: false } : cacheClause(params.credentialCache, identityCacheKey(entry.id), credential);
    const authenticatesWith =
      credential !== undefined ? `credential ${describeCredential(credential)}` : identityProvider !== undefined ? `the credential of provider "${identityProvider}"` : "its stored login";
    push(
      "identity",
      cache.unreadable ? "fail" : "pass",
      `${entry.name} is valid and authenticates with ${authenticatesWith}${cache.text}.`,
      entry.name,
    );
    // A grant names its borrower by id, and what is lent is the stored login whatever the identity's own launches authenticate with.
    const keychainItem = params.platform === "darwin" && params.run !== undefined ? keychainHasItem(params.run, entry.farmRoot) : undefined;
    for (const grant of validated.data.grants ?? []) {
      if (!identityIds.has(grant.to)) {
        push("identity", "warn", `${entry.name} lends its login to identity id "${grant.to}", which does not exist. Remove that entry from its identity.json.`, entry.name);
      }
      if (grantScopeProblem(grant) === "missing-scope") {
        const borrowerName = params.identities.find((candidate) => candidate.id === grant.to)?.name ?? grant.to;
        push("identity", "warn", `${entry.name} grants remote-control to "${borrowerName}" without naming the sessions it covers, so it covers none. Run \`agent-shim identity grant ${entry.name} --to ${borrowerName} --feature remote-control --session <id>\` (ids from \`agent-shim frontdoor rc list\`) or add \`--all-sessions\`.`, entry.name);
      }
      if (grantScopeProblem(grant) === "scope-without-feature") {
        push("identity", "warn", `${entry.name} names remote-control sessions for identity id "${grant.to}" without granting the remote-control feature, so they cover nothing. Remove \`sessions\` from that entry in its identity.json.`, entry.name);
      }
    }
    for (const [surface, lenderId] of Object.entries(validated.data.toolLogins ?? {})) {
      if (!identityIds.has(lenderId)) {
        push("identity", "warn", `${entry.name} serves "${surface}" from identity id "${lenderId}", which does not exist. Remove that entry from its identity.json.`, entry.name);
      } else if (!grantsCoverServerTools(params.identities, lenderId, entry.id)) {
        push("identity", "warn", `${entry.name} serves "${surface}" from identity id "${lenderId}", which does not currently grant it "server-tools". Grant it, or remove the tool login.`, entry.name);
      }
    }
    if (validated.data.grants !== undefined && keychainItem !== true && !entry.credentialsFilePresent) {
      push("sign-in", "warn", `${entry.name} lends its login but has none stored, so every borrowed request fails. Run \`agent-shim run @${entry.name}\` and sign in.`, entry.name);
    }
    // A `token` answer rests on the credential block or on the provider, never both being absent; anything else here is a stored login.
    const standing = credential !== undefined ? "uses a credential block" : identityProvider !== undefined ? `exists for provider "${identityProvider}"` : "is signed in";
    const signIn = decideSignIn({
      hasCredentialBlock: credential !== undefined,
      provider: identityProvider,
      keychainItem,
      credentialsFile: entry.credentialsFilePresent,
      platform: params.platform,
    });
    push(
      "sign-in",
      signIn.state === "signed-out" ? "warn" : "pass",
      signIn.state === "signed-out"
        ? `${entry.name} is signed out (${signIn.detail}). Run \`agent-shim run @${entry.name}\` and sign in.`
        : `${entry.name} ${standing} (${signIn.detail}).`,
      entry.name,
    );
    if (signIn.state === "signed-in" && entry.account !== undefined) {
      signedInAccounts.push({ name: entry.name, account: entry.account });
    }
  }
  // Identities holding one login share its quota window, so all but one are redundant. A different organisation or a different account is a different login (`loginKeyOf`).
  for (const group of groupSharedLogins(signedInAccounts, (entry) => loginKeyOf(entry.account))) {
    const names = group.map((entry) => entry.name);
    const holder = group
      .map((entry) => summariseIdentityAccount(entry.account))
      .map((summary) => (summary === undefined ? undefined : describeAccountHolder(summary)))
      .find((described) => described !== undefined);
    push(
      "sign-in",
      "warn",
      `Identities ${joinNames(names)} hold the same login${holder === undefined ? "" : ` (${holder})`}, so they share one quota window and all but one are redundant. Remove the redundant ones with \`agent-shim identity remove <name>\`.`,
    );
  }

  const validatedGlobalConfig = isAbsent(params.globalConfig) ? undefined : validateJson(GlobalConfigSchema, params.globalConfig);
  const pools = validatedGlobalConfig?.ok === true ? (validatedGlobalConfig.data.pools ?? {}) : {};
  const accountByIdentity = new Map(params.identities.flatMap((entry) => (validIdentityAgents.has(entry.name) && entry.account !== undefined ? [[entry.name, entry.account] as const] : [])));
  for (const [poolName, pool] of Object.entries(pools)) {
    const missing = pool.identities.filter((member) => poolNameOf(poolMemberIdentity(member)) === undefined && !validIdentityAgents.has(poolMemberIdentity(member)));
    const undefinedPools = pool.identities.flatMap((member) => {
      const nested = poolNameOf(poolMemberIdentity(member));
      return nested === undefined || Object.hasOwn(pools, nested) ? [] : [nested];
    });
    if (missing.length === 0 && undefinedPools.length === 0) {
      push("pool", "pass", `${poolName} is valid (${pool.identities.map(poolMemberIdentity).join(", ")}).`, poolName);
    } else {
      const problems = [
        ...missing.map((member) => `identity "${poolMemberIdentity(member)}", which does not exist`),
        ...undefinedPools.map((nested) => `pool "${nested}", which is not defined`),
      ];
      push("pool", "fail", `Pool "${poolName}" names ${problems.join(" and ")}.`, poolName);
    }
    // Members on one login draw on one quota window, so the pool ranks them as one candidate and never fails over between them.
    for (const shared of sharedLoginMembers(pool.identities.map(poolMemberIdentity), (identityName) => accountByIdentity.get(identityName))) {
      push("pool", "warn", describeSharedLoginMembers(poolName, shared), poolName);
    }
  }
  // A cycle can only appear by editing config.json by hand (add and set refuse one), and every pool on it is reported once.
  const reportedCycles = new Set<string>();
  for (const poolName of Object.keys(pools).sort()) {
    const chain = poolCycleOf(pools, poolName);
    if (chain === undefined) {
      continue;
    }
    const key = [...chain].slice(0, -1).sort().join(">");
    if (reportedCycles.has(key)) {
      continue;
    }
    reportedCycles.add(key);
    push("pool", "fail", `Pool cycle: ${chain.join(" -> ")}. A pool cannot nest itself, directly or through another pool.`, chain[0]);
  }
  // A window an identity does not receive answers nothing, so whatever reads it for that identity stays undecided or idle without failing.
  const { usageSnapshots } = params;
  if (usageSnapshots !== undefined) {
    const windowsOf = (identityName: string) => receivedWindows(ownEntry(usageSnapshots, identityName));
    for (const finding of poolWindowReadFindings(pools, windowsOf)) {
      push("pool", "warn", finding.message, finding.subject);
    }
    const jobs = validatedGlobalConfig?.ok === true ? (validatedGlobalConfig.data.jobs ?? {}) : {};
    for (const finding of jobWindowReadFindings(jobs, pools, windowsOf)) {
      push("global-config", "warn", finding.message, finding.subject);
    }
  }
  /** Whether what a rule or the active-identity file selects (an identity, or `pool:<name>`) exists. */
  const selectionExists = (selector: string): boolean => {
    const poolName = poolNameOf(selector);
    return poolName === undefined ? validIdentityAgents.has(selector) : Object.hasOwn(pools, poolName);
  };

  // Every http provider's base URL is probed in one batch before any finding is pushed, up to `MAX_CONCURRENT_PROBES` distinct targets at once, so their bounds run together within a round and add only across rounds.
  const unreachableLines = params.probeBaseUrls === undefined ? new Map<string, string>() : probeProviderReachabilities(params.providers.flatMap(validProviderOf), params.probeBaseUrls);
  for (const entry of params.providers) {
    if (!pushNameFinding(push, "provider", "provider", entry)) {
      continue;
    }
    pushProvider(push, entry, params.credentialCache, params.chatgptSignIn, unreachableLines.get(entry.name));
    const redirectReason = params.catalogueRedirects?.get(entry.name);
    if (redirectReason !== undefined) {
      pushCatalogueRedirectFinding(push, entry.name, redirectReason);
    }
  }
  const providerNames = new Set(params.providers.map((entry) => entry.name));
  for (const finding of aliasFindings(providerAliases, providerNames)) {
    push("provider", finding.level, finding.message, finding.alias);
  }

  pushKeychainFindings(push, params.platform, params.run, params.identities, validIdentityAgents);
  if (params.farmLinks !== undefined) {
    pushFarmLinkFindings(push, params.farmLinks, validIdentityAgents);
  }

  if (isAbsent(params.directoryRules)) {
    push("directory-rules", "pass", "No directory-rules.json configured.");
  } else {
    const validated = validate(DirectoryRulesSchema, params.directoryRules, "directory-rules");
    if (!validated.ok) {
      push("directory-rules", "fail", validated.message);
    } else {
      push("directory-rules", "pass", `${params.directoryRules.path} is valid.`);
      for (const rule of validated.data.rules) {
        const badRefs: string[] = [];
        if (rule.identity !== undefined && !selectionExists(rule.identity)) {
          badRefs.push(poolNameOf(rule.identity) === undefined ? `identity "${rule.identity}"` : `pool "${poolNameOf(rule.identity) ?? ""}"`);
        }
        if (rule.configProfile !== undefined && !validProfileNames.has(rule.configProfile)) {
          badRefs.push(`configuration profile "${rule.configProfile}"`);
        }
        checkPin("directory-rules", rule.path, `Rule for "${rule.path}"`, rule.launch?.claudeVersion);
        if (badRefs.length > 0) {
          push("directory-rules", "fail", `Rule for "${rule.path}" names ${badRefs.join(" and ")}, which do not exist.`, rule.path);
        } else {
          push("directory-rules", "pass", `Rule for "${rule.path}" is valid.`, rule.path);
        }
      }
    }
  }

  if (isAbsent(params.globalConfig)) {
    push("global-config", "pass", "No config.json configured.");
  } else {
    const validated = validate(GlobalConfigSchema, params.globalConfig, "global-config");
    if (!validated.ok) {
      push("global-config", "fail", validated.message);
    } else {
      const defaultProfile = validated.data.defaultConfigProfile;
      if (defaultProfile !== undefined && !validProfileNames.has(defaultProfile)) {
        push(
          "global-config",
          "fail",
          `config.json names configuration profile "${defaultProfile}" as its default, but no such profile exists.`,
        );
      } else {
        push("global-config", "pass", `${params.globalConfig.path} is valid.`);
        checkPin("global-config", undefined, "config.json", validated.data.launch?.claudeVersion);
      }
    }
  }

  {
    const models = params.models;
    if (models === undefined) {
      push("models", "pass", "No models block configured.");
    } else {
      for (const finding of modelsFindings({ models, providers: params.providers.map((entry) => entry.name), identities: params.identities.map((entry) => entry.name), ...(params.modelTargets === undefined ? {} : { targets: params.modelTargets }) })) {
        push("models", finding.severity, finding.message);
      }
      push("models", "pass", "The models block is consistent.");
    }
  }

  if (params.routeOverrides !== undefined) {
    for (const finding of routeOverrideDoctorFindings(params.routeOverrides.path, isAbsent(params.routeOverrides) ? undefined : validate(readerOfZod(RouteOverridesSchema), params.routeOverrides, "route-overrides"), { providers: params.providers.map((entry) => entry.name), identities: params.identities.map((entry) => entry.name), profiles: params.configProfiles.map((entry) => entry.name), pools: Object.keys(pools), models: params.models, targets: params.modelTargets ?? [] }, params.routeOverrideTargetPorts)) {
      push("route-overrides", finding.severity, finding.message);
    }
  }

  if (isAbsent(params.categoriesLocal)) {
    push("categories-local", "pass", "No categories.local.json configured.");
  } else {
    const validated = validate(CategoryClassificationOverlaySchema, params.categoriesLocal, "categories-local");
    push(
      "categories-local",
      validated.ok ? "pass" : "fail",
      validated.ok ? `${params.categoriesLocal.path} is valid.` : validated.message,
    );
  }

  if (params.headroom.state.unreadable !== undefined) {
    push("headroom", "fail", unreadableMessage(params.headroom.state.path, params.headroom.state.unreadable));
  } else if (params.headroom.state.raw === undefined) {
    push("headroom", "pass", "No headroom daemon has ever run; nothing to check.");
  } else if (tcpPortEraRecord(params.headroom.state.raw)) {
    // Claimable, not broken: the single-file design treats this content as absent and the next launch through headroom overwrites it, so it must not fail the audit on a machine that never launches with headroom on.
    push("headroom", "pass", `${params.headroom.state.path} holds a previous release's TCP-port state record; the next launch through headroom claims over it.`);
  } else {
    const validated = validateJson(readerOfZod(HeadroomStateSchema), params.headroom.state);
    if (!validated.ok) {
      push("headroom", "fail", validated.message);
    } else {
      const state = validated.data;
      const supervisorAlive = state.supervisorPid !== undefined && params.headroom.isRunning(state.supervisorPid);
      const headroomAlive = state.headroomPid !== undefined && params.headroom.isRunning(state.headroomPid);
      if (state.supervisorPid === undefined) {
        if (state.lastError === undefined) {
          push("headroom", "pass", "Headroom daemon is stopped (idle shutdown) with no recorded error.");
        } else {
          push("headroom", "warn", `Headroom supervisor is not running; last error: ${state.lastError}`);
        }
      } else if (!supervisorAlive) {
        push(
          "headroom",
          "warn",
          `Headroom state names supervisor pid ${String(state.supervisorPid)}, which is not running; the next launch through headroom will start a replacement.`,
        );
      } else if (state.headroomPid === undefined || state.socketPath === undefined) {
        push(
          "headroom",
          "warn",
          state.lastError === undefined
            ? "Headroom supervisor is running but the daemon has no healthy process; it should be restarting it."
            : `Headroom supervisor is running but the daemon is down; last error: ${state.lastError}`,
        );
      } else if (!headroomAlive) {
        push(
          "headroom",
          "warn",
          `Headroom state names daemon pid ${String(state.headroomPid)}, which is not running; its supervisor should be restarting it.`,
        );
      } else {
        push(
          "headroom",
          "pass",
          `Headroom daemon is up on unix socket ${state.socketPath} (supervisor ${String(state.supervisorPid)}, daemon ${String(state.headroomPid)}).`,
        );
      }
      const allowlist = params.headroom.allowlist;
      if (allowlist !== undefined) {
        pushRefusedAllowlistFile(push, allowlist);
      }
      if (allowlist !== undefined && headroomAlive && state.headroomPid !== undefined) {
        pushHeadroomAllowlist(push, allowlist, { headroomPid: state.headroomPid, liveSupervisorPid: supervisorAlive ? state.supervisorPid : undefined });
      }
      if (state.lastError !== undefined && supervisorAlive) {
        push("headroom", "warn", `Headroom recorded a previous error: ${state.lastError}`);
      }
      if (state.installedSource !== undefined && isMovingGitSource(state.installedSource)) {
        push(
          "headroom",
          "warn",
          `Headroom is installed from a git ref that can move (${state.installedSource}); pin headroom.source to a full commit SHA so a rebased or deleted branch cannot change or break the install.`,
        );
      }
    }
  }

  if (params.frontDoor !== undefined) {
    const validated = isAbsent(params.frontDoor.state) ? undefined : validateJson(readerOfZod(FrontDoorStateSchema), params.frontDoor.state);
    if (params.frontDoor.state.unreadable !== undefined) {
      push("frontdoor", "fail", unreadableMessage(params.frontDoor.state.path, params.frontDoor.state.unreadable));
    }
    pushFrontDoor(push, params.frontDoor.supervisors, validated?.ok === true ? validated.data.supervisorPid : undefined, params.frontDoor.liveSessions, params.frontDoor.draining ?? []);
    pushFrontDoorReadings(push, params.frontDoor);
  }

  if (params.activeIdentity.unreadable !== undefined) {
    push("active-identity", "fail", unreadableMessage(params.activeIdentity.path, params.activeIdentity.unreadable));
  } else if (params.activeIdentity.raw === undefined) {
    push("active-identity", "pass", "No active identity set.");
  } else {
    const trimmed = params.activeIdentity.raw.trim();
    if (trimmed === "") {
      push("active-identity", "warn", "active-identity is present but empty — treated the same as unset.");
    } else if (!selectionExists(trimmed)) {
      push("active-identity", "fail", `active-identity names "${trimmed}", which does not exist.`);
    } else {
      push("active-identity", "pass", `Active identity "${trimmed}" is valid.`);
    }
  }

  return { findings, ok: !findings.some((finding) => finding.severity === "fail") };
}

/** What `collectDoctorReport` needs from its caller. */
export interface CollectDoctorReportParams {
  readonly paths: LayoutPaths;
  readonly env: NodeJS.ProcessEnv;
}

/** Probes the listeners of the door the state file names, or reads nothing when no supervisor of it is alive. */
function servingDoorListeners(paths: LayoutPaths): readonly FrontDoorListenerReading[] {
  const state = readFrontDoorState(realFarmFs, paths.frontdoorStateFile) ?? {};
  const alive = state.supervisorPid !== undefined && realIsProcessRunning(state.supervisorPid);
  return readFrontDoorListeners(state, alive, realFrontDoorListenerProbes(paths));
}

/**
 * Audits the whole state root against this machine: the edge adapter that enumerates every identity, configuration profile and provider on disk, reads every top-level config file as raw text (never pre-parsing, so one malformed file cannot abort the report), discovers the real Claude Code binary and resolves where a bare command name runs from, and hands the facts to the pure `runDoctor`.
 */
export function collectDoctorReport(params: CollectDoctorReportParams): DoctorReport {
  const { paths } = params;
  const { names: identityNames, unreachable: unreachableIdentities } = listIdentityDirectories(paths);
  const records = identityRecords(paths);
  // A record whose entry holds no identity.json was read from a superseded farm (its directory missing, or swapped in before the file was carried over): it is reported as displaced, with what puts it back, rather than as a missing file; an entry that cannot be reached is reported as that instead.
  const displacedIdentities = records.filter((record) => !identityIdExists(paths, record.id) && !unreachableIdentities.some((entry) => entry.name === record.id));
  // An entry that is one directory with another (a symlink beside an identity's directory) holds an identity.json but has no record of its own: it is reported once, under the entry that holds it, as `identity list` lists it.
  const identities: DoctorIdentityInput[] = identityNames.filter((id) => (records.some((record) => record.id === id) || !fs.existsSync(path.join(paths.identitiesDir, id, "identity.json"))) && !displacedIdentities.some((record) => record.id === id)).map((id) => {
    const farmRoot = path.join(paths.identitiesDir, id);
    const identityPath = path.join(farmRoot, "identity.json");
    return { name: identityNameIn(records, id) ?? id, id, path: identityPath, ...readForDoctor(realFsPort, identityPath), farmRoot, credentialsFilePresent: fs.existsSync(credentialsFilePath(farmRoot)), account: readIdentityAccount(realFsPort, paths.identitiesDir, id)?.account };
  });

  // An unreadable snapshot leaves that identity's windows unknown, which the window checks report nothing for, rather than failing the audit. Snapshots are filed by id and looked up by the name the checks reason in.
  const usageSnapshots: Record<string, UsageSnapshot> = {};
  for (const { id, name } of identities) {
    try {
      const snapshot = readUsageSnapshot(realFsPort, paths.usageSnapshotsDir, id);
      if (snapshot !== undefined) {
        usageSnapshots[name] = snapshot;
      }
    } catch (error) {
      if (!(error instanceof UsageSnapshotError || isSystemReadError(error))) {
        throw error;
      }
    }
  }

  const profileNames = fs.existsSync(paths.configProfilesDir)
    ? fs
        .readdirSync(paths.configProfilesDir, { withFileTypes: true })
        .filter((entry) => entry.isFile() && entry.name.endsWith(".json"))
        .map((entry) => entry.name.slice(0, -".json".length))
        .sort()
    : [];
  const configProfiles: DoctorConfigProfileInput[] = profileNames.map((name) => {
    const profilePath = path.join(paths.configProfilesDir, `${name}.json`);
    return { name, path: profilePath, ...readForDoctor(realFsPort, profilePath) };
  });

  const providerNames = fs.existsSync(paths.providersDir)
    ? fs
        .readdirSync(paths.providersDir, { withFileTypes: true })
        .filter((entry) => entry.isFile() && entry.name.endsWith(".json"))
        .map((entry) => entry.name.slice(0, -".json".length))
        .sort()
    : [];
  const providers: DoctorProviderInput[] = providerNames.map((name) => {
    const providerPath = path.join(paths.providersDir, `${name}.json`);
    return { name, path: providerPath, ...readForDoctor(realFsPort, providerPath) };
  });

  const ownExecutablePath = realOwnExecutablePath();

  let binaryDiscovery: DoctorBinaryDiscovery;
  try {
    const binary = realResolveClaudeBinary(resolveOwnBinaryCheck(paths, realContentSourcePath()))();
    binaryDiscovery = { ok: true, binary };
  } catch (error) {
    binaryDiscovery = { ok: false, message: error instanceof Error ? error.message : String(error) };
  }

  // The shim record is read as every audited file is: one that cannot be read or does not parse is a finding in its section, never an abort.
  const shimRead = readForDoctor(realFsPort, paths.claudeShimFile);
  const shimValidated = shimRead.raw === undefined ? undefined : validateJson(readerOfZod(ClaudeShimStateSchema), { path: paths.claudeShimFile, raw: shimRead.raw });
  const shimState = shimValidated?.ok === true ? shimValidated.data : undefined;
  const shimProblem = shimRead.unreadable !== undefined ? unreadableMessage(paths.claudeShimFile, shimRead.unreadable) : shimValidated?.ok === false ? shimValidated.message : undefined;

  const pathDirs = (params.env.PATH ?? "").split(path.delimiter).filter((dir) => dir !== "");
  const claudeShimShadow =
    shimState === undefined
      ? undefined
      : refinePathShadow(
          findPathShadow({
            pathDirs,
            targetDir: path.dirname(shimState.targetPath),
            targetFilename: path.basename(shimState.targetPath),
            findExecutableInDir,
          }),
          shimState.targetPath,
          realpathOrSelf,
          (target) => resolveMiseDispatcher(target, pathDirs, params.env, shimState.targetPath),
        );

  // Process listing needs a POSIX uid; where there is none the front-door check is skipped rather than guessed.
  const uid = process.getuid?.();
  const allowlistRead = readForDoctor(realFarmFs, paths.headroomAllowlistFile);
  const allowlistContent = allowlistRead.raw;
  const allowlistInputs = currentHeadroomAllowlistInputs(realFarmFs, paths, realFrontDoorLiveness);
  const servingHeadroom = resolveServingHeadroomState(realFarmFs, { stateFile: paths.headroomStateFile, legacyStateFile: paths.headroomLegacyStateFile }, realIsProcessRunning);
  const servingState = servingHeadroom?.state;
  const servingDaemon = servingState?.headroomPid !== undefined && servingState.socketPath !== undefined && realIsProcessRunning(servingState.headroomPid) ? { pid: servingState.headroomPid, socketPath: servingState.socketPath } : undefined;
  const servingEarlierRelease = servingDaemon === undefined ? undefined : earlierReleaseDaemon(realFarmFs, paths, { commandLine: realProcessCommandLine(servingDaemon.pid), socketPath: servingDaemon.socketPath, recordedHash: servingState?.allowlistHash });

  const report = runDoctor({
    env: params.env,
    credentialCache: realCredentialCacheEnv(paths),
    chatgptSignIn: { path: paths.chatgptSignInFile, ...readForDoctor(realFsPort, paths.chatgptSignInFile) },
    installedClaudeVersions: realInstalledClaudeVersions(),
    identities,
    farmLinks: identities.map(({ name, id, farmRoot }) => ({ name, id, dangling: danglingFarmLinks(realFarmFs, farmRoot) })),
    usageSnapshots,
    configProfiles,
    providers,
    providerAliases: { path: paths.providerAliasesFile, ...readForDoctor(realFsPort, paths.providerAliasesFile) },
    probeBaseUrls: realBaseUrlBatchProbe,
    catalogueRedirects: providersWithRedirectedCatalogue(realFarmFs, paths, new Map(providers.map((entry) => [entry.name, currentCatalogueSettings(paths, entry.name)] as const))),
    renameJournals: listRenameJournals(realFarmFs, paths.identityRenamesDir),
    unreachableIdentities,
    identityRecords: { all: records, displaced: displacedIdentities.map((record) => ({ ...record, directoryPresent: fs.existsSync(path.join(paths.identitiesDir, record.id)) })), nameRenames: unfinishedNameRenames(paths).map((record) => ({ from: record.from, description: describeInterruptedNameRename(paths, record) })), strayNameRenameFiles: strayNameRenameRecordFiles(paths) },
    directoryRules: { path: paths.directoryRulesFile, ...readForDoctor(realFsPort, paths.directoryRulesFile) },
    globalConfig: { path: paths.globalConfigFile, ...readForDoctor(realFsPort, paths.globalConfigFile) },
    models: readableOr(() => readGlobalConfig(paths)?.models, undefined),
    modelTargets: targetRefs(paths),
    routeOverrides: { path: paths.routeOverridesFile, ...readForDoctor(realFsPort, paths.routeOverridesFile) },
    routeOverrideTargetPorts: (routeProvider) => routeTargetPorts(paths, routeProvider),
    categoriesLocal: { path: paths.categoriesLocalFile, ...readForDoctor(realFsPort, paths.categoriesLocalFile) },
    activeIdentity: { path: paths.activeIdentityFile, ...readForDoctor(realFsPort, paths.activeIdentityFile) },
    binaryDiscovery,
    claudeShim: { state: shimState, targetExists: shimState !== undefined && fs.existsSync(shimState.targetPath), ...(shimProblem === undefined ? {} : { problem: shimProblem }) },
    rootPath: paths.root,
    pathResolution: {
      ownExecutablePath,
      agentShim: refinePathShadow(
        findPathShadow({
          pathDirs,
          targetDir: path.dirname(ownExecutablePath),
          targetFilename: commandFilename(ownExecutablePath, "agent-shim"),
          findExecutableInDir,
        }),
        ownExecutablePath,
        realpathOrSelf,
        (target) => resolveMiseDispatcher(target, pathDirs, params.env, ownExecutablePath),
      ),
      ...(claudeShimShadow === undefined ? {} : { claude: claudeShimShadow }),
    },
    run: realRunPort,
    platform: process.platform,
    headroom: {
      // Read-only resolution like `headroom status`: the doctor reports whichever record a launch would join, migrating nothing.
      state: (() => {
        const resolved = resolveServingHeadroomState(realFarmFs, { stateFile: paths.headroomStateFile, legacyStateFile: paths.headroomLegacyStateFile }, realIsProcessRunning);
        const statePath = resolved?.path ?? paths.headroomStateFile;
        return { path: statePath, ...readForDoctor(realFarmFs, statePath) };
      })(),
      isRunning: realIsProcessRunning,
      allowlist: {
        drift: diagnoseAllowlistDrift({
          allowlist: allowlistInputs.frontDoorOrigins,
          fileContent: allowlistContent,
          recordedHash: servingHeadroom?.state.allowlistHash,
          earlierRelease: servingEarlierRelease,
        }),
        file: paths.headroomAllowlistFile,
        undeterminedFrontDoors: undeterminedFrontDoors(allowlistInputs),
        // An earlier release's daemon reads no allowlist file, so there is nothing to check while one serves.
        // A file that cannot be read is one headroom cannot read either, which no supervisor tick repairs.
        fileProblem: allowlistRead.unreadable !== undefined ? { message: `it cannot be read (${allowlistRead.unreadable})`, repairable: false } : servingEarlierRelease === undefined ? reportableAllowlistFileProblem(paths.headroomAllowlistFile, realHeadroomSocketTrust, servingHeadroom?.state.allowlistHash !== undefined) : undefined,
        logPath: paths.headroomLogPath,
      },
    },
    ...(uid === undefined
      ? {}
      : { frontDoor: { state: { path: paths.frontdoorStateFile, ...readForDoctor(realFsPort, paths.frontdoorStateFile) }, supervisors: listFrontDoorSupervisors(realRunPort, uid), liveSessions: listFrontDoorSessions(realFarmFs, paths.frontdoorSessionsDir).filter((session) => realIsProcessRunning(session.pid)), draining: listDrainingFrontDoors(realFarmFs, paths.frontdoorDrainingDir, realIsProcessRunning), listeners: servingDoorListeners(paths), ...rcSelfHostMintFacts(realFarmFs, paths.identitiesDir, paths.frontdoorDir) } }),
  });
  return report;
}
