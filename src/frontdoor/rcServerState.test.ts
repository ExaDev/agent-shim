import { describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";
import { noOAuthCredentialMessage, rcSessionNotObservedMessage, readRcServerState, type RcDialAnswer, type RcEventDial, type RcObservedCredential } from "./rcWrites";

const SESSION_ID = "cse_00000000-0000-4000-8000-000000000001";
const CREDENTIAL: RcObservedCredential = { authorization: "Bearer sk-ant-oat", anthropicVersion: "2023-06-01", anthropicClientPlatform: undefined };

interface Read {
  readonly sessionId: string;
  readonly headers: Readonly<Record<string, string>>;
}

/** A dial whose session read answers `answer` and records what it was asked; every write is refused, because a read never writes. */
function dialAnswering(answer: () => Promise<RcDialAnswer>, onRead: (read: Read) => void = () => undefined): RcEventDial {
  const refused = async (): Promise<RcDialAnswer> => await Promise.reject(new Error("a read never writes"));
  return {
    writeEvents: refused,
    writeTeleportEvents: refused,
    postSessionLifecycle: refused,
    putSessionTitle: async () => await Promise.reject(new Error("the title write is not under test")),
    readSession: async (sessionId, headers) => {
      onRead({ sessionId, headers });
      return await answer();
    },
  };
}

const observed = (credential: RcObservedCredential | undefined = CREDENTIAL) => (sessionId: string): RcObservedCredential | undefined => (sessionId === SESSION_ID ? credential : undefined);
const record = (status: string, extra: Record<string, unknown> = {}): string => JSON.stringify({ response_shape: { id: SESSION_ID, status, ...extra } });
const ok = async (body: string): Promise<RcDialAnswer> => await Promise.resolve({ status: HTTP_STATUS.ok, body });

describe("the session's server-side state read", () => {
  it("reads an archived session's status and its worker and connection facts with the observed credential and no write headers", async () => {
    const reads: Read[] = [];
    const state = await readRcServerState({ credentialOf: observed(), dial: dialAnswering(async () => await ok(record("archived", { worker_status: "idle", connection_status: "disconnected" })), (read) => {
      reads.push(read);
    }) }, SESSION_ID);
    expect(state).toEqual({ kind: "read", status: "archived", workerStatus: "idle", connectionStatus: "disconnected" });
    expect(reads).toEqual([{ sessionId: SESSION_ID, headers: { authorization: "Bearer sk-ant-oat", "anthropic-version": "2023-06-01" } }]);
  });

  it("reads a record the host does not wrap, and leaves the optional facts out when it omits them", async () => {
    const state = await readRcServerState({ credentialOf: observed(), dial: dialAnswering(async () => await ok(JSON.stringify({ id: SESSION_ID, status: "active" }))) }, SESSION_ID);
    expect(state).toEqual({ kind: "read", status: "active" });
  });

  it("answers unknown, never active, for a session the door has not observed or holds only a worker credential for", async () => {
    const unreachable = dialAnswering(async () => await Promise.reject(new Error("must not be dialled")));
    expect(await readRcServerState({ credentialOf: observed(), dial: unreachable }, "cse_never_seen")).toEqual({ kind: "unknown", reason: rcSessionNotObservedMessage("cse_never_seen") });
    expect(await readRcServerState({ credentialOf: observed({ ...CREDENTIAL, authorization: undefined }), dial: unreachable }, SESSION_ID)).toEqual({ kind: "unknown", reason: noOAuthCredentialMessage(SESSION_ID) });
  });

  it("answers unknown with the reason for a refusal, an unreadable body and an unreachable host", async () => {
    const credentialOf = observed();
    expect(await readRcServerState({ credentialOf, dial: dialAnswering(async () => await Promise.resolve({ status: HTTP_STATUS.notFound, body: "{}" })) }, SESSION_ID)).toEqual({ kind: "unknown", reason: `the API host answered ${String(HTTP_STATUS.notFound)} to the session read` });
    expect(await readRcServerState({ credentialOf, dial: dialAnswering(async () => await ok("<html>")) }, SESSION_ID)).toEqual({ kind: "unknown", reason: "the session read answered no status" });
    expect(await readRcServerState({ credentialOf, dial: dialAnswering(async () => await Promise.reject(new Error("ECONNREFUSED"))) }, SESSION_ID)).toEqual({ kind: "unknown", reason: "the door could not reach the API host to read the session: ECONNREFUSED" });
  });
});
