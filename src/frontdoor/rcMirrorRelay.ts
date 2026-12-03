import { RcUpstreamRefused, type RcUpstreamWorker, type RcWorkerBridge, type RcWorkerClientEvent } from "./rcUpstreamWorker";

/** The session the relay mirrors, as the door serves it: what its own worker produces, and the way to deliver a client event to it as its client half would. */
export interface RcMirrorLocal {
  /** Told every payload the session's own worker produces (assistant and user messages, results, control requests), in order. Returns the function that detaches. */
  readonly subscribeWorkerEvents: (listener: (payload: Readonly<Record<string, unknown>>) => void) => () => void;
  /** Delivers one client event to the session. */
  readonly injectClientEvent: (payload: Readonly<Record<string, unknown>>) => void;
}

/**
 * The answers already given to the session's pending control requests, shared by every view of one session (its own and each mirror), so the first answer to a request is the only one delivered: a permission answered in one view must not be answered again from another.
 */
export interface RcPendingClaims {
  /** Records `requestId` as answered and returns true when this is the first answer; false for every later one. */
  readonly claim: (requestId: string) => boolean;
}

export function createRcPendingClaims(): RcPendingClaims {
  const answered = new Set<string>();
  return {
    claim: (requestId) => {
      if (answered.has(requestId)) {
        return false;
      }
      answered.add(requestId);
      return true;
    },
  };
}

/** Everything one mirror needs, injected so it runs against fakes. */
export interface RcMirrorDeps {
  readonly worker: RcUpstreamWorker;
  /** The mirror session's id upstream, created under the controller's login. */
  readonly mirrorSessionId: string;
  readonly local: RcMirrorLocal;
  readonly claims: RcPendingClaims;
  readonly sleep: (ms: number) => Promise<void>;
  /** How long to wait before reopening a read stream that ended or failed. */
  readonly retryMs: number;
  readonly log?: (line: string) => void;
}

/** A running mirror. */
export interface RcMirror {
  /** Resolves once the mirror has ended: stopped, or its mirror session was ended upstream. */
  readonly done: Promise<void>;
  readonly stop: () => void;
}

const CONTROL_RESPONSE = "control_response";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** The request id a `control_response` payload answers, which the protocol nests inside `response`. */
function answeredRequestId(payload: Readonly<Record<string, unknown>>): string | undefined {
  const response = payload.response;
  const id = isRecord(response) ? response.request_id : undefined;
  return typeof id === "string" ? id : undefined;
}

/**
 * Relays one session to one mirror session upstream and back: everything the session's worker produces is posted to the mirror as the mirror's own worker, and every client event the mirror's web client sends is delivered to the session as that client's, once, with the first answer to a pending request the only one let through. A turn typed in the mirror's claude.ai therefore reaches the session as the web client sent it, rather than as a peer message.
 *
 * It runs until stopped or until the mirror session ends upstream. A refused JWT bridges again and carries on from the last sequence number read; any other failure of the read stream waits `retryMs` and reopens it the same way.
 */
export function startRcMirror(deps: RcMirrorDeps): RcMirror {
  const stopper = new AbortController();
  const delivered = new Set<string>();
  let lastSequenceNum: number | undefined;
  let bridge: RcWorkerBridge | undefined;
  let outbound: Promise<void> = Promise.resolve();
  // Read through a call: the loop's condition would otherwise narrow the flag as constant across its awaits.
  const stopped = (): boolean => stopper.signal.aborted;
  let markReady: () => void = () => undefined;
  // Worker events the session produces before the first bridge completes wait here rather than being lost.
  const ready = new Promise<void>((resolve) => {
    markReady = resolve;
  });

  const detach = deps.local.subscribeWorkerEvents((payload) => {
    outbound = outbound.then(async () => {
      await ready;
      const current = bridge;
      if (current === undefined || stopper.signal.aborted) {
        return;
      }
      try {
        await deps.worker.postEvents(deps.mirrorSessionId, current, [{ payload }]);
      } catch (error) {
        deps.log?.(`rc mirror ${deps.mirrorSessionId}: posting a worker event failed: ${error instanceof Error ? error.message : String(error)}`);
      }
    });
  });

  const admit = (event: RcWorkerClientEvent): boolean => {
    const uuid = event.payload.uuid;
    if (typeof uuid === "string") {
      if (delivered.has(uuid)) {
        return false;
      }
      delivered.add(uuid);
    }
    if (event.payload.type === CONTROL_RESPONSE) {
      const requestId = answeredRequestId(event.payload);
      return requestId === undefined || deps.claims.claim(requestId);
    }
    return true;
  };

  const run = async (): Promise<void> => {
    try {
      while (!stopper.signal.aborted) {
        try {
          bridge ??= await deps.worker.bridge(deps.mirrorSessionId);
          const current = bridge;
          markReady();
          await deps.worker.readClientEvents(
            deps.mirrorSessionId,
            current,
            lastSequenceNum,
            (event) => {
              lastSequenceNum = event.sequenceNum;
              const accept = admit(event);
              outbound = outbound.then(async () => {
                await deps.worker.postDelivery(deps.mirrorSessionId, current, [event.eventId]).catch(() => undefined);
              });
              if (accept) {
                deps.local.injectClientEvent(event.payload);
              }
            },
            stopper.signal,
          );
        } catch (error) {
          if (error instanceof RcUpstreamRefused && error.reason === "session-ended") {
            deps.log?.(`rc mirror ${deps.mirrorSessionId}: the mirror session ended upstream, so the relay ends`);
            return;
          }
          if (error instanceof RcUpstreamRefused) {
            bridge = undefined;
          }
          if (!stopped()) {
            deps.log?.(`rc mirror ${deps.mirrorSessionId}: the read stream ended: ${error instanceof Error ? error.message : String(error)}`);
          }
        }
        if (!stopped()) {
          await deps.sleep(deps.retryMs);
        }
      }
    } finally {
      detach();
    }
  };

  return {
    done: run(),
    stop: () => {
      stopper.abort();
    },
  };
}
