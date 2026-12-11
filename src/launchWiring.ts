import os from "node:os";
import path from "node:path";
import { randomUUID } from "node:crypto";

import { CliError } from "./cliError";
import { resolveOwnBinaryCheck } from "./claudeShim";
import { loadClassification } from "./config/classify";
import { jsonFileReader } from "./config/load";
import type { UpdateMode } from "./config/schema";
import type { Pool } from "../wasm/schemas.js";
import { agentShimCliPath } from "./ownCli";
import { realCredentialCacheEnv } from "./realCredentialCache";
import { realFrontDoorPort } from "./frontdoor/realFrontDoorPort";
import { prepareLaunch, resolveLaunch, type FarmRuntime, type LaunchPlan, type LaunchResolution, type PrepareLaunchParams } from "./launcher";
import { resolveUpdateMode } from "./update/launchHook";
import { loadCascadeInput, readDirectorySelections } from "./launcher/cascade";
import type { LogPort, ProcPort, RunPort } from "./launcher/ports";
import { resolveWithAsyncRuns, type AsyncRun } from "./replayRun";
import { resolveClaudeHome, resolveLayoutPaths, type LayoutPaths } from "./paths";
import { identitySignIn, storedLoginUsable } from "./usage/signIn";
import { realStartBaseUrlProbe } from "./providerReachability";
import { stageLaunchControl } from "./supervise/launchControl";
import type { ClaudeBinaryResolver } from "./versionDiscovery";
import {
  realContentSourcePath,
  realCredentialPort,
  realFarmFs,
  realFsPort,
  realHeadroomPort,
  realHoldPort,
  realIsProcessAlive,
  realIsProcessRunning,
  realResolveClaudeBinary,
  realRunAsync,
  realRunPort,
  realSleepSync,
  resolveGitBranch,
  spawnDaemonThrough,
  spawnDaemonThroughScript,
  type DaemonSpawner,
} from "./realPorts";

/** Builds the farm runtime the launcher's resync step needs for a launch in `cwd`, wired to real filesystem, clock, git, and process facilities, plus the directory-scoped selections the launcher needs before it can resync anything. */
export function buildFarmRuntime(paths: LayoutPaths, cwd: string, run: RunPort = realRunPort): {
  runtime: FarmRuntime;
  directoryIdentity?: string;
  directoryConfigProfile?: string;
  globalDefaultConfigProfile?: string;
  pools?: Readonly<Record<string, Pool>>;
  updateMode?: UpdateMode;
} {
  const home = os.homedir();
  const read = jsonFileReader();
  const classification = loadClassification(paths);
  const loaded = loadCascadeInput({ paths, home, cwd, read });
  const selections = readDirectorySelections(loaded);
  const git = resolveGitBranch(run, cwd);
  const updateMode = resolveUpdateMode(loaded.globalConfig);

  return {
    runtime: {
      fs: realFarmFs,
      claudeHome: resolveClaudeHome(),
      home,
      cwd,
      ...(git.branch === undefined ? {} : { branch: git.branch }),
      ...(git.branchDetached === undefined ? {} : { branchDetached: git.branchDetached }),
      classification,
      loadCascade: (baseConfigProfile, cliOverride) =>
        loadCascadeInput({
          paths,
          home,
          cwd,
          read,
          ...(baseConfigProfile === undefined ? {} : { baseConfigProfile }),
          ...(cliOverride === undefined ? {} : { cliOverride }),
        }).input,
      now: () => Date.now(),
      uniqueSuffix: `${String(process.pid)}.${randomUUID()}`,
      // Zombie-aware on purpose: a previous launcher that crashed out of a resync without releasing the lock may sit unreaped, still answering signal 0 as alive, and must read as a dead holder so this launch takes the lock over instead of timing out.
      lock: { pid: process.pid, isRunning: realIsProcessRunning, sleep: realSleepSync },
    },
    ...(selections.identity === undefined ? {} : { directoryIdentity: selections.identity }),
    ...(selections.configProfile === undefined ? {} : { directoryConfigProfile: selections.configProfile }),
    ...(loaded.globalConfig?.defaultConfigProfile === undefined
      ? {}
      : { globalDefaultConfigProfile: loaded.globalConfig.defaultConfigProfile }),
    ...(loaded.globalConfig?.pools === undefined ? {} : { pools: loaded.globalConfig.pools }),
    ...(updateMode === "off" ? {} : { updateMode }),
  };
}

/** Everything `realPrepareLaunchParams` takes beyond the state root: the process facts to launch against, the farm runtime for the directory, and whether a missing configuration profile was knowingly chosen. */
export interface RealLaunchOptions {
  readonly proc: ProcPort;
  readonly farm: ReturnType<typeof buildFarmRuntime>;
  readonly log: LogPort;
  /** Starts the front door and headroom daemons when a launch needs them: the command line spawns itself, a library host names the agent-shim executable. */
  readonly spawnDaemon: DaemonSpawner;
  /** Runs the auxiliary commands a launch decision asks for (the Keychain probe); the real, blocking one unless a caller that must not block supplies another. */
  readonly run?: RunPort;
  readonly allowMissingConfigProfile?: boolean;
}

/** The real `claude` binary discovery for this machine, skipping agent-shim's own binary: what a launch and a `--native` launch both resolve through. */
export function realClaudeBinaryResolver(paths: LayoutPaths): ClaudeBinaryResolver {
  return realResolveClaudeBinary(resolveOwnBinaryCheck(paths, realContentSourcePath()));
}

/** The launcher's inputs wired to this machine: the real filesystem, daemon ports, credential resolver and `claude` binary discovery. The launch-time update check's port is deliberately absent: it re-invokes this very binary as `agent-shim update`, which is only correct when this process is agent-shim itself, so `src/runClaude.ts` wires it and a library host (whose `process.execPath` is the host program, not agent-shim) goes without and checks nothing. */
export function realPrepareLaunchParams(paths: LayoutPaths, options: RealLaunchOptions): PrepareLaunchParams {
  const { farm } = options;
  return {
    paths,
    fs: realFsPort,
    proc: options.proc,
    log: options.log,
    resolveClaudeBinary: realClaudeBinaryResolver(paths),
    farm: farm.runtime,
    headroom: realHeadroomPort(paths, { spawnDaemon: options.spawnDaemon, cwd: farm.runtime.cwd }),
    frontdoor: realFrontDoorPort(paths, options.spawnDaemon),
    credentials: { ...realCredentialPort, cache: realCredentialCacheEnv(paths) },
    startBaseUrlProbe: realStartBaseUrlProbe,
    hold: realHoldPort,
    hasStoredLogin: (identity) => identitySignIn(realFarmFs, { platform: process.platform, run: options.run ?? realRunPort }, { farmRoot: path.join(paths.identitiesDir, identity), hasCredentialBlock: false, provider: undefined }).state !== "signed-out",
    hasUsableLogin: (identity, claudeBin) => storedLoginUsable(options.run ?? realRunPort, claudeBin, path.join(paths.identitiesDir, identity), options.proc.env),
    stageControlPlugin: () => stageLaunchControl({ fs: realFarmFs, paths, pid: process.pid, isRunning: realIsProcessRunning }),
    ...(farm.directoryIdentity === undefined ? {} : { directoryPinnedIdentity: farm.directoryIdentity }),
    ...(farm.directoryConfigProfile === undefined ? {} : { directoryRuleConfigProfile: farm.directoryConfigProfile }),
    ...(farm.globalDefaultConfigProfile === undefined ? {} : { globalDefaultConfigProfile: farm.globalDefaultConfigProfile }),
    ...(farm.pools === undefined ? {} : { pools: farm.pools }),
    ...(farm.updateMode === undefined ? {} : { updateMode: farm.updateMode }),
    ...(options.allowMissingConfigProfile === undefined ? {} : { allowMissingConfigProfile: options.allowMissingConfigProfile }),
  };
}

/** Raised by `prepareClaudeLaunch` when the launch is refused: no identity, a missing profile, an ambient credential, an unresolvable credential and the like. `message` is what the launcher logged; `exitCode` is the status the command line would have exited with. */
export class LaunchRefusedError extends CliError {
  override readonly exitCode: number;

  constructor(message: string, exitCode: number) {
    super(message);
    this.name = "LaunchRefusedError";
    this.exitCode = exitCode;
  }
}

/** What `prepareClaudeLaunch` needs from its caller. */
export interface PrepareClaudeLaunchOptions {
  /** The arguments after `agent-shim run`, exactly as the command line takes them: `@name`, launch flags, then the arguments for `claude`. */
  readonly argv: readonly string[];
  /** The directory the launch is for. */
  readonly cwd: string;
  /** The environment the launch inherits; a variable it sets is what the child sees. */
  readonly env: Readonly<Record<string, string | undefined>>;
  /** The state root; defaults to the one the command line resolves. */
  readonly paths?: LayoutPaths;
  /** The path of the agent-shim executable, used to start the front door and headroom daemons when the launch routes through them. Without it the daemons start through the command line bundle of this same package (`agentShimCliPath`), run with the Node running this process; pass it to use another build or a compiled binary. */
  readonly agentShim?: string;
}

/** What `prepareClaudeLaunch` returns: the launch's plan, and the warnings preparing it raised (a provider whose base URL accepts no connection, a quota the front door last saw, an unreadable login file), which the command line prints to standard error and a library host decides what to do with. */
export type ClaudeLaunchPlan = LaunchPlan & { readonly warnings: readonly string[] };

/**
 * The spawner a library launch starts the front door and headroom daemons through: the executable at `agentShim` when one is named, otherwise the package's own command line bundle (`agentShimCliPath`) run with the Node running this process, found when a launch first needs a daemon.
 */
export function daemonSpawnerFor(agentShim: string | undefined): DaemonSpawner {
  return agentShim === undefined ? (spawnPaths, subcommand, logPath) => spawnDaemonThroughScript(agentShimCliPath())(spawnPaths, subcommand, logPath) : spawnDaemonThrough(agentShim);
}

/**
 * Resolves a launch for `options.cwd` on this machine and returns what to spawn, so another tool can start `claude` as an identity, through a provider, with the same sharing rules the command line applies, without shelling out. It performs the effects the child depends on: the identity's farm is resynced, and the front door and headroom are brought up and this process registered with them. Call `release` on the plan when the child has exited.
 *
 * A refused launch throws `LaunchRefusedError` carrying the launcher's own message. A launch that proceeds despite a problem it noticed (an unreachable provider among them) returns it in the plan's `warnings`. Interactive offers (creating a missing identity or profile on a terminal) belong to the command line and are not made here.
 */
export function prepareClaudeLaunch(options: PrepareClaudeLaunchOptions): ClaudeLaunchPlan {
  const paths = options.paths ?? resolveLayoutPaths();
  const refusals: string[] = [];
  const warnings: string[] = [];
  const log: LogPort = {
    info: () => undefined,
    report: () => undefined,
    warn: (message) => {
      warnings.push(message);
    },
    error: (message) => {
      refusals.push(message);
    },
  };
  const proc: ProcPort = {
    env: options.env,
    argv: options.argv,
    isProcessAlive: realIsProcessAlive,
    exit: (code) => {
      throw new LaunchRefusedError(refusals.join("\n") || `the launch was refused (exit ${String(code)})`, code);
    },
  };
  const spawnDaemon = daemonSpawnerFor(options.agentShim);
  return { ...prepareLaunch(realPrepareLaunchParams(paths, { proc, log, spawnDaemon, farm: buildFarmRuntime(paths, options.cwd) })), warnings };
}

/** What `resolveClaudeLaunch` needs from its caller: the launch `prepareClaudeLaunch` takes, less the daemon executable, since a resolution starts no daemon. */
export type ResolveClaudeLaunchOptions = Omit<PrepareClaudeLaunchOptions, "agentShim">;

/** A launch's resolution and the warnings resolving it raised (a quota the front door last saw, a pool member whose identity is gone). */
export interface ClaudeLaunchResolution {
  readonly resolution: LaunchResolution;
  readonly warnings: readonly string[];
}

/**
 * Reports what a launch for `options.cwd` would resolve to on this machine, changing nothing: the identity (and the pool pick behind it), configuration profile, provider, launch flags, pinned version, binary, arguments, the credential by its block and the names of the environment variables it would set. It recovers and resyncs no farm, starts no daemon, registers no session, records no pool pick and runs no credential command, so it is safe to call from a read.
 *
 * A launch that would be refused throws `LaunchRefusedError` carrying the launcher's own message, exactly as `prepareClaudeLaunch` does.
 */
export function resolveClaudeLaunch(options: ResolveClaudeLaunchOptions, run: RunPort = realRunPort): ClaudeLaunchResolution {
  const paths = options.paths ?? resolveLayoutPaths();
  const refusals: string[] = [];
  const warnings: string[] = [];
  const log: LogPort = {
    info: () => undefined,
    report: () => undefined,
    warn: (message) => {
      warnings.push(message);
    },
    error: (message) => {
      refusals.push(message);
    },
  };
  const proc: ProcPort = {
    env: options.env,
    argv: options.argv,
    isProcessAlive: realIsProcessAlive,
    exit: (code) => {
      throw new LaunchRefusedError(refusals.join("\n") || `the launch was refused (exit ${String(code)})`, code);
    },
  };
  // A read-only decision reaches no daemon, so a spawner that is ever called is a bug in that guarantee and fails loudly instead of starting one.
  const spawnDaemon: DaemonSpawner = () => {
    throw new Error("resolving a launch starts no daemon");
  };
  return { resolution: resolveLaunch(realPrepareLaunchParams(paths, { proc, log, spawnDaemon, run, farm: buildFarmRuntime(paths, options.cwd, run) })), warnings };
}

/**
 * `resolveClaudeLaunch` for a process whose event loop serves other processes (the front door): the same decision, with the commands it asks for (the git branch of the directory, the Keychain probe of an identity's login) run without blocking the calling thread and the decision started again once each has an answer. A resolution changes nothing, so starting it again is safe.
 */
export async function resolveClaudeLaunchAsync(options: ResolveClaudeLaunchOptions, runAsync: AsyncRun = realRunAsync): Promise<ClaudeLaunchResolution> {
  return await resolveWithAsyncRuns((run) => resolveClaudeLaunch(options, run), runAsync);
}
