import { afterEach, describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";
import { IDENTITY_HEADER } from "./route";
import { MINTED_OAUTH_TOKEN, call, makeWorld, type TestWorld } from "./rcSelfHostTestWorld";

const worlds: TestWorld[] = [];

afterEach(async () => {
  await Promise.all(
    worlds.splice(0).map(async (world) => {
      await world.close();
    }),
  );
});

const authorization = { authorization: `Bearer ${MINTED_OAUTH_TOKEN}` };

interface Seen {
  readonly started: string[];
  readonly workerEvents: Record<string, unknown>[];
  readonly ended: string[];
}

async function observedWorld(): Promise<{ readonly world: TestWorld; readonly seen: Seen }> {
  const seen: Seen = { started: [], workerEvents: [], ended: [] };
  const world = await makeWorld(undefined, {
    observer: {
      sessionStarted: (sessionId, identityId) => {
        seen.started.push(`${sessionId}:${identityId}`);
      },
      workerEvent: (_sessionId, payload) => {
        seen.workerEvents.push({ ...payload });
      },
      sessionEnded: (sessionId) => {
        seen.ended.push(sessionId);
      },
    },
  });
  worlds.push(world);
  return { world, seen };
}

async function createAs(world: TestWorld, identity: string | undefined): Promise<string> {
  const created = await call(world.port, "POST", "/v1/code/sessions", { title: "t", bridge: {} }, { ...authorization, ...(identity === undefined ? {} : { [IDENTITY_HEADER]: identity }) });
  expect(created.status).toBe(HTTP_STATUS.ok);
  const parsed: unknown = JSON.parse(created.body);
  const session = typeof parsed === "object" && parsed !== null && "session" in parsed ? parsed.session : undefined;
  const id = typeof session === "object" && session !== null && "id" in session ? session.id : undefined;
  if (typeof id !== "string") {
    throw new Error("the create answered no session id");
  }
  return id;
}

describe("the self-hosted surface's observer", () => {
  it("announces a session with the identity its launch runs as, and never one created with none", async () => {
    const { world, seen } = await observedWorld();
    const named = await createAs(world, "work");
    await createAs(world, undefined);
    expect(seen.started).toEqual([`${named}:work`]);
  });

  it("files an injected client event into the session and returns false for a session it does not hold", async () => {
    const { world } = await observedWorld();
    const id = await createAs(world, "work");
    expect(world.surface.injectClientEvent(id, { type: "user", uuid: "u1" })).toBe(true);
    expect(world.surface.injectClientEvent("cse_unknown", { type: "user" })).toBe(false);
  });

  it("reports an event the session's own worker files", async () => {
    const { world, seen } = await observedWorld();
    const id = await createAs(world, "work");
    const bridged = await call(world.port, "POST", `/v1/code/sessions/${id}/bridge`, {}, authorization);
    const parsed: unknown = JSON.parse(bridged.body);
    const jwt = typeof parsed === "object" && parsed !== null && "worker_jwt" in parsed ? parsed.worker_jwt : undefined;
    const posted = await call(world.port, "POST", `/v1/code/sessions/${id}/worker/events`, { events: [{ payload: { type: "assistant", uuid: "w1" } }], worker_epoch: 1 }, { authorization: `Bearer ${String(jwt)}` });
    expect(posted.status).toBe(HTTP_STATUS.ok);
    expect(seen.workerEvents).toEqual([{ type: "assistant", uuid: "w1" }]);
  });

  it("does not report an injected client event as a worker event", async () => {
    const { world, seen } = await observedWorld();
    const id = await createAs(world, "work");
    world.surface.injectClientEvent(id, { type: "user", uuid: "u1" });
    expect(seen.workerEvents).toEqual([]);
  });

  it("reports a session ending when the surface closes", async () => {
    const { world, seen } = await observedWorld();
    const id = await createAs(world, "work");
    world.surface.close();
    expect(seen.ended).toEqual([id]);
  });
});
