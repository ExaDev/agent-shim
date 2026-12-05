import { HTTP_STATUS } from "../codex/http";
import { createSseParser } from "./rcStream";

const SUCCESS_STATUS_MAX_EXCLUSIVE = 300;

function isSuccessful(status: number): boolean {
  return status >= HTTP_STATUS.ok && status < SUCCESS_STATUS_MAX_EXCLUSIVE;
}

/** One answer from the upstream API: the status and the whole body, which for every call here is one small JSON document. */
interface RcUpstreamAnswer {
  readonly status: number;
  readonly body: string;
  /** The `Retry-After` header in whole seconds, when the answer carried one in that form. */
  readonly retryAfterSeconds?: number;
}

/** One request to the upstream API, with the headers of whichever credential is making it. */
export interface RcUpstreamRequest {
  readonly method: "GET" | "POST" | "PUT";
  readonly path: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly body?: string;
}

/**
 * The only network effects the worker client performs, injected so it runs against fakes: one request-and-answer call, and one open read stream whose chunks arrive as the server sends them. Production dials the real API host over the door's interception-proof agent.
 */
export interface RcUpstreamPorts {
  readonly request: (request: RcUpstreamRequest) => Promise<RcUpstreamAnswer>;
  readonly openStream: (path: string, headers: Readonly<Record<string, string>>, signal: AbortSignal) => Promise<{ readonly status: number; readonly chunks: AsyncIterable<Uint8Array> }>;
}

/** What the server hands a worker when it bridges a session: the JWT every later worker call carries and the epoch that fences out an earlier worker. */
export interface RcWorkerBridge {
  readonly workerJwt: string;
  readonly workerEpoch: number;
  readonly expiresInSeconds: number;
}

/** One client event as the worker's read stream delivers it. */
export interface RcWorkerClientEvent {
  readonly eventId: string;
  readonly sequenceNum: number;
  readonly eventType: string;
  readonly payload: Readonly<Record<string, unknown>>;
}

/** Why a worker call was refused in a way the caller must act on, not retry: the session is over (`409`) or the JWT is no longer accepted (`401`). */
export class RcUpstreamRefused extends Error {
  public constructor(
    public readonly reason: "session-ended" | "unauthorized",
    public readonly status: number,
  ) {
    super(`the upstream refused the Remote Control worker call with ${String(status)} (${reason})`);
    this.name = "RcUpstreamRefused";
  }
}

/** The upstream shed load (`429`): the same call may succeed later, so the caller backs off, waiting at least `retryAfterSeconds` when the answer named it. */
export class RcUpstreamThrottled extends Error {
  public constructor(public readonly retryAfterSeconds: number | undefined) {
    super(`the upstream throttled the Remote Control worker call with ${String(HTTP_STATUS.tooManyRequests)}`);
    this.name = "RcUpstreamThrottled";
  }
}

/** The upstream answered a call successfully but without the fields the protocol promises, so repeating the call cannot help: the caller stops rather than retries. */
export class RcUpstreamMalformed extends Error {
  public constructor(what: string) {
    super(`the upstream answered ${what}`);
    this.name = "RcUpstreamMalformed";
  }
}

const SESSIONS_PATH = "/v1/code/sessions";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseJson(body: string): unknown {
  try {
    const parsed: unknown = JSON.parse(body);
    return parsed;
  } catch {
    return undefined;
  }
}

/** Throws on any status the caller cannot proceed past; returns the parsed body otherwise. */
function expectOk(answer: RcUpstreamAnswer, what: string): unknown {
  if (answer.status === HTTP_STATUS.conflict) {
    throw new RcUpstreamRefused("session-ended", answer.status);
  }
  if (answer.status === HTTP_STATUS.unauthorized) {
    throw new RcUpstreamRefused("unauthorized", answer.status);
  }
  if (answer.status === HTTP_STATUS.tooManyRequests) {
    throw new RcUpstreamThrottled(answer.retryAfterSeconds);
  }
  if (!isSuccessful(answer.status)) {
    throw new Error(`the upstream answered ${String(answer.status)} to ${what}`);
  }
  return parseJson(answer.body);
}

/**
 * A Remote Control worker's half of the upstream protocol under one credential, over injected ports: create the session as the credential's login, bridge it for a worker JWT, report worker state, post the SDK events the session produces, acknowledge delivery of client events, keep the heartbeat, read the client events a web client sends, and archive. It holds no state of its own: the epoch and JWT it is handed are the caller's to keep and renew.
 *
 * `loginHeaders` are the headers of the login that owns the session (its bearer and the client headers the server expects) and authenticate the calls only a login may make (create, bridge, archive); every other call carries the worker JWT as its bearer beside `clientHeaders`, which is what the real worker does.
 */
export interface RcUpstreamWorker {
  /** Creates a session owned by the login and returns its id. */
  readonly create: (title: string) => Promise<string>;
  /** Bridges the session, which fences out any earlier worker by raising the epoch. */
  readonly bridge: (sessionId: string) => Promise<RcWorkerBridge>;
  readonly putWorker: (sessionId: string, bridge: RcWorkerBridge, state: Readonly<Record<string, unknown>>) => Promise<void>;
  readonly postEvents: (sessionId: string, bridge: RcWorkerBridge, events: readonly Readonly<Record<string, unknown>>[]) => Promise<void>;
  readonly postDelivery: (sessionId: string, bridge: RcWorkerBridge, eventIds: readonly string[]) => Promise<void>;
  /** Sends one heartbeat and returns how many seconds the server asks for before the next. */
  readonly heartbeat: (sessionId: string, bridge: RcWorkerBridge, idleSeconds: number, intervalSeconds: number) => Promise<number>;
  /** Reads the client events of the session until the stream ends or `signal` aborts, resuming after `fromSequenceNum` when given. Resolves once the stream has ended; a non-success status throws. */
  readonly readClientEvents: (sessionId: string, bridge: RcWorkerBridge, fromSequenceNum: number | undefined, onEvent: (event: RcWorkerClientEvent) => void, signal: AbortSignal) => Promise<void>;
  readonly archive: (sessionId: string) => Promise<void>;
  /** Renames a session owned by the login: the `PUT` of `{title}` to the session's path that Claude Code's own title writer makes. */
  readonly retitle: (sessionId: string, title: string) => Promise<void>;
}

export function createRcUpstreamWorker(ports: RcUpstreamPorts, loginHeaders: Readonly<Record<string, string>>, clientHeaders: Readonly<Record<string, string>>): RcUpstreamWorker {
  const workerHeaders = (bridge: RcWorkerBridge): Record<string, string> => ({ ...clientHeaders, authorization: `Bearer ${bridge.workerJwt}`, "content-type": "application/json" });
  const json = (value: unknown): string => JSON.stringify(value);
  const workerPath = (sessionId: string, tail: string): string => `${SESSIONS_PATH}/${sessionId}/worker${tail}`;
  return {
    create: async (title) => {
      const parsed = expectOk(await ports.request({ method: "POST", path: SESSIONS_PATH, headers: { ...loginHeaders, "content-type": "application/json" }, body: json({ title, tags: ["remote-control-repl"], bridge: {}, config: {} }) }), "creating a session");
      const session = isRecord(parsed) ? parsed.session : undefined;
      const id = isRecord(session) ? session.id : undefined;
      if (typeof id !== "string") {
        throw new RcUpstreamMalformed("a session create without a session id");
      }
      return id;
    },
    bridge: async (sessionId) => {
      const parsed = expectOk(await ports.request({ method: "POST", path: `${SESSIONS_PATH}/${sessionId}/bridge`, headers: { ...loginHeaders, "content-type": "application/json" }, body: "{}" }), "bridging a session");
      const jwt = isRecord(parsed) ? parsed.worker_jwt : undefined;
      // The service sends the epoch as a decimal string; a worker carries it back as a number.
      const rawEpoch = isRecord(parsed) ? parsed.worker_epoch : undefined;
      const epoch = typeof rawEpoch === "string" && rawEpoch.trim() !== "" ? Number(rawEpoch) : rawEpoch;
      const expires = isRecord(parsed) ? parsed.expires_in : undefined;
      if (typeof jwt !== "string" || typeof epoch !== "number" || !Number.isFinite(epoch) || typeof expires !== "number") {
        throw new RcUpstreamMalformed("a bridge without a worker JWT, epoch and expiry");
      }
      return { workerJwt: jwt, workerEpoch: epoch, expiresInSeconds: expires };
    },
    putWorker: async (sessionId, bridge, state) => {
      expectOk(await ports.request({ method: "PUT", path: workerPath(sessionId, ""), headers: workerHeaders(bridge), body: json({ worker_epoch: bridge.workerEpoch, ...state }) }), "reporting worker state");
    },
    postEvents: async (sessionId, bridge, events) => {
      expectOk(await ports.request({ method: "POST", path: workerPath(sessionId, "/events"), headers: workerHeaders(bridge), body: json({ events, worker_epoch: bridge.workerEpoch }) }), "posting worker events");
    },
    postDelivery: async (sessionId, bridge, eventIds) => {
      expectOk(await ports.request({ method: "POST", path: workerPath(sessionId, "/events/delivery"), headers: workerHeaders(bridge), body: json({ worker_epoch: bridge.workerEpoch, updates: eventIds.map((eventId) => ({ event_id: eventId, status: "received" })) }) }), "acknowledging delivery");
    },
    heartbeat: async (sessionId, bridge, idleSeconds, intervalSeconds) => {
      const parsed = expectOk(
        await ports.request({
          method: "POST",
          path: workerPath(sessionId, "/heartbeat"),
          headers: workerHeaders(bridge),
          body: json({ session_id: sessionId, worker_epoch: bridge.workerEpoch, idle_seconds: idleSeconds, current_interval_seconds: intervalSeconds, supports_heartbeat_probe: true }),
        }),
        "a heartbeat",
      );
      const next = isRecord(parsed) ? parsed.heartbeat_interval_seconds : undefined;
      if (typeof next !== "number") {
        throw new Error("the upstream answered a heartbeat without the next interval");
      }
      return next;
    },
    readClientEvents: async (sessionId, bridge, fromSequenceNum, onEvent, signal) => {
      const query = fromSequenceNum === undefined ? "" : `?from_sequence_num=${String(fromSequenceNum)}`;
      const headers: Record<string, string> = { ...workerHeaders(bridge), accept: "text/event-stream", ...(fromSequenceNum === undefined ? {} : { "last-event-id": String(fromSequenceNum) }) };
      const answer = await ports.openStream(workerPath(sessionId, `/events/stream${query}`), headers, signal);
      if (answer.status === HTTP_STATUS.conflict) {
        throw new RcUpstreamRefused("session-ended", answer.status);
      }
      if (answer.status === HTTP_STATUS.unauthorized) {
        throw new RcUpstreamRefused("unauthorized", answer.status);
      }
      if (answer.status === HTTP_STATUS.tooManyRequests) {
        throw new RcUpstreamThrottled(undefined);
      }
      if (!isSuccessful(answer.status)) {
        throw new Error(`the upstream answered ${String(answer.status)} to opening the worker stream`);
      }
      const parser = createSseParser();
      const decoder = new TextDecoder();
      for await (const chunk of answer.chunks) {
        for (const parsed of parser.write(decoder.decode(chunk, { stream: true }))) {
          const data = parseJson(parsed.data);
          if (parsed.event !== "client_event" || !isRecord(data) || typeof data.event_id !== "string" || typeof data.sequence_num !== "number" || !isRecord(data.payload)) {
            continue;
          }
          onEvent({ eventId: data.event_id, sequenceNum: data.sequence_num, eventType: typeof data.event_type === "string" ? data.event_type : "", payload: data.payload });
        }
      }
    },
    retitle: async (sessionId, title) => {
      expectOk(await ports.request({ method: "PUT", path: `${SESSIONS_PATH}/${sessionId}`, headers: { ...loginHeaders, "content-type": "application/json" }, body: json({ title }) }), "retitling a session");
    },
    archive: async (sessionId) => {
      expectOk(await ports.request({ method: "POST", path: `${SESSIONS_PATH}/${sessionId}/archive`, headers: { ...loginHeaders, "content-type": "application/json" }, body: "{}" }), "archiving a session");
    },
  };
}
