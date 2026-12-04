import { rcControllersOf } from "../rcControlGrants";
import type { IdentityGrant } from "../identityGrants";
import { MIRROR_MAX_CONSECUTIVE_FAILURES, createRcPendingClaims, startRcMirror, type RcMirror, type RcPendingClaims } from "./rcMirrorRelay";
import { RcUpstreamMalformed, createRcUpstreamWorker, type RcUpstreamPorts, type RcUpstreamWorker } from "./rcUpstreamWorker";

/** The identities the hub reads grants from: the same shape `rcControllersOf` takes. */
export type RcHubIdentity = Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[] }>;

/** What a login's bearer and the client headers the upstream expects look like for one controller. Undefined when the controller's login cannot be read right now, so no mirror is made under it. */
interface RcControllerHeaders {
  readonly login: Readonly<Record<string, string>>;
  readonly client: Readonly<Record<string, string>>;
}

/** Everything the hub needs, injected so it runs against fakes. */
export interface RcMirrorHubDeps {
  readonly identities: () => readonly RcHubIdentity[];
  /** The headers of `identityId`'s own login, read without blocking the door's event loop. */
  readonly controllerHeaders: (identityId: string) => Promise<RcControllerHeaders | undefined>;
  readonly ports: RcUpstreamPorts;
  /** Delivers one client event, as a controller's web client sent it, to the session. */
  readonly injectClientEvent: (sessionId: string, payload: Readonly<Record<string, unknown>>) => void;
  readonly sleep: (ms: number) => Promise<void>;
  readonly retryMs: number;
  readonly log?: (line: string) => void;
  /** Builds the worker client for one controller; defaults to the real one over `ports`. */
  readonly workerFor?: (headers: RcControllerHeaders) => RcUpstreamWorker;
}

/** The three facts about a self-hosted session the hub reacts to. */
export interface RcMirrorHub {
  /** A session came up on the door under `identityId`: mirror it to every identity that grants `identityId` remote-control. */
  readonly sessionStarted: (sessionId: string, identityId: string, title: string | undefined) => void;
  /** The session's own worker produced one event: relay it to every live mirror, ending those whose grant has been revoked. */
  readonly workerEvent: (sessionId: string, payload: Readonly<Record<string, unknown>>) => void;
  /** The session ended: stop and archive its mirrors. */
  readonly sessionEnded: (sessionId: string) => void;
}

interface LiveMirror {
  readonly controllerId: string;
  readonly mirrorSessionId: string;
  readonly worker: RcUpstreamWorker;
  readonly relay: RcMirror;
}

interface HubSession {
  readonly identityId: string;
  readonly claims: RcPendingClaims;
  readonly listeners: Set<(payload: Readonly<Record<string, unknown>>) => void>;
  readonly mirrors: Map<string, LiveMirror>;
  /** Controllers whose mirror is being set up, so a second event cannot start a duplicate. */
  readonly pending: Set<string>;
  /** Controllers whose mirror the hub has given up on for this session (a terminal failure, or too many failed attempts to open one): no later event reopens it, so a failing upstream is not asked again on every event. A controller leaving the grants clears its entry, so a fresh grant starts afresh. */
  readonly failed: Set<string>;
  /** Consecutive failed attempts to open a mirror, per controller; cleared by a success. */
  readonly openFailures: Map<string, number>;
  ended: boolean;
}

/**
 * Mirrors each self-hosted session to a session of its own under every login that granted its identity `remote-control`, so a person signed in as that login drives the session from claude.ai. A mirror is a session created under the controller's login, relayed by `startRcMirror`; the first answer to a pending permission wins across every view because they share one claim set. A revoked grant ends and archives that controller's mirror on the session's next event, and the session ending archives them all. A mirror the relay gives up on is archived and, like one its web client ended or one that failed to open too many times in a row, is not reopened for that session unless the grant is revoked and made afresh.
 */
export function createRcMirrorHub(deps: RcMirrorHubDeps): RcMirrorHub {
  const sessions = new Map<string, HubSession>();
  // Read through a call: the flag changes across the awaits below, which narrowing on the property would not see.
  const isEnded = (session: HubSession): boolean => session.ended;

  const stopMirror = async (mirror: LiveMirror): Promise<void> => {
    mirror.relay.stop();
    await mirror.worker.archive(mirror.mirrorSessionId).catch((error: unknown) => {
      deps.log?.(`rc mirror ${mirror.mirrorSessionId}: archiving failed: ${error instanceof Error ? error.message : String(error)}`);
    });
  };

  const openMirror = async (sessionId: string, session: HubSession, controllerId: string, title: string | undefined): Promise<void> => {
    session.pending.add(controllerId);
    try {
      const headers = await deps.controllerHeaders(controllerId);
      if (headers === undefined || isEnded(session)) {
        return;
      }
      const worker = deps.workerFor === undefined ? createRcUpstreamWorker(deps.ports, headers.login, headers.client) : deps.workerFor(headers);
      const mirrorSessionId = await worker.create(title ?? "agent-shim mirror");
      const relay = startRcMirror({
        worker,
        mirrorSessionId,
        claims: session.claims,
        sleep: deps.sleep,
        retryMs: deps.retryMs,
        ...(deps.log === undefined ? {} : { log: deps.log }),
        local: {
          subscribeWorkerEvents: (listener) => {
            session.listeners.add(listener);
            return () => {
              session.listeners.delete(listener);
            };
          },
          injectClientEvent: (payload) => {
            deps.injectClientEvent(sessionId, payload);
          },
        },
      });
      const mirror: LiveMirror = { controllerId, mirrorSessionId, worker, relay };
      if (isEnded(session)) {
        await stopMirror(mirror);
        return;
      }
      session.mirrors.set(controllerId, mirror);
      session.openFailures.delete(controllerId);
      void relay.done.then((end) => {
        if (session.mirrors.get(controllerId) === mirror) {
          session.mirrors.delete(controllerId);
        }
        // Only the hub's own stop ends a mirror as "stopped". An upstream end (its web client archived it) or a give-up is final for this session: reopening on the next event would create a session the controller just ended, or one the upstream keeps refusing.
        if (end !== "stopped") {
          session.failed.add(controllerId);
        }
        if (end === "gave-up") {
          void stopMirror(mirror);
        }
      });
      deps.log?.(`rc mirror ${mirrorSessionId}: relaying session ${sessionId} to a controller's login`);
    } catch (error) {
      const failures = (session.openFailures.get(controllerId) ?? 0) + 1;
      session.openFailures.set(controllerId, failures);
      deps.log?.(`rc mirror for session ${sessionId}: could not be opened: ${error instanceof Error ? error.message : String(error)}`);
      if (error instanceof RcUpstreamMalformed || failures >= MIRROR_MAX_CONSECUTIVE_FAILURES) {
        session.failed.add(controllerId);
        deps.log?.(`rc mirror for session ${sessionId}: gave up opening one for a controller's login`);
      }
    } finally {
      session.pending.delete(controllerId);
    }
  };

  /** Brings the session's mirrors in line with the grants as they stand now: opens one per controller lacking one, ends those whose grant is gone. */
  const reconcile = (sessionId: string, session: HubSession, title: string | undefined): void => {
    const controllers = rcControllersOf(deps.identities(), session.identityId, sessionId).map((controller) => controller.identityId);
    for (const [controllerId, mirror] of [...session.mirrors]) {
      if (!controllers.includes(controllerId)) {
        session.mirrors.delete(controllerId);
        void stopMirror(mirror);
      }
    }
    for (const controllerId of [...session.failed, ...session.openFailures.keys()]) {
      if (!controllers.includes(controllerId)) {
        session.failed.delete(controllerId);
        session.openFailures.delete(controllerId);
      }
    }
    for (const controllerId of controllers) {
      if (!session.mirrors.has(controllerId) && !session.pending.has(controllerId) && !session.failed.has(controllerId)) {
        void openMirror(sessionId, session, controllerId, title);
      }
    }
  };

  return {
    sessionStarted: (sessionId, identityId, title) => {
      const session: HubSession = { identityId, claims: createRcPendingClaims(), listeners: new Set(), mirrors: new Map(), pending: new Set(), failed: new Set(), openFailures: new Map(), ended: false };
      sessions.set(sessionId, session);
      reconcile(sessionId, session, title);
    },
    workerEvent: (sessionId, payload) => {
      const session = sessions.get(sessionId);
      if (session === undefined) {
        return;
      }
      for (const listener of [...session.listeners]) {
        listener(payload);
      }
      reconcile(sessionId, session, undefined);
    },
    sessionEnded: (sessionId) => {
      const session = sessions.get(sessionId);
      if (session === undefined) {
        return;
      }
      session.ended = true;
      sessions.delete(sessionId);
      for (const mirror of session.mirrors.values()) {
        void stopMirror(mirror);
      }
      session.mirrors.clear();
    },
  };
}
