import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { generateCa, LOOPBACK_LEAF_NAMES, mintLeaf, type CaMaterial } from "./connect";
import { KEYGEN_TIMEOUT_MS } from "./connectTestWorld";
import { createRcApiNodeHandler, frontDoorRcApiClient } from "./rcApi";
import { RC_GOAL_CONDITION_MAX_CHARS, RC_SESSION_COMMAND_MAX_WAIT_MS, RC_TURN_TEXT_MAX_CHARS, type RcCompactOptions, type RcSessionCommandResult } from "./rcSessionCommands";
import { createRcEventFanout } from "./rcStream";
import { HTTP_STATUS } from "../codex/http";
import { createRcSessionTracker, RC_IDLE_EXPIRY_MS } from "./rcSessions";
import type { RcServerState } from "./rcSchemas";
import type { RcAnswerDecision, RcEventWriteResult, RcSessionLifecycleResult } from "./rcWrites";
import { createFrontDoorServer, listenFrontDoor } from "./server";

/**
 * The end-to-end proof of the wider control-verb family on the typed API: the door's real server builder serving the Remote Control router as its one pre-pipeline surface, over TLS signed by a freshly generated CA, reached by the CLI's own TLS-pinned client. The write operations are recording stand-ins (the operations' own behaviour over a real dial is the self-host e2e's subject); what this file proves is the mount's part: the token middleware, the procedure-to-operation wiring, and the output contract naming the minted request id, all across real transport and in both directions of validation. The input enums' narrowing is asserted at the schema source in `rcWrites.test.ts` (the typed client refuses an out-of-enum input at compile time, which is the narrowing working).
 */

/** The token the mounted door accepts, standing in for the per-generation value the real door writes owner-only. */
const CONTROL_TOKEN = "e2e-control-token";
/** The session id the recording operations echo, of the protocol's own shape. */
const SESSION_ID = "cse_00000000-0000-4000-8000-000000000001";
/** The request id every recording write answers with, so a procedure's output naming it proves the id crossed the mount. */
const MINTED_REQUEST_ID = "minted-00000000-0000-4000-8000-000000000002";
/** The sequence numbers the recording writes answer with, named so the literal never reads as a magic number. */
const ANSWERED_SEQUENCE_NUM = 411;
/** The token counts the recorded compaction reports, distinct so the answer is seen to carry both. */
const COMPACT_PRE_TOKENS = 1200;
const COMPACT_POST_TOKENS = 300;

/** The wait bound the set call names, so the procedure is seen to hand it through. */
const COMMAND_WAIT_MS = 30_000;
const TURN_UUID = "00000000-0000-4000-8000-0000000000a1";
/** The version gate's warning one fake verb answers with, as a session on an unverified patch release gets it. */
const UNVERIFIED_WARNING = "Claude Code 9.9.9 has not been verified for goal, compaction and turn control";

const SEQUENCE_NUMS = [ANSWERED_SEQUENCE_NUM];

describe("the wider control-verb family on the door's typed API, end to end over its own TLS", () => {
  let ca: CaMaterial;
  let port: number;
  let close: (() => Promise<void>) | undefined;
  /** Every operation call the mount carried out, so the assertions read exactly what each procedure handed its dependency. */
  const calls: { readonly op: string; readonly args: readonly unknown[] }[] = [];
  /** A recording stand-in for one operation: notes what it was handed and answers with the fixed delivered write. */
  const note = async (op: string, args: readonly unknown[]): Promise<RcEventWriteResult> => {
    calls.push({ op, args });
    return await Promise.resolve({ ok: true, sequenceNums: [...SEQUENCE_NUMS], requestId: MINTED_REQUEST_ID });
  };

  /** The options a verb was handed, without the request's abort signal. */
  const withoutSignal = (options: RcCompactOptions): Record<string, unknown> => ({ ...(options.waitMs === undefined ? {} : { waitMs: options.waitMs }), ...(options.instructions === undefined ? {} : { instructions: options.instructions }) });
  /** The same recording for the goal and compaction verbs, answering with the report each one is handed. */
  const noteCommand = async <T>(op: string, args: readonly unknown[], report: T): Promise<RcSessionCommandResult<T>> => {
    calls.push({ op, args });
    return await Promise.resolve({ ok: true, report });
  };
  /** The same recording for the archive and unarchive operations, answering with the host states each one is handed. */
  const noteLifecycle = async (op: string, args: readonly unknown[], states: { readonly before: RcServerState; readonly after: RcServerState }): Promise<RcSessionLifecycleResult> => {
    calls.push({ op, args });
    return await Promise.resolve({ ok: true, ...states });
  };

  beforeAll(async () => {
    ca = generateCa(new Date());
    const doorApi = createRcApiNodeHandler({
      expectedToken: CONTROL_TOKEN,
      list: () => [],
      statusOf: () => [],
      pendingOf: () => [],
      inject: async (session, text) => note("inject", [session, text]),
      answer: async (session, request, decision) => note("answer", [session, request, decision]),
      interrupt: async (session) => note("interrupt", [session]),
      setModel: async (session, model) => note("setModel", [session, model]),
      setPermissionMode: async (session, mode) => note("setPermissionMode", [session, mode]),
      endSession: async (session, reason) => note("endSession", [session, reason]),
      archive: async (session, force) => noteLifecycle("archive", [session, force], { before: { kind: "read", status: "active", connectionStatus: "disconnected" }, after: { kind: "read", status: "archived", connectionStatus: "disconnected" } }),
      unarchive: async (session, force) => noteLifecycle("unarchive", [session, force], { before: { kind: "read", status: "archived" }, after: { kind: "unknown", reason: "the host answered 401 to the session read" } }),
      rename: async (session, title) => {
        calls.push({ op: "rename", args: [session, title] });
        return await Promise.resolve({ ok: true as const, title });
      },
      getUsage: async (session, skipBehaviors) => note("getUsage", [session, skipBehaviors]),
      getContextUsage: async (session, detail) => note("getContextUsage", [session, detail]),
      readFile: async (session, path, options) => note("readFile", [session, path, options]),
      fileSuggestions: async (session, query) => note("fileSuggestions", [session, query]),
      keepAlive: async (session) => note("keepAlive", [session]),
      mcpStatus: async (session) => note("mcpStatus", [session]),
      mcpReconnect: async (session, serverName) => note("mcpReconnect", [session, serverName]),
      mcpAuthenticate: async (session, serverName, redirectUri) => note("mcpAuthenticate", [session, serverName, redirectUri]),
      mcpOAuthCallbackUrl: async (session, serverName, callbackUrl) => note("mcpOAuthCallbackUrl", [session, serverName, callbackUrl]),
      teleport: async (session, marker) => note("teleport", [session, marker]),
      // The options are recorded without their abort signal, which every request carries and no assertion can name.
      goalGet: async (session, options) => noteCommand("goalGet", [session, withoutSignal(options)], { route: "supervised" as const, goal: { condition: "the build is green", iterations: 2, lastCheck: "one test still fails" } }),
      goalSet: async (session, condition, options) => noteCommand("goalSet", [session, condition, withoutSignal(options)], { route: "self-hosted" as const, condition, superseded: "the docs are updated" }),
      goalClear: async (session, options) => noteCommand("goalClear", [session, withoutSignal(options)], { route: "supervised" as const, cleared: null, warnings: [UNVERIFIED_WARNING] }),
      turn: async (session, text, options) => noteCommand("turn", [session, text, withoutSignal(options)], { route: "supervised" as const, uuid: TURN_UUID }),
      routeOf: async () => await Promise.resolve({ route: null, refused: "unexercised" }),
      serverStateOf: async () => await Promise.resolve({ kind: "unknown" as const, reason: "unexercised" }),
      compact: async (session, options) => noteCommand("compact", [session, withoutSignal(options), options.signal instanceof AbortSignal], { route: "supervised" as const, trigger: "plugin", preTokens: COMPACT_PRE_TOKENS, postTokens: COMPACT_POST_TOKENS }),
      fanout: createRcEventFanout(),
    });
    const server = createFrontDoorServer(
      async () => {
        await Promise.resolve();
      },
      () => undefined,
      mintLeaf(ca, LOOPBACK_LEAF_NAMES, new Date()),
      undefined,
      [doorApi],
    );
    const handle = await listenFrontDoor(server, { ca: ca.certPem });
    port = handle.port;
    close = handle.close;
  }, KEYGEN_TIMEOUT_MS);

  afterAll(async () => {
    await close?.();
  });

  it("serves one verb per family through the real mount, each answer naming the minted request id beside the sequence numbers", async () => {
    const api = frontDoorRcApiClient(port, ca.certPem, CONTROL_TOKEN);
    // The simple session-bound verbs: end-session carries its optional reason, keep-alive is the one payload with no request envelope and so no request id in its answer.
    expect(await api.rc.endSession({ session: SESSION_ID, reason: "done for today" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.keepAlive({ session: SESSION_ID })).toEqual({ session: SESSION_ID, sequenceNums: SEQUENCE_NUMS });
    // The query verbs: usage, context usage with the SDK's own detail level, and the file read with its byte cap and encoding.
    expect(await api.rc.getUsage({ session: SESSION_ID, skipBehaviors: true })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.getContextUsage({ session: SESSION_ID, detail: "summary" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.readFile({ session: SESSION_ID, path: "src/index.ts", maxBytes: 4096, encoding: "base64" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.fileSuggestions({ session: SESSION_ID, query: "src/front" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    // The teleport write: the one verb with no request envelope, so its answer names no request id.
    expect(await api.rc.teleport({ session: SESSION_ID, marker: "__ULTRAPAN_TELEPORT_LOCAL__" })).toEqual({ session: SESSION_ID, sequenceNums: SEQUENCE_NUMS });
    // The mcp_* family.
    expect(await api.rc.mcpStatus({ session: SESSION_ID })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.mcpReconnect({ session: SESSION_ID, serverName: "github" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.mcpAuthenticate({ session: SESSION_ID, serverName: "github", redirectUri: "https://example.com/cb" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(await api.rc.mcpOAuthCallbackUrl({ session: SESSION_ID, serverName: "github", callbackUrl: "https://example.com/cb?code=x" })).toEqual({ session: SESSION_ID, request: MINTED_REQUEST_ID, sequenceNums: SEQUENCE_NUMS });
    expect(calls).toEqual([
      { op: "endSession", args: [SESSION_ID, "done for today"] },
      { op: "keepAlive", args: [SESSION_ID] },
      { op: "getUsage", args: [SESSION_ID, true] },
      { op: "getContextUsage", args: [SESSION_ID, "summary"] },
      { op: "readFile", args: [SESSION_ID, "src/index.ts", { maxBytes: 4096, encoding: "base64" }] },
      { op: "fileSuggestions", args: [SESSION_ID, "src/front"] },
      { op: "teleport", args: [SESSION_ID, "__ULTRAPAN_TELEPORT_LOCAL__"] },
      { op: "mcpStatus", args: [SESSION_ID] },
      { op: "mcpReconnect", args: [SESSION_ID, "github"] },
      { op: "mcpAuthenticate", args: [SESSION_ID, "github", "https://example.com/cb"] },
      { op: "mcpOAuthCallbackUrl", args: [SESSION_ID, "github", "https://example.com/cb?code=x"] },
    ]);
  });

  it("serves the goal, compaction and turn verbs, each answer carrying the session's report and the route that served it, with the request's signal handed through and the wait bounded", async () => {
    const api = frontDoorRcApiClient(port, ca.certPem, CONTROL_TOKEN);
    const before = calls.length;
    expect(await api.rc.goalGet({ session: SESSION_ID })).toEqual({ session: SESSION_ID, route: "supervised", goal: { condition: "the build is green", iterations: 2, lastCheck: "one test still fails" } });
    expect(await api.rc.goalSet({ session: SESSION_ID, condition: "the build is green", waitMs: COMMAND_WAIT_MS })).toEqual({ session: SESSION_ID, route: "self-hosted", condition: "the build is green", superseded: "the docs are updated" });
    // The version gate's warning on a session running an unverified patch release reaches the caller as the answer's own field, through the schema.
    expect(await api.rc.goalClear({ session: SESSION_ID })).toEqual({ session: SESSION_ID, route: "supervised", cleared: null, warnings: [UNVERIFIED_WARNING] });
    expect(await api.rc.compact({ session: SESSION_ID })).toEqual({ session: SESSION_ID, route: "supervised", trigger: "plugin", preTokens: COMPACT_PRE_TOKENS, postTokens: COMPACT_POST_TOKENS });
    await api.rc.compactWithInstructions({ session: SESSION_ID, instructions: "keep the decisions" });
    await expect(api.rc.goalSet({ session: SESSION_ID, condition: "x", waitMs: RC_SESSION_COMMAND_MAX_WAIT_MS + 1 })).rejects.toMatchObject({ code: "BAD_REQUEST" });
    // A condition that fits once trimmed is accepted whatever whitespace surrounds it; the verb sets the trimmed one.
    const fits = "x".repeat(RC_GOAL_CONDITION_MAX_CHARS);
    expect(await api.rc.goalSet({ session: SESSION_ID, condition: `  ${fits}  ` })).toMatchObject({ condition: fits });
    calls.pop();
    // A person's turn is carried as typed, surrounding whitespace included; text that is only whitespace is the router's to refuse, and the wait bound is the same.
    expect(await api.rc.turn({ session: SESSION_ID, text: "  carry on  ", waitMs: COMMAND_WAIT_MS })).toEqual({ session: SESSION_ID, route: "supervised", uuid: TURN_UUID });
    await expect(api.rc.turn({ session: SESSION_ID, text: "" })).rejects.toMatchObject({ code: "BAD_REQUEST" });
    await expect(api.rc.turn({ session: SESSION_ID, text: "x".repeat(RC_TURN_TEXT_MAX_CHARS + 1) })).rejects.toMatchObject({ code: "BAD_REQUEST" });
    expect(calls.slice(before)).toEqual([
      { op: "goalGet", args: [SESSION_ID, {}] },
      { op: "goalSet", args: [SESSION_ID, "the build is green", { waitMs: COMMAND_WAIT_MS }] },
      { op: "goalClear", args: [SESSION_ID, {}] },
      { op: "compact", args: [SESSION_ID, {}, true] },
      { op: "compact", args: [SESSION_ID, { instructions: "keep the decisions" }, true] },
      { op: "turn", args: [SESSION_ID, "  carry on  ", { waitMs: COMMAND_WAIT_MS }] },
    ]);
  });

  it("refuses a caller without this generation's control token before any operation runs", async () => {
    // The same token middleware the whole mount shares refuses a caller without it, and no operation is carried out: the recording log holds exactly what it held before.
    const callsBefore = calls.length;
    const wrongToken = frontDoorRcApiClient(port, ca.certPem, "not-the-control-token");
    await expect(wrongToken.rc.mcpStatus({ session: SESSION_ID })).rejects.toMatchObject({ code: "UNAUTHORIZED" });
    await expect(wrongToken.rc.endSession({ session: SESSION_ID })).rejects.toMatchObject({ code: "UNAUTHORIZED" });
    expect(calls.length).toBe(callsBefore);
  });

  it("carries an undelivered write as the operation's verbose message, the same refusal the bespoke routes answer 502 with", async () => {
    const surface = createRcApiNodeHandler({
      expectedToken: CONTROL_TOKEN,
      list: () => [],
      statusOf: () => [],
      pendingOf: () => [],
      inject: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      answer: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      interrupt: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      setModel: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      setPermissionMode: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      endSession: async () => await Promise.resolve({ ok: false, message: "the front door has not observed Remote Control session cse_missing" }),
      archive: async () => await Promise.resolve({ ok: false, message: "session cse_running's worker is still connected", refusal: "session-state" as const }),
      unarchive: async () => await Promise.resolve({ ok: false, message: "the API host refused to unarchive session cse_refused (HTTP 403): untrusted device" }),
      rename: async () => await Promise.resolve({ ok: false, message: "the API host refused to title session cse_refused (HTTP 403): untrusted device" }),
      getUsage: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      getContextUsage: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      readFile: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      fileSuggestions: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      keepAlive: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      mcpStatus: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      mcpReconnect: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      mcpAuthenticate: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      mcpOAuthCallbackUrl: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      teleport: async () => await Promise.resolve({ ok: false, message: "unexercised" }),
      goalGet: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      goalSet: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      goalClear: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      compact: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      turn: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      routeOf: async () => await Promise.resolve({ route: null, refused: "unexercised" }),
      serverStateOf: async () => await Promise.resolve({ kind: "unknown" as const, reason: "unexercised" }),
      fanout: createRcEventFanout(),
    });
    const server = createFrontDoorServer(
      async () => {
        await Promise.resolve();
      },
      () => undefined,
      mintLeaf(ca, LOOPBACK_LEAF_NAMES, new Date()),
      undefined,
      [surface],
    );
    const handle = await listenFrontDoor(server, { ca: ca.certPem });
    try {
      const api = frontDoorRcApiClient(handle.port, ca.certPem, CONTROL_TOKEN);
      await expect(api.rc.endSession({ session: "cse_missing" })).rejects.toMatchObject({ code: "BAD_GATEWAY", message: "the front door has not observed Remote Control session cse_missing" });
      // A lifecycle write the door refused itself is CONFLICT; one the host refused is an upstream failure.
      await expect(api.rc.archive({ session: "cse_running" })).rejects.toMatchObject({ code: "CONFLICT", message: "session cse_running's worker is still connected" });
      await expect(api.rc.unarchive({ session: "cse_refused", force: true })).rejects.toMatchObject({ code: "BAD_GATEWAY", message: "the API host refused to unarchive session cse_refused (HTTP 403): untrusted device" });
    } finally {
      await handle.close();
    }
  });
  it("archives and unarchives through the real mount, handing the force flag through and answering with the host's state before and after", async () => {
    const api = frontDoorRcApiClient(port, ca.certPem, CONTROL_TOKEN);
    const callsBefore = calls.length;
    expect(await api.rc.archive({ session: SESSION_ID })).toEqual({ session: SESSION_ID, before: { kind: "read", status: "active", connectionStatus: "disconnected" }, after: { kind: "read", status: "archived", connectionStatus: "disconnected" } });
    expect(await api.rc.unarchive({ session: SESSION_ID, force: true })).toEqual({ session: SESSION_ID, before: { kind: "read", status: "archived" }, after: { kind: "unknown", reason: "the host answered 401 to the session read" } });
    expect(calls.slice(callsBefore)).toEqual([
      { op: "archive", args: [SESSION_ID, false] },
      { op: "unarchive", args: [SESSION_ID, true] },
    ]);
  });

  it("sets a session's title through the real mount, handing the session and the title to the operation", async () => {
    const api = frontDoorRcApiClient(port, ca.certPem, CONTROL_TOKEN);
    const callsBefore = calls.length;
    expect(await api.rc.rename({ session: SESSION_ID, title: "quentin" })).toEqual({ session: SESSION_ID, title: "quentin" });
    expect(calls.slice(callsBefore)).toEqual([{ op: "rename", args: [SESSION_ID, "quentin"] }]);
  });

  it("lists a pending question's questions and carries an answer's choices to the operation, through the typed client", async () => {
    const session = "cse_00000000-0000-4000-8000-0000000000d1";
    const tracker = createRcSessionTracker({ now: () => Date.now(), idleMs: RC_IDLE_EXPIRY_MS });
    const heartbeat = tracker.observeExchange({ method: "POST", url: `/v1/code/sessions/${session}/worker/heartbeat`, headers: { authorization: "Bearer b" } });
    heartbeat?.onResponse(HTTP_STATUS.ok, {});
    heartbeat?.onEnd();
    const questions = [{ question: "Which checks?", header: "Checks", multiSelect: true, options: [{ label: "lint", description: "style" }, { label: "test" }] }];
    tracker.fileStreamEvent(session, { event_type: "control_request", sequence_num: 1, source: "worker", payload: { type: "control_request", request_id: "req_typed", request: { subtype: "can_use_tool", tool_name: "AskUserQuestion", input: { questions } } } });
    const decisions: RcAnswerDecision[] = [];
    const unused = async (): Promise<RcEventWriteResult> => await Promise.resolve({ ok: false, message: "unexercised" });
    const unusedCommand = async (): Promise<RcSessionCommandResult<never>> => await Promise.resolve({ ok: false, message: "unexercised" });
    const surface = createRcApiNodeHandler({
      expectedToken: CONTROL_TOKEN,
      list: tracker.list,
      statusOf: (sessionId?: string) => tracker.statusOf(sessionId),
      pendingOf: (sessionId?: string) => tracker.pendingOf(sessionId),
      inject: unused,
      answer: async (_session, _request, decision) => {
        decisions.push(decision);
        return await Promise.resolve({ ok: true, sequenceNums: [1] });
      },
      interrupt: unused,
      setModel: unused,
      setPermissionMode: unused,
      endSession: unused,
      archive: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      unarchive: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      rename: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      getUsage: unused,
      getContextUsage: unused,
      readFile: unused,
      fileSuggestions: unused,
      keepAlive: unused,
      mcpStatus: unused,
      mcpReconnect: unused,
      mcpAuthenticate: unused,
      mcpOAuthCallbackUrl: unused,
      teleport: unused,
      goalGet: unusedCommand,
      goalSet: unusedCommand,
      goalClear: unusedCommand,
      compact: unusedCommand,
      turn: unusedCommand,
      routeOf: async (id: string) => await Promise.resolve({ route: null, refused: `no route for ${id}` }),
      serverStateOf: async (id: string) => await Promise.resolve({ kind: "read" as const, status: "archived", connectionStatus: `seen ${id}` }),
      fanout: createRcEventFanout(),
    });
    const server = createFrontDoorServer(
      async () => {
        await Promise.resolve();
      },
      () => undefined,
      mintLeaf(ca, LOOPBACK_LEAF_NAMES, new Date()),
      undefined,
      [surface],
    );
    const handle = await listenFrontDoor(server, { ca: ca.certPem });
    try {
      const api = frontDoorRcApiClient(handle.port, ca.certPem, CONTROL_TOKEN);
      const listed = await api.rc.pending({ session });
      expect(listed.pending[0]?.questions).toEqual(questions);
      await api.rc.answer({ session, request: "req_typed", approve: true, choices: [["lint", 2, { text: "fmt" }]] });
      expect(decisions).toEqual([{ approve: true, message: undefined, choices: [["lint", 2, { text: "fmt" }]] }]);
      // The shared schema refuses choices that come with a denial before the operation is reached.
      await expect(api.rc.answer({ session, request: "req_typed", approve: false, choices: [["lint"]] })).rejects.toMatchObject({ code: "BAD_REQUEST" });
      expect(decisions).toHaveLength(1);
      // The status read carries, beside each session, the route the goal, compaction and turn verbs would take for it, read through the same router they use.
      const status = await api.rc.status({ session });
      expect(status.statuses.map((entry) => [entry.id, entry.route])).toEqual([[session, { route: null, refused: `no route for ${session}` }]]);
      // Beside the route it carries what the API host says about the session, read per session through the same call.
      expect(status.statuses.map((entry) => [entry.id, entry.serverState])).toEqual([[session, { kind: "read", status: "archived", connectionStatus: `seen ${session}` }]]);
    } finally {
      await handle.close();
    }
  });

  it("uses routesOf once across multiple sessions in rc.status instead of calling routeOf per session", async () => {
    const sessionA = "cse_00000000-0000-4000-8000-0000000000e1";
    const sessionB = "cse_00000000-0000-4000-8000-0000000000e2";
    const tracker = createRcSessionTracker({ now: () => Date.now(), idleMs: RC_IDLE_EXPIRY_MS });
    for (const session of [sessionA, sessionB]) {
      const heartbeat = tracker.observeExchange({ method: "POST", url: `/v1/code/sessions/${session}/worker/heartbeat`, headers: { authorization: "Bearer b" } });
      heartbeat?.onResponse(HTTP_STATUS.ok, {});
      heartbeat?.onEnd();
    }
    let singleRouteCalls = 0;
    const batchCalls: (readonly string[])[] = [];
    const unused = async (): Promise<RcEventWriteResult> => await Promise.resolve({ ok: false, message: "unexercised" });
    const unusedCommand = async (): Promise<RcSessionCommandResult<never>> => await Promise.resolve({ ok: false, message: "unexercised" });
    const surface = createRcApiNodeHandler({
      expectedToken: CONTROL_TOKEN,
      list: tracker.list,
      statusOf: (sessionId?: string) => tracker.statusOf(sessionId),
      pendingOf: (sessionId?: string) => tracker.pendingOf(sessionId),
      inject: unused,
      answer: unused,
      interrupt: unused,
      setModel: unused,
      setPermissionMode: unused,
      endSession: unused,
      archive: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      unarchive: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      rename: async () => await Promise.resolve({ ok: false as const, message: "unexercised" }),
      getUsage: unused,
      getContextUsage: unused,
      readFile: unused,
      fileSuggestions: unused,
      keepAlive: unused,
      mcpStatus: unused,
      mcpReconnect: unused,
      mcpAuthenticate: unused,
      mcpOAuthCallbackUrl: unused,
      teleport: unused,
      goalGet: unusedCommand,
      goalSet: unusedCommand,
      goalClear: unusedCommand,
      compact: unusedCommand,
      turn: unusedCommand,
      routeOf: async () => {
        singleRouteCalls += 1;
        return await Promise.resolve({ route: "supervised" as const });
      },
      routesOf: async (ids) => {
        batchCalls.push(ids);
        return await Promise.resolve(new Map([[sessionA, { route: "supervised" as const }], [sessionB, { route: "launched" as const }]]));
      },
      serverStateOf: async () => await Promise.resolve({ kind: "unknown" as const, reason: "unexercised" }),
      fanout: createRcEventFanout(),
    });
    const server = createFrontDoorServer(
      async () => {
        await Promise.resolve();
      },
      () => undefined,
      mintLeaf(ca, LOOPBACK_LEAF_NAMES, new Date()),
      undefined,
      [surface],
    );
    const handle = await listenFrontDoor(server, { ca: ca.certPem });
    try {
      const api = frontDoorRcApiClient(handle.port, ca.certPem, CONTROL_TOKEN);
      const status = await api.rc.status({});
      expect(singleRouteCalls).toBe(0);
      expect(batchCalls).toEqual([[sessionA, sessionB]]);
      expect(status.statuses.map((entry) => [entry.id, entry.route])).toEqual([
        [sessionA, { route: "supervised" }],
        [sessionB, { route: "launched" }],
      ]);
    } finally {
      await handle.close();
    }
  });
});
