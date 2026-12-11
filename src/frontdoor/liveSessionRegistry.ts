import path from "node:path";

import type { ModelsConfig } from "../../wasm/schemas.js";
import type { HeadroomFs } from "../headroom/state";
import type { FarmStat } from "../launcher/ports";
import { isLiveCapability } from "./capability";
import { isSessionRecordName, launchKeyOf, readFrontDoorSessionRecord, sessionRecordName, summaryOf, type FrontDoorLaunch, type FrontDoorSession, type FrontDoorSessionSummary } from "./state";

/**
 * The door's in-memory view of the session registry: which capabilities are live, answered without reading the registry for the requests that present one the door already holds.
 *
 * The registry directory is written by other processes (each launcher registers its own launch, and removes it on exit), so the door cannot be told of a change and must look. It looks at three moments, none of them per admitted request: `rescan` on every supervisor tick, which is also where a dead launch is pruned, `forget` for the launches that prune removed, and `admits` for a token the view does not hold. The last is what makes a launch admissible on its first request: the launcher writes its record before its child starts, so that request can arrive before the next tick.
 */
export interface LiveSessionRegistry {
  /**
   * Whether `token` is a live capability. A token the view holds is answered from memory. Any other costs one directory listing and one stat per record file, plus a read of the records whose file is new or whose stat differs from the one the view recorded: a launch that registered since the last look is found and admitted, a launcher that registered again under its own pid (an in-door launch, a relaunching supervisor) is read again, a record removed since is dropped, and a token nobody holds is refused without a record read, however often it is presented.
   *
   * A record removed by someone else is therefore noticed by a presented token the view does not hold, or by the next `rescan`, not by a request for a token it holds: a removed record's capability stays admissible until the next `rescan`. A rewrite that leaves a record's modification time and size unchanged is likewise first seen at the next `rescan`.
   */
  readonly admits: (token: string) => boolean;
  /**
   * The id of the identity the launch holding `token` runs as, or undefined when no live launch holds the token or the launch recorded none (a launch from before records carried it). For a token `admits` has already accepted, so the lookup is not itself a capability check; an unknown token triggers one reconcile, as in `admits`.
   */
  readonly identityOf: (token: string) => string | undefined;
  /**
   * Re-reads every record in the directory, replacing what the view holds, and returns the listing it saw (sorted by pid, malformed files skipped, no token in it). The supervisor's tick calls this as its listing, so the registry is read once per tick for both the idle decision and the capabilities.
   */
  readonly rescan: () => readonly FrontDoorSessionSummary[];
  /**
   * The models block the launch carrying `sessionId` resolved for itself, or undefined when no live launch carries that id or the launch added nothing to the global block. A session id the view does not hold is looked up as `admits` looks up a token (one listing, a stat per record, a read of only what is new or changed), so a launch is found on its first request and an unknown id costs no record read.
   */
  readonly modelsOf: (sessionId: string) => ModelsConfig | undefined;
  /** The live client session launch holding `token`, or undefined when none does or the record carries no session id (the door's own transparent-surface session, which every redirected client shares, is no launch of any one client's session); looked up as `identityOf` looks one up. A launch is named by its pid and start time (`FrontDoorLaunch`), and found by its capability, never by session id: a `--resume` or `--continue` carries the session id of a launch that may still be live, and the two hold different tokens. */
  readonly launchOfToken: (token: string) => FrontDoorLaunch | undefined;
  /** Whether `launch` is still registered, looked up as `modelsOf` looks one up: what bounds per-launch state the door keeps, which must live exactly as long as the launch it describes. */
  readonly holdsLaunch: (launch: Readonly<FrontDoorLaunch>) => boolean;
  /** The Claude Code version the live launch `launch` recorded for the binary it started, or undefined when the view holds no such launch or its record names none (an older launcher's, or a binary found only on `PATH`); looked up as `holdsLaunch` looks one up. */
  readonly claudeVersionOf: (launch: Readonly<FrontDoorLaunch>) => string | undefined;
  /** Drops the launches `pids` from the view, for the records the caller has just removed (the tick's prune), so their capabilities are refused at once rather than at the next `rescan`. */
  readonly forget: (pids: readonly number[]) => void;
}

/** What `createLiveSessionRegistry` reads through. */
export interface LiveSessionRegistryPorts {
  readonly fs: HeadroomFs;
  readonly sessionsDir: string;
}

/** Whether a file still has the stat the view recorded for it: the fingerprint that says its content has not been rewritten since it was read. */
function sameStat(recorded: Pick<FarmStat, "mtimeMs" | "sizeBytes"> | undefined, current: FarmStat): boolean {
  return recorded?.mtimeMs === current.mtimeMs && recorded.sizeBytes === current.sizeBytes;
}

/**
 * Builds the in-memory registry view over `ports.sessionsDir`. It starts empty, so the first token presented is checked against the directory and the first `rescan` fills the view.
 */
export function createLiveSessionRegistry(ports: LiveSessionRegistryPorts): LiveSessionRegistry {
  const { fs, sessionsDir } = ports;
  /** Every record file the view has read, by file name, with the stat the file had just before it was read: a later stat that differs means the file was rewritten. The record is undefined for a file that is not one, so a listing for an unknown token never parses it again. */
  const known = new Map<string, { readonly stat: Pick<FarmStat, "mtimeMs" | "sizeBytes">; readonly record: FrontDoorSession | undefined }>();
  let tokens: ReadonlySet<string> = new Set();
  /** The live launches by capability token. */
  let byToken: ReadonlyMap<string, FrontDoorSession> = new Map();
  /** The records by the session id their requests carry; a record with none is not in it. */
  let bySessionId: ReadonlyMap<string, FrontDoorSession> = new Map();
  /** The keys of the live launches. */
  let launches: ReadonlySet<string> = new Set();

  const recordNames = (): readonly string[] => fs.readdir(sessionsDir).filter(isSessionRecordName);

  /** The live records by the key of the launch that wrote them. */
  let byLaunch: ReadonlyMap<string, FrontDoorSession> = new Map();

  const rebuildIndexes = (): void => {
    const records = [...known.values()].flatMap(({ record }) => (record === undefined ? [] : [record]));
    tokens = new Set(records.map((record) => record.token));
    byToken = new Map(records.map((record) => [record.token, record] as const));
    bySessionId = new Map(records.flatMap((record) => (record.sessionId === undefined ? [] : [[record.sessionId, record] as const])));
    launches = new Set(records.map(launchKeyOf));
    byLaunch = new Map(records.map((record) => [launchKeyOf(record), record] as const));
  };

  /** Reads one file into the view under `stat`, which the caller took first: a write landing between the stat and the read leaves the view holding newer content under an older stat, which the next look reads again, never older content under a newer stat. */
  const load = (name: string, stat: FarmStat): void => {
    let record: FrontDoorSession | undefined;
    try {
      record = readFrontDoorSessionRecord(fs, sessionsDir, name, true);
    } catch (error) {
      // A read that failed for the moment is kept as nothing: the file is dropped from the view, so the next lookup reads it again, and the failure is passed on.
      known.delete(name);
      throw error;
    }
    known.set(name, { stat: { mtimeMs: stat.mtimeMs, sizeBytes: stat.sizeBytes }, record });
  };

  /** Stats one record file, or undefined when it vanished since the listing. */
  const statOf = (name: string): FarmStat | undefined => fs.lstat(path.join(sessionsDir, name));

  /** Brings `known` in line with the directory, reading only the files that are new or whose stat changed, and reports whether anything changed. */
  const reconcile = (): boolean => {
    const names = new Set(recordNames());
    let changed = false;
    for (const name of known.keys()) {
      if (!names.has(name)) {
        known.delete(name);
        changed = true;
      }
    }
    for (const name of names) {
      const held = known.get(name);
      const stat = statOf(name);
      if (stat === undefined) {
        changed = known.delete(name) || changed;
      } else if (!sameStat(held?.stat, stat)) {
        load(name, stat);
        changed = true;
      }
    }
    if (changed) {
      rebuildIndexes();
    }
    return changed;
  };

  return {
    admits: (token) => {
      if (isLiveCapability(token, tokens)) {
        return true;
      }
      return reconcile() && isLiveCapability(token, tokens);
    },
    identityOf: (token) => (byToken.get(token) ?? (reconcile() ? byToken.get(token) : undefined))?.identity,
    modelsOf: (sessionId) => {
      const held = bySessionId.get(sessionId) ?? (reconcile() ? bySessionId.get(sessionId) : undefined);
      return held?.models;
    },
    launchOfToken: (token) => {
      const held = byToken.get(token) ?? (reconcile() ? byToken.get(token) : undefined);
      return held?.sessionId === undefined ? undefined : { pid: held.pid, startedAt: held.startedAt };
    },
    holdsLaunch: (launch) => launches.has(launchKeyOf(launch)) || (reconcile() && launches.has(launchKeyOf(launch))),
    claudeVersionOf: (launch) => (byLaunch.get(launchKeyOf(launch)) ?? (reconcile() ? byLaunch.get(launchKeyOf(launch)) : undefined))?.claudeVersion,
    rescan: () => {
      known.clear();
      for (const name of recordNames()) {
        const stat = statOf(name);
        if (stat !== undefined) {
          load(name, stat);
        }
      }
      rebuildIndexes();
      return [...known.values()].flatMap(({ record }) => (record === undefined ? [] : [summaryOf(record)])).sort((a, b) => a.pid - b.pid);
    },
    forget: (pids) => {
      for (const pid of pids) {
        known.delete(sessionRecordName(pid));
      }
      rebuildIndexes();
    },
  };
}
