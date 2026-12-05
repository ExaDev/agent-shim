import { Readable } from "node:stream";

import { describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";

import { createRcUpstreamWorker, RcUpstreamMalformed, RcUpstreamRefused, RcUpstreamThrottled, type RcUpstreamPorts, type RcUpstreamRequest, type RcWorkerBridge, type RcWorkerClientEvent } from "./rcUpstreamWorker";

const WORKER_EPOCH = 4;
const EXPIRES_IN_SECONDS = 3600;
const IDLE_SECONDS = 3;
const INTERVAL_SECONDS = 20;
const RESUME_AFTER = 6;
const SPLIT_AT = 20;
const NEXT_EVENT = 7;
const SERVER_ERROR = 500;
const BRIDGE: RcWorkerBridge = { workerJwt: "jwt-1", workerEpoch: WORKER_EPOCH, expiresInSeconds: EXPIRES_IN_SECONDS };
const OK = HTTP_STATUS.ok;

function chunksOf(texts: readonly string[]): AsyncIterable<Uint8Array> {
  return Readable.from(texts.map((text) => new TextEncoder().encode(text)));
}

function fakePorts(answers: Record<string, { status: number; body: string; retryAfterSeconds?: number }>, streamStatus: number = HTTP_STATUS.ok, streamTexts: readonly string[] = []): { ports: RcUpstreamPorts; seen: RcUpstreamRequest[]; streams: { path: string; headers: Readonly<Record<string, string>> }[] } {
  const seen: RcUpstreamRequest[] = [];
  const streams: { path: string; headers: Readonly<Record<string, string>> }[] = [];
  return {
    seen,
    streams,
    ports: {
      request: async (request) => {
        seen.push(request);
        return Promise.resolve(answers[`${request.method} ${request.path}`] ?? { status: HTTP_STATUS.notFound, body: "" });
      },
      openStream: async (path, headers) => {
        streams.push({ path, headers });
        return Promise.resolve({ status: streamStatus, chunks: chunksOf(streamTexts) });
      },
    },
  };
}

const LOGIN = { authorization: "Bearer login-token", "anthropic-version": "2023-06-01" };
const CLIENT = { "anthropic-version": "2023-06-01" };

describe("createRcUpstreamWorker", () => {
  it("reports a 429 as a throttle carrying the Retry-After the answer named", async () => {
    const retryAfter = 12;
    const { ports } = fakePorts({ "POST /v1/code/sessions/cse_1/bridge": { status: HTTP_STATUS.tooManyRequests, body: "", retryAfterSeconds: retryAfter } });
    const worker = createRcUpstreamWorker(ports, { authorization: "Bearer login" }, {});
    const failure: unknown = await worker.bridge("cse_1").then(
      () => undefined,
      (error: unknown) => error,
    );
    expect(failure).toBeInstanceOf(RcUpstreamThrottled);
    expect(failure).toMatchObject({ retryAfterSeconds: retryAfter });
  });

  it("reports a bridge answer without the protocol's fields as malformed, which no retry can fix", async () => {
    const { ports } = fakePorts({ "POST /v1/code/sessions/cse_1/bridge": { status: OK, body: JSON.stringify({ worker_jwt: "jwt-1" }) } });
    const worker = createRcUpstreamWorker(ports, { authorization: "Bearer login" }, {});
    await expect(worker.bridge("cse_1")).rejects.toBeInstanceOf(RcUpstreamMalformed);
  });

  it("reads the worker epoch the service sends as a decimal string into a number", async () => {
    const { ports } = fakePorts({
      "POST /v1/code/sessions/cse_1/bridge": { status: OK, body: JSON.stringify({ worker_jwt: "jwt-1", worker_epoch: String(WORKER_EPOCH), expires_in: EXPIRES_IN_SECONDS }) },
    });
    const worker = createRcUpstreamWorker(ports, { authorization: "Bearer login" }, {});
    expect(await worker.bridge("cse_1")).toEqual({ workerJwt: "jwt-1", workerEpoch: WORKER_EPOCH, expiresInSeconds: EXPIRES_IN_SECONDS });
  });

  it("creates and bridges a session under the login, then speaks as the worker under the JWT", async () => {
    const { ports, seen } = fakePorts({
      "POST /v1/code/sessions": { status: OK, body: JSON.stringify({ session: { id: "cse_1" } }) },
      "POST /v1/code/sessions/cse_1/bridge": { status: OK, body: JSON.stringify({ worker_jwt: "jwt-1", worker_epoch: WORKER_EPOCH, expires_in: EXPIRES_IN_SECONDS }) },
      "PUT /v1/code/sessions/cse_1/worker": { status: OK, body: "{}" },
      "POST /v1/code/sessions/cse_1/worker/events": { status: OK, body: "{}" },
      "POST /v1/code/sessions/cse_1/worker/events/delivery": { status: OK, body: "{}" },
      "POST /v1/code/sessions/cse_1/worker/heartbeat": { status: OK, body: JSON.stringify({ heartbeat_interval_seconds: INTERVAL_SECONDS }) },
    });
    const worker = createRcUpstreamWorker(ports, LOGIN, CLIENT);
    const id = await worker.create("a title");
    const bridge = await worker.bridge(id);
    expect(bridge).toEqual(BRIDGE);
    await worker.putWorker(id, bridge, { worker_status: "idle" });
    await worker.postEvents(id, bridge, [{ payload: { type: "assistant" } }]);
    await worker.postDelivery(id, bridge, ["e1", "e2"]);
    expect(await worker.heartbeat(id, bridge, IDLE_SECONDS, INTERVAL_SECONDS)).toBe(INTERVAL_SECONDS);

    expect(seen.map((request) => request.headers.authorization)).toEqual(["Bearer login-token", "Bearer login-token", "Bearer jwt-1", "Bearer jwt-1", "Bearer jwt-1", "Bearer jwt-1"]);
    expect(JSON.parse(seen[2]?.body ?? "")).toEqual({ worker_epoch: WORKER_EPOCH, worker_status: "idle" });
    expect(JSON.parse(seen[3]?.body ?? "")).toEqual({ events: [{ payload: { type: "assistant" } }], worker_epoch: WORKER_EPOCH });
    expect(JSON.parse(seen[4]?.body ?? "")).toEqual({ worker_epoch: WORKER_EPOCH, updates: [{ event_id: "e1", status: "received" }, { event_id: "e2", status: "received" }] });
  });

  it("retitles a session with a PUT of the title under the login, the call Claude Code's own title writer makes", async () => {
    const { ports, seen } = fakePorts({ "PUT /v1/code/sessions/cse_1": { status: OK, body: "{}" } });
    await createRcUpstreamWorker(ports, LOGIN, CLIENT).retitle("cse_1", "a new title");
    expect(seen).toHaveLength(1);
    expect(seen[0]?.headers.authorization).toBe("Bearer login-token");
    expect(JSON.parse(seen[0]?.body ?? "")).toEqual({ title: "a new title" });
  });

  it("reads client events from the stream across chunk splits and ignores everything else", async () => {
    const frame = `event: client_event\nid: 7\ndata: ${JSON.stringify({ event_id: "e7", sequence_num: NEXT_EVENT, event_type: "user", source: "client", payload: { type: "user" } })}\n\n`;
    const { ports, streams } = fakePorts({}, OK, [":keepalive\n\n", frame.slice(0, SPLIT_AT), frame.slice(SPLIT_AT), "event: other\ndata: {}\n\n"]);
    const events: RcWorkerClientEvent[] = [];
    await createRcUpstreamWorker(ports, LOGIN, CLIENT).readClientEvents("cse_1", BRIDGE, RESUME_AFTER, (event) => {
      events.push(event);
    }, new AbortController().signal);
    expect(events).toEqual([{ eventId: "e7", sequenceNum: NEXT_EVENT, eventType: "user", payload: { type: "user" } }]);
    expect(streams[0]?.path).toBe(`/v1/code/sessions/cse_1/worker/events/stream?from_sequence_num=${String(RESUME_AFTER)}`);
    expect(streams[0]?.headers["last-event-id"]).toBe(String(RESUME_AFTER));
    expect(streams[0]?.headers.authorization).toBe("Bearer jwt-1");
  });

  it("tells an ended session and a refused JWT apart from any other failure", async () => {
    const worker = createRcUpstreamWorker(fakePorts({ "POST /v1/code/sessions/cse_1/worker/events": { status: HTTP_STATUS.conflict, body: "{}" }, "POST /v1/code/sessions/cse_1/worker/events/delivery": { status: HTTP_STATUS.unauthorized, body: "{}" }, "PUT /v1/code/sessions/cse_1/worker": { status: SERVER_ERROR, body: "" } }).ports, LOGIN, CLIENT);
    await expect(worker.postEvents("cse_1", BRIDGE, [])).rejects.toMatchObject({ reason: "session-ended" });
    await expect(worker.postDelivery("cse_1", BRIDGE, ["e"])).rejects.toBeInstanceOf(RcUpstreamRefused);
    await expect(worker.putWorker("cse_1", BRIDGE, {})).rejects.toThrow("answered 500");
  });

  it("refuses an answer missing the field the caller needs", async () => {
    const worker = createRcUpstreamWorker(fakePorts({ "POST /v1/code/sessions": { status: OK, body: "{}" }, "POST /v1/code/sessions/cse_1/bridge": { status: OK, body: JSON.stringify({ worker_jwt: "j" }) } }).ports, LOGIN, CLIENT);
    await expect(worker.create("t")).rejects.toThrow("without a session id");
    await expect(worker.bridge("cse_1")).rejects.toThrow("without a worker JWT");
  });
});
