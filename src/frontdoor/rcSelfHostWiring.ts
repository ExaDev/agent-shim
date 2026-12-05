import { randomBytes, randomUUID } from "node:crypto";

import { realFarmFs } from "../realPorts";
import type { LayoutPaths } from "../paths";
import { parentTable, peerProcessOf } from "./peerProcess";
import { MINTED_TOKEN_RANDOM_BYTES } from "./rcCommands";
import type { LenderLoginPorts } from "../lenderLogin";
import { createRealRcMirrorHub } from "./rcMirrorWiring";
import { RC_MIRROR_SHUTDOWN_BUDGET_MS, stopMirrorsWithin } from "./rcMirrorShutdown";
import { createRcTapMirror, type RcTapMirror } from "./rcTapMirror";
import type { RcSessionTrackerDeps } from "./rcSessions";
import { injectRcClientPayload, type RcControlRequestDeps } from "./rcWrites";
import { createRcSelfHostSurface } from "./rcSelfHost";
import { createRcSelfHostLaunchCheck, type RcSelfHostLaunchCheck } from "./rcSelfHostLaunches";
import { backfillRcSelfHostIdentity, readRcSelfHostRecord } from "./rcSelfHostMint";
import { rcWebFetchAllowsPrivateFromEnv, realRcWebFetch } from "./rcWebFetch";
import type { FrontDoorLaunch } from "./state";

/**
 * The door's real wiring of the self-hosted mode's ownership decisions: the launch check over the door's own files and the process table, for the door process `doorPid`. The minted record is read fresh on every call, so a re-mint applies without a restart.
 */
function realRcSelfHostLaunchCheck(paths: LayoutPaths, doorPid: number): RcSelfHostLaunchCheck {
  return createRcSelfHostLaunchCheck({ fs: realFarmFs, sessionsDir: paths.frontdoorSessionsDir, launchesDir: paths.launchesDir, identitiesDir: paths.identitiesDir, mintedRecord: () => readRcSelfHostRecord(realFarmFs, paths.frontdoorDir), peerProcessOf, parentTable, doorPid });
}

/**
 * Attributes a mint from before the record named its identity to the identity holding its credential, so existing users keep their native sessions, and logs what it did through `log`. Only a mint no single identity holds is left, which makes the door refuse every launch's calls on the intercepted hosts until the identity is minted again.
 */
export function attributeRcSelfHostMint(paths: LayoutPaths, log: (line: string) => void): void {
  const backfill = backfillRcSelfHostIdentity(realFarmFs, paths.identitiesDir, paths.frontdoorDir);
  if (backfill.kind === "backfilled") {
    log(`self-hosted Remote Control surface: recorded the minted credential's identity (${backfill.identityId}), which the mint predated recording`);
  } else if (backfill.kind === "unmatched") {
    log(`self-hosted Remote Control surface: the minted credential names no identity and ${String(backfill.holders)} identities hold it, so no launch can be told apart from it and every launch's calls on the intercepted hosts are refused until the identity is minted again (agent-shim frontdoor rc selfhost mint <identity>)`);
  }
}

/**
 * The served self-hosted Remote Control surface of one door process, in memory only, with the real launch check its ownership decisions rest on. Its route rides the route resolver (so its exchanges are observed by the tracker exactly as the real host's are), and its local answers ride the connect surface's config.
 */
export function createRealRcSelfHostSurface(paths: LayoutPaths, doorPid: number, env: Readonly<Record<string, string | undefined>>, launchVersionOf: (launch: Readonly<FrontDoorLaunch>) => string | undefined, log: (line: string) => void, loginPorts: LenderLoginPorts): ReturnType<typeof createRcSelfHostSurface> & Readonly<{ stopMirrors: () => Promise<void> }> {
  const ownership = realRcSelfHostLaunchCheck(paths, doorPid);
  // The hub's delivery target is the surface it observes, so the surface is reached through a late binding.
  const deliver: { current: ((sessionId: string, payload: Readonly<Record<string, unknown>>) => void) | undefined } = { current: undefined };
  const observer = createRealRcMirrorHub(paths, loginPorts, (sessionId, payload) => {
    deliver.current?.(sessionId, payload);
  }, log);
  const surface = createRcSelfHostSurface({
    now: () => Date.now(),
    newUuid: randomUUID,
    randomToken: () => randomBytes(MINTED_TOKEN_RANDOM_BYTES).toString("base64url"),
    credentialRecord: () => readRcSelfHostRecord(realFarmFs, paths.frontdoorDir),
    webFetch: realRcWebFetch({ allowPrivate: rcWebFetchAllowsPrivateFromEnv(env) }),
    ownsLaunch: ownership.ownsLaunch,
    ownsPeer: ownership.ownsPeer,
    launchVersionOf,
    log,
    observer,
  });
  deliver.current = (sessionId, payload) => {
    surface.injectClientEvent(sessionId, payload);
  };
  return { ...surface, stopMirrors: observer.stopAll };
}

/** The tap mirror, plus the late binding of the door's client-half writer: the tracker that feeds the mirror is built before the dial that writes back, so the writer is supplied once the dial exists. */
export interface RealRcTapMirror extends RcTapMirror {
  /** The tracker's dependencies with the mirror fed from them: its transitions reach the mirror after the caller's own sink, and its worker events are the mirror's input. */
  readonly tapping: (deps: RcSessionTrackerDeps) => RcSessionTrackerDeps;
  /** Supplies the door's client-half writer and returns it unchanged, so the same dependencies serve the door's own writes. */
  readonly bind: <T extends RcControlRequestDeps & Readonly<{ completePending: (sessionId: string, requestId: string) => void }>>(deps: T) => T;
}

const SESSION_ID_FIELD = "session_id";

/** The request id a relayed `control_response` answers, which the protocol nests inside `response`. */
function answeredRequestIdOf(payload: Readonly<Record<string, unknown>>): string | undefined {
  const response = payload.response;
  if (typeof response !== "object" || response === null || !("request_id" in response)) {
    return undefined;
  }
  return typeof response.request_id === "string" ? response.request_id : undefined;
}

/**
 * The cross-login Remote Control mirror for sessions on a real login, wired to this machine. A controller's web client event is written into the session through the door's own client half, the write `frontdoor rc send` makes, so it reaches the worker as a peer message and a slash command in it is not run (docs/claude-code-service-contracts.md records this).
 */
export function createRealRcTapMirror(paths: LayoutPaths, loginPorts: LenderLoginPorts, log: (line: string) => void): RealRcTapMirror {
  let deps: (RcControlRequestDeps & Readonly<{ completePending: (sessionId: string, requestId: string) => void }>) | undefined;
  const inject = (sessionId: string, payload: Readonly<Record<string, unknown>>): void => {
    const bound = deps;
    if (bound === undefined) {
      log(`rc tap mirror: a controller's event for ${sessionId} arrived before the door's client half was ready`);
      return;
    }
    // The controller's client addressed the event to its mirror session; the session it belongs to is this one.
    const addressed = SESSION_ID_FIELD in payload ? { ...payload, [SESSION_ID_FIELD]: sessionId } : { ...payload };
    void injectRcClientPayload(bound, sessionId, addressed).then((result) => {
      if (!result.ok) {
        log(`rc tap mirror: delivering a controller's event to ${sessionId} failed: ${result.message}`);
        return;
      }
      const requestId = answeredRequestIdOf(payload);
      if (payload.type === "control_response" && requestId !== undefined) {
        bound.completePending(sessionId, requestId);
      }
    });
  };
  const mirror = createRcTapMirror(createRealRcMirrorHub(paths, loginPorts, inject, log));
  return {
    ...mirror,
    tapping: (trackerDeps) => ({
      ...trackerDeps,
      onTransition: (transition) => {
        trackerDeps.onTransition?.(transition);
        mirror.transition(transition);
      },
      onWorkerEvent: mirror.workerEvent,
    }),
    bind: (next) => {
      deps = next;
      return next;
    },
  };
}

/** Stops the door's mirrors (each stop undefined where the door has none of that kind) within `RC_MIRROR_SHUTDOWN_BUDGET_MS`. */
export async function stopRcMirrors(stops: readonly (Promise<void> | undefined)[]): Promise<void> {
  await stopMirrorsWithin(stops.filter((stop) => stop !== undefined), RC_MIRROR_SHUTDOWN_BUDGET_MS);
}
