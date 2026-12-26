import { randomUUID } from "node:crypto";
import os from "node:os";
import { parseCatalogueBinding, savedCatalogueFingerprint } from "./codex/catalogueCredential";
import { isDeepStrictEqual } from "node:util";
import path from "node:path";

import packageJson from "../package.json";
import { parseEnvBool } from "./cli/envBool";
import type { LayoutPaths } from "./paths";
import { parseLauncherArgv, type ParsedLauncherArgv } from "./launcher/argv";
import { buildCliOverride, type CliOverride } from "./launcher/cliOverride";
import { IdentityGoneError, recoverFarmWarning, resyncFarm } from "./launcher/farm";
import { registerLaunch } from "./launcher/launchRecords";
import { acquireIdentityNamesLock, realIdentityNamesLockPorts, type IdentityNamesLockPorts } from "./identityNamesLock";
import { evaluateAmbientCredentialGuard } from "./launcher/guard";
import { IDENTITY_FILE } from "./identityRecords";
import { missingIdentityRemedy } from "./identityNameRenameRecord";
import { decideConfigProfile, decideIdentity, loadIdentity, resolveIdentityId, type ConfigProfileDecisionSource, type IdentityDecision, type IdentityDecisionSource } from "./launcher/identity";
import { buildArgv, buildEnv, buildFlagArgs, resolveLaunchFlags, sessionNameFromArgs, type ResolvedLaunchFlags, type ResolvedProvider } from "./launcher/flags";
import { splitExtraFlags } from "./launcher/extraFlags";
import { hasSettingsArgument, mergeSettings, withLauncherSettings, withSupervision, type SupervisedLaunch } from "./launcher/claudeSession";
import { isClaudeSubcommand } from "./launcher/claudeSubcommand";
import { diagnosticLines, printDiagnosticLines, reportDiagnostics, type DiagnosticLine } from "./launcher/diagnostics";
import { exitAfterUnwinding } from "./launcher/refusal";
import { holdBeforeLaunch, LAUNCH_CANCELLED_EXIT, type HoldOutcome, type HoldPort } from "./launcher/hold";
import type { Candidate } from "./usage/pick";
import { decisionRows, farmRow, noteRow, pinnedVersionRow, routingRows, type BillingFacts, type LastRanAs } from "./launcher/launchReport";
import { modelPickerSettingsFromRows, routedModelRows } from "./launcher/modelPicker";
import { readFrontDoorCodexRecord, readFrontDoorState } from "./frontdoor/state";
import { catalogueMatchesSettings, parseCatalogueCache, parseCatalogueSettings, type CatalogueModel } from "./providerCatalogue";
import { StoredCatalogue, TolerantReader, skipUnreadableCatalogue } from "./storedCatalogue";
import { listProviderNames, loadProvider } from "./providersStore";
import { type CategoryClassification, type CategoryClassificationOverlay, GlobalConfigSchema, type IdentityCredential as Credential, type Launch as LaunchFlags, type ModelsConfig, type Pool, type Provider } from "../wasm/schemas.js";
import { memberProviderResolver } from "./launcher/memberProvider";
import { resolvePoolLaunch } from "./launcher/pool";
import { resumedContextTokens } from "./usage/resumeContext";
import { IdentityLockBusyError } from "./launcher/lock";
import type { FarmFs, FsPort, FrontDoorPort, HeadroomPort, HeadroomUp, LogPort, ProcPort, ReportRow, SpawnPort } from "./launcher/ports";
import { childExitCode } from "./launcher/spawn";
import { stageControlPluginFor, type StagedLaunchControl } from "./supervise/launchControl";
import { resolveProvider, resolveRoutedProviderCredentials, selectProvider, type SelectedProvider } from "./providersStore";
import { loadConfigFile } from "./config/load";
import { flattenLayers } from "./resolve/flatten";
import { assembleCascade } from "./resolve/walk";
import { CREDENTIAL_TARGET_VARS, type UpdateMode, isHttpProvider, isRouterProvider } from "./config/schema";
import { startProviderReachability, type StartBaseUrlProbe, type StartedProviderReachability } from "./providerReachability";
import { CREDENTIAL_UNAVAILABLE_EXIT, credentialVariables, describeSource, identityCacheKey, resolveCredential, summariseCredential, type CredentialPort, type CredentialSummary, type ResolvedCredential } from "./credential";
import type { CascadeInput } from "./resolve/walk";
import { ANTHROPIC_PROVIDER } from "./usage/middleware";
import { AccountMetadataError, readAccountMetadata } from "./usage/account";
import { quotaWarnings } from "./usage/preflight";
import { readUsageSnapshot, UsageSnapshotError } from "./usage/read";
import type { AccountMetadata, UsageSnapshot } from "./usage/schema";
import type { ClaudeBinaryResolver } from "./versionDiscovery";
import { resolveClaudeVersion, type PinnedClaudeVersion } from "./launcher/claudeVersion";
import { runLaunchUpdateCheck, type UpdateLaunchPort } from "./update/launchHook";
import { targetRefs } from "./models/targets";
import { profileFilePath } from "./config/names";
import { INJECTED_ENV, launchEnvironment } from "./launcher/injected";
import { ownEntry } from "./ownEntry";

/**
 * Everything the farm resync needs that the launcher itself has no way to produce: a real filesystem, a real clock, the working directory, and a way to load the cascade for it.
 *
 * Supplied by `src/cli.ts` in normal operation. A caller that omits it launches with no farm at all, which is the right behaviour in exactly the cases where there is no agent-shim-managed farm to resync — and is what the launcher's own pre-farm tests exercise.
 */
export interface FarmRuntime {
  readonly fs: FarmFs;
  /** The canonical `~/.claude` every farm symlink points back into. */
  readonly claudeHome: string;
  readonly home: string;
  readonly cwd: string;
  /** The git branch at `cwd`, for `when: { branch }` conditions. Undefined when `cwd` is not in a repository. */
  readonly branch?: string;
  readonly branchDetached?: boolean;
  readonly classification: { readonly defaults: CategoryClassification; readonly overlay?: CategoryClassificationOverlay };
  /** Loads and assembles the cascade for `cwd` under the given configuration profile and one-off command-line/environment overrides. Injected so the launcher never reads a config file itself. */
  readonly loadCascade: (baseConfigProfile: string | undefined, cliOverride: CliOverride | undefined) => CascadeInput;
  readonly now: () => number;
  /** Distinguishes this process's scratch and superseded farm directories from any other's. */
  readonly uniqueSuffix: string;
  readonly lock: {
    readonly pid: number;
    readonly isRunning: (pid: number) => boolean;
    readonly sleep: (ms: number) => void;
    readonly staleAfterMs?: number;
    readonly retryDelayMs?: number;
    readonly maxAttempts?: number;
  };
}

/** Inputs to `prepareLaunch`: everything a launch needs except the means of spawning the child. */
export interface PrepareLaunchParams {
  readonly paths: LayoutPaths;
  readonly namesLock?: IdentityNamesLockPorts;
  readonly fs: FsPort;
  readonly proc: ProcPort;
  readonly log: LogPort;
  /** Discovers the real `claude` binary to spawn. Injected so `runLauncher` never depends on `src/versionDiscovery.ts`'s own filesystem/PATH inputs directly — the caller (`src/cli.ts`) wires the real discovery, tests wire a fake that returns a fixed path. */
  readonly resolveClaudeBinary: ClaudeBinaryResolver;
  /** The identity (or `pool:<name>`) the person chose at the identity picker, which takes the place of whatever the arguments named: the question was asked because that choice was not settled. */
  readonly pickedIdentity?: string;
  /** An identity pinned to `$PWD` by a directory rule. Accepted as an already-resolved value — the rules-loading code that produces it lands in Phase 4/5. */
  readonly directoryPinnedIdentity?: string;
  /** A directory rule's `configProfile` selection for `$PWD`. Accepted as an already-resolved value for the same reason. */
  readonly directoryRuleConfigProfile?: string;
  /** An explicit `--config-profile` value, when the caller wants to force one regardless of argv — normal operation instead relies on `parseLauncherArgv` finding `--config-profile` in `proc.argv` itself, so this is only needed to override that. */
  readonly cliFlagConfigProfile?: string;
  /** The user-global `~/.agent-shim/config.json` default configuration profile, when one is configured. */
  readonly globalDefaultConfigProfile?: string;
  /** The user-global `pools`, which a `pool:<name>` selector picks a member of. */
  readonly pools?: Readonly<Record<string, Pool>>;
  /** Wires the farm resync. Omitted only by a caller that has no farm to manage. */
  readonly farm?: FarmRuntime;
  /** Wires headroom routing. Omitted by a caller that cannot route through the daemon; a launch that resolves `headroom` on with no port wired is refused loudly rather than silently bypassing it. */
  readonly headroom?: HeadroomPort;
  /** Wires the front-door daemon. Omitted by a caller that cannot run it; a launch that routes anything (a provider, or headroom) with no port wired is refused rather than started against an address nothing serves. */
  readonly frontdoor?: FrontDoorPort;
  /** Resolves credential blocks (a provider's, or the launching identity's own). Omitted by a caller that cannot read secret files or run commands; a launch that needs a credential is then refused rather than started without it. */
  readonly credentials?: CredentialPort;
  /** Starts one connection to an http provider's base URL, bounded by the provider's connect timeout, and returns before it is answered. With it, a launch on an http provider whose base URL accepts no connection carries a warning naming the URL after its report, and goes ahead; a caller that cannot open connections omits it and reports nothing. */
  readonly startBaseUrlProbe?: StartBaseUrlProbe;
  /** True when the user was asked on a terminal whether to create the selected configuration profile and chose to launch without it. Without that explicit choice, a selected profile with no file is refused rather than silently skipped. */
  readonly allowMissingConfigProfile?: boolean;
  /** The user-global `update.mode`, resolved from the same global config the launcher already loads. Absent means `off`, and `off` runs no launch-time update check at all. */
  readonly updateMode?: UpdateMode;
  /** Set by a supervising launcher (see `src/supervise/supervise.ts`): the session id this launch carries, how claude is told it, and, for a relaunch, the pool member to run as. Absent for an ordinary launch, which draws a fresh session id and leaves claude's arguments as the person typed them. */
  readonly supervised?: SupervisedLaunch;
  /** Wires the launch-time update check behind `update.mode`. Omitted by a caller that cannot resolve releases, re-invoke this binary, or write to the terminal; a mode of `notify` or `auto` with no port wired simply checks nothing. */
  readonly update?: UpdateLaunchPort;
  /** Waits for the person where the launch's `delay` and `pause` settings ask. Omitted by a caller that has no terminal to wait on, and then the launch is never held. */
  readonly hold?: HoldPort;
  /** Whether an identity has a stored login Claude Code can use (a Keychain item or a credentials file). Absent when the caller cannot ask, in which case a launch assumes it does. */
  readonly hasStoredLogin?: (identity: string) => boolean;
  /** Whether Claude Code can authenticate with the login an identity has stored, asked only for an identity that has one (`claudeBin` is the binary the launch would run). Undefined when it cannot be determined, and then the stored login is assumed good. Absent when the caller cannot ask. */
  readonly hasUsableLogin?: (identity: string, claudeBin: string) => boolean | undefined;
  /** Stages the in-process control plugin for an unsupervised launch that loads one (`launchControlPluginGate`) and records where it listens for the front door (`supervise/launchControl.ts`). Absent when the caller cannot stage it, and then no launch loads it. */
  readonly stageControlPlugin?: () => StagedLaunchControl;
}

/** Inputs to `runLauncher`: a launch's inputs plus the port that spawns the child. */
export interface RunLauncherParams extends PrepareLaunchParams {
  readonly spawn: SpawnPort;
}

/** The pick a pool made for a launch: the pool, why the ranking chose the member it did, and, for a resumed conversation, the member it left. */
export interface LaunchPoolDecision {
  /** The pool the launch selected with `pool:<name>`. */
  readonly name: string;
  /** Every reason the ranking gave for the chosen member, in the ranking's order. */
  readonly reasons: readonly string[];
  /** The provider the ranking read for the chosen member, when the launch spends one in place of the member's Claude account: the member's quota was judged on that provider's slice of its usage, not on the Claude account's. Absent when the pick was ranked on the Claude account. */
  readonly provider?: string;
  /** The member a resumed conversation left, and why the ranking could not keep it. */
  readonly movedOff?: { readonly identity: string; readonly reason: string };
}

/**
 * What a launch resolved to, and where each decision came from. Everything here is a name or a path, never a credential.
 */
export interface LaunchDecision {
  /** The identity the launch runs as. Absent when the escape hatch applied or nothing resolved one. */
  readonly identity?: string;
  /** The id `identity` is stored under: the directory under the identities directory, which a rename keeps. Absent exactly when `identity` is. */
  readonly identityId?: string;
  /** Which precedence rule selected the identity (or the pool the identity was picked from). */
  readonly identitySource: IdentityDecisionSource;
  /** The pool pick behind `identity`, when the launch selected a pool. */
  readonly pool?: LaunchPoolDecision;
  /** True when `CLAUDE_CONFIG_DIR` was already set and nothing on the command line named an identity, so no identity was resolved and no farm was managed. An identity named on the command line outranks the variable and leaves this false. */
  readonly configDirEscapeHatch: boolean;
  /** The configuration directory the child runs with: the identity's own, or the one the caller named. Absent when none is set. */
  readonly configDir?: string;
  /** The configuration profile that applied, when one did. */
  readonly configProfile?: string;
  /** Which precedence rule selected the configuration profile. */
  readonly configProfileSource: ConfigProfileDecisionSource;
  /** The provider the launch routes through, when it selected one. */
  readonly provider?: string;
}

/**
 * What one launch resolved to, once every effect its child depends on is in place (the identity's farm resynced, the front door and headroom up and this launch registered with them): the real binary, its arguments and its environment.
 */
export interface LaunchPlan {
  readonly bin: string;
  readonly args: readonly string[];
  readonly env: Readonly<Record<string, string | undefined>>;
  /** The id this launch's session carries: the front door's session header, and, for a supervised launch, claude's own conversation id. */
  readonly sessionId: string;
  /** Releases the daemon session registrations this launch holds. Call it when the child has exited; it is safe to call more than once. */
  readonly release: () => void;
  /** What the launch resolved to, as data: the facts the launcher's report states. */
  readonly decision: LaunchDecision;
  /** Marks the moment this plan's child is spawned: the launch-time update check suppresses its notify line from then on, since a line printed after the child took over the terminal would land mid-session. Call it immediately before spawning; it is safe to call more than once. */
  readonly markChildStarted: () => void;
  /** Holds the launch as its `delay` and `pause` settings say, once the launcher has printed everything it will: call it just before spawning the child. `cancelled` means the person pressed Ctrl-C at the pause, and the child must not start. A launch with no hold port, or nobody watching, goes at once. */
  readonly hold: () => HoldOutcome;
}

/** The outcome of resolving the launching identity's own credential block: the credential, or a refusal with its exit status. */
type IdentityCredentialResolution =
  | { readonly ok: true; readonly credential: ResolvedCredential }
  | { readonly ok: false; readonly status: number; readonly message: string };

/** Resolves an identity's credential block, refusing with exit 1 when no credential port is wired and with `CREDENTIAL_UNAVAILABLE_EXIT` when no source yields a token. The identity is named by `identity.name` in messages, and its cached credential is filed under its id. */
function resolveIdentityCredential(
  identity: { readonly name: string; readonly id: string },
  credential: Credential,
  env: Readonly<Record<string, string | undefined>>,
  port: CredentialPort | undefined,
): IdentityCredentialResolution {
  if (port === undefined) {
    return { ok: false, status: 1, message: `agent-shim: identity ${identity.name} needs its credential resolved, but this launcher has no credential port wired` };
  }
  const resolution = resolveCredential({ credential, env, port, subject: `identity ${identity.name}`, cacheKey: identityCacheKey(identity.id) });
  return resolution.ok ? resolution : { ok: false, status: CREDENTIAL_UNAVAILABLE_EXIT, message: `agent-shim: ${resolution.message}` };
}

/** The identity decision after any pool selector has been resolved to one of the pool's members, and the pick's explanation for the decision log line. Exits the launch when no member can be picked. */
function pickFromPool(
  decided: IdentityDecision,
  params: PrepareLaunchParams,
  parsedArgv: ParsedLauncherArgv,
  readOnly: boolean,
  providerSelections: { readonly env: Readonly<Record<string, string | undefined>>; readonly cliOverride: CliOverride | undefined },
): { readonly identityDecision: IdentityDecision; readonly poolPick?: LaunchPoolDecision; readonly poolRanking?: readonly Candidate[]; readonly lastRanAs?: LastRanAs } {
  const { paths, fs, proc, log } = params;
  if (decided.pool === undefined) {
    return { identityDecision: decided };
  }
  // A supervising launcher has already chosen the member this relaunch runs as, under its own lock and with the other moving sessions counted, so no pick is made here.
  if (params.supervised?.member !== undefined) {
    const reasons = ["resumed here by the supervising launcher after the previous member ran out of quota"];
    return { identityDecision: { ...decided, name: params.supervised.member }, poolPick: { name: decided.pool, reasons } };
  }
  const farmRuntime = params.farm;
  if (farmRuntime === undefined) {
    log.error(`agent-shim: pool "${decided.pool}" was selected, but this launcher has no farm wired to read usage and pick a member with.`);
    return proc.exit(1);
  }
  const resumeContextTokens = resumedContextTokens(farmRuntime.fs, { claudeHome: farmRuntime.claudeHome, cwd: farmRuntime.cwd, passthrough: parsedArgv.rest });
  // The provider is decided before the member is picked, since it decides whose quota the ranking reads. It is resolved for each member the way the launch will resolve it for the one it runs as, from the same flag, cascade and profile precedence, and reads no credential.
  const cliFlagConfigProfile = params.cliFlagConfigProfile ?? parsedArgv.configProfile;
  const providerOf = memberProviderResolver({
    paths,
    fs,
    env: providerSelections.env,
    cliProvider: parsedArgv.provider,
    ...(cliFlagConfigProfile === undefined ? {} : { cliFlagConfigProfile }),
    ...(params.directoryRuleConfigProfile === undefined ? {} : { directoryRuleConfigProfile: params.directoryRuleConfigProfile }),
    ...(params.globalDefaultConfigProfile === undefined ? {} : { globalDefaultConfigProfile: params.globalDefaultConfigProfile }),
    loadCascade: (baseConfigProfile) => farmRuntime.loadCascade(baseConfigProfile, providerSelections.cliOverride),
  });
  const resolution = resolvePoolLaunch({
    poolName: decided.pool,
    selectedVia: decided.source,
    pools: params.pools,
    paths,
    fs,
    usageFs: farmRuntime.fs,
    cwd: farmRuntime.cwd,
    now: farmRuntime.now,
    sleep: farmRuntime.lock.sleep,
    passthrough: parsedArgv.rest,
    providerOf,
    ...(resumeContextTokens === undefined ? {} : { resumeContextTokens }),
    // A read-only decision never sleeps for a refused pool and never records its pick, so asking what a launch would pick leaves the next real launch's keep-warm preference as it was.
    wait: !readOnly && parsedArgv.wait === true,
    recordPick: !readOnly,
    log,
  });
  if (!resolution.ok) {
    log.error(resolution.message);
    return proc.exit(1);
  }
  return {
    identityDecision: { ...decided, name: resolution.identity },
    poolPick: { name: decided.pool, reasons: resolution.reasons, ...(resolution.provider === undefined ? {} : { provider: resolution.provider }), ...(resolution.movedOff === undefined ? {} : { movedOff: resolution.movedOff }) },
    poolRanking: resolution.candidates,
    ...(resolution.lastRanAs === undefined ? {} : { lastRanAs: { identity: resolution.lastRanAs.identity, agoMs: farmRuntime.now() - Date.parse(resolution.lastRanAs.at) } }),
  };
}

/**
 * Everything a launch decides before any daemon is started or registered and before the farm is written: the identity (and the pool pick behind it), the configuration profile, the provider, the identity's own credential, the resolved launch flags, the pinned Claude Code version, the real binary and the argument list.
 */
interface DecidedLaunch {
  readonly parsedArgv: ParsedLauncherArgv;
  readonly identityDecision: IdentityDecision;
  /** The resolved identity's display label, when it has one. */
  readonly identityLabel: string | undefined;
  readonly poolPick: LaunchPoolDecision | undefined;
  /** Every member the pool pick ranked, best first. Absent when the launch picked no member itself (no pool, or a supervisor already chose the member). */
  readonly poolRanking: readonly Candidate[] | undefined;
  /** The identity this directory's pool pick last ran as, read before this launch's pick replaced the record. */
  readonly lastRanAs: LastRanAs | undefined;
  /** What the launch report's account and quota rows read; absent when the launch has no identity farm to read them for. */
  readonly billing: BillingFacts | undefined;
  readonly configDirEscapeHatch: boolean;
  /** The environment the launch inherits once what its parent launcher injected is dropped (`withoutInjected`), unless the escape hatch applied and it is the caller's as it stands. Everything below that reads the inherited environment reads this. */
  readonly env: Readonly<Record<string, string | undefined>>;
  /** The identity whose farm this launch manages: absent when the caller named a configuration directory or no identity resolved. */
  readonly farmIdentity: string | undefined;
  readonly farmContext: { readonly farm: FarmRuntime; readonly identity: string; readonly cascade: CascadeInput } | undefined;
  readonly configProfileDecision: ReturnType<typeof decideConfigProfile>;
  /** The provider the launch routes through, by name and definition. */
  readonly provider: SelectedProvider | undefined;
  /** The same provider with its credential resolved; absent from a read-only decision, which resolves none. */
  readonly resolvedProvider: ResolvedProvider | undefined;
  /** The identity's credential block when it applies to this launch (no provider selected, and the identity owns the configuration directory). */
  readonly identityCredentialBlock: Credential | undefined;
  /** That block resolved to a token; absent from a read-only decision, which resolves none. */
  readonly identityCredential: ResolvedCredential | undefined;
  readonly pinnedVersion: PinnedClaudeVersion | undefined;
  /** What a person should know about this launch that is not one of its decisions: a setting that did not apply, and why. */
  readonly notes: readonly string[];
  readonly flags: ResolvedLaunchFlags;
  /** The models block this launch resolves: the global block with every deeper layer (profile, directory rule, committed file) applied, which is what the picker rows, the credential check and the door's resolution for this session are taken from. */
  readonly models: ModelsConfig | undefined;
  /** The global models block alone, which a session that adds no definitions of its own leaves the door to follow live. */
  readonly globalModels: ModelsConfig | undefined;
  readonly bin: string;
  /** The version of `bin`, when discovery found it in the versions directory; a binary found on PATH has none. */
  readonly binVersion: string | undefined;
  /** Whether the arguments start a session, rather than a claude subcommand. */
  readonly startsSession: boolean;
  readonly args: readonly string[];
  readonly argsForSupervisor: (supervisorPid?: number) => { readonly args: readonly string[]; readonly pickerSuppressed: boolean };
  readonly decision: LaunchDecision;
}

/**
 * Says, on the launch's warning stream, that an identity named on the command line outranked the `CLAUDE_CONFIG_DIR` the launch inherited, so the child runs in the identity's directory and not the one a parent session exported. Silent when nothing was set aside, and when the inherited directory already is the identity's own, since nothing then differs from what the caller asked for.
 */
function warnOfSupersededConfigDir(warn: (message: string) => void, fs: Pick<FsPort, "sameDirectory">, superseded: string | undefined, identity: string, identityDir: string): void {
  // `sameDirectory` already reads an unreachable path as a different directory; any other filesystem error propagates, since a filesystem failing that way fails the launch's next read of the identity's directory anyway and hiding it here would only move the report.
  if (superseded === undefined || superseded === identityDir || fs.sameDirectory(superseded, identityDir)) {
    return;
  }
  warn(`agent-shim: the identity named on the command line outranks the inherited CLAUDE_CONFIG_DIR ${superseded}; running as ${identity} in ${identityDir}`);
}

/**
 * Decides one launch, in order: the identity decision (with the `CLAUDE_CONFIG_DIR` escape hatch it applies when no identity is named on the command line) and the configuration-profile decision, the provider decision, the identity's own credential, the ambient-credential guard, the resolved launch flags, the pinned Claude Code version, binary discovery and the argument list.
 *
 * With `readOnly` false this is the launch's own first half: a crashed farm swap is recovered before the identity is read, a pool pick is recorded and may wait for a refused pool, and the provider's and the identity's credentials are resolved, which may run a credential command or ask a keychain. With `readOnly` true nothing is written, started or resolved: the farm is left as it is, the pick is not recorded and never waits, and credentials are reported by their block only, so a caller asking what a launch would do changes nothing on the machine.
 *
 * A refusal is logged through `params.log` and ends in `params.proc.exit`, exactly as a launch is refused.
 */
function decideLaunch(params: PrepareLaunchParams, readOnly: boolean, onRecorded?: (remove: () => void) => void): DecidedLaunch {
  const { paths, fs, proc, log } = params;
  const { argv } = proc;

  const parsedArgv = parseLauncherArgv(argv);

  const decidedIdentity = decideIdentity({
    env: proc.env,
    argv0Identity: params.pickedIdentity ?? parsedArgv.identity,
    directoryPinnedIdentity: params.directoryPinnedIdentity,
    readActiveIdentityFile: () => {
      const raw = fs.readFileUtf8(paths.activeIdentityFile);
      if (raw === undefined) {
        return undefined;
      }
      const trimmed = raw.trim();
      return trimmed === "" ? undefined : trimmed;
    },
  });

  // The hatch applies only when the decision says so: an identity named on the command line outranks an inherited `CLAUDE_CONFIG_DIR`, so the variable alone does not make it apply.
  const configDirEscapeHatchApplies = decidedIdentity.configDirEscapeHatch;

  // A launch that resolves its own identity does not inherit what its parent launcher injected into the environment (the parent's credential, routing headers, provider variables): they describe the parent's session, not this one. Under the escape hatch the child is the parent's session, so its environment stays as it is.
  const env = launchEnvironment(proc.env, configDirEscapeHatchApplies);
  const cliOverride = buildCliOverride({
    env,
    categoryFlags: parsedArgv.categoryFlags,
    shareFlags: parsedArgv.shareFlags,
    hideFlags: parsedArgv.hideFlags,
  });

  // A pool selector is resolved to one member here, ahead of everything that reads the identity: farm recovery, loading, the credential and the resync all work on the chosen name exactly as if it had been typed.
  const { identityDecision, poolPick, poolRanking, lastRanAs } = pickFromPool(decidedIdentity, params, parsedArgv, readOnly, { env, cliOverride });

  const lockFarm = !readOnly && !configDirEscapeHatchApplies && identityDecision.name !== undefined ? params.farm : undefined;
  const lockPorts = params.namesLock ?? (lockFarm === undefined ? realIdentityNamesLockPorts : { fs: lockFarm.fs, nowMs: lockFarm.now, ...lockFarm.lock });
  const namesLock = readOnly || configDirEscapeHatchApplies || identityDecision.name === undefined ? undefined : acquireIdentityNamesLock(paths, lockPorts);
  try {
    // The identity is reached on disk through its id, the directory it was created under, which a rename leaves alone: the farm, its lock and launch record, the usage snapshot, the login and the session's `CLAUDE_CONFIG_DIR` are all filed under it. There is a farm to manage only when an identity resolved and the caller did not name a configuration directory itself.
    const farmIdentity = configDirEscapeHatchApplies || identityDecision.name === undefined ? undefined : resolveIdentityId(paths.identitiesDir, identityDecision.name, fs);
    const farm = farmIdentity === undefined ? undefined : params.farm;
    // A pool relaunch under a supervisor prepares the launch again, with its member named: the first launch has already said it.
    if (!readOnly && params.supervised?.member === undefined && farmIdentity !== undefined && identityDecision.name !== undefined) {
      warnOfSupersededConfigDir(log.warn, fs, identityDecision.supersededConfigDir, identityDecision.name, path.join(paths.identitiesDir, farmIdentity));
    }

    // Recovery runs before the identity is loaded, not merely before the farm is rebuilt: `identity.json` lives inside the farm root, so a crash between the swap's two renames leaves it in a superseded directory. Reading it first would launch with the identity's own configuration profile silently unset.
    if (!readOnly && farm !== undefined && farmIdentity !== undefined) {
      try {
        recoverFarmWarning(
          { fs: farm.fs, identitiesDir: paths.identitiesDir, identity: farmIdentity, now: farm.now, lock: farm.lock, classification: farm.classification },
          log.warn,
        );
      } catch (error) {
        if (error instanceof IdentityLockBusyError) {
          log.error(error.message);
          proc.exit(1);
        }
        throw error;
      }
    }

    let loadedIdentity: ReturnType<typeof loadIdentity>;
    if (identityDecision.name !== undefined) {
      loadedIdentity = loadIdentity(paths.identitiesDir, identityDecision.name, fs);
      if (loadedIdentity === undefined) {
        log.error(
          `agent-shim: no identity named "${identityDecision.name}" (selected via ${identityDecision.source}). ${missingIdentityRemedy(paths, identityDecision.name)}`,
        );
        proc.exit(1);
      }
    }

    if (loadedIdentity?.config.agent === "codex") {
      log.error(`Identity "${identityDecision.name ?? ""}" belongs to Codex. Use agent-shim run --agent codex @${identityDecision.name ?? ""}.`);
      proc.exit(1);
    }

    const configProfileDecision = decideConfigProfile({
      env,
      cliFlagConfigProfile: params.cliFlagConfigProfile ?? parsedArgv.configProfile,
      directoryRuleConfigProfile: params.directoryRuleConfigProfile,
      identityDefaultConfigProfile: loadedIdentity?.config.defaultConfigProfile,
      globalDefaultConfigProfile: params.globalDefaultConfigProfile,
    });
    if (
      configProfileDecision.name !== undefined &&
      params.allowMissingConfigProfile !== true &&
      fs.readConfigFile(profileFilePath(paths.configProfilesDir, configProfileDecision.name, `the configuration profile selected via ${configProfileDecision.source}`)) === undefined
    ) {
      log.error(
        `agent-shim: no configuration profile named "${configProfileDecision.name}" (selected via ${configProfileDecision.source}). ` +
          `Run \`agent-shim profile add ${configProfileDecision.name}\` first.`,
      );
      proc.exit(1);
    }

    // The cascade is loaded once here, ahead of both the provider decision below and the farm resync further down. A provider name can be pinned by any cascade layer exactly like a launch flag, so it has to be knowable before the ambient-credential guard runs: a provider launch injects its own credential into the child after the guard, which is exactly what the guard would otherwise refuse over. Loading once and passing the same value into the resync also avoids reading the config files twice.
    const farmContext =
      farm !== undefined && farmIdentity !== undefined
        ? { farm, identity: farmIdentity, cascade: farm.loadCascade(configProfileDecision.name, cliOverride) }
        : undefined;

    // `--no-provider` opts this one launch out of whatever provider the cascade or the identity would otherwise select, so selection is skipped outright rather than asked to ignore its own cascade input. A read-only decision names the provider from its definition alone and resolves no credential.
    const providerParams = {
      paths,
      port: fs,
      ...(parsedArgv.provider === undefined || parsedArgv.provider === false ? {} : { cliProvider: parsedArgv.provider }),
      ...(farmContext === undefined ? {} : { cascade: farmContext.cascade }),
      ...(loadedIdentity?.config.provider === undefined ? {} : { identityProvider: loadedIdentity.config.provider }),
    };
    let selectedProvider: SelectedProvider | undefined;
    let resolvedProvider: ResolvedProvider | undefined;
    if (parsedArgv.provider !== false && readOnly) {
      const selection = selectProvider(providerParams);
      if (selection !== undefined && !selection.ok) {
        log.error(selection.message);
        proc.exit(selection.status);
      }
      selectedProvider = selection?.ok === true ? selection.provider : undefined;
    } else if (parsedArgv.provider !== false) {
      const provider = resolveProvider({ ...providerParams, env, ...(params.credentials === undefined ? {} : { credentials: params.credentials }) });
      if (provider !== undefined && !provider.ok) {
        log.error(provider.message);
        proc.exit(provider.status);
      }
      resolvedProvider = provider?.ok === true ? provider.provider : undefined;
      selectedProvider = resolvedProvider;
      for (const warning of provider?.ok === true ? provider.warnings : []) {
        log.warn(warning);
      }
    }

    // A launch is never blocked by quota: the warning only says what the front door last saw for the provider this launch will use.
    let billing: BillingFacts | undefined;
    if (farm !== undefined && farmIdentity !== undefined) {
      let snapshot: UsageSnapshot | undefined;
      try {
        snapshot = readUsageSnapshot(farm.fs, paths.usageSnapshotsDir, farmIdentity);
        // The snapshot is filed by id; the warning names the identity by the name it was launched as.
        const named = snapshot === undefined || identityDecision.name === undefined ? snapshot : { ...snapshot, identity: identityDecision.name };
        for (const warning of quotaWarnings(named, selectedProvider?.name ?? ANTHROPIC_PROVIDER, farm.now())) {
          log.warn(warning);
        }
      } catch (error) {
        if (!(error instanceof UsageSnapshotError)) {
          throw error;
        }
        log.warn(`agent-shim: ${error.message}`);
      }
      // The report's account row reads the stored login, as the pool pick does; a login file that cannot be read is said so and leaves the row to the snapshot's copy.
      let login: AccountMetadata | undefined;
      try {
        login = readAccountMetadata(farm.fs, paths.identitiesDir, farmIdentity);
      } catch (error) {
        if (!(error instanceof AccountMetadataError)) {
          throw error;
        }
        log.warn(`agent-shim: ${error.message}`);
      }
      billing = { login, snapshot, provider: selectedProvider?.name, nowMs: farm.now() };
    }

    // The identity's own credential applies only when no provider was selected (the provider's credential authenticates against its endpoint instead) and the identity owns this launch's configuration directory (under the CLAUDE_CONFIG_DIR escape hatch, the directory and whatever login it holds are the caller's). A read-only decision reports the block and resolves nothing.
    const identityCredentialBlock = selectedProvider === undefined && farmIdentity !== undefined ? loadedIdentity?.config.credential : undefined;
    const identityResolution =
      !readOnly && identityCredentialBlock !== undefined && farmIdentity !== undefined && identityDecision.name !== undefined
        ? resolveIdentityCredential({ name: identityDecision.name, id: farmIdentity }, identityCredentialBlock, env, params.credentials)
        : undefined;
    if (identityResolution !== undefined && !identityResolution.ok) {
      log.error(identityResolution.message);
      proc.exit(identityResolution.status);
    }
    const identityCredential = identityResolution?.ok === true ? identityResolution.credential : undefined;
    for (const warning of identityCredential?.warnings ?? []) {
      log.warn(warning);
    }

    const guardResult = evaluateAmbientCredentialGuard({
      env,
      allowAmbientCredential: loadedIdentity?.config.allowAmbientCredential ?? false,
      allowAmbientCredentialOverride: parseEnvBool("AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL", env.AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL) === true,
      identityName: identityDecision.name,
      providerSelected: selectedProvider !== undefined,
      ...(identityCredential === undefined
        ? {}
        : { injectedCredential: { variable: CREDENTIAL_TARGET_VARS[identityCredential.target], token: identityCredential.token } }),
    });
    if (!guardResult.ok) {
      // A read-only decision resolves no credential, so it cannot tell an ambient variable that merely equals the identity's own injected token (a nested launch inheriting its parent's environment, which the real launch exempts) from a foreign one. With a credential block that could be the case, the outcome is indeterminate and is reported as a warning instead of a refusal.
      if (readOnly && identityCredentialBlock !== undefined) {
        log.warn(`${guardResult.message} (not resolved here: the launch proceeds only if that value is the identity's own injected credential)`);
      } else {
        log.error(guardResult.message);
        proc.exit(1);
      }
    }

    // Launch flags come from the cascade's `launch` block: the same flattening of the same assembled cascade the farm resync computes, so a decision made before the resync reports what the resync will carry. Escape-hatch and bare launches have no farm to resync, but launch flags are agent-shim's own behaviour, not the farm's: a global `launch.headroom` (or any other launch setting) must still apply when CLAUDE_CONFIG_DIR was already set or no identity resolved. This reads and flattens the cascade and writes nothing.
    const launchCascade = farmContext?.cascade ?? (params.farm === undefined ? undefined : params.farm.loadCascade(configProfileDecision.name, cliOverride));
    let cascadeLaunch: LaunchFlags | undefined;
    let cascadeModels: ModelsConfig | undefined;
    if (launchCascade !== undefined && params.farm !== undefined) {
      const assembled = assembleCascade(launchCascade);
      const flattened = flattenLayers(assembled.layers, { home: params.farm.home });
      cascadeLaunch = flattened.launch;
      cascadeModels = flattened.models;
      // A launch that resyncs a farm reports these through the resync. One with no farm (the escape hatch, or no identity resolved) and a read-only decision resync nothing, so they are reported here rather than leaving a layer partly ignored without a word. A read-only decision has no way to refuse, so it reports an error as a warning.
      if (readOnly || farmContext === undefined) {
        reportDiagnostics(log, [...assembled.diagnostics, ...flattened.diagnostics], { errorsAsWarnings: readOnly });
      }
    }

    // A pinned Claude Code version comes from the same three forms as every launch setting, and is resolved before discovery because discovery has to run that exact version or fail.
    const pinnedVersion = resolveClaudeVersion({ env, ...(parsedArgv.claudeVersion === undefined ? {} : { flag: parsedArgv.claudeVersion }), ...(cascadeLaunch?.claudeVersion === undefined ? {} : { cascade: cascadeLaunch.claudeVersion }) });
    const discovered = params.resolveClaudeBinary(pinnedVersion === undefined ? undefined : { version: pinnedVersion.version });

    const requestedFlags = resolveLaunchFlags({
      env,
      ...(cascadeLaunch === undefined ? {} : { cascade: cascadeLaunch }),
      flags: {
        ...(parsedArgv.skipPermissions === undefined ? {} : { skipPermissions: parsedArgv.skipPermissions }),
        ...(parsedArgv.remoteControl === undefined ? {} : { remoteControl: parsedArgv.remoteControl }),
        ...(parsedArgv.headroom === undefined ? {} : { headroom: parsedArgv.headroom }),
        ...(parsedArgv.trackUsage === undefined ? {} : { trackUsage: parsedArgv.trackUsage }),
        ...(parsedArgv.pause === undefined ? {} : { pause: parsedArgv.pause }),
        ...(parsedArgv.explain === undefined ? {} : { explain: parsedArgv.explain }),
        ...(parsedArgv.delay === undefined ? {} : { delay: parsedArgv.delay }),
      },
    });
    // Remote Control is a claude.ai feature and needs the identity's own login. A provider session does not: the door attaches the provider's credential. So a provider launch on an identity whose login is missing, or stored but no longer usable (expired and not refreshable), runs without Remote Control instead of failing at its first turn with "Not logged in" or an expired-login error.
    const loginlessProvider = (() => {
      if (!requestedFlags.remoteControl || selectedProvider === undefined || farmIdentity === undefined || identityDecision.name === undefined) {
        return undefined;
      }
      const stored = params.hasStoredLogin?.(farmIdentity);
      if (stored === false) {
        return { identity: identityDecision.name, provider: selectedProvider.name, why: "has no stored login" };
      }
      if (stored === true && params.hasUsableLogin?.(farmIdentity, discovered.path) === false) {
        return { identity: identityDecision.name, provider: selectedProvider.name, why: "has a stored login that is no longer usable" };
      }
      return undefined;
    })();
    const notes: string[] = [];
    if (loginlessProvider !== undefined) {
      notes.push(`${loginlessProvider.identity} ${loginlessProvider.why}, so Remote Control is off; provider ${loginlessProvider.provider} runs without it`);
    }
    const flags = loginlessProvider === undefined ? requestedFlags : { ...requestedFlags, remoteControl: false };

    // `/model` lists every provider's models qualified, which needs claude's `--settings`; a launch that passes its own keeps claude's names, since claude takes one value and a second replaces the first.
    // A session that routes by model name (the flag, or a router provider) lists the whole catalogue: its virtual models first, then every provider's models qualified. Every other session lists the same qualified rows without the virtual and family ones (a bare name it has not opted in to route by name cannot serve), so a session can always select another provider's model by its qualified name, which the door resolves whatever the session launched on. A provider session's rows replace the built-in Claude names; a provider-less (OAuth) session keeps them and appends.

    // The cascade's block when a cascade was read (a launch with a farm), else the global block alone; read through the launcher's own config port so a test sees its own filesystem.
    const globalModels = loadConfigFile(paths.globalConfigFile, GlobalConfigSchema, params.fs.readConfigFile)?.config.models;
    const models = launchCascade !== undefined && params.farm !== undefined ? cascadeModels : globalModels;
    const extraFlags = splitExtraFlags(env.CLAUDE_EXTRA_FLAGS);
    const callerSettings = hasSettingsArgument([...extraFlags, ...parsedArgv.rest]);
    const startsSession = !isClaudeSubcommand(parsedArgv.rest);
    const argsForSupervisor = (supervisorPid?: number): { readonly args: readonly string[]; readonly pickerSuppressed: boolean } => {
    const door = readFrontDoorState(params.fs, paths.frontdoorStateFile);
    const recordedPid = door?.port === undefined ? undefined : door.supervisorPid;
    const doorPid = supervisorPid ?? (recordedPid !== undefined && proc.isProcessAlive(recordedPid) ? recordedPid : undefined);
    const doorRecord = doorPid === undefined ? undefined : readFrontDoorCodexRecord(params.fs, paths.frontdoorDir, doorPid);
    const doorHome = doorRecord?.codexHome;
    const catalogueEnv = doorHome === undefined ? env : { ...env, CODEX_HOME: doorHome };
    // The provider list is read through the launch's own filesystem port (a broken file lists no rows rather than failing the launch; `doctor` is where a broken file is reported), never the process's real one, so a test's fake filesystem is what decides.
    // A stored catalogue file or login the launch cannot read leaves that one provider with its own rows and none from a catalogue: the launch goes on.
    const reader = new TolerantReader((file) => params.fs.readFileUtf8(file), skipUnreadableCatalogue);
    const stored = new StoredCatalogue(paths, reader);
    const listedProviders = listProviderNames(fs.readdir, paths.providersDir).flatMap((name): readonly [string, Provider, readonly CatalogueModel[]][] => {
      try {
        const definition = loadProvider(paths.providersDir, name, fs);
        if (definition === undefined) return [];
        const owner = definition.kind === "codex" && doorPid !== undefined && doorRecord !== undefined ? { pid: doorPid, generation: doorRecord.generation } : undefined;
        const cache = parseCatalogueCache(stored.cacheText(name, owner));
        if (definition.kind === "codex" && cache !== undefined && cache.supervisorPid !== doorPid) return [];
        if (definition.kind === "codex" && doorPid !== undefined && doorRecord === undefined) return [];
        if (definition.kind === "codex" && readOnly && cache !== undefined) {
          const binding = parseCatalogueBinding(stored.bindingText(name, owner));
          const configuredHome = catalogueEnv.CODEX_HOME;
          const home = configuredHome === undefined || configuredHome === "" ? path.join(os.homedir(), ".codex") : configuredHome;
          const source = definition.codex?.login === "chatgpt-sign-in" ? paths.chatgptSignInFile : path.resolve(home, "auth.json");
          const revision = params.fs.fileRevision?.(source);
          if (binding === undefined || binding.fingerprint !== cache.credentialFingerprint || binding.source !== source || revision === undefined || revision !== binding.revision) return [];
        }
        const fingerprint = definition.kind === "codex" && !readOnly ? savedCatalogueFingerprint(definition, paths, catalogueEnv, os.homedir(), reader) : undefined;
        if (definition.kind === "codex" && !readOnly && cache !== undefined && (fingerprint === undefined || cache.credentialFingerprint !== fingerprint)) return [];
        if (isHttpProvider(definition) && cache !== undefined && !catalogueMatchesSettings(parseCatalogueSettings(stored.digestText(name)), cache, definition)) return [[name, definition, []]];
        return [[name, definition, cache?.models ?? []]];
      } catch {
        return [];
      }
    });
    const pickerSettings = modelPickerSettingsFromRows(routedModelRows(models ?? {}, listedProviders), selectedProvider !== undefined);
    const launcherSettings = params.supervised?.settingsFile ?? mergeSettings([params.supervised?.settings, callerSettings ? undefined : pickerSettings]);

    // A claude subcommand (`plugin install`, `auth status`) starts no session and rejects the options a session takes, so it receives the caller's arguments as typed.
    const args = startsSession
      ? buildArgv({
          toolFlags: buildFlagArgs(flags, sessionNameFromArgs(parsedArgv.rest)),
          extraFlags,
          passthrough: withLauncherSettings(params.supervised === undefined ? parsedArgv.rest : withSupervision(parsedArgv.rest, params.supervised), launcherSettings),
        })
      : [...parsedArgv.rest];
    return { args, pickerSuppressed: startsSession && pickerSettings !== undefined && callerSettings };
    };
    const args = argsForSupervisor().args;

    // The configuration directory the child runs with, as `buildEnv` will set it: the identity's own directory unless the caller named one.
    const configDir = configDirEscapeHatchApplies || farmIdentity === undefined ? env.CLAUDE_CONFIG_DIR : path.join(paths.identitiesDir, farmIdentity);
    const decision: LaunchDecision = {
      identitySource: identityDecision.source,
      configDirEscapeHatch: identityDecision.configDirEscapeHatch,
      configProfileSource: configProfileDecision.source,
      ...(identityDecision.name === undefined ? {} : { identity: identityDecision.name }),
      ...(farmIdentity === undefined ? {} : { identityId: farmIdentity }),
      ...(poolPick === undefined ? {} : { pool: poolPick }),
      ...(configDir === undefined || configDir === "" ? {} : { configDir }),
      ...(configProfileDecision.name === undefined ? {} : { configProfile: configProfileDecision.name }),
      ...(selectedProvider === undefined ? {} : { provider: selectedProvider.name }),
    };
    if (farmContext !== undefined && onRecorded !== undefined) {
      const { farm: launchFarm, identity: launchIdentity } = farmContext;
      const unregister = registerLaunch(launchFarm.fs, paths.launchesDir, { pid: launchFarm.lock.pid, identity: launchIdentity, startedAtMs: launchFarm.now() }, launchFarm.lock.isRunning);
      onRecorded(unregister);
    }
    return {
      parsedArgv,
      identityDecision,
      identityLabel: loadedIdentity?.config.label,
      poolPick,
      poolRanking,
      lastRanAs,
      billing,
      notes,
      configDirEscapeHatch: configDirEscapeHatchApplies,
      env,
      farmIdentity,
      farmContext,
      configProfileDecision,
      provider: selectedProvider,
      resolvedProvider,
      identityCredentialBlock,
      identityCredential,
      pinnedVersion,
      flags,
      models,
      globalModels,
      bin: discovered.path,
      binVersion: discovered.version,
      startsSession,
      args,
      argsForSupervisor,
      decision,
    };
  } finally {
    namesLock?.release();
  }
}

/**
 * Decides one launch and brings everything its child depends on into place; see `prepareRegisteredLaunch` for the steps.
 *
 * When the launch resyncs an identity's farm it records itself first (see `registerLaunch`), and the record stays until the returned plan is released. A launch that fails after recording removes the record before the failure propagates, so a library host that outlives the failure does not leave an identity that can never be renamed.
 */
export function prepareLaunch(params: PrepareLaunchParams): LaunchPlan {
  return exitAfterUnwinding(params.proc, (proc) => {
    const removers: (() => void)[] = [];
    try {
      return prepareRegisteredLaunch({ ...params, proc }, (remove) => {
        removers.push(remove);
      });
    } catch (error) {
      for (const remove of removers) {
        remove();
      }
      throw error;
    }
  });
}

/** Runs `bringUp` and returns its result; when it throws (a refusal in a library host, a daemon that would not start), the provider reachability probe it overlaps is cancelled first, so no worker thread outlives a launch that never reads it. */
function cancelOnThrow<T>(reachability: StartedProviderReachability | undefined, bringUp: () => T): T {
  try {
    return bringUp();
  } catch (error) {
    reachability?.cancel();
    throw error;
  }
}

/**
 * Prepares one `claude` launch, in order:
 *
 * The identity decision, whose `CLAUDE_CONFIG_DIR` escape hatch applies only when nothing on the command line names an identity, then the config-profile decision, the provider decision, the identity's own credential, the ambient-credential guard, the config-gated launch-time update check (fired after the decision line and never awaited; see `runLaunchUpdateCheck`), farm resync, version discovery, flag resolution (and, when headroom resolved on, daemon bring-up), the extra-flags split, and the final argument list and environment, returned as a `LaunchPlan` for the caller to spawn. It refuses through `params.proc.exit`, so a caller that is not a command line process passes a `proc` whose `exit` throws.
 *
 * A launch that resolves an identity with no `identity.json`, or a configuration profile with no file, is refused with exit 1 naming the missing name and how it was selected: silently proceeding would create a brand-new login for a mistyped `@name`, or launch with a whole cascade layer missing. On a terminal, `src/runClaude.ts` offers to create either before this runs.
 *
 * The farm resync is skipped when `CLAUDE_CONFIG_DIR` was already set and no identity was named on the command line (the escape hatch means the user has named a configuration directory explicitly, and agent-shim manages neither its contents nor its lifetime) and when no identity resolved at all (a bare launch against plain `~/.claude`, matching the legacy tool's own behaviour). In both cases there is no agent-shim-managed farm for a resync to act on.
 */
function prepareRegisteredLaunch(params: PrepareLaunchParams, onRecorded: (remove: () => void) => void): LaunchPlan {
  const { paths, proc, log } = params;
  let unregisterLaunch: (() => void) | undefined;
  const decided = decideLaunch(params, false, (remove) => { unregisterLaunch = remove; onRecorded(remove); });
  const { env } = decided;
  const { identityDecision, configProfileDecision, resolvedProvider, identityCredential, poolPick, poolRanking, lastRanAs, billing, notes, flags: resolvedFlags, configDirEscapeHatch: configDirEscapeHatchApplies, decision } = decided;

  // Everything the launch has to say about itself is collected as it is decided and printed as one block once the launch is ready to start, so what a person reads is a single table of facts and not lines scattered between the steps. The warnings the launch raises as it decides follow it, the provider's unreachable warning first; a warning a daemon's bring-up raises is printed as it arises, above it.
  const rows: ReportRow[] = [
    ...decisionRows({
      identity: identityDecision.name,
      identityLabel: decided.identityLabel,
      identitySource: identityDecision.source,
      pool: poolPick,
      ranking: resolvedFlags.explain ? poolRanking : undefined,
      profile: configProfileDecision.name === undefined ? undefined : { name: configProfileDecision.name, source: configProfileDecision.source },
      provider: resolvedProvider === undefined ? undefined : { name: resolvedProvider.name, credential: `${resolvedProvider.credential.target} from ${describeSource(resolvedProvider.credential.source)}` },
      identityCredential: identityCredential === undefined ? undefined : `${identityCredential.target} from ${describeSource(identityCredential.source)}`,
      billing,
      lastRanAs,
      limitRelaunchFrom: params.supervised?.from,
    }),
  ];
  let warnings: readonly DiagnosticLine[] = [];

  // The launch-time update check sits directly after the launch's decisions are made: it is the last thing that may write to the terminal before the child owns it, it never awaits anything (its answer arrives, if at all, while the child runs), and it is wrapped so a network or filesystem failure never delays, blocks or fails the launch.
  const updateCheck = runLaunchUpdateCheck({
    mode: params.updateMode ?? "off",
    checkPath: path.join(paths.root, "update.check"),
    currentVersion: packageJson.version,
    port: params.update,
  });

  // The farm resync sits here, between the identity/profile decision above and the daemons below, because it needs the first: the launch flags it would otherwise have produced are already in `decided`, computed from the same assembled cascade it consumes.
  if (decided.farmContext !== undefined) {
    const { farm: resyncFarmRuntime, identity: resyncIdentity, cascade } = decided.farmContext;
    let result;
    try {
      result = resyncFarm({
        fs: resyncFarmRuntime.fs,
        identitiesDir: paths.identitiesDir,
        identity: resyncIdentity,
        ...(configProfileDecision.name === undefined ? {} : { configProfile: configProfileDecision.name }),
        claudeHome: resyncFarmRuntime.claudeHome,
        home: resyncFarmRuntime.home,
        cwd: resyncFarmRuntime.cwd,
        env,
        ...(resyncFarmRuntime.branch === undefined ? {} : { branch: resyncFarmRuntime.branch }),
        ...(resyncFarmRuntime.branchDetached === undefined ? {} : { branchDetached: resyncFarmRuntime.branchDetached }),
        cascade,
        classification: resyncFarmRuntime.classification,
        now: resyncFarmRuntime.now,
        uniqueSuffix: resyncFarmRuntime.uniqueSuffix,
        identityExists: () => params.fs.readConfigFile(path.join(paths.identitiesDir, resyncIdentity, IDENTITY_FILE)) !== undefined,
        lock: resyncFarmRuntime.lock,
      });
    } catch (error) {
      if (error instanceof IdentityLockBusyError || error instanceof IdentityGoneError) {
        log.error(error.message);
        proc.exit(1);
      }
      throw error;
    }

    warnings = diagnosticLines(result.diagnostics);
    // A farm that already matched has nothing to report: the row would say the same on every launch.
    if (!result.noOp) {
      rows.push(farmRow(result.manifest.links.length, result.manifest.materialised.length, result.adopted.length));
    }
  }

  if (decided.pinnedVersion !== undefined) {
    rows.push(pinnedVersionRow(decided.pinnedVersion.version, decided.pinnedVersion.source));
  }

  // Every session resolves model names through the models block when one exists, so every provider a definition names can carry this session's requests: its credential is resolved now, so a missing one fails the launch naming the provider instead of surfacing as a bare 502 on the first request that names it. A family member is checked through every provider that offers a target of the family, and an account member is the door's to resolve (it relaunches rather than dialling out). A read-only resolution never reaches this code, so it still resolves no credential.
  const namesResolved = decided.models !== undefined;
  if (namesResolved) {
    const check = resolveRoutedProviderCredentials({ paths, port: params.fs, env, ...(params.credentials === undefined ? {} : { credentials: params.credentials }), models: decided.models, targets: () => targetRefs(paths) });
    if (!check.ok) {
      log.error(check.message);
      proc.exit(check.status);
    }
  }

  // A provider whose base URL accepts no connection now cannot answer the session's first request, so the launch warns, naming the URL, through `log.warn` like the launcher's other warnings, after the report: on standard error, so output a caller pipes from the session stays clean, and in the warnings a library host is handed. The launch still goes ahead, because the probe can be wrong about later: a tunnel that comes up a moment after, a base URL reachable only once the door is up, a provider that is still starting. When it is still down the door's answer and `doctor` say the same. The probe is started here, before the daemons come up, and read just before the report, so a base URL nothing answers costs the launch only what the bring-up did not already spend. Only the launch's own provider is probed: a provider the models block routes some requests to is reported by the door when a request reaches it.
  const reachability = resolvedProvider === undefined ? undefined : startProviderReachability(resolvedProvider.name, resolvedProvider.definition, params.startBaseUrlProbe);
  const brought = cancelOnThrow(reachability, () => {
    // The front door comes up first, before headroom: every routed session (a provider's, or headroom's) enters through it, and headroom's allowlist must hold the door's direct origin, which is what every provider session routed through headroom (a codex session's included) is forwarded back to, and the headroom supervisor lists the origin of a door that has served. `ensure` authenticates the door's listener over TLS before returning anything, so the address the child is handed below (and sends its credential to) belongs to a listener holding a leaf from agent-shim's CA.
    const frontDoorPort = params.frontdoor;
    const frontDoorEngaged = resolvedProvider !== undefined || resolvedFlags.headroom || resolvedFlags.trackUsage;
    if (frontDoorEngaged && frontDoorPort === undefined) {
      log.error("agent-shim: this launch routes through the front-door daemon, but this launcher has no front-door port wired; refusing to launch without it.");
      proc.exit(1);
    }
    // The id this launch's requests carry in their session header, and the models block the door resolves them against: the global block live when this launch adds nothing to it, else the block this launch resolved (a deeper layer's definitions the door cannot read from the global file). An absent resolved block against a present global one means a deeper layer removed everything, which the door is told as an empty block.
    const sessionId = params.supervised?.sessionId ?? randomUUID();
    const resolvedModels = decided.models ?? (decided.globalModels === undefined ? undefined : {});
    const sessionModels = isDeepStrictEqual(resolvedModels, decided.globalModels) ? undefined : resolvedModels;
    // The configuration directory the child runs with is always named to the door: the decision's, or Claude Code's own default when the launch names none, so a session record without one can only be an older launcher's.
    const session = { sessionId, ...(decided.farmIdentity === undefined ? {} : { identity: decided.farmIdentity }), ...(sessionModels === undefined ? {} : { models: sessionModels }), configDir: decision.configDir ?? path.join(os.homedir(), ".claude"), ...(decided.binVersion === undefined ? {} : { claudeVersion: decided.binVersion }) };
    let frontDoor = frontDoorEngaged && frontDoorPort !== undefined ? frontDoorPort.ensure(env.NODE_EXTRA_CA_CERTS, session) : undefined;
    if (frontDoor !== undefined && frontDoorPort !== undefined) {
      let beforePid = frontDoor.supervisorPid;
      for (;;) {
        const catalogueWarning = frontDoorPort.waitForCatalogues?.(frontDoor.supervisorPid);
        if (catalogueWarning !== undefined) log.warn(catalogueWarning);
        const after = readFrontDoorState(params.fs, paths.frontdoorStateFile);
        if (after?.supervisorPid === undefined || after.supervisorPid === beforePid) break;
        frontDoor = frontDoorPort.ensure(env.NODE_EXTRA_CA_CERTS, session);
        if (frontDoor.supervisorPid === beforePid) break;
        beforePid = frontDoor.supervisorPid;
      }
    }
    if (frontDoor?.trustWarning !== undefined) {
      log.warn(frontDoor.trustWarning);
    }

    let headroom: HeadroomUp | undefined;
    const headroomPort = params.headroom;
    if (resolvedFlags.headroom && headroomPort !== undefined) {
      headroom = headroomPort.ensure({ routesProvider: resolvedProvider !== undefined });
    } else if (resolvedFlags.headroom) {
      log.error("agent-shim: headroom routing was requested but this launcher has no headroom port wired; refusing to launch without it.");
      proc.exit(1);
    }
    rows.push(...routingRows({ frontDoor, headroom, provider: resolvedProvider !== undefined }));
    const frontDoorRelease = frontDoor === undefined ? undefined : frontDoorPort?.release;

    const finalEnv = buildEnv({
      baseEnv: env,
      configDirEscapeHatch: configDirEscapeHatchApplies,
      identityId: decided.farmIdentity,
      identitiesDir: paths.identitiesDir,
      ...(resolvedProvider === undefined ? {} : { provider: resolvedProvider }),
      ...(identityCredential === undefined ? {} : { identityCredential }),
      ...(frontDoor === undefined ? {} : { frontdoor: frontDoor }),
      ...(headroom === undefined ? {} : { headroom }),
      sessionId,
      remoteControl: resolvedFlags.remoteControl,
     
      ...(decided.models?.tiers === undefined ? {} : { tierModels: decided.models.tiers }),
      proxyBypass: resolvedFlags.proxyBypass,
      ...(resolvedFlags.statusline === undefined ? {} : { statusline: resolvedFlags.statusline }),
    });

    const picker = decided.argsForSupervisor(frontDoor?.supervisorPid);
    // An unsupervised session gets the same in-process control plugin a supervised one does, so the door can reach it for the goal, compaction and turn verbs.
    const control = stageControlPluginFor({ args: picker.args, version: decided.binVersion, startsSession: decided.startsSession, supervised: params.supervised !== undefined }, params.stageControlPlugin, log.warn);
    // Every daemon session registration this launch holds, and its control plugin, released when the child exits.
    const releases = [...(unregisterLaunch === undefined ? [] : [unregisterLaunch]), ...(headroom === undefined || headroomPort === undefined ? [] : [headroomPort.release]), ...(frontDoorRelease === undefined ? [] : [frontDoorRelease]), ...(control === undefined ? [] : [control.release])];
    const release = (): void => {
      for (const registered of releases) {
        registered();
      }
    };
    if (picker.pickerSuppressed) rows.push(noteRow("--settings was passed, so /model keeps Claude Code's own model names"));
    rows.push(...notes.map(noteRow));
    return { finalEnv, release, args: control === undefined ? picker.args : control.args(picker.args), sessionId };
  });
  const unreachable = reachability?.line();
  log.report(rows);
  if (unreachable !== undefined) {
    log.warn(unreachable);
  }
  printDiagnosticLines(log, warnings, { errorsAsWarnings: false });
  const hold = (): HoldOutcome => holdBeforeLaunch({ delayMs: resolvedFlags.delayMs, pause: resolvedFlags.pause }, params.hold, log);
  return { bin: decided.bin, args: brought.args, env: brought.finalEnv, sessionId: brought.sessionId, release: brought.release, markChildStarted: updateCheck.markChildStarted, hold, decision };
}

/**
 * What one launch would resolve to, reported without performing it: the decision, the resolved launch flags, the binary and argument list, the credential that would apply (by its block, never a token) and the names of the environment variables the launch would set.
 */
export interface LaunchResolution {
  /** What the launch resolved to, as data: the same decision a real launch reports. */
  readonly decision: LaunchDecision;
  /** The launch flags after the command line, the environment and the cascade have each had their say. */
  readonly flags: ResolvedLaunchFlags;
  /** The Claude Code version the launch pins, and what pinned it, when it pins one. */
  readonly claudeVersion?: PinnedClaudeVersion;
  /** The real `claude` binary the launch would spawn. */
  readonly bin: string;
  /** The arguments the launch would pass it. */
  readonly args: readonly string[];
  /** The credential the launch would authenticate with, summarised by target and source kinds. Absent when none applies. */
  readonly credential?: { readonly subject: "provider" | "identity"; readonly name: string; readonly summary: CredentialSummary };
  /** Which daemons the launch would route through. */
  readonly routing: { readonly frontDoor: boolean; readonly headroom: boolean };
  /** The names of the environment variables the launch would set or unset, sorted. Values are never reported: the launcher's environment carries tokens and per-launch capabilities that mean nothing outside it. */
  readonly environment: readonly string[];
}

/**
 * Resolves one launch exactly as `prepareLaunch` decides it and reports the result, changing nothing: no farm recovery or resync, no daemon started or session registered, no pool pick recorded or waited for, no credential command run or token read.
 *
 * Refusals surface as `prepareLaunch` surfaces them: logged through `params.log` and ended in `params.proc.exit`.
 */
export function resolveLaunch(params: PrepareLaunchParams): LaunchResolution {
  const decided = decideLaunch(params, true);
  const { env } = decided;
  const frontDoor = decided.provider !== undefined || decided.flags.headroom || decided.flags.trackUsage;
  // The environment the launch would build, with placeholders for what a daemon would supply: only which names it sets is reported, and the placeholders never leave this function.
  const built = buildEnv({
    baseEnv: env,
    configDirEscapeHatch: decided.configDirEscapeHatch,
    identityId: decided.farmIdentity,
    identitiesDir: params.paths.identitiesDir,
    ...(decided.provider === undefined ? {} : { provider: decided.provider }),
    ...(frontDoor ? { frontdoor: { port: 0, connectPort: 0, trustBundlePath: "", sessionToken: "" } } : {}),
    ...(decided.flags.headroom ? { headroom: { socketPath: "", projectId: "" } } : {}),
    sessionId: "",
    remoteControl: decided.flags.remoteControl,
    proxyBypass: decided.flags.proxyBypass,
    ...(decided.flags.statusline === undefined ? {} : { statusline: decided.flags.statusline }),
  });
  const credentialNames = decided.identityCredentialBlock === undefined ? [] : Object.keys(credentialVariables(decided.identityCredentialBlock.target ?? "bearer", ""));
  const environment = [...new Set([...Object.keys(built).filter((name) => name !== INJECTED_ENV && ownEntry(built, name) !== ownEntry(env, name)), ...credentialNames])].sort();
  const credential =
    decided.provider !== undefined
      ? isRouterProvider(decided.provider.definition)
        ? undefined
        : { subject: "provider" as const, name: decided.provider.name, summary: summariseCredential(decided.provider.definition.credential) }
      : decided.identityCredentialBlock !== undefined && decided.farmIdentity !== undefined && decided.identityDecision.name !== undefined
        ? { subject: "identity" as const, name: decided.identityDecision.name, summary: summariseCredential(decided.identityCredentialBlock) }
        : undefined;
  return {
    decision: decided.decision,
    flags: decided.flags,
    ...(decided.pinnedVersion === undefined ? {} : { claudeVersion: decided.pinnedVersion }),
    bin: decided.bin,
    args: decided.args,
    ...(credential === undefined ? {} : { credential }),
    routing: { frontDoor, headroom: decided.flags.headroom },
    environment,
  };
}

/**
 * Runs the child a `plan` describes under `spawn` and returns its exit code, in the order every launch observes: the update check's notice is suppressed from the moment the child takes the terminal, the child runs to completion, and the plan's session registrations are released whether it exited, was signalled or could not be spawned. A spawn failure is thrown after the release rather than turned into an exit code.
 */
export function runLaunchPlan(plan: LaunchPlan, spawn: SpawnPort): number {
  try {
    if (plan.hold() === "cancelled") {
      return LAUNCH_CANCELLED_EXIT;
    }
    // Marked before the spawn, not after it: the synchronous spawn blocks the event loop for the whole session, so a check answer arriving from here on is late by definition and must print nothing.
    plan.markChildStarted();
    const result = spawn.spawnSync(plan.bin, plan.args, { stdio: "inherit", env: plan.env });
    if (result.error !== undefined) {
      throw result.error;
    }
    return childExitCode(result);
  } finally {
    plan.release();
  }
}

/**
 * Runs one `claude` launch: `prepareLaunch`, then the child under `params.spawn`, whose exit code becomes this process's.
 *
 * The session registrations are released by `runLaunchPlan` before `proc.exit` runs, because the real `process.exit` never unwinds a `finally` block.
 */
export function runLauncher(params: RunLauncherParams): void {
  params.proc.exit(runLaunchPlan(prepareLaunch(params), params.spawn));
}
