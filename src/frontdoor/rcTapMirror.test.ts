import { describe, expect, it } from "vitest";

import type { RcMirrorHub } from "./rcMirrorHub";
import { createRcTapMirror } from "./rcTapMirror";

function recordingHub(): { readonly hub: RcMirrorHub; readonly calls: string[] } {
  const calls: string[] = [];
  return {
    calls,
    hub: {
      sessionStarted: (session, identity) => {
        calls.push(`started ${session} ${identity}`);
      },
      workerEvent: (session, payload) => {
        calls.push(`event ${session} ${String(payload.uuid)}`);
      },
      sessionEnded: (session) => {
        calls.push(`ended ${session}`);
      },
      stopAll: async () => {
        calls.push("stopped all");
        await Promise.resolve();
      },
    },
  };
}

describe("createRcTapMirror", () => {
  it("announces a session once, on its first event, then relays every event", () => {
    const { hub, calls } = recordingHub();
    const tap = createRcTapMirror(hub);
    tap.workerEvent("cse_1", "work", { uuid: "a" });
    tap.workerEvent("cse_1", "work", { uuid: "b" });
    expect(calls).toEqual(["started cse_1 work", "event cse_1 a", "event cse_1 b"]);
  });

  it("does not mirror a session whose identity is unknown", () => {
    const { hub, calls } = recordingHub();
    createRcTapMirror(hub).workerEvent("cse_1", undefined, { uuid: "a" });
    expect(calls).toEqual([]);
  });

  it("ends the mirrors of a session the tracker ends, once, and ignores other transitions and unannounced sessions", () => {
    const { hub, calls } = recordingHub();
    const tap = createRcTapMirror(hub);
    tap.workerEvent("cse_1", "work", { uuid: "a" });
    tap.transition({ kind: "worker-state", session: "cse_1", state: "idle", at: 1 });
    tap.transition({ kind: "session-ended", session: "cse_2", reason: "expired", at: 2 });
    tap.transition({ kind: "session-ended", session: "cse_1", reason: "archived", at: 3 });
    tap.transition({ kind: "session-ended", session: "cse_1", reason: "archived", at: 4 });
    expect(calls).toEqual(["started cse_1 work", "event cse_1 a", "ended cse_1"]);
  });

  it("ends a session's mirrors for a real end (archived or conflict) but keeps them when the tracker only lost sight of the session", () => {
    const { hub, calls } = recordingHub();
    const tap = createRcTapMirror(hub);
    tap.workerEvent("cse_1", "work", { uuid: "a" });
    tap.transition({ kind: "session-ended", session: "cse_1", reason: "expired", at: 1 });
    tap.workerEvent("cse_1", "work", { uuid: "b" });
    expect(calls).toEqual(["started cse_1 work", "event cse_1 a", "event cse_1 b"]);
    tap.transition({ kind: "session-ended", session: "cse_1", reason: "conflict", at: 2 });
    tap.workerEvent("cse_1", "work", { uuid: "c" });
    expect(calls).toEqual(["started cse_1 work", "event cse_1 a", "event cse_1 b", "ended cse_1", "started cse_1 work", "event cse_1 c"]);
  });

  it("archives every mirror on stopAll", async () => {
    const { hub, calls } = recordingHub();
    await createRcTapMirror(hub).stopAll();
    expect(calls).toEqual(["stopped all"]);
  });
});
