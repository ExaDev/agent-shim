import nodeFs from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

import type { CompactionResult } from "../supervise/realCompact";
import { activeGoalOfTranscript } from "../supervise/sessionGoal";
import { SESSION_CONTROL_PLUGIN_NAME } from "../supervise/sessionControlPlugin";
import { NO_PLUGIN_TURNS, pluginTurnsAfterLine, type PluginTurns } from "../supervise/sessionPluginTurns";
import { createSelfHostedSessionVersions, rcSelfHostEventDial, type RcSelfHostCommandDeps } from "./rcSelfHostCommands";
import { RC_SESSION_COMMAND_VERIFIED_VERSIONS, claudeCodeVersionsGated } from "../supervise/verifiedVersions";
import { UNVERIFIED_MINOR_VERSION, UNVERIFIED_PATCH_VERSION, VERIFIED_VERSION } from "../supervise/verifiedVersionsTestWorld";
import type { RcStreamEvent } from "./rcSchemas";
import { RC_GOAL_CONDITION_MAX_CHARS, RC_TURN_TEXT_MAX_CHARS, createRcSessionCommands, type RcSessionCommandDeps, type RcSupervisedTarget } from "./rcSessionCommands";
import { createRcEventFanout } from "./rcStream";

const SESSION = "cse_00000000-0000-4000-8000-000000000000";
const TRANSCRIPT = "/transcripts/conversation.jsonl";

/** A wait short enough that the bounded case ends at once, named so its refusal can be checked to name it. */
const SHORT_WAIT_MS = 5;

/** The supervised sessions a world whose session no supervisor owns holds: none. */
const NO_SUPERVISORS = new Map<string, RcSupervisedTarget>();

/** Finds no supervisor. */
async function noSupervisor(sessionId: string): Promise<RcSupervisedTarget | { readonly refused: string } | undefined> {
  return await Promise.resolve(NO_SUPERVISORS.get(sessionId));
}

/** The files a world whose route never reaches a transcript holds: none. */
const NO_FILES = new Map<string, null>();

/** Reads no transcript. */
async function noFile(file: string): Promise<null | undefined> {
  return await Promise.resolve(NO_FILES.get(file));
}

/** The transcripts a world whose route never reaches one holds, for the turns read: none. */
const NO_TURN_FILES = new Map<string, PluginTurns>();

/** Reads no transcript's turns. */
async function noTurns(file: string): Promise<PluginTurns | undefined> {
  return await Promise.resolve(NO_TURN_FILES.get(file));
}

/** One user row the control plugin submitted as the person's words, in the shape the 2.1.319 CLI writes it. */
function pluginTurnRow(uuid: string, text: string, origin: Record<string, unknown> = { kind: "plugin", name: SESSION_CONTROL_PLUGIN_NAME, asUser: true }): string {
  return JSON.stringify({ type: "user", uuid, origin, message: { role: "user", content: text } });
}


/** One `goal_status` row in the shape the 2.1.319 CLI writes. */
function goalRow(attachment: Record<string, unknown>): string {
  return JSON.stringify({ type: "attachment", attachment: { type: "goal_status", ...attachment } });
}

/** A session whose control plugin edits an in-memory transcript the way the real CLI does (a set writes a sentinel row, a clear a met sentinel), found through a supervisor or, with `launched`, through an unsupervised launch's control record. */
function supervisedWorld(options: Readonly<{ version?: string; transcript?: string[]; compact?: CompactionResult; turn?: "recorded" | "unrecorded" | "framed" | "other-text"; launched?: true }> = {}) {
  const transcript = options.transcript ?? [];
  const ran: string[] = [];
  const submitted: string[] = [];
  const instructed: (string | undefined)[] = [];
  const target: RcSupervisedTarget = {
    conversationId: "conversation",
    transcriptPath: TRANSCRIPT,
    version: "version" in options ? options.version : VERIFIED_VERSION,
    compact: async (_signal, instructions) => {
      instructed.push(instructions);
      return await Promise.resolve(options.compact ?? { kind: "compacted", beforeTokens: 900, afterTokens: 120 });
    },
    runGoal: async (args) => {
      ran.push(args);
      const active = transcript.filter((line) => line.includes("sentinel")).at(-1);
      if (args === "clear") {
        const condition = active === undefined ? "" : String((JSON.parse(active) as { attachment: { condition: unknown } }).attachment.condition);
        transcript.push(goalRow({ met: true, sentinel: true, condition }));
      } else {
        transcript.push(goalRow({ met: false, sentinel: true, condition: args }));
      }
      await Promise.resolve();
    },
    // As the plugin API does: the engine stamps the origin, and the CLI writes the row once the turn starts.
    submitTurn: async (text) => {
      submitted.push(text);
      const turn = options.turn ?? "recorded";
      if (turn === "recorded" || turn === "other-text") {
        transcript.push(pluginTurnRow(`turn-${String(submitted.length)}`, turn === "recorded" ? text : `${text} (edited)`));
      }
      return await Promise.resolve({ text, asUser: turn !== "framed" });
    },
  };
  const found = async (): Promise<RcSupervisedTarget> => await Promise.resolve(target);
  const deps: RcSessionCommandDeps = {
    ...(options.launched === true ? { supervisedOf: noSupervisor, launchedOf: found } : { supervisedOf: found }),
    goalOf: async (file) => await Promise.resolve(file === TRANSCRIPT ? activeGoalOfTranscript(transcript.join("\n")) : undefined),
    pluginTurnsOf: async (file) => await Promise.resolve(file === TRANSCRIPT ? transcript.reduce(pluginTurnsAfterLine, NO_PLUGIN_TURNS) : undefined),
    selfHost: undefined,
    isObserved: () => true,
  };
  return { deps, ran, instructed, transcript, submitted };
}

/** A self-hosted session with no supervisor, whose self-hosted dial records each write and whose surface answers 500; `unavailable` is the surface's refusal, when it gives one. */
function selfHostedWorld(version: string | undefined, unavailable?: string, accepts = false) {
  const written: string[] = [];
  const dial = rcSelfHostEventDial(() => ({ host: "127.0.0.1", port: 47_592 }), () => ({
    writeEvents: async (_sessionId, _headers, body) => {
      written.push(body);
      // An accepting surface numbers the write and its worker never answers, so only the verb's own deadline ends the wait.
      return await Promise.resolve(accepts ? { status: 200, body: JSON.stringify({ results: [{ sequence_num: String(written.length) }] }) } : { status: 500, body: "the self-hosted surface refused the write" });
    },
    writeTeleportEvents: async () => await Promise.reject(new Error("unused")),
    readSession: async () => await Promise.reject(new Error("the status read is not under test")),
    postSessionLifecycle: async () => await Promise.reject(new Error("the lifecycle writes are not under test")),
    putSessionTitle: async () => await Promise.reject(new Error("the title write is not under test")),
  }));
  const selfHost: RcSelfHostCommandDeps = {
    personWrite: { credentialOf: () => ({ authorization: "Bearer sk-ant-oat", anthropicVersion: undefined, anthropicClientPlatform: "claude_code_cli" }), noteSequenceNums: () => undefined, newUuid: () => "00000000-0000-4000-8000-000000000001", dial },
    unavailable: () => unavailable,
    fanout: createRcEventFanout(),
    versionOf: () => version,
    setTimer: () => () => undefined,
    defaultWaitMs: 1,
  };
  const deps: RcSessionCommandDeps = { supervisedOf: noSupervisor, goalOf: noFile, pluginTurnsOf: noTurns, selfHost, isObserved: () => true };
  return { deps, written };
}

describe("goal and compaction control over Remote Control, by route", () => {
  it("reads a supervised session's goal from its transcript without running anything in it", async () => {
    const world = supervisedWorld({ transcript: [goalRow({ met: false, sentinel: true, condition: "tests pass" }), goalRow({ met: false, condition: "tests pass", reason: "two fail" })] });
    const commands = createRcSessionCommands(world.deps);
    expect(await commands.goalGet(SESSION)).toEqual({ ok: true, report: { route: "supervised", goal: { condition: "tests pass", iterations: 1, lastCheck: "two fail" } } });
    expect(world.ran).toEqual([]);
  });

  it("sets a supervised session's goal through its plugin, naming the goal it replaced and confirming it from the transcript", async () => {
    const world = supervisedWorld({ transcript: [goalRow({ met: false, sentinel: true, condition: "docs are updated" })] });
    const commands = createRcSessionCommands(world.deps);
    expect(await commands.goalSet(SESSION, "  tests pass ")).toEqual({ ok: true, report: { route: "supervised", condition: "tests pass", superseded: "docs are updated" } });
    expect(world.ran).toEqual(["tests pass"]);
  });

  it("clears a supervised session's goal, and clears nothing when it has none", async () => {
    const world = supervisedWorld({ transcript: [goalRow({ met: false, sentinel: true, condition: "tests pass" })] });
    const commands = createRcSessionCommands(world.deps);
    expect(await commands.goalClear(SESSION)).toEqual({ ok: true, report: { route: "supervised", cleared: "tests pass" } });
    expect(await commands.goalClear(SESSION)).toEqual({ ok: true, report: { route: "supervised", cleared: null } });
    expect(world.ran).toEqual(["clear"]);
  });

  it("compacts a supervised session through its plugin, with instructions when given, and reports a refusal in the session's words", async () => {
    const world = supervisedWorld();
    const commands = createRcSessionCommands(world.deps);
    expect(await commands.compact(SESSION, { instructions: " keep the plan " })).toEqual({ ok: true, report: { route: "supervised", trigger: "plugin", preTokens: 900, postTokens: 120 } });
    expect(await commands.compact(SESSION, { instructions: "  " })).toMatchObject({ ok: true });
    expect(world.instructed).toEqual(["keep the plan", undefined]);
    const refused = await createRcSessionCommands(supervisedWorld({ compact: { kind: "unchanged", reason: "Not enough messages to compact." } }).deps).compact(SESSION);
    expect(refused).toEqual({ ok: false, message: `session ${SESSION} was not compacted: Not enough messages to compact.` });
  });

  it("refuses a supervised session on an unverified version or whose plugin has not loaded, naming the version, before acting", async () => {
    const unverified = supervisedWorld({ version: "2.0.1" });
    const result = await createRcSessionCommands(unverified.deps).goalSet(SESSION, "tests pass");
    expect(result.ok ? "" : result.message).toContain("runs Claude Code 2.0.1");
    expect(result.ok ? "" : result.message).toContain(VERIFIED_VERSION);
    expect(result).toMatchObject({ ok: false, refusal: "session-state" });
    const unloaded = supervisedWorld({ version: undefined });
    const unknown = await createRcSessionCommands(unloaded.deps).compact(SESSION);
    expect(unknown.ok ? "" : unknown.message).toContain("control plugin has not loaded");
    expect(unknown).toMatchObject({ ok: false, refusal: "session-state" });
    expect([...unverified.ran, ...unloaded.instructed]).toEqual([]);
  });

  it("refuses unsent a goal condition that is empty, a clear word, or longer than /goal accepts", async () => {
    const world = supervisedWorld();
    const commands = createRcSessionCommands(world.deps);
    for (const condition of ["   ", "Stop", "x".repeat(RC_GOAL_CONDITION_MAX_CHARS + 1)]) {
      expect(await commands.goalSet(SESSION, condition)).toMatchObject({ ok: false, refusal: "invalid-input" });
    }
    expect(world.ran).toEqual([]);
  });

  it("runs one session's verbs one at a time, in the order they were asked", async () => {
    const order: string[] = [];
    let release: (() => void) | undefined;
    const world = supervisedWorld();
    const commands = createRcSessionCommands({
      ...world.deps,
      supervisedOf: async () => {
        const target = await world.deps.supervisedOf(SESSION);
        if (target === undefined || "refused" in target) throw new Error("no target");
        return {
          ...target,
          compact: async () => {
            order.push("compact started");
            await new Promise<void>((resolve) => {
              release = resolve;
            });
            order.push("compact ended");
            return { kind: "compacted" as const };
          },
          runGoal: async (args, signal, waitMs) => {
            order.push("goal ran");
            await target.runGoal(args, signal, waitMs);
          },
        };
      },
    });
    const compacting = commands.compact(SESSION);
    const setting = commands.goalSet(SESSION, "tests pass");
    await new Promise((resolve) => {
      setImmediate(resolve);
    });
    expect(order).toEqual(["compact started"]);
    release?.();
    await Promise.all([compacting, setting]);
    expect(order).toEqual(["compact started", "compact ended", "goal ran"]);
  });

  it("takes the self-hosted route only for a session no supervisor owns, gated on the worker's own reported version", async () => {
    const unknown = selfHostedWorld(undefined);
    const refused = await createRcSessionCommands(unknown.deps).goalGet(SESSION);
    expect(refused.ok ? "" : refused.message).toContain("has not reported its Claude Code version");
    expect(unknown.written).toEqual([]);
    const verified = selfHostedWorld(VERIFIED_VERSION);
    const delivered = await createRcSessionCommands(verified.deps).goalClear(SESSION);
    expect(delivered).toEqual({ ok: false, message: "the API answered HTTP 500 to the injected event: the self-hosted surface refused the write" });
    expect(verified.written.map((body) => body.includes('"content":"/goal clear"'))).toEqual([true]);
  });

  it("gates a self-hosted session on the version its launch recorded before the worker reports one, refusing an unverified one unsent", async () => {
    // What a fresh self-hosted session presents: no system/init yet, so the version the verbs see is its launch's.
    const recorded = selfHostedWorld(createSelfHostedSessionVersions({ reported: () => undefined, recorded: () => VERIFIED_VERSION, warn: () => undefined })(SESSION));
    await createRcSessionCommands(recorded.deps).goalClear(SESSION);
    expect(recorded.written.map((body) => body.includes('"content":"/goal clear"'))).toEqual([true]);
    const unverified = selfHostedWorld(createSelfHostedSessionVersions({ reported: () => undefined, recorded: () => "0.0.1", warn: () => undefined })(SESSION));
    const refused = await createRcSessionCommands(unverified.deps).goalClear(SESSION);
    expect(refused.ok ? "" : refused.message).toContain("runs Claude Code 0.0.1");
    expect(unverified.written).toEqual([]);
  });

  it("refuses an unsupervised session when the door self-hosts but its own surface is unbound, naming why, and writes nothing", async () => {
    const unbound = selfHostedWorld(VERIFIED_VERSION, "AGENT_SHIM_TRANSPARENT_SURFACE is not set");
    const refused = await createRcSessionCommands(unbound.deps).goalSet(SESSION, "tests pass");
    expect(refused.ok ? "" : refused.message).toContain("cannot take a command: AGENT_SHIM_TRANSPARENT_SURFACE is not set");
    expect(refused).toMatchObject({ ok: false, refusal: "session-state" });
    expect(unbound.written).toEqual([]);
  });

  it("refuses a session no route reaches with the reason, and an unknown one as unknown", async () => {
    const deps: RcSessionCommandDeps = { supervisedOf: noSupervisor, goalOf: noFile, pluginTurnsOf: noTurns, selfHost: undefined, isObserved: (id) => id === SESSION };
    const commands = createRcSessionCommands(deps);
    const unsupported = await commands.compact(SESSION);
    expect(unsupported.ok ? "" : unsupported.message).toContain("no agent-shim launch's in-process control plugin records session");
    expect(unsupported.ok ? "" : unsupported.message).toContain("treats any other writer as a peer");
    expect(unsupported).toMatchObject({ ok: false, refusal: "session-state" });
    const missing = await commands.goalGet("cse_missing");
    expect(missing.ok ? "" : missing.message).toBe("the front door has not observed Remote Control session cse_missing");
    expect(missing).toMatchObject({ ok: false, refusal: "not-observed" });
  });

  it("bounds a supervised request by the wait, aborting the plugin's wait when it passes", async () => {
    const world = supervisedWorld();
    let seen: AbortSignal | undefined;
    const commands = createRcSessionCommands({
      ...world.deps,
      supervisedOf: async () => {
        const target = await world.deps.supervisedOf(SESSION);
        if (target === undefined || "refused" in target) throw new Error("no target");
        return {
          ...target,
          // A plugin that never answers, as one queued behind a turn waiting on a permission prompt does: only the signal ends its wait.
          compact: async (signal) => {
            seen = signal;
            await new Promise<void>((resolve) => {
              signal.addEventListener("abort", () => {
                resolve();
              }, { once: true });
            });
            signal.throwIfAborted();
            return { kind: "compacted" as const };
          },
        };
      },
    });
    const result = await commands.compact(SESSION, { waitMs: SHORT_WAIT_MS });
    expect(seen?.aborted).toBe(true);
    expect(result.ok ? "" : result.message).toContain(`within ${String(SHORT_WAIT_MS)} ms`);
  });

  it("bounds a self-hosted verb by one deadline in all, however many commands it runs", async () => {
    const world = selfHostedWorld(VERIFIED_VERSION, undefined, true);
    const result = await createRcSessionCommands(world.deps).goalSet(SESSION, "tests pass", { waitMs: SHORT_WAIT_MS });
    expect(result.ok ? "" : result.message).toContain(`within ${String(SHORT_WAIT_MS)} ms in all`);
    // The goal set reads the goal it replaces first; the deadline passed during that read, so the set itself was never written.
    expect(world.written).toHaveLength(1);
  });

  it("waits for the transcript row that records a goal set when it lands after the command returns", async () => {
    const world = supervisedWorld();
    const lagging: RcSessionCommandDeps = {
      ...world.deps,
      supervisedOf: async () => {
        const target = await world.deps.supervisedOf(SESSION);
        if (target === undefined || "refused" in target) throw new Error("no target");
        return {
          ...target,
          // The command resolves before its row is written, as a transcript flush can trail the command's own completion.
          runGoal: async (args) => {
            world.ran.push(args);
            setTimeout(() => {
              world.transcript.push(goalRow({ met: false, sentinel: true, condition: args }));
            }, 0);
            await Promise.resolve();
          },
        };
      },
    };
    expect(await createRcSessionCommands(lagging).goalSet(SESSION, "tests pass")).toEqual({ ok: true, report: { route: "supervised", condition: "tests pass", superseded: null } });
  });

  it("refuses a goal condition that spans lines, unsent", async () => {
    const world = supervisedWorld();
    const result = await createRcSessionCommands(world.deps).goalSet(SESSION, "tests pass\nand docs build");
    expect(result.ok ? "" : result.message).toContain("a goal condition is one line");
    expect(result).toMatchObject({ ok: false, refusal: "invalid-input" });
    expect(world.ran).toEqual([]);
  });

  it("refuses with the reason when the door cannot tell which supervised launch the session is", async () => {
    const deps: RcSessionCommandDeps = { supervisedOf: async () => await Promise.resolve({ refused: "two launches claim it" }), goalOf: noFile, pluginTurnsOf: noTurns, selfHost: undefined, isObserved: () => true };
    expect(await createRcSessionCommands(deps).goalGet(SESSION)).toEqual({ ok: false, message: "two launches claim it", refusal: "session-state" });
  });

  it("does not start a verb whose request was already aborted", async () => {
    const world = supervisedWorld();
    const controller = new AbortController();
    controller.abort();
    const result = await createRcSessionCommands(world.deps).goalSet(SESSION, "tests pass", { signal: controller.signal });
    expect(result.ok ? "" : result.message).toContain("aborted before it ran");
    expect(world.ran).toEqual([]);
  });
});

describe("a person's turn over Remote Control, by route", () => {
  it("submits a supervised session's turn through its plugin as typed and confirms it from the transcript row the plugin submitted as the person's words", async () => {
    const world = supervisedWorld({ transcript: [pluginTurnRow("earlier", "carry on")] });
    const commands = createRcSessionCommands(world.deps);
    expect(await commands.turn(SESSION, " carry on ")).toEqual({ ok: true, report: { route: "supervised", uuid: "turn-1" } });
    expect(world.submitted).toEqual([" carry on "]);
  });

  it("fails loudly when Claude Code did not stamp the turn as the person's words, or the transcript records no turn or another text", async () => {
    const framed = await createRcSessionCommands(supervisedWorld({ turn: "framed" }).deps).turn(SESSION, "carry on");
    expect(framed.ok ? "" : framed.message).toContain("did not stamp it as the person's words");
    // A verb that was attempted and not delivered carries no refusal: it is the session or its plugin that failed, not the request.
    expect(framed).not.toHaveProperty("refusal");
    const unrecorded = await createRcSessionCommands(supervisedWorld({ turn: "unrecorded" }).deps).turn(SESSION, "carry on", { waitMs: SHORT_WAIT_MS });
    expect(unrecorded.ok ? "" : unrecorded.message).toContain("did not record it");
    expect(unrecorded).not.toHaveProperty("refusal");
    const otherText = await createRcSessionCommands(supervisedWorld({ turn: "other-text" }).deps).turn(SESSION, "carry on");
    expect(otherText.ok ? "" : otherText.message).toContain("its text is not the text sent");
  });

  it("refuses unsent a turn that is empty, starts with a slash or is longer than one request carries", async () => {
    const world = supervisedWorld();
    const commands = createRcSessionCommands(world.deps);
    for (const text of ["", "   ", " /goal tests pass", "x".repeat(RC_TURN_TEXT_MAX_CHARS + 1)]) {
      expect(await commands.turn(SESSION, text)).toMatchObject({ ok: false, refusal: "invalid-input" });
    }
    expect(world.submitted).toEqual([]);
  });

  it("writes a turn on the self-hosted surface as a person's app, and refuses a session no route reaches, naming what would give it one", async () => {
    const world = selfHostedWorld(VERIFIED_VERSION, undefined, true);
    const result = await createRcSessionCommands(world.deps).turn(SESSION, "carry on", { waitMs: SHORT_WAIT_MS });
    expect(result.ok ? "" : result.message).toContain(`did not answer within ${String(SHORT_WAIT_MS)} ms`);
    expect(result).not.toHaveProperty("refusal");
    expect(world.written.map((body) => JSON.stringify(JSON.parse(body)).includes('"content":"carry on"'))).toEqual([true]);
    const deps: RcSessionCommandDeps = { supervisedOf: noSupervisor, goalOf: noFile, pluginTurnsOf: noTurns, selfHost: undefined, isObserved: () => true };
    const refused = await createRcSessionCommands(deps).turn(SESSION, "carry on");
    expect(refused.ok ? "" : refused.message).toContain("no agent-shim launch's in-process control plugin records session");
    expect(refused.ok ? "" : refused.message).toContain(`Start the session through agent-shim run on ${claudeCodeVersionsGated()} without --bare`);
  });

  it("reads which route a session has, or why it has none, without waiting behind a verb queued on it", async () => {
    expect(await createRcSessionCommands(supervisedWorld().deps).routeOf(SESSION)).toEqual({ route: "supervised" });
    expect(await createRcSessionCommands(selfHostedWorld(VERIFIED_VERSION).deps).routeOf(SESSION)).toEqual({ route: "self-hosted" });
    const unverified = await createRcSessionCommands(selfHostedWorld("2.0.1").deps).routeOf(SESSION);
    expect(unverified).toMatchObject({ route: null });
    expect(unverified.route === null ? unverified.refused : "").toContain("2.0.1");
    const unbound = await createRcSessionCommands(selfHostedWorld(VERIFIED_VERSION, "the surface is not bound").deps).routeOf(SESSION);
    expect(unbound.route === null ? unbound.refused : "").toContain("the surface is not bound");
    const world = supervisedWorld({ turn: "unrecorded" });
    const commands = createRcSessionCommands(world.deps);
    let settled = false;
    const waiting = commands.turn(SESSION, "carry on", { waitMs: 50 }).then(() => {
      settled = true;
    });
    expect(await commands.routeOf(SESSION)).toEqual({ route: "supervised" });
    expect(settled).toBe(false);
    await waiting;
    expect(world.submitted).toEqual(["carry on"]);
  });
});

/** The document that records what each verified version was checked with. */
const RC_SLASH_COMMANDS_DOC = path.join(__dirname, "..", "..", "docs", "rc-slash-commands.md");

describe("the verified versions", () => {
  it("are each named as verified in the document's supported versions section, so a version is added to the gate only with the record of its checks", () => {
    const doc = nodeFs.readFileSync(RC_SLASH_COMMANDS_DOC, "utf8");
    const versions = /^## Supported versions\n\nThe goal, compaction and turn verbs are verified on Claude Code (?<versions>[^(\n]+) \(/mu.exec(doc)?.groups?.versions;
    if (versions === undefined) {
      throw new Error(`${RC_SLASH_COMMANDS_DOC} no longer opens its supported versions section with the sentence naming the verified versions`);
    }
    const documented = versions.split(/, | and /u).map((version) => version.trim());
    expect(RC_SESSION_COMMAND_VERIFIED_VERSIONS.length).toBeGreaterThan(0);
    expect([...documented].sort()).toEqual([...RC_SESSION_COMMAND_VERIFIED_VERSIONS].sort());
  });
});

describe("a session the launcher started with no supervisor, through its control plugin", () => {
  it("takes the launched route for every verb, and names it in the status read", async () => {
    const world = supervisedWorld({ launched: true, transcript: [goalRow({ met: false, sentinel: true, condition: "tests pass" })] });
    const commands = createRcSessionCommands(world.deps);
    expect(await commands.routeOf(SESSION)).toEqual({ route: "launched" });
    expect(await commands.goalGet(SESSION)).toEqual({ ok: true, report: { route: "launched", goal: { condition: "tests pass", iterations: 0 } } });
    expect(await commands.goalSet(SESSION, "docs build")).toEqual({ ok: true, report: { route: "launched", condition: "docs build", superseded: "tests pass" } });
    expect(await commands.goalClear(SESSION)).toEqual({ ok: true, report: { route: "launched", cleared: "docs build" } });
    expect(await commands.compact(SESSION)).toEqual({ ok: true, report: { route: "launched", trigger: "plugin", preTokens: 900, postTokens: 120 } });
    expect(await commands.turn(SESSION, "carry on")).toEqual({ ok: true, report: { route: "launched", uuid: "turn-1" } });
    expect(world.ran).toEqual(["docs build", "clear"]);
    expect(world.submitted).toEqual(["carry on"]);
  });

  it("prefers a supervisor's claim, and is not asked when one holds the session", async () => {
    const world = supervisedWorld();
    let asked = 0;
    const deps: RcSessionCommandDeps = { ...world.deps, launchedOf: async () => { asked += 1; return await Promise.resolve({ refused: "unused" }); } };
    expect(await createRcSessionCommands(deps).routeOf(SESSION)).toEqual({ route: "supervised" });
    expect(asked).toBe(0);
  });

  it("refuses a launched session on an unverified version or not yet loaded, and passes on the lookup's own refusal", async () => {
    const unverified = await createRcSessionCommands(supervisedWorld({ launched: true, version: "2.0.1" }).deps).routeOf(SESSION);
    expect(unverified.route === null ? unverified.refused : "").toContain("runs Claude Code 2.0.1");
    const unloaded = await createRcSessionCommands(supervisedWorld({ launched: true, version: undefined }).deps).routeOf(SESSION);
    expect(unloaded.route === null ? unloaded.refused : "").toContain("its launch's control plugin has not loaded");
    const deps: RcSessionCommandDeps = { supervisedOf: noSupervisor, launchedOf: async () => await Promise.resolve({ refused: "two launches claim it" }), goalOf: noFile, pluginTurnsOf: noTurns, selfHost: undefined, isObserved: () => true };
    expect(await createRcSessionCommands(deps).routeOf(SESSION)).toEqual({ route: null, refused: "two launches claim it" });
  });
});

/** The sequence number the answering surface numbers its writes after, leaving room for each write's answer to follow it. */
const FIRST_ANSWERED_SEQUENCE = 40;

/** A self-hosted session on `version` whose worker answers every `/goal` with no argument as a live session with no goal does, once the door's write is numbered. */
function answeringSelfHostedWorld(version: string) {
  const fanout = createRcEventFanout();
  const written: string[] = [];
  const event = (sequenceNum: number, payload: Record<string, unknown>, source: string): RcStreamEvent => ({ session: SESSION, envelope: { event_type: String(payload.type), sequence_num: sequenceNum, source, payload } });
  const dial = rcSelfHostEventDial(() => ({ host: "127.0.0.1", port: 47_592 }), () => ({
    writeEvents: async (_sessionId, _headers, body) => {
      written.push(body);
      const sequenceNum = FIRST_ANSWERED_SEQUENCE + written.length * 2;
      queueMicrotask(() => {
        fanout.publish(event(sequenceNum + 1, { type: "assistant", message: { model: "<synthetic>", role: "assistant", content: [{ type: "text", text: "No goal set. Usage: /goal <condition>" }] }, local_command_run: { command: "goal", args: "" } }, "worker"));
      });
      return await Promise.resolve({ status: 200, body: JSON.stringify({ results: [{ sequence_num: String(sequenceNum) }] }) });
    },
    writeTeleportEvents: async () => await Promise.reject(new Error("unused")),
    readSession: async () => await Promise.reject(new Error("the status read is not under test")),
    postSessionLifecycle: async () => await Promise.reject(new Error("the lifecycle writes are not under test")),
    putSessionTitle: async () => await Promise.reject(new Error("the title write is not under test")),
  }));
  const selfHost: RcSelfHostCommandDeps = {
    personWrite: { credentialOf: () => ({ authorization: "Bearer sk-ant-oat", anthropicVersion: undefined, anthropicClientPlatform: "claude_code_cli" }), noteSequenceNums: () => undefined, newUuid: () => "00000000-0000-4000-8000-000000000001", dial },
    unavailable: () => undefined,
    fanout,
    versionOf: () => version,
    setTimer: () => () => undefined,
    defaultWaitMs: 1_000,
  };
  const deps: RcSessionCommandDeps = { supervisedOf: noSupervisor, goalOf: noFile, pluginTurnsOf: noTurns, selfHost, isObserved: () => true };
  return { deps, written };
}

describe("the version gate, on every verb and route", () => {
  const pluginRoutes = [
    { route: "supervised", world: (version: string) => supervisedWorld({ version, transcript: [goalRow({ met: false, sentinel: true, condition: "tests pass" })] }) },
    { route: "launched", world: (version: string) => supervisedWorld({ launched: true, version, transcript: [goalRow({ met: false, sentinel: true, condition: "tests pass" })] }) },
  ] as const;

  /** Every verb, run once each in order against one world. */
  const everyVerb = async (deps: RcSessionCommandDeps) => {
    const commands = createRcSessionCommands(deps);
    return [await commands.goalGet(SESSION), await commands.goalSet(SESSION, "docs build"), await commands.goalClear(SESSION), await commands.compact(SESSION), await commands.turn(SESSION, "carry on")];
  };

  for (const { route, world } of pluginRoutes) {
    it(`runs every verb on the ${route} route on a verified version with no warning on any answer or the route read`, async () => {
      const verified = world(VERIFIED_VERSION);
      for (const result of await everyVerb(verified.deps)) {
        expect(result).toMatchObject({ ok: true, report: { route } });
        expect(result.ok ? result.report : {}).not.toHaveProperty("warnings");
      }
      expect(await createRcSessionCommands(verified.deps).routeOf(SESSION)).toEqual({ route });
    });

    it(`runs every verb on the ${route} route on a patch release of a verified minor, each answer and the route read carrying the warning that names the version as unverified`, async () => {
      const patch = world(UNVERIFIED_PATCH_VERSION);
      const results = await everyVerb(patch.deps);
      for (const result of results) {
        expect(result).toMatchObject({ ok: true, report: { route } });
        const warnings = result.ok ? result.report.warnings : undefined;
        expect(warnings).toHaveLength(1);
        expect(warnings?.[0]).toContain(`Claude Code ${UNVERIFIED_PATCH_VERSION} has not been verified`);
      }
      expect(patch.ran).toEqual(["docs build", "clear"]);
      expect(patch.submitted).toEqual(["carry on"]);
      expect(patch.instructed).toEqual([undefined]);
      const read = await createRcSessionCommands(patch.deps).routeOf(SESSION);
      expect(read).toMatchObject({ route });
      expect(read.route === null ? [] : read.warnings).toEqual(results[0]?.ok === true ? results[0].report.warnings : []);
    });

    it(`refuses every verb on the ${route} route on a version of an unverified minor, running nothing and saying what to do`, async () => {
      const refused = world(UNVERIFIED_MINOR_VERSION);
      for (const result of await everyVerb(refused.deps)) {
        expect(result).toMatchObject({ ok: false, refusal: "session-state" });
        expect(result.ok ? "" : result.message).toContain(`runs Claude Code ${UNVERIFIED_MINOR_VERSION}`);
        expect(result.ok ? "" : result.message).toContain("Start the session on one of those versions");
      }
      expect(refused.ran).toEqual([]);
      expect(refused.submitted).toEqual([]);
      expect(refused.instructed).toEqual([]);
      const read = await createRcSessionCommands(refused.deps).routeOf(SESSION);
      expect(read.route === null ? read.refused : "").toContain(`runs Claude Code ${UNVERIFIED_MINOR_VERSION}`);
    });
  }

  it("answers a self-hosted verb with no warning on a verified version, and with the warning on a patch release of a verified minor", async () => {
    const verified = answeringSelfHostedWorld(VERIFIED_VERSION);
    expect(await createRcSessionCommands(verified.deps).goalGet(SESSION)).toEqual({ ok: true, report: { route: "self-hosted", goal: null } });
    expect(await createRcSessionCommands(verified.deps).routeOf(SESSION)).toEqual({ route: "self-hosted" });
    const patch = answeringSelfHostedWorld(UNVERIFIED_PATCH_VERSION);
    const answered = await createRcSessionCommands(patch.deps).goalGet(SESSION);
    expect(answered).toMatchObject({ ok: true, report: { route: "self-hosted", goal: null } });
    const warnings = answered.ok ? answered.report.warnings : undefined;
    expect(warnings).toHaveLength(1);
    expect(warnings?.[0]).toContain(`Claude Code ${UNVERIFIED_PATCH_VERSION} has not been verified`);
    expect(await createRcSessionCommands(patch.deps).routeOf(SESSION)).toEqual({ route: "self-hosted", warnings });
  });

  it("writes every verb on the self-hosted surface on a patch release of a verified minor, and none on a version of an unverified minor", async () => {
    const patch = selfHostedWorld(UNVERIFIED_PATCH_VERSION, undefined, true);
    const commands = createRcSessionCommands(patch.deps);
    const verbs = [async () => await commands.goalGet(SESSION), async () => await commands.goalSet(SESSION, "docs build"), async () => await commands.goalClear(SESSION), async () => await commands.compact(SESSION), async () => await commands.turn(SESSION, "carry on")];
    for (const verb of verbs) {
      const before = patch.written.length;
      await verb();
      expect(patch.written.length).toBeGreaterThan(before);
    }
    const refused = selfHostedWorld(UNVERIFIED_MINOR_VERSION, undefined, true);
    for (const result of await everyVerb(refused.deps)) {
      expect(result).toMatchObject({ ok: false, refusal: "session-state" });
      expect(result.ok ? "" : result.message).toContain(`runs Claude Code ${UNVERIFIED_MINOR_VERSION}`);
    }
    expect(refused.written).toEqual([]);
  });
});

describe("batch route resolution for rc.status", () => {
  const mkTarget = (conversationId: string, version: string): RcSupervisedTarget => ({
    conversationId,
    transcriptPath: TRANSCRIPT,
    version,
    compact: async () => await Promise.resolve({ kind: "compacted", beforeTokens: 100, afterTokens: 20 }),
    runGoal: async () => {
      await Promise.resolve();
    },
    submitTurn: async (text) => await Promise.resolve({ text, asUser: true }),
  });

  it("calls supervisedOfAll once, calls launchedOfAll once only for unclaimed ids, and matches routeOf across all route outcomes", async () => {
    const supId = "cse_00000000-0000-4000-8000-000000000011";
    const supPatchId = "cse_00000000-0000-4000-8000-000000000012";
    const supRefusedId = "cse_00000000-0000-4000-8000-000000000013";
    const launchedId = "cse_00000000-0000-4000-8000-000000000014";
    const launchedMinorId = "cse_00000000-0000-4000-8000-000000000015";
    const selfHostId = "cse_00000000-0000-4000-8000-000000000016";
    const unobservedId = "cse_00000000-0000-4000-8000-000000000017";

    const supMap = new Map<string, RcSupervisedTarget | { readonly refused: string }>([
      [supId, mkTarget("c1", VERIFIED_VERSION)],
      [supPatchId, mkTarget("c2", UNVERIFIED_PATCH_VERSION)],
      [supRefusedId, { refused: "ambiguous supervisor" }],
    ]);
    const launchMap = new Map<string, RcSupervisedTarget | { readonly refused: string }>([
      [launchedId, mkTarget("c4", VERIFIED_VERSION)],
      [launchedMinorId, mkTarget("c5", UNVERIFIED_MINOR_VERSION)],
    ]);

    const supervisedAllCalls: (readonly string[])[] = [];
    const launchedAllCalls: (readonly string[])[] = [];
    const selfHosted = selfHostedWorld(VERIFIED_VERSION);
    const commands = createRcSessionCommands({
      supervisedOf: async (id) => await Promise.resolve(supMap.get(id)),
      supervisedOfAll: async (ids) => {
        supervisedAllCalls.push(ids);
        return await Promise.resolve(supMap);
      },
      launchedOf: async (id) => await Promise.resolve(launchMap.get(id)),
      launchedOfAll: async (ids) => {
        launchedAllCalls.push(ids);
        return await Promise.resolve(launchMap);
      },
      goalOf: noFile,
      pluginTurnsOf: noTurns,
      selfHost: selfHosted.deps.selfHost,
      isObserved: (id) => id !== unobservedId,
    });

    const ids = [supId, supPatchId, supRefusedId, launchedId, launchedMinorId, selfHostId, unobservedId, supId];
    const batch = await commands.routesOf(ids);
    expect(supervisedAllCalls).toEqual([[supId, supPatchId, supRefusedId, launchedId, launchedMinorId, selfHostId, unobservedId]]);
    expect(launchedAllCalls).toEqual([[launchedId, launchedMinorId, selfHostId, unobservedId]]);
    for (const id of new Set(ids)) {
      expect(batch.get(id)).toEqual(await commands.routeOf(id));
    }
    expect(batch.get(supId)).toEqual({ route: "supervised" });
    expect(batch.get(launchedId)).toEqual({ route: "launched" });
    expect(batch.get(selfHostId)).toEqual({ route: "self-hosted" });
    expect(batch.get(supRefusedId)).toEqual({ route: null, refused: "ambiguous supervisor" });
    expect(batch.get(unobservedId)).toEqual({ route: null, refused: `the front door has not observed Remote Control session ${unobservedId}` });
  });

  it("skips launchedOfAll when all sessions are claimed by a supervisor, and returns empty for empty input", async () => {
    const supId = "cse_00000000-0000-4000-8000-000000000021";
    let supCalls = 0;
    let launchCalls = 0;
    const commands = createRcSessionCommands({
      supervisedOf: noSupervisor,
      supervisedOfAll: async () => {
        supCalls += 1;
        return await Promise.resolve(new Map([[supId, mkTarget("c1", VERIFIED_VERSION)]]));
      },
      launchedOfAll: async () => {
        launchCalls += 1;
        return await Promise.resolve(new Map());
      },
      goalOf: noFile,
      pluginTurnsOf: noTurns,
      selfHost: undefined,
      isObserved: () => true,
    });
    expect(await commands.routesOf([])).toEqual(new Map());
    expect(supCalls).toBe(0);
    expect(launchCalls).toBe(0);
    expect(await commands.routesOf([supId])).toEqual(new Map([[supId, { route: "supervised" }]]));
    expect(supCalls).toBe(1);
    expect(launchCalls).toBe(0);
  });
});
