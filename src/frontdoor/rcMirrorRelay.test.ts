import { describe, expect, it } from "vitest";

import { MIRROR_MAX_BACKOFF_MS, MIRROR_MAX_CONSECUTIVE_FAILURES, createRcPendingClaims, startRcMirror, type RcMirrorLocal } from "./rcMirrorRelay";
import { RcUpstreamMalformed, RcUpstreamRefused, RcUpstreamThrottled, type RcUpstreamWorker, type RcWorkerBridge, type RcWorkerClientEvent } from "./rcUpstreamWorker";

const BRIDGE: RcWorkerBridge = { workerJwt: "jwt", workerEpoch: 1, expiresInSeconds: 3600 };
const RETRY_MS = 5;
const SETTLE_FACTOR = 10;
const UNAUTHORIZED = 401;
const CONFLICT = 409;

interface Harness {
  readonly posted: Record<string, unknown>[];
  readonly acked: string[];
  readonly injected: Record<string, unknown>[];
  readonly bridges: () => number;
  readonly emitWorker: (payload: Record<string, unknown>) => void;
  readonly worker: RcUpstreamWorker;
  readonly local: RcMirrorLocal;
}

/** A worker whose read stream delivers each scripted batch of client events in turn, then fails with the scripted refusal (or ends) until the script is exhausted. */
function harness(script: readonly (readonly RcWorkerClientEvent[] | RcUpstreamRefused)[]): Harness {
  const posted: Record<string, unknown>[] = [];
  const acked: string[] = [];
  const injected: Record<string, unknown>[] = [];
  const listeners = new Set<(payload: Readonly<Record<string, unknown>>) => void>();
  let bridges = 0;
  let step = 0;
  const worker: RcUpstreamWorker = {
    create: async () => Promise.resolve("mirror"),
    bridge: async () => {
      bridges += 1;
      return Promise.resolve(BRIDGE);
    },
    putWorker: async () => Promise.resolve(),
    postEvents: async (_session, _bridge, events) => {
      posted.push(...events.map((event) => event.payload as Record<string, unknown>));
      return Promise.resolve();
    },
    postDelivery: async (_session, _bridge, ids) => {
      acked.push(...ids);
      return Promise.resolve();
    },
    heartbeat: async () => Promise.resolve(1),
    readClientEvents: async (_session, _bridge, _from, onEvent, signal) => {
      const next = script[step];
      step += 1;
      if (next === undefined) {
        await new Promise<void>((resolve) => {
          signal.addEventListener("abort", () => {
            resolve();
          });
        });
        return;
      }
      if (next instanceof RcUpstreamRefused) {
        throw next;
      }
      next.forEach(onEvent);
      return Promise.resolve();
    },
    archive: async () => Promise.resolve(),
    retitle: async () => Promise.resolve(),
  };
  const local: RcMirrorLocal = {
    subscribeWorkerEvents: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    injectClientEvent: (payload) => {
      injected.push(payload);
    },
  };
  return {
    posted,
    acked,
    injected,
    bridges: () => bridges,
    emitWorker: (payload) => {
      listeners.forEach((listener) => {
        listener(payload);
      });
    },
    worker,
    local,
  };
}

const event = (eventId: string, sequenceNum: number, payload: Record<string, unknown>): RcWorkerClientEvent => ({ eventId, sequenceNum, eventType: "user", payload });

async function settle(): Promise<void> {
  await new Promise<void>((resolve) => {
    setTimeout(resolve, RETRY_MS * SETTLE_FACTOR);
  });
}

describe("startRcMirror", () => {
  it("delivers each client event to the session once, acknowledges it, and posts the session's worker events to the mirror", async () => {
    const h = harness([[event("e1", 1, { type: "user", uuid: "u1" }), event("e2", 2, { type: "user", uuid: "u1" })]]);
    const mirror = startRcMirror({ worker: h.worker, mirrorSessionId: "mirror", local: h.local, claims: createRcPendingClaims(), sleep: async () => Promise.resolve(), retryMs: RETRY_MS, });
    h.emitWorker({ type: "assistant", uuid: "a1" });
    await settle();
    mirror.stop();
    await mirror.done;
    expect(h.injected).toEqual([{ type: "user", uuid: "u1" }]);
    expect(h.acked).toEqual(["e1", "e2"]);
    expect(h.posted).toEqual([{ type: "assistant", uuid: "a1" }]);
  });

  it("lets only the first answer to a pending request through, whichever view gave it", async () => {
    const claims = createRcPendingClaims();
    expect(claims.claim("req-1")).toBe(true);
    const h = harness([[event("e1", 1, { type: "control_response", response: { subtype: "success", request_id: "req-1" } }), event("e2", 2, { type: "control_response", response: { subtype: "success", request_id: "req-2" } })]]);
    const mirror = startRcMirror({ worker: h.worker, mirrorSessionId: "mirror", local: h.local, claims, sleep: async () => Promise.resolve(), retryMs: RETRY_MS });
    await settle();
    mirror.stop();
    await mirror.done;
    expect(h.injected.map((payload) => (payload.response as { request_id: string }).request_id)).toEqual(["req-2"]);
  });

  it("bridges again after a refused JWT and ends when the mirror session ends upstream", async () => {
    const h = harness([new RcUpstreamRefused("unauthorized", UNAUTHORIZED), [event("e1", 1, { type: "user", uuid: "u1" })], new RcUpstreamRefused("session-ended", CONFLICT)]);
    const mirror = startRcMirror({ worker: h.worker, mirrorSessionId: "mirror", local: h.local, claims: createRcPendingClaims(), sleep: async () => Promise.resolve(), retryMs: RETRY_MS });
    await mirror.done;
    expect(h.bridges()).toBe(2);
    expect(h.injected).toEqual([{ type: "user", uuid: "u1" }]);
  });

  describe("when the upstream fails", () => {
    interface Scripted {
      readonly worker: RcUpstreamWorker;
      readonly local: RcMirrorLocal;
      readonly sleeps: number[];
      readonly logs: string[];
      readonly bridgeCalls: () => number;
    }

    /** A worker whose bridge fails per `bridges` (then succeeds) and whose read stream does per `reads` (then waits for abort), recording every wait the relay asks for. */
    function scripted(bridges: readonly Error[], reads: readonly (readonly RcWorkerClientEvent[] | Error)[]): Scripted {
      const sleeps: number[] = [];
      const logs: string[] = [];
      let bridgeCalls = 0;
      let readCalls = 0;
      const worker: RcUpstreamWorker = {
        create: async () => Promise.resolve("mirror"),
        bridge: async () => {
          const failure = bridges[bridgeCalls];
          bridgeCalls += 1;
          if (failure !== undefined) {
            throw failure;
          }
          return Promise.resolve(BRIDGE);
        },
        putWorker: async () => Promise.resolve(),
        postEvents: async () => Promise.resolve(),
        postDelivery: async () => Promise.resolve(),
        heartbeat: async () => Promise.resolve(1),
        readClientEvents: async (_session, _bridge, _from, onEvent, signal) => {
          const next = reads[readCalls];
          readCalls += 1;
          if (next === undefined) {
            await new Promise<void>((resolve) => {
              signal.addEventListener("abort", () => {
                resolve();
              });
            });
            return;
          }
          if (next instanceof Error) {
            throw next;
          }
          next.forEach(onEvent);
          return Promise.resolve();
        },
        archive: async () => Promise.resolve(),
        retitle: async () => Promise.resolve(),
      };
      const local: RcMirrorLocal = { subscribeWorkerEvents: () => () => undefined, injectClientEvent: () => undefined };
      return { worker, local, sleeps, logs, bridgeCalls: () => bridgeCalls };
    }

    const run = (s: Scripted, retryMs = RETRY_MS): ReturnType<typeof startRcMirror> =>
      startRcMirror({
        worker: s.worker,
        mirrorSessionId: "mirror",
        local: s.local,
        claims: createRcPendingClaims(),
        sleep: async (ms) => {
          s.sleeps.push(ms);
          return Promise.resolve();
        },
        retryMs,
        log: (line) => {
          s.logs.push(line);
        },
      });

    it("gives up at once on a bridge answer missing the protocol's fields, logging it once and never retrying", async () => {
      const s = scripted([new RcUpstreamMalformed("a bridge without a worker JWT, epoch and expiry")], []);
      expect(await run(s).done).toBe("gave-up");
      expect(s.bridgeCalls()).toBe(1);
      expect(s.sleeps).toEqual([]);
      expect(s.logs).toHaveLength(1);
    });

    it("doubles the wait after each throttle and gives up once the failures in a row reach the limit", async () => {
      const s = scripted(
        Array.from({ length: MIRROR_MAX_CONSECUTIVE_FAILURES + 2 }, () => new RcUpstreamThrottled(undefined)),
        [],
      );
      expect(await run(s).done).toBe("gave-up");
      expect(s.bridgeCalls()).toBe(MIRROR_MAX_CONSECUTIVE_FAILURES);
      expect(s.sleeps).toEqual(Array.from({ length: MIRROR_MAX_CONSECUTIVE_FAILURES - 1 }, (_unused, index) => RETRY_MS * 2 ** index));
    });

    it("waits at least as long as a Retry-After names, and never longer than the cap", async () => {
      const named = 30;
      const msPerSecond = 1000;
      const s = scripted([new RcUpstreamThrottled(named), new RcUpstreamThrottled(MIRROR_MAX_BACKOFF_MS)], [new RcUpstreamRefused("session-ended", CONFLICT)]);
      expect(await run(s).done).toBe("ended-upstream");
      expect(s.sleeps).toEqual([named * msPerSecond, MIRROR_MAX_BACKOFF_MS]);
    });

    it("caps the exponential wait however many failures have built up", async () => {
      const s = scripted(
        Array.from({ length: MIRROR_MAX_CONSECUTIVE_FAILURES }, () => new Error("the upstream answered 500 to bridging a session")),
        [],
      );
      await run(s, MIRROR_MAX_BACKOFF_MS / 2).done;
      expect(Math.max(...s.sleeps)).toBe(MIRROR_MAX_BACKOFF_MS);
    });

    it("counts only failures in a row: reading an event, or a stream that ends cleanly, starts the count again", async () => {
      const failed = new Error("the upstream answered 500 to bridging a session");
      const s = scripted([failed, failed, failed], [[event("e1", 1, { type: "user", uuid: "u1" })], failed, failed, failed, new RcUpstreamRefused("session-ended", CONFLICT)]);
      expect(await run(s).done).toBe("ended-upstream");
      const doubled = (failures: number): number => RETRY_MS * 2 ** failures;
      expect(s.sleeps).toEqual([doubled(0), doubled(1), doubled(2), RETRY_MS, doubled(0), doubled(1), doubled(2)]);
    });
  });
});
