import { randomUUID } from "node:crypto";

import { CliError } from "../cliError";
import type { LayoutPaths } from "../paths";
import { readStartLock, type HeadroomFs, type HeadroomLock } from "../headroom/state";
import type { ListenerVerdict } from "./probe";
import { replacementLine, type ReplacementReason, type ReplacementSignal, type RequestedReplacementReason } from "./replacement";
import { FRONT_DOOR_HANDOVER_PROTOCOL, FRONT_DOOR_PROTOCOL, listFrontDoorSessions, readFrontDoorState, recordOf, removeFrontDoorSession, writeFrontDoorSession, type FrontDoorSessionDetails } from "./state";

/**
 * How long one launch waits for the front door. The listener is this same binary binding one loopback port, so a cold start takes a second or two; the bound only bites when something is genuinely broken. It is also how long a door handing its listeners over waits for its successor to serve them before it gives up and drains the ordinary way, since a successor not serving by then has failed the launch that asked for it.
 */
export const FRONTDOOR_START_TIMEOUT_MS = 30_000;

/** The launcher's poll rate while waiting for the door. */
export const FRONTDOOR_LAUNCHER_POLL_MS = 100;

/** How many times a listener that fails authentication is probed before it is believed. One failed probe is what a busy door looks like (sessions reattaching all at once miss the probe's own deadline), so a listener is distrusted only after consecutive failures: three misses in a row are a wedged or foreign listener, not slowness. */
export const FRONTDOOR_PROBE_ATTEMPTS = 3;

/** How long a supervisor asked to exit gets before it is killed outright. A door that is not wedged closes its listeners and its stream hub within a few polls; one still running after this cannot be running its signal handler (its event loop is blocked), so waiting longer only spends the launch's deadline. */
const FRONTDOOR_EXIT_GRACE_MS = 5_000;

/** Raised when the front door cannot be brought up in time or has recorded a fatal error: a routed launch has no other way to reach its provider, so it must fail rather than start a session that can never answer. */
export class FrontDoorStartError extends CliError {
  constructor(message: string) {
    super(message);
    this.name = "FrontDoorStartError";
  }
}

/** Every effect the ensure step performs, injected so it runs against fakes in tests. */
export interface EnsureFrontDoorPorts {
  readonly fs: HeadroomFs;
  /** Zombie-aware liveness (see `realIsProcessRunning`). */
  readonly isRunning: (pid: number) => boolean;
  readonly now: () => number;
  readonly sleep: (ms: number) => void;
  /** Spawns the detached front-door supervisor, returning its pid. */
  readonly spawnSupervisor: (paths: LayoutPaths) => number;
  /** Authenticates the provider listener on `port`: a TLS handshake chaining to agent-shim's CA and a healthy answer, with no capability sent (see `probeFrontDoorSync`). */
  readonly verifyListener: (port: number) => ListenerVerdict;
  /** Asks a running front-door supervisor to exit, without waiting for it to: the caller polls `isRunning`. Only ever called for a pid whose recorded listener has just authenticated as agent-shim's own, or whose process is agent-shim's front-door supervisor (`isFrontDoorSupervisor`). */
  readonly stopSupervisor: (pid: number) => void;
  /**
   * Asks a running front-door supervisor to hand its listening sockets to a successor it starts itself (see `./handover.ts`), without waiting for it to: the caller polls the state file for the successor. Only ever called for a pid whose listener has just authenticated, whose recorded protocol is `FRONT_DOOR_HANDOVER_PROTOCOL` or later, and whose process is agent-shim's own front-door supervisor, the process that installs the handler for the request. Absent where the platform has no way to deliver the request (Windows, which has no user signals), so every replacement there takes the stop-and-start path.
   */
  readonly requestHandover?: (pid: number) => void;
  /** Appends one line to the front door's own log. Called before every signal sent to a door, so the door's log names the cause of its own exit. */
  readonly recordReplacement: (line: string) => void;
  /** Ends a supervisor that did not exit when asked to, without giving it the chance to refuse: a door whose event loop is blocked never runs its signal handler. Called only for a pid `isFrontDoorSupervisor` has just confirmed, after `stopSupervisor` and a grace period. */
  readonly killSupervisor: (pid: number) => void;
  /** Whether `pid` is a live agent-shim front-door supervisor process, read from the process's own command line. This is what separates a wedged door of this tool, which a replacement must retire so the two never coexist, from an unrelated process that reuses the recorded pid, which must never be signalled. */
  readonly isFrontDoorSupervisor: (pid: number) => boolean;
}

/**
 * Brings the front door up for this launch, or finds it serving, and registers this launcher pid in its session registry: the fact that keeps the door from idling out while this session lives, and the record that holds this launch's capability token. The same lock-and-poll coordination as headroom's and the old codex daemon's ensure: the exclusive-create start lock decides which of several concurrent launches spawns the one supervisor, everyone waits on state.json, and a lock whose holder died is removed and retried. Ready means state names a live supervisor and both listeners' ports, which the supervisor writes only after both have bound (and the provider listener has answered its own health probe).
 *
 * A live pid in state proves nothing about who holds the port it names: the door may have crashed and left the port to anyone, or the pid may have been reused by an unrelated process. So before anything is registered or returned, the provider listener is authenticated over TLS against agent-shim's CA. A listener that fails (wrong certificate, nothing answering, a bad answer) is treated as a stale or hostile owner: its pid is distrusted for the rest of this call and a replacement supervisor is spawned, which binds a free port when the sticky one is held and is then verified in turn. If a supervisor this call spawned also fails verification, the launch is refused naming the reason and the daemon log; no capability is written and no address is handed to the child.
 */
export function ensureFrontDoor(params: {
  readonly paths: LayoutPaths;
  readonly launcherPid: number;
  readonly ports: EnsureFrontDoorPorts;
  /** Replaces a serving door whatever its protocol, once, and names why: `update-restart` is the restart a binary update asks for, so the new generation serves the sessions already running without waiting for the registry to empty, and `restart-command` is the deliberate `frontdoor restart`. */
  readonly replace?: RequestedReplacementReason;
  /** What this launch tells the door about itself beyond its token: the id its requests carry in their session header, and the models block it resolved when it added definitions of its own to the global one. Recorded in the launch's registry entry, so it lives and is pruned with the launch. */
  readonly session?: FrontDoorSessionDetails;
}): { readonly port: number; readonly connectPort: number; readonly token: string; readonly supervisorPid: number } {
  const { paths, ports } = params;
  // Extended once by a handover's wait (see `handOverAndAwait`), so a handover that fails late still leaves the launch the time to start a door the ordinary way.
  const startedAt = ports.now();
  let deadline = startedAt + FRONTDOOR_START_TIMEOUT_MS;
  let spawned = false;
  let replaced = false;
  const distrusted = new Set<number>();
  let lastRejection: string | undefined;
  /** The door this launch is waiting on because it failed its probe while holding live sessions, for the deadline message. */
  let busyDoor: { readonly pid: number; readonly sessions: number } | undefined;

  /**
   * How many registered launches other than this one are running against the door `doorPid`. A launch records the door it was sent to, but a replacement binds the same sticky ports, so a launch recorded against a door that has since exited is still served by the door now holding those addresses: it counts. A record from a release before `supervisorPid` was recorded cannot say which door it uses, so it counts for every door. Only a launch recorded against another door that is still running is not this door's.
   *
   * Counting the earlier generation matters because this number decides whether a door that misses its probes is retired: under load a healthy door misses probes, and a door replaced once would otherwise look empty and be signalled while it still carries every session that predates the replacement.
   */
  const liveSessionsOn = (doorPid: number): number =>
    listFrontDoorSessions(ports.fs, paths.frontdoorSessionsDir).filter(
      (session) =>
        session.pid !== params.launcherPid && ports.isRunning(session.pid) && (session.supervisorPid === undefined || session.supervisorPid === doorPid || !ports.isRunning(session.supervisorPid)),
    ).length;

  /** Probes the listener until it authenticates or `FRONTDOOR_PROBE_ATTEMPTS` consecutive probes have failed, returning the last verdict. */
  const verifyWithRetry = (port: number): ListenerVerdict => {
    let verdict = ports.verifyListener(port);
    for (let attempt = 1; !verdict.ok && attempt < FRONTDOOR_PROBE_ATTEMPTS; attempt += 1) {
      ports.sleep(FRONTDOOR_LAUNCHER_POLL_MS);
      verdict = ports.verifyListener(port);
    }
    return verdict;
  };

  /** Appends the line that names why `doorPid` is about to be signalled, to the door's own log and before the signal, so the door's last words are never the only record of its cause. */
  const recordReplacement = (doorPid: number, doorProtocol: number, reason: ReplacementReason, signal: ReplacementSignal): void => {
    ports.recordReplacement(
      replacementLine({ reason, signal, launcherPid: params.launcherPid, launcherProtocol: FRONT_DOOR_PROTOCOL, doorPid, doorProtocol, liveSessions: liveSessionsOn(doorPid) }),
    );
  };

  /**
   * Asks `supervisorPid` to exit and waits until it has let go of its addresses, so the replacement that follows binds the sticky ports instead of moving off them. A door that drains (see `FrontDoorSupervisorPorts.retire`) releases its listening addresses and stops naming itself as the owner in the state file at once, then stays running while it carries the connections that were open; waiting for that process to exit would hold the launch for as long as the longest tunnel and then kill the very connections the drain exists to keep. An older door, or a wedged one, only lets go by exiting or by being killed after the grace period.
   */
  const stopAndAwaitExit = (supervisorPid: number, doorProtocol: number, reason: ReplacementReason, failure: string): void => {
    recordReplacement(supervisorPid, doorProtocol, reason, "SIGTERM");
    ports.stopSupervisor(supervisorPid);
    const graceEnds = ports.now() + FRONTDOOR_EXIT_GRACE_MS;
    let killed = false;
    const holdsAddresses = (): boolean => ports.isRunning(supervisorPid) && readFrontDoorState(ports.fs, paths.frontdoorStateFile)?.supervisorPid === supervisorPid;
    while (holdsAddresses()) {
      if (!killed && ports.now() >= graceEnds) {
        recordReplacement(supervisorPid, doorProtocol, reason, "SIGKILL");
        ports.killSupervisor(supervisorPid);
        killed = true;
      }
      if (ports.now() >= deadline) {
        throw new FrontDoorStartError(`${failure}. Daemon log: ${paths.frontdoorLogPath}`);
      }
      ports.sleep(FRONTDOOR_LAUNCHER_POLL_MS);
    }
  };

  /**
   * Asks `supervisorPid` to hand its listeners to a successor it starts itself, and waits until the state file names another door. The door keeps accepting until its successor does, so nothing this launch waits through is refused. A door that cannot complete the handover drains by itself within `FRONTDOOR_START_TIMEOUT_MS`, clearing the state file's owner, and the loop then starts a successor the ordinary way; one still recorded as the owner once that budget and the exit grace have passed never acted on the request (its event loop is blocked), and is stopped through `stopAndAwaitExit`.
   */
  const handOverAndAwait = (supervisorPid: number, doorProtocol: number, reason: RequestedReplacementReason, request: (pid: number) => void): void => {
    recordReplacement(supervisorPid, doorProtocol, reason, "SIGUSR2");
    request(supervisorPid);
    const waitEnds = ports.now() + FRONTDOOR_START_TIMEOUT_MS + FRONTDOOR_EXIT_GRACE_MS;
    deadline += FRONTDOOR_START_TIMEOUT_MS + FRONTDOOR_EXIT_GRACE_MS;
    while (ports.isRunning(supervisorPid) && readFrontDoorState(ports.fs, paths.frontdoorStateFile)?.supervisorPid === supervisorPid) {
      if (ports.now() >= waitEnds) {
        stopAndAwaitExit(supervisorPid, doorProtocol, reason, `the front door (pid ${String(supervisorPid)}) did not act on a request to hand its listeners over, and did not exit when asked to`);
        return;
      }
      ports.sleep(FRONTDOOR_LAUNCHER_POLL_MS);
    }
  };

  for (;;) {
    const state = readFrontDoorState(ports.fs, paths.frontdoorStateFile);
    const supervisorPid = state?.supervisorPid;
    if (supervisorPid !== undefined && !distrusted.has(supervisorPid) && ports.isRunning(supervisorPid)) {
      if (state?.port !== undefined && state.connectPort !== undefined) {
        if (supervisorPid === params.launcherPid && params.replace === undefined && ports.isFrontDoorSupervisor(supervisorPid)) {
          // This process is the serving door, which the process's own command line confirms: an equal pid alone proves nothing, since a pid recorded by a door that exited uncleanly can be reused by an ordinary launcher while another user holds the recorded port. A launch planned inside it (the usage probe, the window opener, a job) has nothing to authenticate, and probing itself would block the very event loop that has to answer the probe, stalling every session on the door for the whole wait. It registers the launch like any other and returns its own addresses.
          const token = randomUUID();
          writeFrontDoorSession(ports.fs, paths.frontdoorSessionsDir, { pid: params.launcherPid, startedAt: ports.now(), token, supervisorPid, ...recordOf(params.session) });
          return { port: state.port, connectPort: state.connectPort, token, supervisorPid };
        }
        const verdict = verifyWithRetry(state.port);
        const doorProtocol = state.protocol ?? 0;
        if (verdict.ok && !replaced && !spawned && (params.replace !== undefined || doorProtocol < FRONT_DOOR_PROTOCOL)) {
          // A door older than this launcher speaks a protocol this launcher's sessions cannot use (a door from before the protocol field is protocol 0). It is replaced, never joined: the registry is on disk and the replacement binds the same sticky ports, so sessions already running reach it on the addresses they froze. The listener has authenticated as this tool's own, which is what makes the recorded pid safe to stop.
          // A requested replacement of a door that can hand its listeners over takes that path, so the addresses keep accepting throughout. An older door cannot, and a protocol-older replacement keeps the stop-and-start path too: the successor a handover starts is the door's own installed binary, which need not be this launcher's.
          if (params.replace !== undefined && doorProtocol >= FRONT_DOOR_HANDOVER_PROTOCOL && ports.requestHandover !== undefined && ports.isFrontDoorSupervisor(supervisorPid)) {
            handOverAndAwait(supervisorPid, doorProtocol, params.replace, ports.requestHandover);
          } else {
            stopAndAwaitExit(
              supervisorPid,
              doorProtocol,
              params.replace ?? "protocol-older",
              `the front door (pid ${String(supervisorPid)}, protocol ${String(doorProtocol)}; this launcher speaks protocol ${String(FRONT_DOOR_PROTOCOL)}) was asked to be replaced and did not exit`,
            );
          }
          replaced = true;
          continue;
        }
        if (verdict.ok) {
          // The token is generated here, per launch: the registry entry is what the door's listeners check requests against, and a fresh launch invalidates nothing (its entry is added alongside the live ones).
          const token = randomUUID();
          writeFrontDoorSession(ports.fs, paths.frontdoorSessionsDir, { pid: params.launcherPid, startedAt: ports.now(), token, supervisorPid, ...recordOf(params.session) });
          return { port: state.port, connectPort: state.connectPort, token, supervisorPid };
        }
        lastRejection = `the listener on 127.0.0.1:${String(state.port)} (recorded for pid ${String(supervisorPid)}) failed authentication: ${verdict.reason}`;
        if (spawned) {
          throw new FrontDoorStartError(`${lastRejection}; refusing to send this session's credentials to it. Daemon log: ${paths.frontdoorLogPath}`);
        }
        if (ports.isFrontDoorSupervisor(supervisorPid)) {
          const stranded = liveSessionsOn(supervisorPid);
          if (params.replace !== undefined && !replaced) {
            // An explicit replace is the deliberate way to retire a door that is not answering, which is what a busy-door refusal tells the user to run: it must not be refused for the same reason.
            stopAndAwaitExit(supervisorPid, doorProtocol, "probe-failed-restart", `the front door (pid ${String(supervisorPid)}) stopped answering and did not exit when asked to`);
            replaced = true;
            continue;
          }
          if (stranded > 0) {
            // A miss is what a busy door looks like, and this door has live sessions that retiring it would cut off (every connection and Remote Control stream drops), so it is waited on until this launch's own deadline and never signalled. Retiring on a miss turned a machine under load into a front door replaced again and again.
            busyDoor = { pid: supervisorPid, sessions: stranded };
          } else {
            // This tool's own door that no longer answers and holds no live session: leaving it running makes the replacement move every sticky port (the headroom allowlist then has to be rewritten for the moved direct origin before a provider launch through headroom can proceed) and strands whatever sessions still point at it. It is retired first, so the replacement binds the same ports. A pid that is not a front-door supervisor is only distrusted, never signalled.
            stopAndAwaitExit(supervisorPid, doorProtocol, "probe-failed-idle", `the front door (pid ${String(supervisorPid)}) stopped answering and did not exit when asked to`);
            continue;
          }
        } else {
          distrusted.add(supervisorPid);
          continue;
        }
      }
      if (state?.lastError !== undefined) {
        throw new FrontDoorStartError(`the front door reported a fatal error and is not serving: ${state.lastError} (daemon log: ${paths.frontdoorLogPath})`);
      }
    } else if (!spawned) {
      ports.fs.mkdirp(paths.frontdoorDir);
      const created = ports.fs.writeFileExclusive(paths.frontdoorLockFile, `${JSON.stringify({ pid: params.launcherPid, at: ports.now() } satisfies HeadroomLock)}\n`);
      if (created) {
        ports.spawnSupervisor(paths);
        spawned = true;
      } else {
        const lock = readStartLock(ports.fs, paths.frontdoorLockFile);
        if (lock === undefined || !ports.isRunning(lock.pid)) {
          // A dead holder's lock is litter from a launcher that died before its supervisor could clear it.
          ports.fs.removeRecursive(paths.frontdoorLockFile);
          continue;
        }
      }
    }

    if (ports.now() >= deadline) {
      const lastError = state?.lastError;
      throw new FrontDoorStartError(
        `the front door did not become ready within ${String(deadline - startedAt)}ms` +
          (lastError === undefined ? "" : ` (last error: ${lastError})`) +
          (lastRejection === undefined ? "" : ` (${lastRejection})`) +
          (busyDoor === undefined
            ? ""
            : `. It was not replaced because ${String(busyDoor.sessions)} live session(s) are using it and would lose their connections; run \`agent-shim frontdoor restart\` to replace it deliberately`) +
          `. Daemon log: ${paths.frontdoorLogPath}`,
      );
    }
    ports.sleep(FRONTDOOR_LAUNCHER_POLL_MS);
  }
}

/** The outcome of `restartFrontDoor`: `not-running` when no door was serving (nothing is started: a door exists only for sessions that need one), else the pid replaced and the pid now serving. */
export type RestartFrontDoorResult = { readonly action: "not-running" } | { readonly action: "restarted"; readonly previousPid: number; readonly pid: number };

export type StartFrontDoorResult = { readonly action: "already-running"; readonly pid: number } | { readonly action: "started"; readonly pid: number };

/**
 * Starts a front door when none is serving, exactly as a launch's own lazy start would, without spawning a `claude` process: the one gap `restartFrontDoor` leaves, since it is deliberately a no-op with nothing already running. Attaches to an existing, healthy door rather than starting a second one. The watchdog that notices a dead supervisor calls this, not `restartFrontDoor`.
 */
export function startFrontDoor(params: { readonly paths: LayoutPaths; readonly pid: number; readonly ports: EnsureFrontDoorPorts }): StartFrontDoorResult {
  const { paths, ports } = params;
  const previousPid = readFrontDoorState(ports.fs, paths.frontdoorStateFile)?.supervisorPid;
  if (previousPid !== undefined && ports.isRunning(previousPid)) {
    return { action: "already-running", pid: previousPid };
  }
  try {
    ensureFrontDoor({ paths, launcherPid: params.pid, ports });
  } finally {
    removeFrontDoorSession(ports.fs, paths.frontdoorSessionsDir, params.pid);
  }
  const pid = readFrontDoorState(ports.fs, paths.frontdoorStateFile)?.supervisorPid;
  if (pid === undefined) {
    throw new FrontDoorStartError(`the front door was started but its state records no supervisor. Daemon log: ${paths.frontdoorLogPath}`);
  }
  return { action: "started", pid };
}

/**
 * Replaces the serving front door in place, and the session registry is on disk, so every session already running reaches the new door on its next request. A door that can hand its listeners over (protocol `FRONT_DOOR_HANDOVER_PROTOCOL` or later, on a platform that can deliver the request) starts its successor from the installed binary itself and passes it the listening sockets, so the sticky addresses never stop accepting; an older door is asked to exit and a fresh one binds the same sticky ports once it has let them go, and connections made in between are refused. Either way the old door drains (see `FrontDoorSupervisorPorts.retire`): tunnels and responses already open finish on it, while the sessions it terminates, Remote Control attachments among them, reconnect to the new door and resume from their persisted cursors. A door from before the drain exits at once and drops everything it carried.
 *
 * Nothing is started when no door is serving. The restart's own registry entry is removed again before returning, so it never keeps the new door awake.
 */
export function restartFrontDoor(params: { readonly paths: LayoutPaths; readonly pid: number; readonly reason: RequestedReplacementReason; readonly ports: EnsureFrontDoorPorts }): RestartFrontDoorResult {
  const { paths, ports } = params;
  const previousPid = readFrontDoorState(ports.fs, paths.frontdoorStateFile)?.supervisorPid;
  if (previousPid === undefined || !ports.isRunning(previousPid)) {
    return { action: "not-running" };
  }
  try {
    ensureFrontDoor({ paths, launcherPid: params.pid, replace: params.reason, ports });
  } finally {
    removeFrontDoorSession(ports.fs, paths.frontdoorSessionsDir, params.pid);
  }
  const pid = readFrontDoorState(ports.fs, paths.frontdoorStateFile)?.supervisorPid;
  if (pid === undefined) {
    throw new FrontDoorStartError(`the front door was replaced but its state records no supervisor. Daemon log: ${paths.frontdoorLogPath}`);
  }
  return { action: "restarted", previousPid, pid };
}
