import { realFarmFs, realRunningAmong } from "../realPorts";
import type { LayoutPaths } from "../paths";
import { COMPACT_TIMEOUT_MS } from "../supervise/compactTimeout";
import { launchedSessionOfBridge, launchedSessionsByBridge, type LaunchedBridgeLookup } from "../supervise/launchControl";
import { supervisedSessionOfBridge, supervisedSessionsByBridge, type SupervisedBridgeLookup } from "../supervise/registry";
import { createTranscriptFollower, realTranscriptReadPort } from "../supervise/transcriptFollower";
import { compactInSession, runGoalInSession, sessionControlVersion, submitTurnInSession } from "../supervise/sessionControl";
import { sessionControlPluginPaths } from "../supervise/sessionControlPlugin";
import { createSelfHostedSessionVersions, type RcClaudeCodeVersions, type RcPersonWriteDeps } from "./rcSelfHostCommands";
import { createRcSessionCommands, type RcSessionCommands, type RcSupervisedTarget } from "./rcSessionCommands";
import type { RcEventFanout } from "./rcStream";

/** What the door hands its goal, compaction and turn verbs: its state paths, its tracker's view of the sessions, and, only when it serves Remote Control itself, the self-hosted route's write and stream. */
export interface DoorRcSessionCommandsDeps {
  readonly paths: LayoutPaths;
  /** Whether the tracker holds the session. */
  readonly isTracked: (sessionId: string) => boolean;
  /** Present only in the self-hosted mode: the person's-app write over the self-hosted dial, the fan-out and the observed worker versions. */
  readonly selfHost:
    | {
        /** The person's-app write, over the dial that reaches the door's own surface and nothing else. */
        readonly personWrite: RcPersonWriteDeps;
        /** Why that surface cannot take a command now, or undefined when it can. */
        readonly unavailable: () => string | undefined;
        readonly fanout: RcEventFanout;
        readonly versions: RcClaudeCodeVersions;
        /** The version the launch that created a session recorded for its binary, from the door's own surface. */
        readonly launchVersionOf: (sessionId: string) => string | undefined;
        /** The door's log, where a recorded version the worker's report contradicts is noted. */
        readonly log: (line: string) => void;
      }
    | undefined;
}

/** Builds the control-plugin target actions for a resolved plugin directory and conversation. */
function pluginTargetFor(pluginDirectory: string, conversationId: string, transcriptPath: string | undefined): RcSupervisedTarget {
  const plugin = sessionControlPluginPaths(pluginDirectory);
  return {
    conversationId,
    transcriptPath,
    version: sessionControlVersion(plugin),
    compact: async (signal, instructions, waitMs) => await compactInSession(plugin, conversationId, { signal, expiresInMs: waitMs }, instructions),
    runGoal: async (args, signal, waitMs) => await runGoalInSession(plugin, conversationId, args, { signal, expiresInMs: waitMs }),
    submitTurn: async (text, signal, waitMs) => await submitTurnInSession(plugin, conversationId, text, { signal, expiresInMs: waitMs }),
  };
}

/** Converts a supervised bridge lookup into the target or refusal expected by `RcSessionCommandDeps`. */
function toSupervisedTarget(sessionId: string, lookup: SupervisedBridgeLookup): RcSupervisedTarget | { readonly refused: string } | undefined {
  if (lookup.kind === "ambiguous") {
    return { refused: `more than one live supervised launch records Remote Control session ${sessionId} as its current bridge session (${lookup.sessionIds.join(", ")}), as a resumed or forked conversation can, so the door does not guess which one to act on` };
  }
  const found = lookup.kind === "found" ? lookup.session : undefined;
  if (found?.control === undefined) {
    return undefined;
  }
  return pluginTargetFor(found.control.directory, found.state?.conversationId ?? found.session.sessionId, found.state?.transcriptPath);
}

/** Converts an unsupervised launch bridge lookup into the target or refusal expected by `RcSessionCommandDeps`. */
function toLaunchedTarget(sessionId: string, lookup: LaunchedBridgeLookup): RcSupervisedTarget | { readonly refused: string } | undefined {
  if (lookup.kind === "ambiguous") {
    return { refused: `more than one live launch's control plugin records Remote Control session ${sessionId} as its current bridge session (conversations ${lookup.conversationIds.join(", ")}), as a resumed or forked conversation can, so the door does not guess which one to act on` };
  }
  if (lookup.kind === "none") {
    return undefined;
  }
  return pluginTargetFor(lookup.session.control.directory, lookup.session.conversation.conversationId, lookup.session.conversation.transcriptPath);
}

/** Maps a bridge-indexed lookup map to resolved plugin targets for the requested `sessionIds` only. */
function mapIndexedTargets<TLookup>(sessionIds: readonly string[], byBridge: ReadonlyMap<string, TLookup>, convert: (sessionId: string, lookup: TLookup) => RcSupervisedTarget | { readonly refused: string } | undefined): ReadonlyMap<string, RcSupervisedTarget | { readonly refused: string }> {
  const targets = new Map<string, RcSupervisedTarget | { readonly refused: string }>();
  for (const sessionId of sessionIds) {
    const lookup = byBridge.get(sessionId);
    if (lookup === undefined) {
      continue;
    }
    const target = convert(sessionId, lookup);
    if (target !== undefined) {
      targets.set(sessionId, target);
    }
  }
  return targets;
}

/**
 * The door's goal, compaction and turn verbs over the real machine (`rcSessionCommands.ts` holds the routing): a supervised session is reached through its supervisor's in-process control plugin, found by the bridge-session row in its own transcript, and a session the launcher started with no supervisor through the control plugin its launch recorded, found by the same row in the transcript the plugin recorded; a session on the door's own self-hosted surface gets the command written there as a person's app, over a dial that reaches that surface and nothing else (it refuses rather than fall back to the real API host when the surface is not bound, and the route refuses first with the reason); anything else is refused with the reason.
 */
export function createDoorRcSessionCommands(deps: DoorRcSessionCommandsDeps): RcSessionCommands {
  const { selfHost } = deps;
  // Every plugin-reached transcript's facts, kept across verbs and read asynchronously, so a call reads only what each transcript gained since the last one.
  const follower = createTranscriptFollower(realTranscriptReadPort);
  return createRcSessionCommands({
    supervisedOf: async (sessionId) => toSupervisedTarget(sessionId, await supervisedSessionOfBridge(realFarmFs, deps.paths, sessionId, realRunningAmong, follower)),
    supervisedOfAll: async (sessionIds) => mapIndexedTargets(sessionIds, await supervisedSessionsByBridge(realFarmFs, deps.paths, realRunningAmong, follower), toSupervisedTarget),
    launchedOf: async (sessionId) => toLaunchedTarget(sessionId, await launchedSessionOfBridge(realFarmFs, deps.paths, sessionId, realRunningAmong, follower)),
    launchedOfAll: async (sessionIds) => mapIndexedTargets(sessionIds, await launchedSessionsByBridge(realFarmFs, deps.paths, realRunningAmong, follower), toLaunchedTarget),
    goalOf: async (file) => (await follower.factsOf(file))?.goal,
    pluginTurnsOf: async (file) => (await follower.factsOf(file))?.pluginTurns,
    isObserved: deps.isTracked,
    selfHost:
      selfHost === undefined
        ? undefined
        : {
            personWrite: selfHost.personWrite,
            unavailable: selfHost.unavailable,
            fanout: selfHost.fanout,
            versionOf: createSelfHostedSessionVersions({
              reported: (sessionId) => {
                selfHost.versions.sweep(deps.isTracked);
                return selfHost.versions.versionOf(sessionId);
              },
              recorded: selfHost.launchVersionOf,
              warn: selfHost.log,
            }),
            setTimer: (action, ms) => {
              const timer = setTimeout(action, ms);
              return () => {
                clearTimeout(timer);
              };
            },
            defaultWaitMs: COMPACT_TIMEOUT_MS,
          },
  });
}
