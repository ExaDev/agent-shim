import { describe, expect, it } from "vitest";

import { agentNameOfCommand, createRcBridgeOwnerReader, parsePsProcessList, withBridgeOwners, type RcBridgeOwnerProcess } from "./rcBridgeOwners";

const TEAMMATE_ID = "cse_00000000-0000-4000-8000-000000000001";
const LEAD_ID = "cse_00000000-0000-4000-8000-000000000002";
const OTHER_ID = "cse_00000000-0000-4000-8000-000000000003";
const CREATED_AT = Date.parse("2026-12-03T08:06:24Z");
const FIFTEEN_SECONDS_MS = 15_000;
const ONE_MINUTE_MS = 60_000;
const STARTED_BEFORE = CREATED_AT - FIFTEEN_SECONDS_MS;
const STARTED_AFTER = CREATED_AT + ONE_MINUTE_MS;
const TEAMMATE_PID = 5001;
const LEAD_PID = 5002;
const PS_TEAMMATE_PID = 50974;
const PS_LEAD_PID = 2950;

/** One identity's `.claude.json`, carrying the placeholder map Claude Code writes beside the settings the door does not read. */
function configOf(placeholders: Readonly<Record<string, Readonly<Record<string, unknown>>>>): string {
  return JSON.stringify({ hasUsedRemoteControl: true, projects: { "/repo": { allowedTools: [] } }, replBridgePlaceholders: placeholders });
}

function readerOf(configs: Readonly<Record<string, string>>, processes: Readonly<Record<number, RcBridgeOwnerProcess>>) {
  return createRcBridgeOwnerReader({
    identities: () => Object.keys(configs).map((name) => ({ name, configDir: `/identities/${name}` })),
    readConfig: (file) => configs[file.split("/")[2] ?? ""],
    readProcesses: async (pids) => await Promise.resolve(new Map(pids.flatMap((pid) => (processes[pid] === undefined ? [] : [[pid, processes[pid]] as const])))),
  });
}

describe("the bridge owner reader", () => {
  it("names the process that owns a teammate's bridge, with its agent name and that it is alive", async () => {
    const read = readerOf({ work: configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT } }) }, { [TEAMMATE_PID]: { startedAtMs: STARTED_BEFORE, agentName: "gate-views" } });
    expect(await read()).toEqual(new Map([[TEAMMATE_ID, { pid: TEAMMATE_PID, agentName: "gate-views", alive: true }]]));
  });

  it("reports a bridge whose process has exited as owned by a dead process, with no agent name to give", async () => {
    const read = readerOf({ work: configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT } }) }, {});
    expect(await read()).toEqual(new Map([[TEAMMATE_ID, { pid: TEAMMATE_PID, alive: false }]]));
  });

  it("reports a bridge whose pid now belongs to a process started after the bridge as dead, never as the owner running", async () => {
    const read = readerOf({ work: configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT } }) }, { [TEAMMATE_PID]: { startedAtMs: STARTED_AFTER, agentName: "someone-else" } });
    expect(await read()).toEqual(new Map([[TEAMMATE_ID, { pid: TEAMMATE_PID, alive: false }]]));
  });

  it("names a lead's owner without an agent name, and reads every identity's placeholders", async () => {
    const read = readerOf(
      { work: configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT } }), home: configOf({ [LEAD_ID]: { pid: LEAD_PID, createdAt: CREATED_AT } }) },
      { [TEAMMATE_PID]: { startedAtMs: STARTED_BEFORE, agentName: "gate-views" }, [LEAD_PID]: { startedAtMs: STARTED_BEFORE } },
    );
    expect(await read()).toEqual(
      new Map([
        [TEAMMATE_ID, { pid: TEAMMATE_PID, agentName: "gate-views", alive: true }],
        [LEAD_ID, { pid: LEAD_PID, alive: true }],
      ]),
    );
  });

  it("skips a config that is absent, unparseable or without placeholders, and an entry that is not a placeholder", async () => {
    const read = readerOf(
      { absent: "", broken: "{not json", bare: JSON.stringify({ projects: {} }), work: configOf({ [TEAMMATE_ID]: { pid: "5001", createdAt: CREATED_AT }, [LEAD_ID]: { pid: LEAD_PID, createdAt: CREATED_AT } }) },
      { [LEAD_PID]: { startedAtMs: STARTED_BEFORE } },
    );
    expect(await read()).toEqual(new Map([[LEAD_ID, { pid: LEAD_PID, alive: true }]]));
  });

  it("keeps the live record when two identities hold the same bridge, and the later one when both are dead", async () => {
    const live = readerOf(
      { a: configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT } }), b: configOf({ [TEAMMATE_ID]: { pid: LEAD_PID, createdAt: CREATED_AT + 1 } }) },
      { [TEAMMATE_PID]: { startedAtMs: STARTED_BEFORE } },
    );
    expect((await live()).get(TEAMMATE_ID)).toEqual({ pid: TEAMMATE_PID, alive: true });
    const dead = readerOf({ a: configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT } }), b: configOf({ [TEAMMATE_ID]: { pid: LEAD_PID, createdAt: CREATED_AT + 1 } }) }, {});
    expect((await dead()).get(TEAMMATE_ID)).toEqual({ pid: LEAD_PID, alive: false });
  });

  it("asks the process table for each owning pid once, in one read", async () => {
    const asked: (readonly number[])[] = [];
    const read = createRcBridgeOwnerReader({
      identities: () => [{ name: "a", configDir: "/identities/a" }, { name: "b", configDir: "/identities/b" }],
      readConfig: () => configOf({ [TEAMMATE_ID]: { pid: TEAMMATE_PID, createdAt: CREATED_AT }, [LEAD_ID]: { pid: LEAD_PID, createdAt: CREATED_AT } }),
      readProcesses: async (pids) => {
        asked.push(pids);
        return await Promise.resolve(new Map());
      },
    });
    await read();
    expect(asked).toEqual([[TEAMMATE_PID, LEAD_PID]]);
  });
});

describe("withBridgeOwners", () => {
  const row = (id: string, extra: Readonly<{ pid?: number; agentName?: string; alive?: boolean }> = {}) => ({ id, createdAt: 1, lastSeenAt: 2, ...extra });

  it("adds the owner's pid, agent name and liveness to a row, and leaves a row with no placeholder as it was", () => {
    const owners = new Map([[TEAMMATE_ID, { pid: TEAMMATE_PID, agentName: "gate-views", alive: true }]]);
    expect(withBridgeOwners([row(TEAMMATE_ID), row(OTHER_ID)], owners)).toEqual([row(TEAMMATE_ID, { pid: TEAMMATE_PID, agentName: "gate-views", alive: true }), row(OTHER_ID)]);
  });

  it("keeps a pid the registry already gave a row, and still reports the owner's liveness and agent name", () => {
    const owners = new Map([[LEAD_ID, { pid: LEAD_PID, alive: true }]]);
    expect(withBridgeOwners([row(LEAD_ID, { pid: 4001 })], owners)).toEqual([row(LEAD_ID, { pid: 4001, alive: true })]);
  });
});

describe("the process table text", () => {
  it("takes the agent name from the argument that carries it, and none from a process without one", () => {
    expect(agentNameOfCommand("/bin/claude --agent-id x@t --agent-name gate-views --team-name t --lead-verify-key k")).toBe("gate-views");
    expect(agentNameOfCommand("/bin/claude --remote-control=lead --name lead")).toBeUndefined();
  });

  it("reads each process's pid, start and agent name from ps, in the macOS and the Linux start-time order, and never keeps the rest of the command line", () => {
    const text = [
      `${String(PS_TEAMMATE_PID)} Wed  2 Dec 23:26:59 2026 /bin/claude --agent-id x@t --agent-name gate-views --lead-verify-key secret`,
       `  ${String(PS_LEAD_PID)} Wed Dec  2 05:59:15 2026 /bin/claude --remote-control=lead`,
      "not a process line",
    ].join("\n");
    const parsed = parsePsProcessList(text);
    expect([...parsed.keys()]).toEqual([PS_TEAMMATE_PID, PS_LEAD_PID]);
    expect(parsed.get(PS_TEAMMATE_PID)).toEqual({ startedAtMs: new Date("2026-12-02T23:26:59").getTime(), agentName: "gate-views" });
    expect(parsed.get(PS_LEAD_PID)).toEqual({ startedAtMs: new Date("2026-12-02T05:59:15").getTime() });
    expect(JSON.stringify([...parsed])).not.toContain("secret");
  });
});
