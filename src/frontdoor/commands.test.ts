import { describe, expect, it } from "vitest";

import realFs from "node:fs";
import os from "node:os";
import path from "node:path";

import { writeHeadroomState } from "../headroom/state";
import { buildLayoutPaths } from "../paths";
import { FAKE_UID, createFakeFarmFs, fakeSocketTrust } from "../test-helpers";
import { RC_IDLE_EXPIRY_MS, RC_PENDING_SUMMARY_EXCERPT_CHARS, createRcSessionTracker } from "./rcSessions";
import type { FrontDoorRoute, RoutedRequest } from "./route";
import { formatRcDroppedPending, formatRcLifecycleChange, formatRcPendingList, formatRcRateLimitInfo, parseRcChoiceFlags, formatRcSelfHostMint, formatRcSessionList, formatRcSessionStatus, formatRcStreamEvent, frontDoorRcApiFromState, frontDoorRcControlFromState } from "./rcCommands";
import { rcObservingResolver, realStatOwnExecutable } from "./commands";
import { collectFrontDoorStatus, formatFrontDoorStatus } from "./status";
import { markFrontDoorDraining, writeFrontDoorDirectRecord, writeFrontDoorSession, writeFrontDoorState } from "./state";

const paths = buildLayoutPaths("/home/testuser/.agent-shim");

/** The refusal `parseRcChoiceFlags` gives for these `--choose` values, or the empty string when it accepted them, so a test asserts on the message itself. */
function choiceFlagErrorOf(choose: readonly string[]): string {
  const parsed = parseRcChoiceFlags(choose, []);
  return "error" in parsed ? parsed.error : "";
}
const SUPERVISOR = 10;
/** The milliseconds in one second, the unit that converts the fixed ISO instants into the unix epoch seconds the payload states. */
const MS_PER_SECOND = 1_000;
/** A stand-in capability: front-door registry records carry one per launch. */
const SESSION_TOKEN = "test-capability";
const LIVE_SESSION = 20;
const DEAD_SESSION = 21;
const PORT = 4100;
const CONNECT_PORT = 4200;
const DIRECT_PORT = 4300;
/** An earlier door still carrying connections, and one that has exited. */
const DRAINING_DOOR = 11;
const DEAD_DOOR = 12;
const SUPERSEDED_DOOR = 13;
const HEADROOM_SOCKET = `${paths.headroomSocketDir}/30.sock`;
/** An owner-only socket mode, as headroom creates it. */
const SOCKET_MODE = 0o600;
/** A socket directory mode that lets every user in. */
const WORLD_DIR_MODE = 0o777;

describe("frontdoor status", () => {
  it("reports a serving door with both listeners, the headroom hop and its sessions", () => {
    const fs = createFakeFarmFs({});
    writeFrontDoorState(fs, paths.frontdoorStateFile, { supervisorPid: SUPERVISOR, port: PORT, lastPort: PORT, connectPort: CONNECT_PORT, lastConnectPort: CONNECT_PORT });
    writeHeadroomState(fs, paths.headroomStateFile, { supervisorPid: 30, headroomPid: 31, socketPath: HEADROOM_SOCKET });
    fs.mkdirPrivate(paths.headroomSocketDir);
    const trust = fakeSocketTrust(fs, { overrides: { [HEADROOM_SOCKET]: { kind: "socket", uid: FAKE_UID, mode: SOCKET_MODE } } });
    writeFrontDoorSession(fs, paths.frontdoorSessionsDir, { pid: LIVE_SESSION, startedAt: 0, token: SESSION_TOKEN });
    writeFrontDoorSession(fs, paths.frontdoorSessionsDir, { pid: DEAD_SESSION, startedAt: 0, token: SESSION_TOKEN });
    const alive = new Set([SUPERVISOR, LIVE_SESSION]);
    const status = collectFrontDoorStatus(fs, trust, paths, (pid) => alive.has(pid));
    expect(status.supervisorAlive).toBe(true);
    expect(status.headroomSocket).toEqual({ socketPath: HEADROOM_SOCKET });
    expect(formatFrontDoorStatus(status, paths.frontdoorCaCertFile)).toEqual([
      "supervisor: pid 10 (alive)",
      `front door: listening on https://127.0.0.1:${String(PORT)}, routing /providers/<name> requests`,
      `connect surface: listening on 127.0.0.1:${String(CONNECT_PORT)}, CA ${paths.frontdoorCaCertFile}`,
      `headroom hop: daemon on unix socket ${HEADROOM_SOCKET}`,
      "sessions: 2 registered (20, 21 (dead))",
      `daemon log: ${paths.frontdoorLogPath} (not created yet)`,
    ]);
  });

  it("lists a door that marked itself draining and is still running, and nothing for a dead one or for the serving door", () => {
    const fs = createFakeFarmFs({});
    writeFrontDoorState(fs, paths.frontdoorStateFile, { supervisorPid: SUPERVISOR, port: PORT, lastPort: PORT, connectPort: CONNECT_PORT, lastConnectPort: CONNECT_PORT });
    for (const pid of [DRAINING_DOOR, DEAD_DOOR]) {
      markFrontDoorDraining(fs, paths.frontdoorDrainingDir, pid);
    }
    // A superseded door still serving, and a door that is still starting, have direct records but no marker.
    writeFrontDoorDirectRecord(fs, paths.frontdoorDirectRecordsDir, { pid: SUPERSEDED_DOOR, directPort: DIRECT_PORT });
    const status = collectFrontDoorStatus(fs, fakeSocketTrust(fs), paths, (pid) => pid === SUPERVISOR || pid === DRAINING_DOOR || pid === SUPERSEDED_DOOR);
    expect(status.draining).toEqual([DRAINING_DOOR]);
    expect(formatFrontDoorStatus(status, paths.frontdoorCaCertFile)).toContain(`draining: ${String(DRAINING_DOOR)} (finishing connections opened before the last restart; each exits when they have ended)`);
  });

  it("reports a stopped door with both sticky ports, a missing hop and any last error", () => {
    const fs = createFakeFarmFs({});
    writeFrontDoorState(fs, paths.frontdoorStateFile, { lastPort: PORT, lastConnectPort: CONNECT_PORT, lastError: "gave up" });
    expect(formatFrontDoorStatus(collectFrontDoorStatus(fs, fakeSocketTrust(fs), paths, () => false), paths.frontdoorCaCertFile)).toEqual([
      "supervisor: not running",
      "front door: not listening (next start on 127.0.0.1:4100)",
      "connect surface: not listening (next start on 127.0.0.1:4200)",
      "headroom hop: the daemon is not serving (sessions asking for headroom fail until it is up)",
      "sessions: none",
      "last error: gave up",
      `daemon log: ${paths.frontdoorLogPath} (not created yet)`,
    ]);
  });

  it("reports a recorded socket the hop refuses, naming why, rather than a serving daemon", () => {
    const fs = createFakeFarmFs({});
    writeHeadroomState(fs, paths.headroomStateFile, { supervisorPid: 30, headroomPid: 31, socketPath: HEADROOM_SOCKET });
    fs.mkdirp(paths.headroomSocketDir);
    const trust = fakeSocketTrust(fs, {
      overrides: {
        [paths.headroomSocketDir]: { kind: "dir", uid: FAKE_UID, mode: WORLD_DIR_MODE },
        [HEADROOM_SOCKET]: { kind: "socket", uid: FAKE_UID, mode: SOCKET_MODE },
      },
    });
    const lines = formatFrontDoorStatus(collectFrontDoorStatus(fs, trust, paths, () => false), paths.frontdoorCaCertFile);
    expect(lines).toContain(
      `headroom hop: REFUSING the daemon's socket (sessions asking for headroom fail until it is fixed): the headroom socket directory ${paths.headroomSocketDir} has mode 0777, which lets other users reach it; it must be accessible to its owner only`,
    );
  });
});

describe("frontdoor rc", () => {
  /** One heartbeat's cadence in the fake timestamps, so the last-seen offset is the protocol's own rather than a bare literal. */
  const ONE_HEARTBEAT_MS = 20;
  it("opens the control client only when the door is serving with its CA and control token, naming exactly what is missing otherwise", () => {
    const nothing = createFakeFarmFs({});
    expect(() => frontDoorRcControlFromState(nothing, paths)).toThrow("the front door is not serving");
    const fs = createFakeFarmFs({});
    writeFrontDoorState(fs, paths.frontdoorStateFile, { supervisorPid: SUPERVISOR, port: PORT, lastPort: PORT });
    expect(() => frontDoorRcControlFromState(fs, paths)).toThrow(`the front door's CA certificate is missing at ${paths.frontdoorCaCertFile}`);
    fs.mkdirp(paths.frontdoorCaDir);
    fs.writeFileUtf8(paths.frontdoorCaCertFile, "ca-pem");
    expect(() => frontDoorRcControlFromState(fs, paths)).toThrow(`the serving front door's control token is missing at ${paths.frontdoorControlTokenFile}`);
    fs.writeFileUtf8(paths.frontdoorControlTokenFile, "the-control-token");
    expect(frontDoorRcControlFromState(fs, paths)).toBeDefined();
  });

  it("opens the typed API client under the same serving, CA and control-token contract as the control client", () => {
    const nothing = createFakeFarmFs({});
    expect(() => frontDoorRcApiFromState(nothing, paths)).toThrow("the front door is not serving");
    const fs = createFakeFarmFs({});
    writeFrontDoorState(fs, paths.frontdoorStateFile, { supervisorPid: SUPERVISOR, port: PORT, lastPort: PORT });
    expect(() => frontDoorRcApiFromState(fs, paths)).toThrow(`the front door's CA certificate is missing at ${paths.frontdoorCaCertFile}, so its typed API cannot be authenticated`);
    fs.mkdirp(paths.frontdoorCaDir);
    fs.writeFileUtf8(paths.frontdoorCaCertFile, "ca-pem");
    expect(() => frontDoorRcApiFromState(fs, paths)).toThrow(`the serving front door's control token is missing at ${paths.frontdoorControlTokenFile}`);
    fs.writeFileUtf8(paths.frontdoorControlTokenFile, "the-control-token");
    expect(frontDoorRcApiFromState(fs, paths)).toBeDefined();
  });

  it("formats the observed session list, one line per session and a plain line when there are none", () => {
    expect(formatRcSessionList([])).toEqual(["no Remote Control sessions observed"]);
    const createdAt = 1_000;
    const lastSeenAt = createdAt + ONE_HEARTBEAT_MS;
    expect(formatRcSessionList([{ id: "cse_1", createdAt, lastSeenAt }])).toEqual([
      "cse_1  created 1970-01-01T00:00:01.000Z  last seen 1970-01-01T00:00:01.020Z",
    ]);
  });

  it("ends a session's list line with the owning process's pid, agent name and liveness where a record names one", () => {
    const createdAt = 1_000;
    const base = { createdAt, lastSeenAt: createdAt + ONE_HEARTBEAT_MS };
    const lines = formatRcSessionList([
      { id: "cse_1", ...base, pid: 5001, agentName: "gate-views", alive: true },
      { id: "cse_2", ...base, pid: 5002, alive: false },
      { id: "cse_3", ...base },
    ]);
    expect(lines[0]).toMatch(/last seen \S+ {2}pid 5001 {2}agent "gate-views" {2}owner running$/u);
    expect(lines[1]).toMatch(/last seen \S+ {2}pid 5002 {2}owner exited$/u);
    expect(lines[2]).toMatch(/last seen \S+$/u);
  });

  it("names a status row's owner beside its session facts", () => {
    const status = { id: "cse_1", createdAt: 1_000, lastSeenAt: 1_000, workerState: undefined, workerIdleSeconds: undefined, pending: [], serverState: { kind: "unknown", reason: "unread" }, route: { route: null, refused: "no channel" }, pid: 5001, agentName: "gate-views", alive: true } as const;
    expect(formatRcSessionStatus([status])).toContain('  session: pid 5001  agent "gate-views"  owner running');
  });

  it("formats the session status, the worker facts, and the pending requests, with plain lines for what was never observed", () => {
    const createdAt = 1_000;
    expect(formatRcSessionStatus([])).toEqual(["no Remote Control sessions observed"]);
    expect(formatRcSessionStatus([{ id: "cse_1", createdAt, lastSeenAt: createdAt, workerState: undefined, workerIdleSeconds: undefined, pending: [], serverState: { kind: "unknown", reason: "unread" }, route: { route: null, refused: "no channel" } }])).toEqual([
      "cse_1  created 1970-01-01T00:00:01.000Z  last seen 1970-01-01T00:00:01.000Z",
      "  worker: not observed",
      "  server: unknown (unread)",
      "  goal, compaction and turn verbs: refused: no channel",
      "  pending: none",
    ]);
    expect(
      formatRcSessionStatus([
        {
          id: "cse_1",
          createdAt,
          lastSeenAt: createdAt + ONE_HEARTBEAT_MS,
          workerState: { value: "WORKER_STATUS_RUNNING", observedAt: createdAt },
          workerIdleSeconds: { value: 7, observedAt: createdAt + ONE_HEARTBEAT_MS },
          pending: [{ sessionId: "cse_1", requestId: "req_1", type: "can_use_tool", summary: 'Bash {"command":"pnpm test"}', observedAt: createdAt }],
          serverState: { kind: "unknown", reason: "unread" }, route: { route: "supervised" },
        },
      ]),
    ).toEqual([
      "cse_1  created 1970-01-01T00:00:01.000Z  last seen 1970-01-01T00:00:01.020Z",
      "  worker: state WORKER_STATUS_RUNNING since 1970-01-01T00:00:01.000Z, idle 7 s as of 1970-01-01T00:00:01.020Z",
      "  server: unknown (unread)",
      "  goal, compaction and turn verbs: supervised route",
      "  pending:",
      '    cse_1  req_1  can_use_tool  Bash {"command":"pnpm test"}  observed 1970-01-01T00:00:01.000Z',
    ]);
  });

  it("states what the API host says about a session: its status with the worker and connection facts, or why it could not be read", () => {
    const base = { createdAt: 1_000, lastSeenAt: 1_000, workerState: undefined, workerIdleSeconds: undefined, pending: [], route: { route: "supervised" as const } };
    const lines = formatRcSessionStatus([
      { id: "cse_1", ...base, serverState: { kind: "read", status: "archived", workerStatus: "idle", connectionStatus: "disconnected" } },
      { id: "cse_2", ...base, serverState: { kind: "read", status: "active" } },
    ]);
    expect(lines.filter((line) => line.startsWith("  server:"))).toEqual(["  server: archived, worker idle, connection disconnected", "  server: active"]);
  });

  it("states an archive's or unarchive's outcome with the host's state before and after, in the status read's own words", () => {
    expect(formatRcLifecycleChange("archived", { session: "cse_1", before: { kind: "read", status: "active", workerStatus: "idle", connectionStatus: "disconnected" }, after: { kind: "read", status: "archived", workerStatus: "idle", connectionStatus: "disconnected" } })).toEqual([
      "archived cse_1",
      "  before: active, worker idle, connection disconnected",
      "  after: archived, worker idle, connection disconnected",
    ]);
    expect(formatRcLifecycleChange("unarchived", { session: "cse_1", before: { kind: "read", status: "archived" }, after: { kind: "unknown", reason: "the API host answered 401 to the session read" } })).toEqual([
      "unarchived cse_1",
      "  before: archived",
      "  after: unknown (the API host answered 401 to the session read)",
    ]);
  });

  it("states the version gate's warning under the route it lets a session take, and nothing for a route without one", () => {
    const createdAt = 1_000;
    const lines = formatRcSessionStatus([{ id: "cse_1", createdAt, lastSeenAt: createdAt, workerState: undefined, workerIdleSeconds: undefined, pending: [], serverState: { kind: "unknown", reason: "unread" }, route: { route: "launched", warnings: ["Claude Code 9.9.9 has not been verified"] } }]);
    expect(lines).toEqual([
      "cse_1  created 1970-01-01T00:00:01.000Z  last seen 1970-01-01T00:00:01.000Z",
      "  worker: not observed",
      "  server: unknown (unread)",
      "  goal, compaction and turn verbs: launched route",
      "  warning: Claude Code 9.9.9 has not been verified",
      "  pending: none",
    ]);
  });

  it("states what identifies a session on a line of its own, only for the facts present", () => {
    const createdAt = 1_000;
    const lines = formatRcSessionStatus([
      { id: "cse_1", createdAt, lastSeenAt: createdAt, workerState: undefined, workerIdleSeconds: undefined, pending: [], name: "fix the thing", identity: "work", model: "claude-opus-4", pid: 4_001, cwd: "/repo", serverState: { kind: "unknown", reason: "unread" }, route: { route: "self-hosted" } },
      { id: "cse_2", createdAt, lastSeenAt: createdAt, workerState: undefined, workerIdleSeconds: undefined, pending: [], pid: 4_002, serverState: { kind: "unknown", reason: "unread" }, route: { route: "supervised" } },
    ]);
    expect(lines).toEqual([
      "cse_1  created 1970-01-01T00:00:01.000Z  last seen 1970-01-01T00:00:01.000Z",
      '  session: name "fix the thing"  identity work  model claude-opus-4  pid 4001  cwd "/repo"',
      "  worker: not observed",
      "  server: unknown (unread)",
      "  goal, compaction and turn verbs: self-hosted route",
      "  pending: none",
      "cse_2  created 1970-01-01T00:00:01.000Z  last seen 1970-01-01T00:00:01.000Z",
      "  session: pid 4002",
      "  worker: not observed",
      "  server: unknown (unread)",
      "  goal, compaction and turn verbs: supervised route",
      "  pending: none",
    ]);
  });

  it("formats the pending request list, one line per request and a plain line when there are none", () => {
    expect(formatRcPendingList([])).toEqual(["no pending control requests observed"]);
    expect(formatRcPendingList([{ sessionId: "cse_1", requestId: "req_1", type: "can_use_tool", summary: 'Bash {"command":"pnpm test"}', observedAt: 1_000 }])).toEqual([
      'cse_1  req_1  can_use_tool  Bash {"command":"pnpm test"}  observed 1970-01-01T00:00:01.000Z',
    ]);
  });

  it("formats a pending question as its numbered questions and options, the numbers rc answer --choose names them by", () => {
    const question = {
      sessionId: "cse_1",
      requestId: "req_q",
      type: "can_use_tool",
      summary: "AskUserQuestion {...}",
      questions: [
        { question: "Which database?", header: "Database", multiSelect: false, options: [{ label: "Postgres", description: "relational" }, { label: "SQLite" }] },
        { question: "Which checks?", multiSelect: true, options: [{ label: "lint" }, { label: "test" }] },
      ],
      observedAt: 1_000,
    };
    expect(formatRcPendingList([question])).toEqual([
      "cse_1  req_q  question  observed 1970-01-01T00:00:01.000Z",
      "  1. [Database] Which database?  (choose one)",
      "     1) Postgres: relational",
      "     2) SQLite",
      "  2. Which checks?  (choose one or more)",
      "     1) lint",
      "     2) test",
    ]);
  });

  it("names each session whose requests the door did not list, with the count", () => {
    expect(formatRcDroppedPending([])).toEqual([]);
    expect(formatRcDroppedPending([{ sessionId: "cse_1", count: 2 }])[0]).toMatch(/^cse_1 {2}2 request\(s\) not listed: past the per-session cap of \d+/);
  });

  it("parses --choose and --other into one list of selections per question, numbers as option numbers and other text as labels", () => {
    const optionNumber = 3;
    expect(parseRcChoiceFlags(["2:lint", "1:SQLite", `2:${String(optionNumber)}`], ["2:fmt"])).toEqual({ choices: [["SQLite"], ["lint", optionNumber, { text: "fmt" }]] });
    expect(parseRcChoiceFlags(["1:a:b"], [])).toEqual({ choices: [["a:b"]] });
  });

  it("refuses a choice flag with no question number or no selection, and a gap in the questions answered", () => {
    for (const malformed of ["SQLite", "0:SQLite", "x:SQLite", "1:"]) {
      expect(choiceFlagErrorOf([malformed])).toContain("must be <question number>:");
    }
    expect(choiceFlagErrorOf(["2:lint"])).toContain("question 1 has no --choose or --other");
  });

  it("formats one stream event with its session, identification and a bounded payload sketch, and omits the sketch when the envelope carried no payload", () => {
    expect(
      formatRcStreamEvent({
        session: "cse_1",
        envelope: { event_type: "control_request", sequence_num: 12, source: "worker", payload: { type: "control_request", request_id: "req_1", request: { subtype: "can_use_tool", tool_name: "Bash" } } },
      }),
    ).toBe('cse_1  control_request  sequence_num 12  source worker  {"type":"control_request","request_id":"req_1","request":{"subtype":"can_use_tool","tool_name":"Bash"}}');
    expect(formatRcStreamEvent({ session: "cse_1", envelope: { event_type: "user", sequence_num: 13, source: "worker" } })).toBe("cse_1  user  sequence_num 13  source worker");
    // The sketch is the excerpt budget applied to the payload's JSON form, quotes included: one opening quote and all but one of the payload's x's fit inside it.
    const long = "x".repeat(RC_PENDING_SUMMARY_EXCERPT_CHARS);
    expect(formatRcStreamEvent({ session: "cse_1", envelope: { event_type: "user", sequence_num: 14, source: "worker", payload: long } })).toBe(
      `cse_1  user  sequence_num 14  source worker  "${"x".repeat(RC_PENDING_SUMMARY_EXCERPT_CHARS - 1)}...`,
    );
  });

  it("formats one stream event with its session, identification and a bounded payload sketch, and omits the sketch when the envelope carried no payload", () => {
    expect(
      formatRcStreamEvent({
        session: "cse_1",
        envelope: { event_type: "control_request", sequence_num: 12, source: "worker", payload: { type: "control_request", request_id: "req_1", request: { subtype: "can_use_tool", tool_name: "Bash" } } },
      }),
    ).toBe('cse_1  control_request  sequence_num 12  source worker  {"type":"control_request","request_id":"req_1","request":{"subtype":"can_use_tool","tool_name":"Bash"}}');
    expect(formatRcStreamEvent({ session: "cse_1", envelope: { event_type: "user", sequence_num: 13, source: "worker" } })).toBe("cse_1  user  sequence_num 13  source worker");
    // The sketch is the excerpt budget applied to the payload's JSON form, quotes included: one opening quote and all but one of the payload's x's fit inside it.
    const long = "x".repeat(RC_PENDING_SUMMARY_EXCERPT_CHARS);
    expect(formatRcStreamEvent({ session: "cse_1", envelope: { event_type: "user", sequence_num: 14, source: "worker", payload: long } })).toBe(
      `cse_1  user  sequence_num 14  source worker  "${"x".repeat(RC_PENDING_SUMMARY_EXCERPT_CHARS - 1)}...`,
    );
  });

  it("formats a rate_limit_event as the account's quota state: the payload's own words, resets as the instants it names, never a countdown of the door's making", () => {
    const FIVE_HOUR_RESETS_AT = Date.parse("2025-10-06T16:00:00.000Z") / MS_PER_SECOND;
    const SEVEN_DAY_RESETS_AT = Date.parse("2025-10-13T16:00:00.000Z") / MS_PER_SECOND;
    expect(
      formatRcStreamEvent({
        session: "cse_1",
        envelope: {
          event_type: "rate_limit_event",
          sequence_num: 15,
          source: "worker",
          payload: {
            type: "rate_limit_event",
            rate_limit_info: {
              status: "allowed_warning",
              rateLimitType: "five_hour",
              resetsAt: FIVE_HOUR_RESETS_AT,
              utilization: 0.42,
              overageStatus: "allowed",
              isUsingOverage: false,
              unifiedWindows: { five_hour: { utilization: 0.42, resetsAt: FIVE_HOUR_RESETS_AT }, seven_day: { utilization: 0.12, resetsAt: SEVEN_DAY_RESETS_AT } },
            },
            uuid: "00000000-0000-4000-8000-000000000000",
            session_id: "cse_1",
          },
        },
      }),
    ).toBe(
      "cse_1  rate_limit_event  sequence_num 15  source worker  allowed_warning five_hour 42% resets 2025-10-06T16:00:00.000Z windows five_hour 42% resets 2025-10-06T16:00:00.000Z, seven_day 12% resets 2025-10-13T16:00:00.000Z overage allowed",
    );
    // The summary states only what the payload states: a bare status alone, and overage in use named as the payload's own flag.
    expect(formatRcRateLimitInfo({ status: "rejected" })).toBe("rejected");
    expect(formatRcRateLimitInfo({ status: "allowed", isUsingOverage: true })).toBe("allowed overage in use");
    // A rate_limit_event the narrowing cannot read keeps the bounded JSON sketch, the fallback every other payload takes.
    expect(formatRcStreamEvent({ session: "cse_1", envelope: { event_type: "rate_limit_event", sequence_num: 16, source: "worker", payload: { type: "rate_limit_event", rate_limit_info: { utilization: 0.5 } } } })).toBe(
      'cse_1  rate_limit_event  sequence_num 16  source worker  {"type":"rate_limit_event","rate_limit_info":{"utilization":0.5}}',
    );
  });

  it("formats the self-hosted mint's result as names and next steps, never a token", () => {
    const lines = formatRcSelfHostMint({
      identity: "rig",
      organizationUuid: "11111111-1111-4111-8111-111111111111",
      credentialsFile: "/state/identities/rig/.credentials.json",
      claudeJsonFile: "/state/identities/rig/.claude.json",
      recordFile: "/state/frontdoor/rc-selfhost/credential.json",
      replaced: false,
    });
    expect(lines[0]).toContain("identity:       rig");
    expect(lines[1]).toContain("credential:     /state/identities/rig/.credentials.json");
    expect(lines[lines.length - 1]).toContain("AGENT_SHIM_FRONTDOOR_RC_SELF_HOST=1");
    // The mint's own output contract: no line of it ever carries token material, because the result never received any to print.
    expect(lines.join("\n")).not.toMatch(/sk-ant-/);
  });
});

describe("realStatOwnExecutable", () => {
  it("reports the entry's identity, follows a symlink to what it points at, and sees a rename-install replace it", () => {
    const dir = realFs.mkdtempSync(path.join(os.tmpdir(), "agent-shim-turnover-test-"));
    try {
      const entry = path.join(dir, "agent-shim");
      realFs.writeFileSync(entry, "first");
      const stat = realStatOwnExecutable(entry);
      const before = stat();
      expect(before).toBeDefined();
      // A symlinked alias resolves to the entry it points at, so a door spawned through one watches the same identity.
      const alias = path.join(dir, "claude-use");
      realFs.symlinkSync(entry, alias);
      expect(realStatOwnExecutable(alias)()).toEqual(before);
      // The updater's install shape: verified bytes written beside the target and renamed over it, a new inode at the same path.
      const staged = path.join(dir, "agent-shim.staged");
      realFs.writeFileSync(staged, "second, different bytes so the size differs too");
      realFs.renameSync(staged, entry);
      const after = stat();
      expect(after).toBeDefined();
      expect(after).not.toEqual(before);
    } finally {
      realFs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("reports undefined for a missing entry and for one that is not a regular file", () => {
    const dir = realFs.mkdtempSync(path.join(os.tmpdir(), "agent-shim-turnover-test-"));
    try {
      expect(realStatOwnExecutable(path.join(dir, "agent-shim"))()).toBeUndefined();
      const asDirectory = path.join(dir, "agent-shim");
      realFs.mkdirSync(asDirectory);
      expect(realStatOwnExecutable(asDirectory)()).toBeUndefined();
    } finally {
      realFs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("the Remote Control observing resolver", () => {
  const route: FrontDoorRoute = { name: "http:z", headroomEligible: true, headroomUpstream: undefined, serve: async () => { await Promise.resolve(); } };
  const original = { method: "POST", url: "/v1/messages", headers: {}, body: undefined, signal: new AbortController().signal, session: { identity: undefined, sessionId: "s-1", provider: "z", headroom: true, projectId: undefined } } as unknown as RoutedRequest;

  it("hands on the request a routing scan replayed, because the original's body was consumed by the scan and only the replay can still be read", async () => {
    const replayed = { ...original, url: "/providers/z/v1/messages" };
    const resolve = rcObservingResolver(async () => await Promise.resolve({ ok: true as const, route, request: replayed }), createRcSessionTracker({ now: () => 0, idleMs: RC_IDLE_EXPIRY_MS }));
    const resolution = await resolve(original);
    expect(resolution.ok).toBe(true);
    if (resolution.ok) {
      expect(resolution.request).toBe(replayed);
      expect(resolution.route).not.toBe(route);
    }
  });

  it("keeps an exchange the tracker observes off the headroom hop, whose forwarding never reaches the route's own serve where the observer runs", async () => {
    const resolve = rcObservingResolver(async () => await Promise.resolve({ ok: true as const, route }), createRcSessionTracker({ now: () => 0, idleMs: RC_IDLE_EXPIRY_MS }));
    for (const url of ["/v1/code/sessions", "/v1/code/sessions/cse_x/worker/heartbeat", "/v1/code/sessions/cse_x/client/presence?x=1"]) {
      const resolution = await resolve({ ...original, url });
      expect(resolution.ok && resolution.route.headroomEligible, url).toBe(false);
    }
  });

  it("leaves every other request eligible for the hop, since only a model request has a prompt headroom can compress", async () => {
    const resolve = rcObservingResolver(async () => await Promise.resolve({ ok: true as const, route }), createRcSessionTracker({ now: () => 0, idleMs: RC_IDLE_EXPIRY_MS }));
    for (const url of ["/v1/messages", "/v1/messages/count_tokens", "/v1/mcp_servers", "/v1/code/sessionsfoo"]) {
      const resolution = await resolve({ ...original, url });
      expect(resolution.ok && resolution.route.headroomEligible, url).toBe(true);
    }
  });

  it("passes a refusal through untouched", async () => {
    const refusal = { ok: false, status: 400, message: "no" } as const;
    const resolve = rcObservingResolver(async () => await Promise.resolve(refusal), createRcSessionTracker({ now: () => 0, idleMs: RC_IDLE_EXPIRY_MS }));
    expect(await resolve(original)).toBe(refusal);
  });
});
