import * as fs from "node:fs";
import * as http from "node:http";
import * as os from "node:os";
import * as nodePath from "node:path";

import { z } from "zod";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";
import { LIFECYCLE_AND_CODEX_TEST_DEPS } from "./lifecycleCodexTestDeps";
import { createDoorApiNodeHandler } from "./controlApi";
import { createDoorEventHub, rcFanoutOnDoorHub } from "./eventHub";
import { withRegisteredSessionFacts } from "./rcSessionRegistry";
import { NO_PLUGIN_TURNS } from "../supervise/sessionPluginTurns";
import { createRcSessionCommands, type RcSupervisedTarget } from "./rcSessionCommands";
import { createRcSessionTracker, RC_IDLE_EXPIRY_MS, RC_PENDING_PER_SESSION_MAX, type RcSessionTracker } from "./rcSessions";
import { RC_SESSION_COMMAND_VERIFIED_VERSIONS } from "../supervise/verifiedVersions";
import { RC_SEND_DELIVERY_NOTE, answerRcControlRequest, archiveRcSession, endRcSession, setRcSessionTitle, unarchiveRcSession, injectRcUserMessage, rcSessionNotObservedMessage, setRcSessionModel, type RcAnswerDecision, type RcEventDial, type RcObservedCredential } from "./rcWrites";
import type { RcStreamEvent } from "./rcSchemas";
import { RC_SESSION_EVENT_LOG_CAPACITY, createRcSessionEventLog } from "./rcEventLog";
import { createRcEventFanout } from "./rcStream";
import type { FrontDoorStatus } from "./status";
import { buildLayoutPaths } from "../paths";
import { DOOR_REPORT_ENVIRONMENT_NOTE } from "./controlSchemas";

/** The token the mounted door accepts, standing in for the per-generation value the real door writes owner-only. */
const CONTROL_TOKEN = "unit-openapi-token";
/** One tracked session every status-shaped read names, observed the way the door's own tracker observes one. */
const SESSION_ID = "cse_00000000-0000-4000-8000-000000000001";

/** How long the SSE case may wait for the event it publishes to cross the wire. Loopback and the bridge run in milliseconds; the bound exists only so an overloaded machine fails visibly instead of hanging the suite. */
const WAIT_BUDGET_MS = 5_000;
/** The sequence number every fake write below answers with, one named stand-in for the values the real operations echo back. */
const WRITE_SEQUENCE_NUM = 7;
/** The sequence-number array those writes answer with, built from the named stand-in so no bare number rides an array literal. */
const WRITE_SEQUENCE_NUMS = [WRITE_SEQUENCE_NUM] as const;

/** The settle cadence before the SSE test publishes, generous against a loopback hop's real sub-millisecond cost. */
const SETTLE_MS = 50;

/** The exact REST surface the document must describe: every procedure annotated, and nothing beyond it (an unannotated procedure would leak its router-segment path into this set, so equality proves both halves at once). Every path sits under the mount's one `/rest` namespace, which no RPC procedure path begins with, and the writes are flat verb paths carrying the session in the body, mirroring the CLI's own verbs, because the door's one input shape (the same Zod schema over RPC and REST) must stay one object. */
const EXPECTED_REST_PATHS = [
  "/rest/agent-trees/list",
  "/rest/agent-trees/show",
  "/rest/check",
  "/rest/codex/logout",
  "/rest/codex/status",
  "/rest/config/identity/add",
  "/rest/config/identity/remove",
  "/rest/config/identity/set",
  "/rest/config/identity/use",
  "/rest/config/pool/add",
  "/rest/config/pool/remove",
  "/rest/config/pool/set",
  "/rest/config/pool/use",
  "/rest/config/profile/add",
  "/rest/config/profile/remove",
  "/rest/config/profile/set",
  "/rest/config/profile/use",
  "/rest/config/provider/add",
  "/rest/config/provider/remove",
  "/rest/config/provider/set",
  "/rest/config/route/remove",
  "/rest/config/route/set",
  "/rest/config/rule/add",
  "/rest/config/rule/remove",
  "/rest/config/rule/set",
  "/rest/doctor",
  "/rest/events",
  "/rest/frontdoor/catalogues/refresh",
  "/rest/frontdoor/restart",
  "/rest/frontdoor/sessions",
  "/rest/frontdoor/status",
  "/rest/launch/resolve",
  "/rest/pool/pick",
  "/rest/rc/answer",
  "/rest/rc/archive",
  "/rest/rc/end-session",
  "/rest/rc/compact",
  "/rest/rc/compact-with-instructions",
  "/rest/rc/events",
  "/rest/rc/file-suggestions",
  "/rest/rc/get-context-usage",
  "/rest/rc/get-usage",
  "/rest/rc/goal/clear",
  "/rest/rc/goal/get",
  "/rest/rc/goal/set",
  "/rest/rc/interrupt",
  "/rest/rc/keep-alive",
  "/rest/rc/mcp-authenticate",
  "/rest/rc/mcp-oauth-callback-url",
  "/rest/rc/mcp-reconnect",
  "/rest/rc/mcp-status",
  "/rest/rc/pending",
  "/rest/rc/read-file",
  "/rest/rc/send",
  "/rest/rc/session-events",
  "/rest/rc/session-events/page",
  "/rest/rc/sessions",
  "/rest/rc/rename",
  "/rest/rc/set-model",
  "/rest/rc/set-permission-mode",
  "/rest/rc/status",
  "/rest/rc/teleport",
  "/rest/rc/turn",
  "/rest/rc/unarchive",
  "/rest/update/check",
  "/rest/usage/live",
  "/rest/usage/resets",
  "/rest/usage/snapshots",
  "/rest/usage/windows",
].sort();

/** The error body every refusal over REST carries. */
const RefusalBodySchema = z.object({ code: z.string(), message: z.string() });

/** A session the door observes whose two launches claim it, so no verb can tell where to act. */
const AMBIGUOUS_SESSION_ID = "cse_00000000-0000-4000-8000-000000000002";
/** A session whose control plugin accepts a verb and then fails it. */
const FAILING_PLUGIN_SESSION_ID = "cse_00000000-0000-4000-8000-000000000003";
/** A session whose only observed traffic is its worker's, which carries no client-half credential. */
const WORKER_ONLY_SESSION_ID = "cse_00000000-0000-4000-8000-000000000004";
/** A session id the door has never observed. */
const UNOBSERVED_SESSION_ID = "cse_00000000-0000-4000-8000-0000000000ff";
/** The transcript the failing plugin's session records its turns in. */
const FAILING_PLUGIN_TRANSCRIPT = "/transcripts/failing.jsonl";

/** The verbs over the real session commands, wired to sessions that exercise each way a verb is refused or fails, so the REST status of each kind is read from the real verb rather than restated. */
const SESSION_VERBS = createRcSessionCommands({
  supervisedOf: async (sessionId) => {
    if (sessionId === AMBIGUOUS_SESSION_ID) {
      return await Promise.resolve({ refused: "two launches claim this session" });
    }
    if (sessionId === FAILING_PLUGIN_SESSION_ID) {
      const target: RcSupervisedTarget = {
        conversationId: "conversation",
        transcriptPath: FAILING_PLUGIN_TRANSCRIPT,
        version: RC_SESSION_COMMAND_VERIFIED_VERSIONS[0],
        compact: async () => await Promise.reject(new Error("the plugin cannot compact")),
        runGoal: async () => await Promise.reject(new Error("the plugin cannot run /goal")),
        submitTurn: async () => await Promise.reject(new Error("the plugin cannot submit")),
      };
      return target;
    }
    return undefined;
  },
  goalOf: async () => {
    await Promise.resolve();
    return undefined;
  },
  pluginTurnsOf: async (file) => await Promise.resolve(file === FAILING_PLUGIN_TRANSCRIPT ? NO_PLUGIN_TURNS : undefined),
  selfHost: undefined,
  isObserved: (sessionId) => sessionId !== UNOBSERVED_SESSION_ID,
});

/** The marker that makes the write dial fail as an unreachable API host does, so a case can drive the one failure the door did not cause. */
const UNREACHABLE_MARKER = "unreachable-api-host";

/** The dial the real write operations run over: it accepts every write, numbering it, except one carrying the marker, which fails as an unreachable host does. */
const WRITE_DIAL: RcEventDial = {
  writeEvents: async (_sessionId, _headers, body) => {
    await Promise.resolve();
    if (body.includes(UNREACHABLE_MARKER)) {
      throw new Error("ECONNREFUSED");
    }
    return { status: HTTP_STATUS.ok, body: JSON.stringify({ results: [{ sequence_num: WRITE_SEQUENCE_NUM }] }) };
  },
  writeTeleportEvents: async () => await Promise.reject(new Error("no REST test drives the teleport dial")),
  readSession: async () => await Promise.reject(new Error("ECONNREFUSED")),
  postSessionLifecycle: async () => await Promise.reject(new Error("no REST test sends a lifecycle write past its guards")),
  putSessionTitle: async () => await Promise.reject(new Error("the title write is not under test")),
};

/** The credential the write operations read: the tracker's, except that the worker-only session holds none a client-half write can use (only a worker JWT crossed the door), as the tracker reports for one it observed only through its worker. */
function writeCredentialOf(tracker: RcSessionTracker, sessionId: string): RcObservedCredential | undefined {
  return sessionId === WORKER_ONLY_SESSION_ID ? { authorization: undefined, anthropicVersion: undefined, anthropicClientPlatform: undefined } : tracker.credentialOf(sessionId);
}

/** The stand-in status the frontdoor reads answer, the same shape `frontdoor status` reports. */
const FRONTDOOR_STATUS: FrontDoorStatus = {
  state: { supervisorPid: 10, port: 4100, lastPort: 4100 },
  supervisorAlive: true,
  draining: [],
  sessions: [],
  headroomSocket: undefined,
  logPath: "/home/testuser/.agent-shim/logs/frontdoor.log",
  logExists: false,
};

/** Reads one SSE frame's data payload from a byte stream, resolving on the first `data:` line, so the stream test asserts the protocol's own wire shape rather than a client library's view of it. */
async function firstSseData(body: Readonly<ReadableStream<Uint8Array>>): Promise<unknown> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await Promise.race([
      reader.read(),
      new Promise<never>((_, reject) => {
        setTimeout(() => {
          reject(new Error("the SSE read timed out within the test's wait budget"));
        }, WAIT_BUDGET_MS);
      }),
    ]);
    if (done) {
      throw new Error("the SSE stream ended before any data frame arrived");
    }
    buffer += decoder.decode(value, { stream: true });
    const frame = /^data: (.*)$/m.exec(buffer);
    if (frame !== null) {
      void reader.cancel();
      return JSON.parse(frame[1] ?? "") as unknown;
    }
  }
}

/** Seeds one observed session in a tracker the way the door's own adapters do: the session-create exchange, whose answer carries the `cse_` id. */
function seedSession(tracker: RcSessionTracker, id: string): void {
  const observed = tracker.observeExchange({ method: "POST", url: "/v1/code/sessions", headers: { authorization: "Bearer sk-ant-oat2" } });
  observed?.onResponse(HTTP_STATUS.ok, {});
  observed?.onBodyChunk(Buffer.from(JSON.stringify({ session: { id } }), "utf8"));
  observed?.onEnd();
}

describe("the door's typed API served as REST with an OpenAPI document", () => {
  let base: string;
  let close: () => Promise<void>;
  /** The configuration tree the mount's `config.*` routes write, a throwaway layout so no test touches a real home. */
  let configRoot: string;
  /** The fan-out the subscribe route reads, wrapped on a door hub exactly as the door wires it, so the SSE test publishes the way the held stream does. */
  const doorEvents = createDoorEventHub();
  const fanout = rcFanoutOnDoorHub(createRcEventFanout(), doorEvents);
  /** The door's tracker, hoisted so a case can file the requests the pending route then lists. */
  let tracker: RcSessionTracker;
  /** The decisions the answer operation received, so a case proves a question's choices arrive whole over REST. */
  const answerDecisions: RcAnswerDecision[] = [];

  beforeAll(async () => {
    configRoot = fs.mkdtempSync(nodePath.join(os.tmpdir(), "agent-shim-openapi-config-"));
    tracker = createRcSessionTracker({ now: () => Date.now(), idleMs: RC_IDLE_EXPIRY_MS });
    seedSession(tracker, SESSION_ID);
    const surface = createDoorApiNodeHandler({
      expectedToken: CONTROL_TOKEN,
      paths: buildLayoutPaths(configRoot),
      list: tracker.list,
      statusOf: (sessionId?: string) => withRegisteredSessionFacts(tracker.statusOf(sessionId), new Map([[SESSION_ID, { pid: 4_001, localSessionId: "11111111-1111-4111-8111-111111111111", cwd: "/repo", name: "fix the thing", identity: "work" }]])),
      pendingOf: (sessionId?: string) => tracker.pendingOf(sessionId),
      inject: async (sessionId, text) => await injectRcUserMessage({ credentialOf: (id) => writeCredentialOf(tracker, id), noteSequenceNums: tracker.noteSequenceNums, dial: WRITE_DIAL, newUuid: () => "uuid-1" }, sessionId, text),
      answer: async (session, request, decision) => {
        answerDecisions.push(decision);
        // Only the question the choices case seeds is a stub; every other request runs the real operation, so its refusals are the door's own.
        if (request === "req_q") {
          return await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" });
        }
        return await answerRcControlRequest({ credentialOf: (id) => writeCredentialOf(tracker, id), noteSequenceNums: tracker.noteSequenceNums, pendingOf: (id) => tracker.pendingOf(id), completePending: tracker.completePending, pendingToolInputOf: tracker.pendingToolInputOf, claimPending: tracker.claimPending, dial: WRITE_DIAL }, session, request, decision);
      },
      interrupt: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      setModel: async (sessionId, model) => await setRcSessionModel({ credentialOf: (id) => writeCredentialOf(tracker, id), noteSequenceNums: tracker.noteSequenceNums, dial: WRITE_DIAL, newUuid: () => "req_1" }, sessionId, model),
      setPermissionMode: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      endSession: async (sessionId, reason) => await endRcSession({ credentialOf: (id) => writeCredentialOf(tracker, id), noteSequenceNums: tracker.noteSequenceNums, dial: WRITE_DIAL, newUuid: () => "req_1" }, sessionId, reason),
      archive: async (sessionId, force) => await archiveRcSession({ credentialOf: (id) => writeCredentialOf(tracker, id), dial: WRITE_DIAL }, sessionId, { force }),
      unarchive: async (sessionId, force) => await unarchiveRcSession({ credentialOf: (id) => writeCredentialOf(tracker, id), dial: WRITE_DIAL }, sessionId, { force }),
      rename: async (sessionId, title) => await setRcSessionTitle({ credentialOf: (id) => writeCredentialOf(tracker, id), dial: WRITE_DIAL }, sessionId, title),
      getUsage: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      getContextUsage: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      readFile: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      fileSuggestions: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      keepAlive: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS }),
      mcpStatus: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      mcpReconnect: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      mcpAuthenticate: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      mcpOAuthCallbackUrl: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS, requestId: "req_1" }),
      teleport: async () => await Promise.resolve({ ok: true, sequenceNums: WRITE_SEQUENCE_NUMS }),
      goalGet: async () => await Promise.resolve({ ok: true as const, report: { route: "supervised" as const, goal: null } }),
      goalSet: SESSION_VERBS.goalSet,
      goalClear: async () => await Promise.resolve({ ok: true as const, report: { route: "supervised" as const, cleared: null } }),
      compact: async () => await Promise.resolve({ ok: true as const, report: { route: "supervised" as const, trigger: "plugin" } }),
      turn: SESSION_VERBS.turn,
      routeOf: async () => await Promise.resolve({ route: "supervised" as const }),
      serverStateOf: async () => await Promise.resolve({ kind: "unknown" as const, reason: "unexercised" }),
      fanout,
      sessionEvents: createRcSessionEventLog({ generation: "00000000-0000-4000-8000-0000000000ee", capacity: RC_SESSION_EVENT_LOG_CAPACITY }),
      usageSnapshots: () => [],
      usageSnapshotOf: () => undefined,
      liveRateLimits: () => [],
      latestRateLimit: () => undefined,
      now: () => 0,
      frontDoorStatus: () => FRONTDOOR_STATUS,
      checkReport: async (): Promise<never> => {
        return await Promise.reject(new Error("no REST test drives check.run"));
      },
      doctorReport: async (): Promise<never> => {
        return await Promise.reject(new Error("no REST test drives doctor.run"));
      },
      poolPick: (): never => {
        throw new Error("no REST test drives pool.pick");
      },
      poolNames: () => [],
      ...LIFECYCLE_AND_CODEX_TEST_DEPS,
      sessionList: () => [],
      liveTasks: () => [],
      sessionShow: () => {
        throw new Error("this test serves no sessions");
      },
      resolveLaunch: () => {
        throw new Error("this test resolves no launch");
      },
      events: doorEvents,
    });
    // The listener shape the door's own listener takes: it owns the not-matched 404, the mount owns everything under the prefix.
    const server = http.createServer((request, response) => {
      if (!(request.url ?? "/").startsWith("/__agent-shim/orpc")) {
        response.statusCode = HTTP_STATUS.notFound;
        response.end("outside the mount");
        return;
      }
      const answered = surface.handle(request, response);
      // The door's listener logs a rejection and answers the not-matched 404 itself; this stand-in does the same.
      answered.then(
        (result) => {
          if (!result.matched) {
            response.statusCode = HTTP_STATUS.notFound;
            response.end("no match");
          }
        },
        (error: unknown) => {
          console.error(error);
        },
      );
    });
    await new Promise<void>((resolve) => {
      server.listen(0, "127.0.0.1", () => {
        resolve(undefined);
      });
    });
    const address = server.address();
    if (typeof address !== "object" || address === null) {
      throw new Error("expected a bound TCP server");
    }
    base = `http://127.0.0.1:${String(address.port)}/__agent-shim/orpc`;
    close = async () => {
      await new Promise<void>((resolve) => {
        server.close(() => {
          resolve(undefined);
        });
        server.closeAllConnections();
      });
    };
  });

  afterAll(async () => {
    await close();
    fs.rmSync(configRoot, { recursive: true, force: true });
  });

  /** One plain HTTP call, the shape a non-TypeScript consumer makes: no client library, no envelope. `token: null` sends none (a default parameter would swallow an explicit `undefined`, so absence is spelled `null`). */
  async function call(method: string, path: string, body?: unknown, token: string | null = CONTROL_TOKEN): Promise<{ readonly status: number; readonly type: string | null; readonly text: string }> {
    const answered = await fetch(base + path, {
      method,
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      headers: { ...(body === undefined ? {} : { "content-type": "application/json" }), ...(token === null ? {} : { authorization: `Bearer ${token}` }) },
    });
    return { status: answered.status, type: answered.headers.get("content-type"), text: await answered.text() };
  }

  it("lists sessions over REST with the control token", async () => {
    const listed = await call("GET", "/rest/rc/sessions");
    expect(listed.status).toBe(HTTP_STATUS.ok);
    expect(listed.type).toContain("application/json");
    expect(JSON.parse(listed.text)).toMatchObject({ sessions: [{ id: SESSION_ID }] });
  });

  it("refuses a REST call without the control token, in the same error shape the RPC protocol answers with", async () => {
    const refused = await call("GET", "/rest/rc/sessions", undefined, null);
    expect(refused.status).toBe(HTTP_STATUS.unauthorized);
    expect(JSON.parse(refused.text)).toMatchObject({ code: "UNAUTHORIZED" });
    const wrong = await call("GET", "/rest/rc/sessions", undefined, "not-the-token");
    expect(wrong.status).toBe(HTTP_STATUS.unauthorized);
  });

  it("refuses a REST call whose body fails the shared schema, naming the field", async () => {
    const refused = await call("POST", "/rest/rc/send", { session: SESSION_ID });
    expect(refused.status).toBe(HTTP_STATUS.badRequest);
    expect(refused.text).toContain("text");
  });

  it("answers a verb's refusal with the status of whose fault it is, and the refusal's own text", async () => {
    const answered = async (path: string, body: unknown): Promise<{ readonly status: number; readonly code: string; readonly message: string }> => {
      const { status, text } = await call("POST", path, body);
      return { status, ...RefusalBodySchema.parse(JSON.parse(text)) };
    };
    // A request that can never succeed as written: the verb's own refusals of what the input schema lets through.
    expect(await answered("/rest/rc/turn", { session: SESSION_ID, text: "   " })).toEqual({ status: HTTP_STATUS.badRequest, code: "BAD_REQUEST", message: "a turn needs non-empty text" });
    const slash = await answered("/rest/rc/turn", { session: SESSION_ID, text: " /goal tests pass" });
    expect([slash.status, slash.code]).toEqual([HTTP_STATUS.badRequest, "BAD_REQUEST"]);
    expect(slash.message).toContain("a turn's text starts with /");
    const clearWord = await answered("/rest/rc/goal/set", { session: SESSION_ID, condition: "clear" });
    expect([clearWord.status, clearWord.code]).toEqual([HTTP_STATUS.badRequest, "BAD_REQUEST"]);
    expect(clearWord.message).toContain("cannot be set as a goal condition");
    // A session the door does not observe, as the status and pending reads answer it.
    expect(await answered("/rest/rc/turn", { session: UNOBSERVED_SESSION_ID, text: "carry on" })).toEqual({ status: HTTP_STATUS.notFound, code: "NOT_FOUND", message: `the front door has not observed Remote Control session ${UNOBSERVED_SESSION_ID}` });
    // A session whose state does not let the verb run: no route reaches it, or two launches claim it.
    const unrouted = await answered("/rest/rc/turn", { session: SESSION_ID, text: "carry on" });
    expect([unrouted.status, unrouted.code]).toEqual([HTTP_STATUS.conflict, "CONFLICT"]);
    expect(unrouted.message).toContain("no agent-shim launch's in-process control plugin records session");
    expect(await answered("/rest/rc/goal/set", { session: AMBIGUOUS_SESSION_ID, condition: "tests pass" })).toEqual({ status: HTTP_STATUS.conflict, code: "CONFLICT", message: "two launches claim this session" });
    // A verb that was attempted and not delivered stays an upstream failure.
    expect(await answered("/rest/rc/turn", { session: FAILING_PLUGIN_SESSION_ID, text: "carry on" })).toEqual({ status: HTTP_STATUS.badGateway, code: "BAD_GATEWAY", message: `session ${FAILING_PLUGIN_SESSION_ID}'s control plugin did not complete the request: the plugin cannot submit` });
  });

  it("answers a write's refusal with the status of whose fault it is, and the refusal's own text", async () => {
    const answered = async (path: string, body: unknown): Promise<{ readonly status: number; readonly code: string; readonly message: string }> => {
      const { status, text } = await call("POST", path, body);
      return { status, ...RefusalBodySchema.parse(JSON.parse(text)) };
    };
    // A session the door does not observe, on a plain write and on control requests.
    const missing = rcSessionNotObservedMessage(UNOBSERVED_SESSION_ID);
    expect(await answered("/rest/rc/send", { session: UNOBSERVED_SESSION_ID, text: "hello" })).toEqual({ status: HTTP_STATUS.notFound, code: "NOT_FOUND", message: missing });
    expect(await answered("/rest/rc/set-model", { session: UNOBSERVED_SESSION_ID, model: "opus" })).toEqual({ status: HTTP_STATUS.notFound, code: "NOT_FOUND", message: missing });
    expect(await answered("/rest/rc/end-session", { session: UNOBSERVED_SESSION_ID })).toEqual({ status: HTTP_STATUS.notFound, code: "NOT_FOUND", message: missing });
    // Input the door itself rejects, which the input schema lets through: choices for a request that is not a question.
    tracker.fileStreamEvent(SESSION_ID, { event_type: "control_request", sequence_num: 2, source: "worker", payload: { type: "control_request", request_id: "req_plain", request: { subtype: "can_use_tool", tool_name: "Bash", input: { command: "ls" } } } });
    const choicesForApproval = await answered("/rest/rc/answer", { session: SESSION_ID, request: "req_plain", approve: true, choices: [["SQLite"]] });
    expect([choicesForApproval.status, choicesForApproval.code]).toEqual([HTTP_STATUS.badRequest, "BAD_REQUEST"]);
    expect(choicesForApproval.message).toContain("is not a question");
    tracker.completePending(SESSION_ID, "req_plain");
    // A pending request the door does not observe, and a session only worker calls crossed.
    const unknownRequest = await answered("/rest/rc/answer", { session: SESSION_ID, request: "req_unknown", approve: true });
    expect([unknownRequest.status, unknownRequest.code]).toEqual([HTTP_STATUS.notFound, "NOT_FOUND"]);
    expect(unknownRequest.message).toContain("has not observed control request req_unknown");
    const workerOnly = await answered("/rest/rc/send", { session: WORKER_ONLY_SESSION_ID, text: "hello" });
    expect([workerOnly.status, workerOnly.code]).toEqual([HTTP_STATUS.conflict, "CONFLICT"]);
    expect(workerOnly.message).toContain("no claude.ai OAuth bearer has been observed");
    // The lifecycle writes: an unobserved session, a worker-only one, and one whose state the door could not read, which is never taken as ended.
    expect(await answered("/rest/rc/archive", { session: UNOBSERVED_SESSION_ID })).toEqual({ status: HTTP_STATUS.notFound, code: "NOT_FOUND", message: missing });
    const workerOnlyArchive = await answered("/rest/rc/archive", { session: WORKER_ONLY_SESSION_ID });
    expect([workerOnlyArchive.status, workerOnlyArchive.code]).toEqual([HTTP_STATUS.conflict, "CONFLICT"]);
    const unconfirmed = await answered("/rest/rc/archive", { session: SESSION_ID });
    expect([unconfirmed.status, unconfirmed.code]).toEqual([HTTP_STATUS.conflict, "CONFLICT"]);
    expect(unconfirmed.message).toContain("could not confirm");
    // A write that was attempted and not delivered stays an upstream failure.
    expect(await answered("/rest/rc/set-model", { session: SESSION_ID, model: UNREACHABLE_MARKER })).toEqual({ status: HTTP_STATUS.badGateway, code: "BAD_GATEWAY", message: `the door could not reach the API host to set the model on session ${SESSION_ID}: ECONNREFUSED` });
  });

  it("delivers a write over REST and answers with the operation's own shape", async () => {
    const sent = await call("POST", "/rest/rc/send", { session: SESSION_ID, text: "hello" });
    expect(sent.status).toBe(HTTP_STATUS.ok);
    expect(JSON.parse(sent.text)).toEqual({ session: SESSION_ID, sequenceNums: WRITE_SEQUENCE_NUMS });
  });

  it("lists a pending question's questions and options over REST, and carries an answer's choices to the operation", async () => {
    const questions = [{ question: "Which database?", header: "Database", multiSelect: false, options: [{ label: "Postgres", description: "relational" }, { label: "SQLite" }] }];
    tracker.fileStreamEvent(SESSION_ID, { event_type: "control_request", sequence_num: 1, source: "worker", payload: { type: "control_request", request_id: "req_q", request: { subtype: "can_use_tool", tool_name: "AskUserQuestion", input: { questions } } } });
    const listed: unknown = JSON.parse((await call("GET", `/rest/rc/pending?session=${SESSION_ID}`)).text);
    expect(listed).toMatchObject({ pending: [{ requestId: "req_q", questions }] });
    const chosen = await call("POST", "/rest/rc/answer", { session: SESSION_ID, request: "req_q", approve: true, choices: [["SQLite", { text: "fmt" }]] });
    expect(chosen.status).toBe(HTTP_STATUS.ok);
    expect(answerDecisions.at(-1)).toEqual({ approve: true, message: undefined, choices: [["SQLite", { text: "fmt" }]] });
    // The schema refuses what the operation never sees: choices with a denial, an empty selection list, a zero option number and blank free text.
    for (const refusedBody of [
      { session: SESSION_ID, request: "req_q", approve: false, choices: [["SQLite"]] },
      { session: SESSION_ID, request: "req_q", approve: true, choices: [[]] },
      { session: SESSION_ID, request: "req_q", approve: true, choices: [[0]] },
      { session: SESSION_ID, request: "req_q", approve: true, choices: [[{ text: " " }]] },
    ]) {
      expect((await call("POST", "/rest/rc/answer", refusedBody)).status).toBe(HTTP_STATUS.badRequest);
    }
    tracker.completePending(SESSION_ID, "req_q");
  });

  it("describes the pending questions and the answer's choices in the OpenAPI document", async () => {
    const doc: unknown = JSON.parse((await call("GET", "/openapi.json")).text);
    const text = JSON.stringify(doc);
    // The document is the MCP tools' source, so the fields a caller needs to list and answer a question must be in it by name.
    expect(text).toContain('"choices"');
    expect(text).toContain('"multiSelect"');
    expect(text).toContain('"unanswerable"');
  });

  it("names over REST each session whose requests the door did not list, with the count", async () => {
    const crowded = "cse_00000000-0000-4000-8000-0000000000cc";
    seedSession(tracker, crowded);
    for (let index = 0; index <= RC_PENDING_PER_SESSION_MAX; index += 1) {
      tracker.fileStreamEvent(crowded, { event_type: "control_request", sequence_num: index, source: "worker", payload: { type: "control_request", request_id: `req-${String(index)}`, request: { subtype: "can_use_tool", tool_name: "Bash", input: {} } } });
    }
    const listed = await call("GET", `/rest/rc/pending?session=${crowded}`);
    expect(listed.status).toBe(HTTP_STATUS.ok);
    const body: unknown = JSON.parse(listed.text);
    expect(body).toMatchObject({ dropped: [{ sessionId: crowded, count: 1 }] });
    const quiet: unknown = JSON.parse((await call("GET", `/rest/rc/pending?session=${SESSION_ID}`)).text);
    expect(quiet).toEqual({ pending: [] });
    // The crowded session archives, so the cases after this one see the one session they were written against.
    const archive = tracker.observeExchange({ method: "POST", url: `/v1/code/sessions/${crowded}/archive`, headers: { authorization: "Bearer b" } });
    archive?.onResponse(HTTP_STATUS.ok, {});
    archive?.onEnd();
  });

  it("decodes query parameters and keeps the named-session refusal rule", async () => {
    const named = await call("GET", `/rest/rc/status?session=${SESSION_ID}`);
    expect(named.status).toBe(HTTP_STATUS.ok);
    expect(JSON.parse(named.text)).toMatchObject({ statuses: [{ id: SESSION_ID, pid: 4_001, cwd: "/repo", name: "fix the thing", identity: "work" }] });
    const unknown = await call("GET", "/rest/rc/status?session=cse_00000000-0000-4000-8000-0000000000ff");
    expect(unknown.status).toBe(HTTP_STATUS.notFound);
    expect(unknown.text).toContain("has not observed Remote Control session");
  });

  it("serves the configuration writes over REST, behind the control token, in the verbs' own result shape", async () => {
    const refused = await call("POST", "/rest/config/identity/add", { name: "work" }, null);
    expect(refused.status).toBe(HTTP_STATUS.unauthorized);
    expect(fs.existsSync(nodePath.join(configRoot, "identities", "work"))).toBe(false);

    const created = await call("POST", "/rest/config/identity/add", { name: "work" });
    expect(created.status).toBe(HTTP_STATUS.ok);
    expect(JSON.parse(created.text)).toEqual({ action: "created", kind: "identity", name: "work", value: { name: "work", allowAmbientCredential: false } });

    const duplicate = await call("POST", "/rest/config/identity/add", { name: "work" });
    expect(duplicate.status).toBe(HTTP_STATUS.conflict);
    expect(JSON.parse(duplicate.text)).toMatchObject({ code: "CONFLICT" });

    const unconfirmed = await call("POST", "/rest/config/identity/remove", { name: "work", confirm: false });
    expect(unconfirmed.status).toBe(HTTP_STATUS.badRequest);
    expect(JSON.parse(unconfirmed.text)).toMatchObject({ code: "BAD_REQUEST" });
  });

  it("refuses a command credential source over REST and leaves the identity without a credential", async () => {
    await call("POST", "/rest/config/identity/add", { name: "scripted" });
    const refused = await call("POST", "/rest/config/identity/set", { name: "scripted", credential: { sources: [{ command: ["sh", "-c", "echo token"] }] } });
    expect(refused.status).toBe(HTTP_STATUS.badRequest);
    const shown = await call("POST", "/rest/config/identity/set", { name: "scripted", allowAmbientCredential: false });
    expect(JSON.parse(shown.text)).toMatchObject({ value: { name: "scripted", allowAmbientCredential: false } });
    expect(JSON.parse(shown.text)).not.toHaveProperty("value.credential");
  });

  it("serves the OpenAPI document under the same token, describing exactly the annotated surface", async () => {
    const refused = await call("GET", "/openapi.json", undefined, null);
    expect(refused.status).toBe(HTTP_STATUS.unauthorized);
    const doc = await call("GET", "/openapi.json");
    expect(doc.status).toBe(HTTP_STATUS.ok);
    const parsed = JSON.parse(doc.text) as { info: { title: string; version: string }; paths: Record<string, { get?: { description?: string; responses?: Record<string, { content?: Record<string, unknown> } | undefined> } | undefined }> };
    expect(parsed.info.title).toBe("agent-shim front door API");
    expect(parsed.info.version).toMatch(/^\d+\.\d+\.\d+/);
    expect(Object.keys(parsed.paths).sort()).toEqual(EXPECTED_REST_PATHS);
    // The two report procedures say under what environment they collect, in the same words, and name the statuses of their failures.
    for (const route of ["/rest/check", "/rest/doctor"]) {
      const description = parsed.paths[route]?.get?.description ?? "";
      expect(description, route).toContain(DOOR_REPORT_ENVIRONMENT_NOTE);
      expect(description, route).toContain("504 when the worker outlasted its deadline or stalled");
    }
    // The SSE routes describe their wire shape, so a consumer knows what the stream is before dialling it.
    const streamResponses = parsed.paths["/rest/rc/events"]?.get?.responses;
    expect(Object.keys(streamResponses?.["200"]?.content ?? {})).toContain("text/event-stream");
  });

  it("describes the send procedure as a peer message the receiving session may hold, never as a person's typed turn", async () => {
    const doc = await call("GET", "/openapi.json");
    const parsed = JSON.parse(doc.text) as { paths: Record<string, { post?: { description?: string } } | undefined> };
    const description = parsed.paths["/rest/rc/send"]?.post?.description ?? "";
    expect(description).toBe(RC_SEND_DELIVERY_NOTE);
    expect(description).toContain("message from another session");
    expect(description).toContain("crossSessionInbound");
  });

  it("carries every operation's Zod schemas and their constraints in the document", async () => {
    const doc = await call("GET", "/openapi.json");
    interface Operation { "x-agent-shim-read-only"?: boolean; requestBody?: { content?: Record<string, { schema?: unknown }> }; responses?: Record<string, { content?: Record<string, { schema?: unknown }> }> }
    const parsed = JSON.parse(doc.text) as { paths: Record<string, Record<string, Operation>> };
    // An empty schema or `anyOf: [{}, {not: {}}]` is what a document generated without schemas carries; every JSON response must describe a real shape instead.
    // A union (a discriminated answer such as the session events page) is constrained exactly when every member is, which still rejects the `anyOf: [{}, {not: {}}]` placeholder since its first member is empty.
    const isUnconstrained = (schema: unknown): boolean => {
      if (typeof schema !== "object" || schema === null) {
        return true;
      }
      const members = "anyOf" in schema ? schema.anyOf : "oneOf" in schema ? schema.oneOf : undefined;
      if (Array.isArray(members)) {
        return members.length === 0 || members.some((member: unknown) => isUnconstrained(member));
      }
      return !("type" in schema || "properties" in schema || "$ref" in schema || "items" in schema || "enum" in schema || "const" in schema);
    };
    const operations = Object.values(parsed.paths).flatMap((byMethod) => Object.values(byMethod));
    expect(operations.length).toBeGreaterThan(0);
    for (const operation of operations) {
      const ok = operation.responses?.["200"]?.content;
      const json = ok?.["application/json"];
      if (json !== undefined) {
        expect(isUnconstrained(json.schema)).toBe(false);
      }
    }
    const send = parsed.paths["/rest/rc/send"]?.post?.requestBody?.content?.["application/json"]?.schema;
    expect(send).toMatchObject({ type: "object", properties: { session: { type: "string", minLength: 1 }, text: { type: "string", minLength: 1 } } });
    expect(parsed.paths["/rest/launch/resolve"]?.post?.["x-agent-shim-read-only"]).toBe(true);
    expect(parsed.paths["/rest/rc/send"]?.post?.["x-agent-shim-read-only"]).toBeUndefined();
    const resolve = parsed.paths["/rest/launch/resolve"]?.post?.requestBody?.content?.["application/json"]?.schema;
    expect(resolve).toMatchObject({ type: "object", properties: { path: { type: "string", minLength: 1 }, argv: { type: "array" }, env: { type: "object" } }, required: ["path"] });
  });

  it("still serves the RPC protocol beside the REST routes, on the procedure paths the typed clients use", async () => {
    // The web client's own call shape: a POST of the oRPC JSON envelope on the procedure's path. The REST annotation of `/rc/sessions` (GET) must not capture it.
    const answered = await fetch(`${base}/rc/list`, { method: "POST", headers: { "content-type": "application/json", authorization: `Bearer ${CONTROL_TOKEN}` }, body: JSON.stringify({ json: {} }) });
    expect(answered.status).toBe(HTTP_STATUS.ok);
    expect(JSON.parse(await answered.text())).toMatchObject({ json: { sessions: [{ id: SESSION_ID }] } });
  });

  it("lets a method with no annotated route fall through to the 404 the listener owns", async () => {
    // `/rest/rc/sessions` is annotated GET-only, so a POST names no REST route; `/rest` is no procedure's path either, so the RPC handler declines it too and the mount reports no match.
    const fallen = await call("POST", "/rest/rc/sessions", {});
    expect(fallen.status).toBe(HTTP_STATUS.notFound);
  });

  it("streams the SSE route over plain HTTP, one event as one data frame", async () => {
    const answered = await fetch(`${base}/rest/rc/events?session=${SESSION_ID}`, { headers: { authorization: `Bearer ${CONTROL_TOKEN}` } });
    expect(answered.status).toBe(HTTP_STATUS.ok);
    expect(answered.headers.get("content-type")).toContain("text/event-stream");
    if (answered.body === null) {
      throw new Error("expected a streaming body");
    }
    const frame = firstSseData(answered.body);
    // The subscription is live only once its request has landed, so the publish waits a beat for the door to have served it.
    await new Promise((resolve) => {
      setTimeout(resolve, SETTLE_MS);
    });
    const event: RcStreamEvent = { session: SESSION_ID, envelope: { event_type: "message", sequence_num: 1, source: "worker", payload: { message: "rest" } } };
    fanout.publish(event);
    const delivered = (await frame) as { session: string; envelope: { sequence_num: number; payload: { message: string } } };
    expect(delivered.session).toBe(SESSION_ID);
    expect(delivered.envelope.sequence_num).toBe(1);
    expect(delivered.envelope.payload.message).toBe("rest");
  });
});
