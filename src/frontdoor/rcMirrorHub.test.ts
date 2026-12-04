import { describe, expect, it } from "vitest";

import { MIRROR_MAX_CONSECUTIVE_FAILURES } from "./rcMirrorRelay";
import { createRcMirrorHub, type RcHubIdentity } from "./rcMirrorHub";
import { RcUpstreamMalformed, RcUpstreamRefused, type RcUpstreamPorts, type RcUpstreamWorker, type RcWorkerBridge } from "./rcUpstreamWorker";

const BRIDGE: RcWorkerBridge = { workerJwt: "jwt", workerEpoch: 1, expiresInSeconds: 3600 };
const RETRY_MS = 5;
const CONFLICT = 409;
const SETTLE_MS = 40;
const LATER_EVENTS = 3;
const NO_PORTS: RcUpstreamPorts = {
  request: async () => await Promise.reject(new Error("the hub must use the injected worker")),
  openStream: async () => await Promise.reject(new Error("the hub must use the injected worker")),
};

const settle = async (): Promise<void> => {
  await new Promise<void>((resolve) => {
    setTimeout(resolve, SETTLE_MS);
  });
};

interface Controller {
  readonly created: string[];
  readonly posted: Record<string, unknown>[];
  readonly archived: string[];
}

/** What the fake upstream does instead of succeeding: the error each call throws, when set. */
interface Failures {
  readonly create?: Error;
  readonly bridge?: Error;
  readonly read?: Error;
}

/** A fake upstream per controller: records what the hub did under that login, and keeps its read stream open until aborted. */
function fakeWorker(record: Controller, mirrorId: string, failures: Failures = {}): RcUpstreamWorker {
  return {
    create: async (title) => {
      record.created.push(title);
      if (failures.create !== undefined) {
        throw failures.create;
      }
      return await Promise.resolve(mirrorId);
    },
    bridge: async () => {
      if (failures.bridge !== undefined) {
        throw failures.bridge;
      }
      return await Promise.resolve(BRIDGE);
    },
    putWorker: async () => { await Promise.resolve(); },
    postEvents: async (_session, _bridge, events) => {
      for (const event of events) {
        const payload: unknown = event.payload;
        if (typeof payload === "object" && payload !== null) {
          record.posted.push(Object.fromEntries(Object.entries(payload)));
        }
      }
      await Promise.resolve();
    },
    postDelivery: async () => { await Promise.resolve(); },
    heartbeat: async () => await Promise.resolve(1),
    readClientEvents: async (_session, _bridge, _from, _onEvent, signal) => {
      if (failures.read !== undefined) {
        throw failures.read;
      }
      await new Promise<void>((_resolve, reject) => {
        signal.addEventListener("abort", () => {
          reject(new RcUpstreamRefused("session-ended", CONFLICT));
        });
      }); },
    archive: async (id) => {
      record.archived.push(id);
      await Promise.resolve();
    },
  };
}

function setup(initial: readonly RcHubIdentity[], failures: Failures = {}): { readonly identities: { current: readonly RcHubIdentity[] }; readonly byLogin: Map<string, Controller>; readonly hub: ReturnType<typeof createRcMirrorHub> } {
  const identities = { current: initial };
  const byLogin = new Map<string, Controller>();
  const hub = createRcMirrorHub({
    identities: () => identities.current,
    controllerHeaders: async (id) => await Promise.resolve({ login: { authorization: `Bearer ${id}` }, client: { "anthropic-version": "2023-06-01" } }),
    ports: NO_PORTS,
    injectClientEvent: () => {
      // Client events are not exercised here.
    },
    sleep: async () => { await Promise.resolve(); },
    retryMs: RETRY_MS,
    workerFor: (headers) => {
      const id = headers.login.authorization ?? "";
      const record = byLogin.get(id) ?? { created: [], posted: [], archived: [] };
      byLogin.set(id, record);
      return fakeWorker(record, `mirror-of-${id}`, failures);
    },
  });
  return { identities, byLogin, hub };
}

const grantTo = (to: string, sessions: "all" | readonly string[] = "all"): { to: string; features: readonly ["remote-control"]; sessions: "all" | readonly string[] } => ({ to, features: ["remote-control"], sessions });

describe("createRcMirrorHub", () => {
  it("mirrors a session to each identity that granted its identity remote-control, and relays its worker events", async () => {
    const { byLogin, hub } = setup([
      { id: "work", name: "work" },
      { id: "home", name: "home", grants: [grantTo("work")] },
      { id: "other", name: "other" },
    ]);
    hub.sessionStarted("cse_1", "work", "a title");
    await settle();
    hub.workerEvent("cse_1", { type: "assistant", uuid: "u1" });
    await settle();
    expect([...byLogin.keys()]).toEqual(["Bearer home"]);
    expect(byLogin.get("Bearer home")?.created).toEqual(["a title"]);
    expect(byLogin.get("Bearer home")?.posted).toEqual([{ type: "assistant", uuid: "u1" }]);
  });

  it("opens a mirror for a grant made after the session started, on the session's next event", async () => {
    const { identities, byLogin, hub } = setup([{ id: "work", name: "work" }, { id: "home", name: "home" }]);
    hub.sessionStarted("cse_1", "work", undefined);
    await settle();
    expect(byLogin.size).toBe(0);
    identities.current = [{ id: "work", name: "work" }, { id: "home", name: "home", grants: [grantTo("work")] }];
    hub.workerEvent("cse_1", { type: "assistant" });
    await settle();
    expect(byLogin.get("Bearer home")?.created).toHaveLength(1);
  });

  it("archives a controller's mirror once its grant is revoked, leaving other controllers' mirrors running", async () => {
    const { identities, byLogin, hub } = setup([
      { id: "work", name: "work" },
      { id: "home", name: "home", grants: [grantTo("work")] },
      { id: "away", name: "away", grants: [grantTo("work")] },
    ]);
    hub.sessionStarted("cse_1", "work", undefined);
    await settle();
    identities.current = [{ id: "work", name: "work" }, { id: "home", name: "home" }, { id: "away", name: "away", grants: [grantTo("work")] }];
    hub.workerEvent("cse_1", { type: "assistant" });
    await settle();
    expect(byLogin.get("Bearer home")?.archived).toEqual(["mirror-of-Bearer home"]);
    expect(byLogin.get("Bearer away")?.archived).toEqual([]);
  });

  it("archives every mirror when the session ends and relays nothing afterwards", async () => {
    const { byLogin, hub } = setup([{ id: "work", name: "work" }, { id: "home", name: "home", grants: [grantTo("work")] }]);
    hub.sessionStarted("cse_1", "work", undefined);
    await settle();
    hub.sessionEnded("cse_1");
    hub.workerEvent("cse_1", { type: "assistant" });
    await settle();
    expect(byLogin.get("Bearer home")?.archived).toEqual(["mirror-of-Bearer home"]);
    expect(byLogin.get("Bearer home")?.posted).toEqual([]);
  });

  describe("when the upstream refuses", () => {
    const granted: readonly RcHubIdentity[] = [{ id: "work", name: "work" }, { id: "home", name: "home", grants: [grantTo("work")] }];
    const events = async (hub: ReturnType<typeof createRcMirrorHub>, count: number): Promise<void> => {
      for (let index = 0; index < count; index += 1) {
        hub.workerEvent("cse_1", { type: "assistant", uuid: `u${String(index)}` });
        await settle();
      }
    };

    it("archives a mirror whose bridge answer is malformed and does not reopen it on the session's next events", async () => {
      const { byLogin, hub } = setup(granted, { bridge: new RcUpstreamMalformed("a bridge without a worker JWT, epoch and expiry") });
      hub.sessionStarted("cse_1", "work", undefined);
      await settle();
      await events(hub, LATER_EVENTS);
      expect(byLogin.get("Bearer home")?.created).toHaveLength(1);
      expect(byLogin.get("Bearer home")?.archived).toEqual(["mirror-of-Bearer home"]);
    });

    it("stops asking to create a mirror after the failures in a row reach the limit", async () => {
      const { byLogin, hub } = setup(granted, { create: new Error("the upstream answered 500 to creating a session") });
      hub.sessionStarted("cse_1", "work", undefined);
      await settle();
      await events(hub, MIRROR_MAX_CONSECUTIVE_FAILURES + LATER_EVENTS);
      expect(byLogin.get("Bearer home")?.created).toHaveLength(MIRROR_MAX_CONSECUTIVE_FAILURES);
    });

    it("does not recreate a mirror its web client ended upstream", async () => {
      const { byLogin, hub } = setup(granted, { read: new RcUpstreamRefused("session-ended", CONFLICT) });
      hub.sessionStarted("cse_1", "work", undefined);
      await settle();
      await events(hub, LATER_EVENTS);
      expect(byLogin.get("Bearer home")?.created).toHaveLength(1);
    });

    it("tries again once the grant has been revoked and made afresh", async () => {
      const { identities, byLogin, hub } = setup(granted, { bridge: new RcUpstreamMalformed("a bridge without a worker JWT, epoch and expiry") });
      hub.sessionStarted("cse_1", "work", undefined);
      await settle();
      identities.current = [{ id: "work", name: "work" }, { id: "home", name: "home" }];
      await events(hub, 1);
      identities.current = granted;
      await events(hub, 1);
      expect(byLogin.get("Bearer home")?.created).toHaveLength(2);
    });
  });

  it("mirrors only the sessions a grant names, never another session of the same identity", async () => {
    const { byLogin, hub } = setup([{ id: "work", name: "work" }, { id: "home", name: "home", grants: [grantTo("work", ["cse_named"])] }]);
    hub.sessionStarted("cse_other", "work", "client work");
    hub.sessionStarted("cse_named", "work", "named");
    await settle();
    expect(byLogin.get("Bearer home")?.created).toEqual(["named"]);
  });

  it("archives a named session's mirror on its next event once the grant stops naming it", async () => {
    const { identities, byLogin, hub } = setup([{ id: "work", name: "work" }, { id: "home", name: "home", grants: [grantTo("work", ["cse_named"])] }]);
    hub.sessionStarted("cse_named", "work", undefined);
    await settle();
    identities.current = [{ id: "work", name: "work" }, { id: "home", name: "home", grants: [grantTo("work", ["cse_elsewhere"])] }];
    hub.workerEvent("cse_named", { type: "assistant" });
    await settle();
    expect(byLogin.get("Bearer home")?.archived).toEqual(["mirror-of-Bearer home"]);
  });

  it("mirrors nothing for a remote-control grant that names no scope", async () => {
    const { byLogin, hub } = setup([{ id: "work", name: "work" }, { id: "home", name: "home", grants: [{ to: "work", features: ["remote-control"] }] }]);
    hub.sessionStarted("cse_1", "work", undefined);
    await settle();
    expect(byLogin.size).toBe(0);
  });
});
