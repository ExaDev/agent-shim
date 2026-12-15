import { describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";
import { createRcSessionTracker, type RcSessionTracker } from "./rcSessions";
import { rcSidebarSessionId, setRcSessionTitle, type RcEventDial } from "./rcWrites";

const SESSION_ID = "cse_00000000-0000-4000-8000-000000000001";

const rejecting = (what: string) => async (): Promise<never> => await Promise.reject(new Error(what));
const dialWith = (putSessionTitle: RcEventDial["putSessionTitle"]): RcEventDial => ({
  writeEvents: rejecting("a title is not an event write"),
  writeTeleportEvents: rejecting("a title is not a teleport write"),
  readSession: rejecting("a title write reads no session record"),
  postSessionLifecycle: rejecting("a title write is not a lifecycle write"),
  putSessionTitle,
});

const observed = (): RcSessionTracker => {
  const tracker = createRcSessionTracker({ now: () => 0, idleMs: 45_000 });
  const exchange = tracker.observeExchange({ method: "POST", url: "/v1/code/sessions", headers: { authorization: "Bearer sk-ant-oat", "anthropic-version": "2023-06-01" } });
  exchange?.onResponse(HTTP_STATUS.ok, {});
  exchange?.onBodyChunk(Buffer.from(JSON.stringify({ session: { id: SESSION_ID } }), "utf8"));
  exchange?.onEnd();
  return tracker;
};

describe("setRcSessionTitle over an injected dial", () => {
  it("puts the title to the sidebar's form of the session id with the observed bearer", async () => {
    const tracker = observed();
    const dialled: { sessionId: string; headers: Record<string, string>; body: string }[] = [];
    const dial = dialWith(async (sessionId, headers, body) => {
      dialled.push({ sessionId, headers: { ...headers }, body });
      return await Promise.resolve({ status: HTTP_STATUS.ok, body: "{}" });
    });
    expect(await setRcSessionTitle({ credentialOf: tracker.credentialOf, dial }, SESSION_ID, "quentin")).toEqual({ ok: true, title: "quentin" });
    expect(dialled).toEqual([{ sessionId: "session_00000000-0000-4000-8000-000000000001", headers: { "content-type": "application/json", authorization: "Bearer sk-ant-oat", "anthropic-version": "2023-06-01" }, body: JSON.stringify({ title: "quentin" }) }]);
  });

  it("addresses a session by the same suffix in either id form", () => {
    expect(rcSidebarSessionId("cse_abc")).toBe("session_abc");
    expect(rcSidebarSessionId("session_abc")).toBe("session_abc");
  });

  it("refuses an empty title, an unobserved session, a refusal by the host and an unreachable host, each verbosely", async () => {
    const tracker = observed();
    const accepting = dialWith(async () => await Promise.resolve({ status: HTTP_STATUS.ok, body: "{}" }));
    expect(await setRcSessionTitle({ credentialOf: tracker.credentialOf, dial: accepting }, SESSION_ID, "  ")).toMatchObject({ ok: false, refusal: "invalid-input" });
    expect(await setRcSessionTitle({ credentialOf: tracker.credentialOf, dial: accepting }, "cse_unknown", "x")).toMatchObject({ ok: false, refusal: "not-observed" });
    const refusing = dialWith(async () => await Promise.resolve({ status: HTTP_STATUS.forbidden, body: "untrusted device" }));
    expect(await setRcSessionTitle({ credentialOf: tracker.credentialOf, dial: refusing }, SESSION_ID, "x")).toMatchObject({ ok: false, message: expect.stringContaining("HTTP 403): untrusted device") as unknown });
    const unreachable = dialWith(async () => await Promise.reject(new Error("ECONNREFUSED")));
    expect(await setRcSessionTitle({ credentialOf: tracker.credentialOf, dial: unreachable }, SESSION_ID, "x")).toMatchObject({ ok: false, message: expect.stringContaining("ECONNREFUSED") as unknown });
  });
});
