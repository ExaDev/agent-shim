import { randomBytes, randomUUID } from "node:crypto";

import { COMPACT_TIMEOUT_MS } from "../supervise/compactTimeout";
import type { Command } from "commander";
import { printJson, withExamples } from "../cli/commandDeps";
import { collectRepeated } from "../cli/parsers";
import { UsageError } from "../cliError";
import type { HeadroomFs } from "../headroom/state";
import type { LayoutPaths } from "../paths";
import { realFarmFs } from "../realPorts";
import { readFrontDoorControlMaterial } from "./doorClient";
import { withBridgeOwners, type RcRowOwnerFacts } from "./rcBridgeOwners";
import { realRcBridgeOwners } from "./rcBridgeOwnersReal";
import { frontDoorRcApiClient, type RcApiClient } from "./rcApi";
import { frontDoorRcControl, realRcControlTransport, type FrontDoorRcControl } from "./rcControl";
import { registerRcEventsCommand } from "./rcEventsCommand";
import { rcRateLimitInfoOf } from "./rcLiveUsage";
import type { RcRateLimitInfo, RcServerState, RcSessionStatusWithRoute } from "./rcSchemas";
import { mintRcSelfHostCredential, type RcSelfHostMintResult } from "./rcSelfHostMint";
import { RC_GOAL_CLEAR_WORDS, RC_SESSION_COMMAND_MAX_WAIT_MS } from "./rcSessionCommands";
import { claudeCodeVersionsGated } from "../supervise/verifiedVersions";
import type { RcQuestionSelection } from "./rcQuestions";
import { RC_PENDING_PER_SESSION_MAX, rcExcerpt, type RcPendingRequestSummary, type RcSessionSummary } from "./rcSessions";
import { RC_CONTEXT_USAGE_DETAILS, RC_PERMISSION_MODES, RC_READ_FILE_ENCODINGS, RC_SEND_DELIVERY_NOTE, isRcContextUsageDetail, isRcPermissionMode, isRcReadFileEncoding, type RcEventWriteResult } from "./rcWrites";
import type { RcStreamEvent } from "./rcSchemas";

/**
 * The `agent-shim frontdoor rc` command tree, its output formatters, and the two state-reading client openers its verbs dial the serving door through: the CLI's whole Remote Control surface, extracted from `commands.ts` so each file stays a readable size. The verbs ride the door's control client (the bespoke token-gated routes) for the reads and writes, and the typed API's TLS-pinned client for the stream watch.
 */

/** How much random material a locally minted token carries: 32 bytes is the session-key scale, far past any guessing surface a local credential needs. */
export const MINTED_TOKEN_RANDOM_BYTES = 32;

/** Reports one control write's result for a `frontdoor rc` verb: the JSON answer names the minted request id (whose echo on `frontdoor rc watch` is how the worker's answer is matched) and the assigned sequence numbers, and the plain line says the same in one row. Throws the operation's verbose failure when the write did not deliver. */
function reportControlWrite(what: string, session: string, result: RcEventWriteResult, json: boolean | undefined, extra: Readonly<Record<string, unknown>> = {}): void {
  if (!result.ok) {
    throw new Error(result.message);
  }
  if (json === true) {
    printJson({ session, ...(result.requestId === undefined ? {} : { request: result.requestId }), sequenceNums: result.sequenceNums, ...extra });
    return;
  }
  console.log(`${what} on ${session}${result.requestId === undefined ? "" : `: request ${result.requestId}`} sequence_num ${result.sequenceNums.join(", ")}`);
}

/** The words naming a row's owning process: a teammate's agent name and whether the process that created the bridge still runs. Empty when no record names an owner. */
function ownerParts(row: RcRowOwnerFacts): string[] {
  return [row.agentName === undefined ? undefined : `agent ${JSON.stringify(row.agentName)}`, row.alive === undefined ? undefined : `owner ${row.alive ? "running" : "exited"}`].filter((part) => part !== undefined);
}

/** Formats `agent-shim frontdoor rc list`, one line per observed session, ending with the owning process's pid, agent name and liveness where a record names one. */
export function formatRcSessionList(sessions: readonly (RcSessionSummary & RcRowOwnerFacts & { readonly pid?: number })[]): string[] {
  if (sessions.length === 0) {
    return ["no Remote Control sessions observed"];
  }
  return sessions.map((session) => {
    const owner = [...(session.pid === undefined ? [] : [`pid ${String(session.pid)}`]), ...ownerParts(session)];
    return `${session.id}  created ${new Date(session.createdAt).toISOString()}  last seen ${new Date(session.lastSeenAt).toISOString()}${owner.length === 0 ? "" : `  ${owner.join("  ")}`}`;
  });
}

/** One session's server-side state in words: the host's status with its worker and connection facts, or why it could not be read. */
function formatRcServerState(state: RcServerState): string {
  if (state.kind === "unknown") {
    return `unknown (${state.reason})`;
  }
  return [state.status, state.workerStatus === undefined ? undefined : `worker ${state.workerStatus}`, state.connectionStatus === undefined ? undefined : `connection ${state.connectionStatus}`].filter((part) => part !== undefined).join(", ");
}

/** The lines an archive or unarchive prints: what happened to the session, and the host's state read before and after the write. */
export function formatRcLifecycleChange(done: string, change: Readonly<{ session: string; before: RcServerState; after: RcServerState }>): string[] {
  return [`${done} ${change.session}`, `  before: ${formatRcServerState(change.before)}`, `  after: ${formatRcServerState(change.after)}`];
}

/** Formats `agent-shim frontdoor rc status`: one line per observed session, its worker facts, and its pending control requests indented beneath. */
export function formatRcSessionStatus(statuses: readonly (RcSessionStatusWithRoute & RcRowOwnerFacts)[]): string[] {
  if (statuses.length === 0) {
    return ["no Remote Control sessions observed"];
  }
  const lines: string[] = [];
  for (const status of statuses) {
    lines.push(`${status.id}  created ${new Date(status.createdAt).toISOString()}  last seen ${new Date(status.lastSeenAt).toISOString()}`);
    const identification = [
      status.name === undefined ? undefined : `name ${JSON.stringify(status.name)}`,
      status.identity === undefined ? undefined : `identity ${status.identity}`,
      status.model === undefined ? undefined : `model ${status.model}`,
      status.pid === undefined ? undefined : `pid ${String(status.pid)}`,
      ...ownerParts(status),
      status.cwd === undefined ? undefined : `cwd ${JSON.stringify(status.cwd)}`,
    ].filter((part) => part !== undefined);
    if (identification.length > 0) {
      lines.push(`  session: ${identification.join("  ")}`);
    }
    const worker =
      status.workerState === undefined && status.workerIdleSeconds === undefined
        ? "not observed"
        : [
            status.workerState === undefined ? "state unknown" : `state ${status.workerState.value} since ${new Date(status.workerState.observedAt).toISOString()}`,
            status.workerIdleSeconds === undefined ? "idle unknown" : `idle ${String(status.workerIdleSeconds.value)} s as of ${new Date(status.workerIdleSeconds.observedAt).toISOString()}`,
          ].join(", ");
    lines.push(`  worker: ${worker}`);
    lines.push(`  server: ${formatRcServerState(status.serverState)}`);
    lines.push(status.route.route === null ? `  goal, compaction and turn verbs: refused: ${status.route.refused}` : `  goal, compaction and turn verbs: ${status.route.route} route`);
    if (status.route.route !== null) {
      lines.push(...(status.route.warnings ?? []).map((warning) => `  warning: ${warning}`));
    }
    if (status.pending.length === 0) {
      lines.push("  pending: none");
    } else {
      lines.push("  pending:");
      for (const pending of status.pending) {
        lines.push(...formatRcPendingList([pending]).map((line) => `    ${line}`));
      }
    }
    if (status.pendingDropped !== undefined) {
      lines.push(`  pending dropped: ${String(status.pendingDropped)} request(s) not listed (the per-session cap, or an id the protocol does not mint)`);
    }
  }
  return lines;
}

/** Formats `agent-shim frontdoor rc pending`, one line per control request awaiting an answer; a question request lists, instead of its raw input, each question by the number `rc answer --choose` names it with, its header, whether it takes several options, and its numbered options. */
export function formatRcPendingList(pending: readonly RcPendingRequestSummary[]): string[] {
  if (pending.length === 0) {
    return ["no pending control requests observed"];
  }
  return pending.flatMap((request) => {
    const observed = `observed ${new Date(request.observedAt).toISOString()}`;
    if (request.questions === undefined) {
      const mark = request.unanswerable !== undefined ? `  [a question the door cannot answer: ${request.unanswerable}; answer it in the session]` : request.oversized === true ? "  [oversized: only this summary is held; answer it in the session]" : "";
      return [`${request.sessionId}  ${request.requestId}  ${request.type}${request.summary === "" ? "" : `  ${request.summary}`}  ${observed}${mark}`];
    }
    return [
      `${request.sessionId}  ${request.requestId}  question  ${observed}`,
      ...request.questions.flatMap((question, index) => [
        `  ${String(index + 1)}. ${question.header === undefined ? "" : `[${question.header}] `}${question.question}${question.multiSelect ? "  (choose one or more)" : "  (choose one)"}`,
        ...question.options.map((option, optionIndex) => `     ${String(optionIndex + 1)}) ${option.label}${option.description === undefined ? "" : `: ${option.description}`}`),
      ]),
    ];
  });
}

/** Formats the sessions whose requests the door did not list, one line each, so `rc pending` says when a question may be missing from it. */
export function formatRcDroppedPending(dropped: readonly { readonly sessionId: string; readonly count: number }[]): string[] {
  return dropped.map((entry) => `${entry.sessionId}  ${String(entry.count)} request(s) not listed: past the per-session cap of ${String(RC_PENDING_PER_SESSION_MAX)}, or an id the protocol does not mint; answer them in the session`);
}

/** Separates the question number from the selection in one `--choose` or `--other` value. */
const CHOICE_FLAG_SEPARATOR = ":";

/** A `--choose` option written only in digits is the option's number, as `frontdoor rc pending` numbers it. */
const OPTION_NUMBER = /^\d+$/;

/**
 * Turns the `--choose <question>:<option>` and `--other <question>:<text>` values into the answer's choices: one list of selections per question, in question order, each question named by its one-based number. An option written only in digits is its number, anything else its label; `--other` is free text. Every question from 1 to the highest named must have a selection, and every refusal names the flag value at fault.
 */
export function parseRcChoiceFlags(choose: readonly string[], other: readonly string[]): { readonly choices: readonly (readonly RcQuestionSelection[])[] } | { readonly error: string } {
  const byQuestion = new Map<number, RcQuestionSelection[]>();
  const entries = [...choose.map((value) => ({ flag: "--choose", value })), ...other.map((value) => ({ flag: "--other", value }))];
  for (const { flag, value } of entries) {
    const at = value.indexOf(CHOICE_FLAG_SEPARATOR);
    const questionText = at === -1 ? "" : value.slice(0, at);
    const selectionText = at === -1 ? "" : value.slice(at + 1);
    const question = Number(questionText);
    if (!OPTION_NUMBER.test(questionText) || question < 1 || selectionText === "") {
      return { error: `${flag} ${JSON.stringify(value)} must be <question number>${CHOICE_FLAG_SEPARATOR}<${flag === "--choose" ? "option label or number" : "text"}>, with questions numbered from 1 as \`frontdoor rc pending\` lists them` };
    }
    const selection: RcQuestionSelection = flag === "--other" ? { text: selectionText } : OPTION_NUMBER.test(selectionText) ? Number(selectionText) : selectionText;
    byQuestion.set(question, [...(byQuestion.get(question) ?? []), selection]);
  }
  const highest = Math.max(...byQuestion.keys());
  const choices: (readonly RcQuestionSelection[])[] = [];
  for (let question = 1; question <= highest; question += 1) {
    const selections = byQuestion.get(question);
    if (selections === undefined) {
      return { error: `question ${String(question)} has no --choose or --other, but question ${String(highest)} does: answer every question` };
    }
    choices.push(selections);
  }
  return { choices };
}

/** The percent scale, the one unit a whole-percentage rendering divides by. */
const PERCENT_SCALE = 100;

/** The milliseconds in one second, the unit that converts the payload's own unix-epoch-second reset instants into the epoch milliseconds `Date` reads. */
const MS_PER_SECOND = 1_000;

/** One utilization fraction as a whole percentage, rounded: the fraction the payload reports (which may exceed 1 when usage runs past a window's cap) stated at the precision a one-line read wants. */
function percentOf(fraction: number): string {
  return `${String(Math.round(fraction * PERCENT_SCALE))}%`;
}

/** One reset instant the payload states (unix epoch seconds) as the ISO instant it names; no countdown is derived from it, because a ticking derivation would claim a freshness the event stream never promised. */
function resetInstantOf(epochSeconds: number): string {
  return new Date(epochSeconds * MS_PER_SECOND).toISOString();
}

/** Formats one rate-limit payload's facts as the quota summary `frontdoor rc watch` prints beside a `rate_limit_event`: the limiting window's own status and utilisation, each subscription window the payload carries, and the overage state, every value the payload's own words. */
export function formatRcRateLimitInfo(info: RcRateLimitInfo): string {
  const parts: string[] = [info.status];
  if (info.rateLimitType !== undefined) {
    parts.push(info.rateLimitType);
  }
  if (info.utilization !== undefined) {
    parts.push(percentOf(info.utilization));
  }
  if (info.resetsAt !== undefined) {
    parts.push(`resets ${resetInstantOf(info.resetsAt)}`);
  }
  const windows: string[] = [];
  for (const name of ["five_hour", "seven_day", "seven_day_overage_included"] as const) {
    const window = info.unifiedWindows?.[name];
    if (window === undefined) {
      continue;
    }
    const bits: string[] = [];
    if (window.utilization !== undefined) {
      bits.push(percentOf(window.utilization));
    }
    if (window.resetsAt !== undefined) {
      bits.push(`resets ${resetInstantOf(window.resetsAt)}`);
    }
    windows.push(bits.length === 0 ? name : `${name} ${bits.join(" ")}`);
  }
  if (windows.length > 0) {
    parts.push(`windows ${windows.join(", ")}`);
  }
  if (info.isUsingOverage === true) {
    parts.push("overage in use");
  } else if (info.overageStatus !== undefined) {
    parts.push(`overage ${info.overageStatus}`);
  }
  return parts.join(" ");
}

/** Formats one client read stream event, as `frontdoor rc watch` prints each line of it: the session, the envelope's own identification, and beside a rate-limit event its quota summary (the payload read through the live usage surface's own narrowing) or otherwise a bounded sketch of the payload. */
export function formatRcStreamEvent(event: RcStreamEvent): string {
  const { envelope } = event;
  const rateLimit = rcRateLimitInfoOf(event);
  const sketch = rateLimit !== undefined ? `  ${formatRcRateLimitInfo(rateLimit)}` : envelope.payload === undefined ? "" : `  ${rcExcerpt(JSON.stringify(envelope.payload))}`;
  return `${event.session}  ${envelope.event_type}  sequence_num ${String(envelope.sequence_num)}  source ${envelope.source}${sketch}`;
}

/** Formats `frontdoor rc selfhost mint`'s result: names and next steps only, never a token. */
export function formatRcSelfHostMint(result: RcSelfHostMintResult): string[] {
  return [
    `identity:       ${result.identity} (organisation ${result.organizationUuid})`,
    `credential:     ${result.credentialsFile}${result.replaced ? " (replacing this door's previous mint)" : ""}`,
    `account block:  ${result.claudeJsonFile} (oauthAccount and the feature-cache seed merged in)`,
    `door record:    ${result.recordFile} (the copy the door's served surface authenticates against)`,
    "next:           start the door with AGENT_SHIM_FRONTDOOR_RC_SELF_HOST=1 and its transparent surface pointed at the interception port, then launch this identity and switch Remote Control on; no claude.ai login is involved",
  ];
}

/**
 * Opens the serving door's Remote Control control client: the provider listener's address from the same state file `frontdoor status` reads, its CA from the same CA path, and this generation's control token from the owner-only file the door writes. Throws with the verbose reason when the door is not serving or its control material is missing, so a verb never dials anything on a guess.
 */
export function frontDoorRcControlFromState(fsPort: HeadroomFs, paths: LayoutPaths): FrontDoorRcControl {
  const { port, ca, token } = readFrontDoorControlMaterial(fsPort, paths, "its control listener");
  return frontDoorRcControl(realRcControlTransport(port, ca), token);
}

/**
 * Opens the serving door's typed Remote Control API client, from the same state file, CA path and owner-only control token file the bespoke control client reads. Throws with the verbose reason when the door is not serving or its control material is missing, so a verb never dials anything on a guess.
 */
export function frontDoorRcApiFromState(fsPort: HeadroomFs, paths: LayoutPaths): RcApiClient {
  const { port, ca, token } = readFrontDoorControlMaterial(fsPort, paths, "its typed API");
  return frontDoorRcApiClient(port, ca, token);
}
/** Registers the `frontdoor rc` verbs on the frontdoor command: the reads, the writes, the watch, and the self-hosted minting. */
export function registerRcCommand(frontdoor: Command, paths: LayoutPaths): void {
  const rc = withExamples(
    frontdoor.command("rc").description("Observe the Remote Control sessions passing through the front door, watch the stream their attached client receives, send a prompt into one, answer its pending control requests, and steer one with the client half's own control requests (interrupt, model, permission mode, end-session, the usage and context queries, read-file, file-suggestions, keep-alive, and the mcp_* family)."),
    ["agent-shim frontdoor rc list", "agent-shim frontdoor rc pending"],
  );

  withExamples(
    rc
      .command("list")
      .description("List the Remote Control sessions the front door has observed, with when each was created and last seen, and the process that owns each one's bridge (its pid, a teammate's agent name and whether it still runs) where Claude Code's own record names one. Read-only.")
      .option("--json", "Print the sessions as JSON.")
      .action(async (options: Readonly<{ json?: boolean }>) => {
        const sessions = withBridgeOwners(await frontDoorRcControlFromState(realFarmFs, paths).listSessions(), await realRcBridgeOwners(paths)());
        if (options.json === true) {
          printJson({ sessions });
          return;
        }
        for (const line of formatRcSessionList(sessions)) {
          console.log(line);
        }
      }),
    ["agent-shim frontdoor rc list", "agent-shim frontdoor rc list --json"],
  );

  withExamples(
    rc
      .command("status")
      .description("Report each observed Remote Control session's worker state and idle from its latest observed heartbeat and registration, its pending control requests, and the route the goal, compaction and turn verbs would take for it (or why none would). Read-only.")
      .argument("[session]", "One cse_ session id, as `frontdoor rc list` shows it; every observed session when omitted.")
      .option("--json", "Print the statuses as JSON.")
      .action(async (session: string | undefined, options: Readonly<{ json?: boolean }>) => {
        const { statuses: observed } = await frontDoorRcApiFromState(realFarmFs, paths).rc.status(session === undefined ? {} : { session });
        const statuses = withBridgeOwners(observed, await realRcBridgeOwners(paths)());
        if (options.json === true) {
          printJson({ statuses });
          return;
        }
        for (const line of formatRcSessionStatus(statuses)) {
          console.log(line);
        }
      }),
    ["agent-shim frontdoor rc status", "agent-shim frontdoor rc status cse_00000000-0000-4000-8000-000000000000 --json"],
  );

  withExamples(
    rc
      .command("pending")
      .description("List the control requests (tool and plan approvals above all) the front door has observed and that are still awaiting an answer. Read-only.")
      .argument("[session]", "One cse_ session id, as `frontdoor rc list` shows it; every observed session when omitted.")
      .option("--json", "Print the pending requests as JSON.")
      .action(async (session: string | undefined, options: Readonly<{ json?: boolean }>) => {
        const control = frontDoorRcControlFromState(realFarmFs, paths);
        const pending = await control.pendingOf(session);
        // The status read carries how many requests each session had that the door did not list, so a question dropped at the cap is visible here rather than only in `rc status`.
        const dropped = (await control.statusOf(session)).flatMap((status) => (status.pendingDropped === undefined ? [] : [{ sessionId: status.id, count: status.pendingDropped }]));
        if (options.json === true) {
          printJson({ pending, ...(dropped.length === 0 ? {} : { dropped }) });
          return;
        }
        for (const line of [...formatRcPendingList(pending), ...formatRcDroppedPending(dropped)]) {
          console.log(line);
        }
      }),
    ["agent-shim frontdoor rc pending", "agent-shim frontdoor rc pending --json"],
  );

  withExamples(
    rc
      .command("send")
      .description(`Write a text prompt into one observed Remote Control session's event stream. ${RC_SEND_DELIVERY_NOTE} The printed sequence numbers confirm the service filed the write, not that the model received it.`)
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--text <text>", "The prompt text to write.")
      .option("--json", "Print the write result as JSON.")
      .action(async (options: Readonly<{ session: string; text: string; json?: boolean }>) => {
        const result = await frontDoorRcControlFromState(realFarmFs, paths).sendPrompt(options.session, options.text);
        if (!result.ok) {
          throw new Error(result.message);
        }
        if (options.json === true) {
          printJson({ session: options.session, sequenceNums: result.sequenceNums });
          return;
        }
        console.log(`sent to ${options.session}: sequence_num ${result.sequenceNums.join(", ")}`);
      }),
    ['agent-shim frontdoor rc send --session cse_00000000-0000-4000-8000-000000000000 --text "run the tests"'],
  );

  withExamples(
    rc
      .command("answer")
      .description("Answer one pending control request on an observed session, approving or denying it as an attached client's approval would, or answering a pending question by choosing its options (--choose and --other, which approve it; --deny dismisses it).")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--request <id>", "The control request's id, as `frontdoor rc pending` shows it.")
      .option("--approve", "Approve the request.")
      .option("--deny", "Deny the request.")
      .option("--text <text>", "The denial message the worker sees; applies to --deny only.")
      .option("--choose <question:option>", "Answer a pending question: choose an option of one question, naming the question by its number in `frontdoor rc pending` and the option by its label or number (repeat for each question, and for each option of a multi-select question).", collectRepeated, [])
      .option("--other <question:text>", "Answer one question of a pending question with free text in place of an option.", collectRepeated, [])
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; request: string; approve?: boolean; deny?: boolean; text?: string; choose: readonly string[]; other: readonly string[]; json?: boolean }>) => {
        const choosing = options.choose.length > 0 || options.other.length > 0;
        if ([options.approve === true, options.deny === true, choosing].filter(Boolean).length !== 1) {
          throw new UsageError("answer exactly one way: pass --approve, --deny, or the --choose and --other selections of a question");
        }
        if (options.deny !== true && options.text !== undefined) {
          throw new UsageError("--text is the denial message; an approval carries no text (the protocol's allow result has no message field)");
        }
        const choices = choosing ? parseRcChoiceFlags(options.choose, options.other) : undefined;
        if (choices !== undefined && "error" in choices) {
          throw new UsageError(choices.error);
        }
        const result = await frontDoorRcControlFromState(realFarmFs, paths).answerRequest(options.session, options.request, { approve: options.deny !== true, message: options.deny === true ? options.text : undefined, ...(choices === undefined ? {} : { choices: choices.choices }) });
        if (!result.ok) {
          throw new Error(result.message);
        }
        if (options.json === true) {
          printJson({ session: options.session, request: options.request, sequenceNums: result.sequenceNums });
          return;
        }
        console.log(`${choosing ? "answered" : options.approve === true ? "approved" : "denied"} ${options.request} on ${options.session}: sequence_num ${result.sequenceNums.join(", ")}`);
      }),
    [
      "agent-shim frontdoor rc answer --session cse_00000000-0000-4000-8000-000000000000 --request req_00000000-0000-4000-8000-000000000000 --approve",
      'agent-shim frontdoor rc answer --session cse_00000000-0000-4000-8000-000000000000 --request req_00000000-0000-4000-8000-000000000000 --deny --text "not today"',
      "agent-shim frontdoor rc answer --session cse_00000000-0000-4000-8000-000000000000 --request req_00000000-0000-4000-8000-000000000000 --choose 1:SQLite --choose 2:lint --choose 2:3",
      "agent-shim frontdoor rc answer --session cse_00000000-0000-4000-8000-000000000000 --request req_00000000-0000-4000-8000-000000000000 --choose 1:2 --other 2:fmt",
    ],
  );

  withExamples(
    rc
      .command("interrupt")
      .description("Interrupt one observed Remote Control session's running turn, as an attached client's stop button would. Queued commands survive the interrupt.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; json?: boolean }>) => {
        reportControlWrite("interrupted", options.session, await frontDoorRcControlFromState(realFarmFs, paths).interruptSession(options.session), options.json);
      }),
    ["agent-shim frontdoor rc interrupt --session cse_00000000-0000-4000-8000-000000000000"],
  );

  withExamples(
    rc
      .command("set-model")
      .description("Set the model one observed Remote Control session's subsequent turns use, as an attached client's model picker would.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--model <model>", "The model id to switch the session to.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; model: string; json?: boolean }>) => {
        reportControlWrite(`set model ${options.model}`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).setModel(options.session, options.model), options.json, { model: options.model });
      }),
    ["agent-shim frontdoor rc set-model --session cse_00000000-0000-4000-8000-000000000000 --model claude-opus-5-5"],
  );

  withExamples(
    rc
      .command("set-permission-mode")
      .description("Set one observed Remote Control session's permission mode, as an attached client's mode switcher would.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--mode <mode>", `The permission mode to set; one of the SDK's own modes (${RC_PERMISSION_MODES.join(", ")}).`)
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; mode: string; json?: boolean }>) => {
        if (!isRcPermissionMode(options.mode)) {
          throw new UsageError(`--mode must be one of the SDK's own permission modes (${RC_PERMISSION_MODES.join(", ")}), not "${options.mode}"`);
        }
        reportControlWrite(`set permission mode ${options.mode}`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).setPermissionMode(options.session, options.mode), options.json, { mode: options.mode });
      }),
    [
      "agent-shim frontdoor rc set-permission-mode --session cse_00000000-0000-4000-8000-000000000000 --mode plan",
      "agent-shim frontdoor rc set-permission-mode --session cse_00000000-0000-4000-8000-000000000000 --mode acceptEdits",
    ],
  );

  withExamples(
    rc
      .command("end-session")
      .description("End one observed Remote Control session, as an attached client closing it would: the worker aborts its turn and shuts down on receipt of the request.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--reason <text>", "The reason the worker's own log names; omitted means the protocol's unspecified form.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; reason?: string; json?: boolean }>) => {
        reportControlWrite("ended", options.session, await frontDoorRcControlFromState(realFarmFs, paths).endSession(options.session, options.reason), options.json);
      }),
    ["agent-shim frontdoor rc end-session --session cse_00000000-0000-4000-8000-000000000000 --reason done for today"],
  );

  withExamples(
    rc
      .command("rename")
      .description("Set the title claude.ai lists one observed Remote Control session under, as renaming it in the sidebar does. Claude Code's own /rename reaches claude.ai only from a session linked at launch, so a session linked later with /remote-control keeps \"Chat on <host>\" until this runs.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--title <text>", "The title to show in claude.ai.")
      .option("--json", "Print the session and the accepted title as JSON.")
      .action(async (options: Readonly<{ session: string; title: string; json?: boolean }>) => {
        const result = await frontDoorRcApiFromState(realFarmFs, paths).rc.rename({ session: options.session, title: options.title });
        if (options.json === true) {
          printJson(result);
          return;
        }
        console.log(`titled ${result.session} ${JSON.stringify(result.title)}`);
      }),
    ['agent-shim frontdoor rc rename --session cse_00000000-0000-4000-8000-000000000000 --title "my session"'],
  );

  for (const lifecycle of [
    {
      verb: "archive",
      done: "archived",
      description: "Archive one observed Remote Control session that has ended, as archiving it in claude.ai does, so it leaves the session list there; Claude Code never archives a Remote Control session itself. Prints the API host's state for the session before and after.",
      force: "Archive it whatever the host's state says: a worker still connected, a session the host does not report as ended or whose state the door could not read, or one already archived.",
    },
    {
      verb: "unarchive",
      done: "unarchived",
      description: "Unarchive one observed Remote Control session, so it is listed in claude.ai again. Prints the API host's state for the session before and after.",
      force: "Unarchive it whatever the host's state says: a session the host does not report as archived, or whose state the door could not read.",
    },
  ] as const) {
    withExamples(
      rc
        .command(lifecycle.verb)
        .description(lifecycle.description)
        .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
        .option("--force", lifecycle.force)
        .option("--json", "Print the session and the host's state before and after as JSON.")
        .action(async (options: Readonly<{ session: string; force?: boolean; json?: boolean }>) => {
          const api = frontDoorRcApiFromState(realFarmFs, paths);
          const input = { session: options.session, ...(options.force === true ? { force: true } : {}) };
          const change = lifecycle.verb === "archive" ? await api.rc.archive(input) : await api.rc.unarchive(input);
          if (options.json === true) {
            printJson(change);
            return;
          }
          for (const line of formatRcLifecycleChange(lifecycle.done, change)) {
            console.log(line);
          }
        }),
      [`agent-shim frontdoor rc ${lifecycle.verb} --session cse_00000000-0000-4000-8000-000000000000`],
    );
  }

  withExamples(
    rc
      .command("get-usage")
      .description("Ask one observed session's worker for its structured usage (session totals plus the plan's rate limits). The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--skip-behaviors", "Skip the worker's local-transcript scan that fills the answer's behaviours section.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; skipBehaviors?: boolean; json?: boolean }>) => {
        reportControlWrite("requested usage", options.session, await frontDoorRcControlFromState(realFarmFs, paths).getUsage(options.session, options.skipBehaviors === true ? true : undefined), options.json);
      }),
    ["agent-shim frontdoor rc get-usage --session cse_00000000-0000-4000-8000-000000000000 --skip-behaviors"],
  );

  withExamples(
    rc
      .command("get-context-usage")
      .description("Ask one observed session's worker for its context-window breakdown by category. The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--detail <level>", `The detail level; one of the SDK's own levels (${RC_CONTEXT_USAGE_DETAILS.join(", ")}); the worker defaults to full.`)
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; detail?: string; json?: boolean }>) => {
        if (options.detail !== undefined && !isRcContextUsageDetail(options.detail)) {
          throw new UsageError(`--detail must be one of the SDK's own context-usage levels (${RC_CONTEXT_USAGE_DETAILS.join(", ")}), not "${options.detail}"`);
        }
        reportControlWrite("requested context usage", options.session, await frontDoorRcControlFromState(realFarmFs, paths).getContextUsage(options.session, options.detail), options.json);
      }),
    ["agent-shim frontdoor rc get-context-usage --session cse_00000000-0000-4000-8000-000000000000 --detail summary"],
  );

  withExamples(
    rc
      .command("read-file")
      .description("Ask one observed session's worker to read one file from the session filesystem, gated by its own read-permission rules. The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--path <path>", "The file's path, as the worker resolves it against the session's cwd.")
      .option("--max-bytes <n>", "The byte cap on the read, a positive whole number.")
      .option("--encoding <encoding>", `How the answer encodes the contents; one of the SDK's own encodings (${RC_READ_FILE_ENCODINGS.join(", ")}).`)
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; path: string; maxBytes?: string; encoding?: string; json?: boolean }>) => {
        if (options.maxBytes !== undefined && !/^[1-9][0-9]*$/.test(options.maxBytes)) {
          throw new UsageError(`--max-bytes must be a positive whole number of bytes, not "${options.maxBytes}"`);
        }
        if (options.encoding !== undefined && !isRcReadFileEncoding(options.encoding)) {
          throw new UsageError(`--encoding must be one of the SDK's own read-file encodings (${RC_READ_FILE_ENCODINGS.join(", ")}), not "${options.encoding}"`);
        }
        reportControlWrite(`requested a read of ${options.path}`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).readFile(options.session, options.path, { ...(options.maxBytes === undefined ? {} : { maxBytes: Number(options.maxBytes) }), ...(options.encoding === undefined ? {} : { encoding: options.encoding }) }), options.json, { path: options.path });
      }),
    [
      'agent-shim frontdoor rc read-file --session cse_00000000-0000-4000-8000-000000000000 --path src/index.ts',
      "agent-shim frontdoor rc read-file --session cse_00000000-0000-4000-8000-000000000000 --path screenshot.png --encoding base64 --max-bytes 65536",
    ],
  );

  withExamples(
    rc
      .command("file-suggestions")
      .description("Ask one observed session's worker for its at-mention file suggestions for a partial path prefix, the same fuzzy-matched results the TUI shows. The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--query <prefix>", "The partial path prefix to fuzzy-match; the empty string is the root listing.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; query: string; json?: boolean }>) => {
        reportControlWrite(`requested file suggestions for "${options.query}"`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).fileSuggestions(options.session, options.query), options.json);
      }),
    ['agent-shim frontdoor rc file-suggestions --session cse_00000000-0000-4000-8000-000000000000 --query "src/frontdoor/rc"'],
  );

  withExamples(
    rc
      .command("keep-alive")
      .description("Send one liveness heartbeat into an observed session: the payload every receiver ignores by its own contract, useful to keep the client half's stream warm without saying anything.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; json?: boolean }>) => {
        reportControlWrite("sent a keep-alive", options.session, await frontDoorRcControlFromState(realFarmFs, paths).keepAlive(options.session), options.json);
      }),
    ["agent-shim frontdoor rc keep-alive --session cse_00000000-0000-4000-8000-000000000000"],
  );

  withExamples(
    rc
      .command("mcp-status")
      .description("Ask one observed session's worker for the status of its MCP server connections. The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; json?: boolean }>) => {
        reportControlWrite("requested MCP status", options.session, await frontDoorRcControlFromState(realFarmFs, paths).mcpStatus(options.session), options.json);
      }),
    ["agent-shim frontdoor rc mcp-status --session cse_00000000-0000-4000-8000-000000000000"],
  );

  withExamples(
    rc
      .command("mcp-reconnect")
      .description("Ask one observed session's worker to reconnect one MCP server, named exactly as `mcp-status` reports it.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--server <name>", "The MCP server's name, as `mcp-status` reports it.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; server: string; json?: boolean }>) => {
        reportControlWrite(`requested a reconnect of MCP server ${options.server}`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).mcpReconnect(options.session, options.server), options.json);
      }),
    ["agent-shim frontdoor rc mcp-reconnect --session cse_00000000-0000-4000-8000-000000000000 --server github"],
  );

  withExamples(
    rc
      .command("mcp-authenticate")
      .description("Start one MCP server's OAuth handshake on an observed session, naming the redirect URI the flow redirects back to. The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--server <name>", "The MCP server's name, as `mcp-status` reports it.")
      .requiredOption("--redirect-uri <uri>", "The URI the server's OAuth flow redirects back to.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; server: string; redirectUri: string; json?: boolean }>) => {
        reportControlWrite(`requested authentication of MCP server ${options.server}`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).mcpAuthenticate(options.session, options.server, options.redirectUri), options.json);
      }),
    ["agent-shim frontdoor rc mcp-authenticate --session cse_00000000-0000-4000-8000-000000000000 --server github --redirect-uri https://example.com/oauth/callback"],
  );

  withExamples(
    rc
      .command("mcp-oauth-callback-url")
      .description("Hand one MCP server's OAuth callback URL to an observed session's worker, completing the handshake `mcp-authenticate` started. The worker's answer arrives on `frontdoor rc watch` as the control_response echoing the printed request id.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--server <name>", "The MCP server's name, as `mcp-status` reports it.")
      .requiredOption("--callback-url <url>", "The callback URL the browser landed on.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; server: string; callbackUrl: string; json?: boolean }>) => {
        reportControlWrite(`handed MCP server ${options.server} its OAuth callback`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).mcpOAuthCallbackUrl(options.session, options.server, options.callbackUrl), options.json);
      }),
    ["agent-shim frontdoor rc mcp-oauth-callback-url --session cse_00000000-0000-4000-8000-000000000000 --server github --callback-url https://example.com/oauth/callback?code=x"],
  );

  withExamples(
    rc
      .command("teleport")
      .description("Send one teleport marker into an observed session over the teleport-events channel, the write half the cloud UI's ultrapan path owns on the real service. The marker rides the SDK user-message shape, the line the teleport relay anchors on.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--marker <text>", "The marker text, the string content the teleport relay anchors on.")
      .option("--json", "Print the delivery result as JSON.")
      .action(async (options: Readonly<{ session: string; marker: string; json?: boolean }>) => {
        reportControlWrite(`teleported a marker into the session`, options.session, await frontDoorRcControlFromState(realFarmFs, paths).teleport(options.session, options.marker), options.json, { marker: options.marker });
      }),
    ['agent-shim frontdoor rc teleport --session cse_00000000-0000-4000-8000-000000000000 --marker "__ULTRAPAN_TELEPORT_LOCAL__"'],
  );

  /** Reads `--wait-ms`, the wait bound every goal, compaction and turn verb accepts, refusing anything but a positive whole number of milliseconds. */
  const waitMsOf = (waitMs: string | undefined): { readonly waitMs?: number } => {
    if (waitMs === undefined) {
      return {};
    }
    if (!/^[1-9][0-9]*$/.test(waitMs) || Number(waitMs) > RC_SESSION_COMMAND_MAX_WAIT_MS) {
      throw new UsageError(`--wait-ms must be a positive whole number of milliseconds no larger than ${String(RC_SESSION_COMMAND_MAX_WAIT_MS)}, not "${waitMs}"`);
    }
    return { waitMs: Number(waitMs) };
  };
  const waitOption = `How long to wait for the session's answer, in milliseconds (default ${String(COMPACT_TIMEOUT_MS)}, at most ${String(RC_SESSION_COMMAND_MAX_WAIT_MS)}).`;
  const versions = claudeCodeVersionsGated();
  /** Prints the version gate's warnings on an answer to standard error, in either output mode, so a person sees them and a parsed standard output carries them only as the answer's own `warnings`. */
  const warnOf = (answer: Readonly<{ warnings?: readonly string[] }>): void => {
    for (const warning of answer.warnings ?? []) {
      console.warn(`warning: ${warning}`);
    }
  };
  const routes = "A session agent-shim launched, under a supervisor (route supervised) or not (route launched), is reached through its in-process control plugin, and one on the door's own self-hosted surface through that surface; any other session is refused with the reason.";

  const goal = withExamples(
    rc
      .command("goal")
      .description(`Read, set or clear one Remote Control session's /goal. ${routes} Runs on ${versions}; a session on any other version is refused.`),
    ["agent-shim frontdoor rc goal get --session cse_00000000-0000-4000-8000-000000000000"],
  );

  withExamples(
    goal
      .command("get")
      .description("Print the active goal's condition, how many turns the goal check has evaluated it on and its last reason, or that there is none.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--wait-ms <ms>", waitOption)
      .option("--json", "Print the answer as JSON.")
      .action(async (options: Readonly<{ session: string; waitMs?: string; json?: boolean }>) => {
        const answer = await frontDoorRcApiFromState(realFarmFs, paths).rc.goalGet({ session: options.session, ...waitMsOf(options.waitMs) });
        warnOf(answer);
        if (options.json === true) {
          printJson(answer);
          return;
        }
        console.log(answer.goal === null ? `no goal set on ${answer.session}` : `goal on ${answer.session}: ${answer.goal.condition} (${answer.goal.iterations === 0 ? "not yet evaluated" : `evaluated on ${String(answer.goal.iterations)} turn${answer.goal.iterations === 1 ? "" : "s"}`})${answer.goal.lastCheck === undefined ? "" : `\nlast check: ${answer.goal.lastCheck}`}`);
      }),
    ["agent-shim frontdoor rc goal get --session cse_00000000-0000-4000-8000-000000000000 --json"],
  );

  withExamples(
    goal
      .command("set")
      .description("Set the goal, so the session's goal check keeps it working until the condition holds; the condition reaches the session's model as a directive. Prints the condition set and the one it replaced.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--condition <text>", `The goal's condition; not one of the words /goal reads as a clear (${RC_GOAL_CLEAR_WORDS.join(", ")}).`)
      .option("--wait-ms <ms>", waitOption)
      .option("--json", "Print the answer as JSON.")
      .action(async (options: Readonly<{ session: string; condition: string; waitMs?: string; json?: boolean }>) => {
        const answer = await frontDoorRcApiFromState(realFarmFs, paths).rc.goalSet({ session: options.session, condition: options.condition, ...waitMsOf(options.waitMs) });
        warnOf(answer);
        if (options.json === true) {
          printJson(answer);
          return;
        }
        console.log(`goal set on ${answer.session}: ${answer.condition}${answer.superseded === null ? "" : ` (replacing: ${answer.superseded})`}`);
      }),
    ['agent-shim frontdoor rc goal set --session cse_00000000-0000-4000-8000-000000000000 --condition "the test suite passes"'],
  );

  withExamples(
    goal
      .command("clear")
      .description("Clear the goal and print the condition it cleared, or that there was none.")
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--wait-ms <ms>", waitOption)
      .option("--json", "Print the answer as JSON.")
      .action(async (options: Readonly<{ session: string; waitMs?: string; json?: boolean }>) => {
        const answer = await frontDoorRcApiFromState(realFarmFs, paths).rc.goalClear({ session: options.session, ...waitMsOf(options.waitMs) });
        warnOf(answer);
        if (options.json === true) {
          printJson(answer);
          return;
        }
        console.log(answer.cleared === null ? `no goal was set on ${answer.session}` : `goal cleared on ${answer.session}: ${answer.cleared}`);
      }),
    ["agent-shim frontdoor rc goal clear --session cse_00000000-0000-4000-8000-000000000000"],
  );

  withExamples(
    rc
      .command("compact")
      .description(`Compact one Remote Control session's conversation and wait for the outcome: the token counts before and after, or the session's reason for not compacting. ${routes} Runs on ${versions}; a session on any other version is refused.`)
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .option("--instructions <text>", "Custom summarisation instructions, a directive to the session's model.")
      .option("--wait-ms <ms>", waitOption)
      .option("--json", "Print the answer as JSON.")
      .action(async (options: Readonly<{ session: string; instructions?: string; waitMs?: string; json?: boolean }>) => {
        const api = frontDoorRcApiFromState(realFarmFs, paths);
        const answer = options.instructions === undefined ? await api.rc.compact({ session: options.session, ...waitMsOf(options.waitMs) }) : await api.rc.compactWithInstructions({ session: options.session, instructions: options.instructions, ...waitMsOf(options.waitMs) });
        warnOf(answer);
        if (options.json === true) {
          printJson(answer);
          return;
        }
        const sizes = answer.preTokens === undefined || answer.postTokens === undefined ? "the session recorded no token counts" : `${String(answer.preTokens)} tokens before, ${String(answer.postTokens)} after`;
        console.log(`compacted ${answer.session} (${answer.trigger}, ${answer.route}): ${sizes}`);
      }),
    ['agent-shim frontdoor rc compact --session cse_00000000-0000-4000-8000-000000000000 --instructions "keep the open decisions"'],
  );

  withExamples(
    rc
      .command("turn")
      .description(`Put a person's typed turn into one Remote Control session, which its model reads as its user's words, and wait until the session records it as a user entry from the person (never as another session's message); prints the entry's uuid and the route. ${routes} Unlike \`send\`, it never delivers the text as a peer's message: a session no route reaches is refused with the reason. Runs on ${versions}; a session on any other version is refused.`)
      .requiredOption("--session <id>", "The cse_ session id, as `frontdoor rc list` shows it.")
      .requiredOption("--text <text>", "The text as the person typed it; not starting with / (the goal and compaction verbs run those commands).")
      .option("--wait-ms <ms>", waitOption)
      .option("--json", "Print the answer as JSON.")
      .action(async (options: Readonly<{ session: string; text: string; waitMs?: string; json?: boolean }>) => {
        const answer = await frontDoorRcApiFromState(realFarmFs, paths).rc.turn({ session: options.session, text: options.text, ...waitMsOf(options.waitMs) });
        warnOf(answer);
        if (options.json === true) {
          printJson(answer);
          return;
        }
        console.log(`turn recorded on ${answer.session} as user entry ${answer.uuid} (${answer.route})`);
      }),
    ['agent-shim frontdoor rc turn --session cse_00000000-0000-4000-8000-000000000000 --text "carry on with the next file"'],
  );

  withExamples(
    rc
      .command("watch")
      .description("Print the observed sessions' client read stream events as they arrive, the approvals the door's held stream receives above all, with each rate_limit_event rendered as the account's quota state. Read-only, until Ctrl-C leaves.")
      .argument("[session]", "One cse_ session id, as `frontdoor rc list` shows it; every observed session when omitted.")
      .option("--json", "Print each event as one JSON line as it arrives.")
      .action(async (session: string | undefined, options: Readonly<{ json?: boolean }>) => {
        const client = frontDoorRcApiFromState(realFarmFs, paths);
        // Ctrl-C leaves the watch rather than killing the process: the abort ends the subscription, the stream's own cleanup runs, and the verb returns. A second Ctrl-C still terminates, because the handler installed here is a one-shot.
        const leave = new AbortController();
        const onInterrupt = (): void => {
          leave.abort();
        };
        process.once("SIGINT", onInterrupt);
        try {
          for await (const event of await client.rc.subscribe(session === undefined ? {} : { session }, { signal: leave.signal })) {
            if (options.json === true) {
              console.log(JSON.stringify(event));
              continue;
            }
            console.log(formatRcStreamEvent(event));
          }
        } catch (error) {
          if (!leave.signal.aborted) {
            throw error;
          }
        } finally {
          process.off("SIGINT", onInterrupt);
        }
      }),
    ["agent-shim frontdoor rc watch", "agent-shim frontdoor rc watch cse_00000000-0000-4000-8000-000000000000 --json"],
  );

  registerRcEventsCommand(rc, paths);

  const selfhost = withExamples(
    rc
      .command("selfhost")
      .description("Mint the local credential behind the door's self-hosted Remote Control surface: the opt-in mode (AGENT_SHIM_FRONTDOOR_RC_SELF_HOST=1 in the door's environment) where the door serves the CCR surface itself and a session activates Remote Control with no Anthropic credential anywhere."),
    ["agent-shim frontdoor rc selfhost mint rig"],
  );

  withExamples(
    selfhost
      .command("mint")
      .description("Mint the local OAuth credential, account block and feature-cache seed one identity needs to activate Remote Control against the door's own served surface, and record the door-side copy the surface authenticates against. Refuses to replace a real claude.ai login unless --force. Never prints a token.")
      .argument("<identity>", "The identity to mint into, as `agent-shim identity list` names it.")
      .option("--force", "Replace an existing OAuth credential this door did not mint.")
      .option("--json", "Print the mint result as JSON.")
      .action((identity: string, options: Readonly<{ force?: boolean; json?: boolean }>) => {
        const result = mintRcSelfHostCredential({
          fs: realFarmFs,
          identitiesDir: paths.identitiesDir,
          frontdoorDir: paths.frontdoorDir,
          identity,
          newUuid: randomUUID,
          randomToken: () => randomBytes(MINTED_TOKEN_RANDOM_BYTES).toString("base64url"),
          force: options.force === true,
          now: () => Date.now(),
        });
        if (options.json === true) {
          printJson(result);
          return;
        }
        for (const line of formatRcSelfHostMint(result)) {
          console.log(line);
        }
      }),
    ["agent-shim frontdoor rc selfhost mint rig", "agent-shim frontdoor rc selfhost mint rig --force"],
  );
}
