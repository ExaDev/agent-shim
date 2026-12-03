import { describe, expect, it } from "vitest";

import { createRcMirrorHub, type RcHubIdentity } from "./rcMirrorHub";
import { RcUpstreamRefused, type RcUpstreamPorts, type RcUpstreamWorker, type RcWorkerBridge } from "./rcUpstreamWorker";

const BRIDGE: RcWorkerBridge = { workerJwt: "jwt", workerEpoch: 1, expiresInSeconds: 3600 };
const RETRY_MS = 5;
const CONFLICT = 409;
const SETTLE_MS = 40;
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

/** A fake upstream per controller: records what the hub did under that login, and keeps its read stream open until aborted. */
function fakeWorker(record: Controller, mirrorId: string): RcUpstreamWorker {
  return {
    create: async (title) => {
      record.created.push(title);
      return await Promise.resolve(mirrorId);
    },
    bridge: async () => await Promise.resolve(BRIDGE),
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
    readClientEvents: async (_session, _bridge, _from, _onEvent, signal) => { await new Promise<void>((_resolve, reject) => {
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

function setup(initial: readonly RcHubIdentity[]): { readonly identities: { current: readonly RcHubIdentity[] }; readonly byLogin: Map<string, Controller>; readonly hub: ReturnType<typeof createRcMirrorHub> } {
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
      return fakeWorker(record, `mirror-of-${id}`);
    },
  });
  return { identities, byLogin, hub };
}

const grantTo = (to: string): { to: string; features: readonly ["remote-control"] } => ({ to, features: ["remote-control"] });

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
});
