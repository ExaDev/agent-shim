import path from "node:path";

import { z } from "zod";

import type { RcRegistryIdentity } from "./rcSessionRegistry";

/**
 * Who owns each Remote Control bridge, read from Claude Code's own record of the bridges it created. Every interactive Claude Code process registers one bridge, teammates included, and files it in the `replBridgePlaceholders` map of the identity's `.claude.json`: the service's `cse_` id against the owning process id and the instant the bridge was created. The session registry (`rcSessionRegistry.ts`) holds only the leads, so this is the one place a teammate's row can be named, and the one record that outlives its process.
 */

/** The file under an identity's configuration directory that holds the placeholder map. */
const CONFIG_FILE = ".claude.json";

/** The agent-name argument Claude Code starts a teammate with. */
const AGENT_NAME_FLAG = "--agent-name";

/** What the process table says about one process: when it started and, for a teammate, the name it was started with. Nothing else of its command line is kept, since a teammate's carries a verification key. */
export interface RcBridgeOwnerProcess {
  readonly startedAtMs: number;
  readonly agentName?: string;
}

/** The owner of one bridge. `alive` is whether the process that created the bridge is still running; `agentName` is present only while it is, because the name exists only in the running process's arguments. */
export interface RcBridgeOwner {
  readonly pid: number;
  readonly agentName?: string;
  readonly alive: boolean;
}

/** One placeholder entry: only the fields the owner is derived from. */
const PlaceholderSchema = z.looseObject({ pid: z.int().positive(), createdAt: z.number() });

/** The part of an identity's `.claude.json` this reader uses. */
const ConfigSchema = z.looseObject({ replBridgePlaceholders: z.record(z.string(), z.unknown()).optional() });

/** The agent name in a teammate's command line, undefined for a process started without one (a lead). */
export function agentNameOfCommand(command: string): string | undefined {
  const words = command.split(/\s+/u);
  const at = words.indexOf(AGENT_NAME_FLAG);
  const name = at === -1 ? undefined : words[at + 1];
  return name === undefined || name === "" ? undefined : name;
}

/** The instant a `ps` start time names, in the machine's local time, for the two orders of day and month ps prints (`Wed  2 Dec 23:26:59 2026` on macOS, `Wed Dec  2 23:26:59 2026` elsewhere). */
function startTimeOf(text: string): number | undefined {
  const [, first, second, time, year] = text.trim().split(/\s+/u);
  const monthFirst = first !== undefined && !/^\d+$/u.test(first);
  const month = monthFirst ? first : second;
  const day = monthFirst ? second : first;
  if (month === undefined || day === undefined || time === undefined || year === undefined) {
    return undefined;
  }
  const instant = new Date(`${month} ${day} ${year} ${time}`).getTime();
  return Number.isNaN(instant) ? undefined : instant;
}

/** One `ps -o pid=,lstart=,command=` line: the pid, the five-word start time and the command. */
const PS_LINE = /^\s*(\d+)\s+(\S+\s+\S+\s+\S+\s+\d{2}:\d{2}:\d{2}\s+\d{4})\s+(.*)$/u;

/** Reads `ps -o pid=,lstart=,command=` output into what the owner reader needs, dropping a line that is not a process line and every part of the command line but the agent name. */
export function parsePsProcessList(text: string): ReadonlyMap<number, RcBridgeOwnerProcess> {
  const processes = new Map<number, RcBridgeOwnerProcess>();
  for (const line of text.split("\n")) {
    const match = PS_LINE.exec(line);
    const [, pidText, started, command] = match ?? [];
    const startedAtMs = started === undefined ? undefined : startTimeOf(started);
    if (pidText === undefined || command === undefined || startedAtMs === undefined) {
      continue;
    }
    const agentName = agentNameOfCommand(command);
    processes.set(Number(pidText), { startedAtMs, ...(agentName === undefined ? {} : { agentName }) });
  }
  return processes;
}

/** Everything the owner reader needs, injected so it runs against fakes. */
export interface RcBridgeOwnerDeps {
  /** The identities to search, read on every call so one added after the door started is covered. */
  readonly identities: () => readonly RcRegistryIdentity[];
  /** The text of a configuration file, or undefined when it is absent or unreadable. */
  readonly readConfig: (file: string) => string | undefined;
  /** What the process table says about each of `pids` that is running; a pid that is not running is absent. */
  readonly readProcesses: (pids: readonly number[]) => Promise<ReadonlyMap<number, RcBridgeOwnerProcess>>;
}

/** A placeholder read from a configuration, before the process table is asked about it. */
interface Placeholder {
  readonly id: string;
  readonly pid: number;
  readonly createdAt: number;
}

/** The placeholders one configuration file holds; none when it is absent, unparseable or has no map, and an entry that is not a placeholder is skipped. */
function placeholdersOf(raw: string | undefined): readonly Placeholder[] {
  if (raw === undefined) {
    return [];
  }
  let config: z.ZodSafeParseResult<z.output<typeof ConfigSchema>>;
  try {
    config = ConfigSchema.safeParse(JSON.parse(raw));
  } catch {
    return [];
  }
  const map = config.success ? config.data.replBridgePlaceholders : undefined;
  return Object.entries(map ?? {}).flatMap(([id, value]) => {
    const entry = PlaceholderSchema.safeParse(value);
    return entry.success ? [{ id, pid: entry.data.pid, createdAt: entry.data.createdAt }] : [];
  });
}

/**
 * Builds the owner reader: each call reads every identity's placeholders and asks the process table once about the pids they name, returning the owner of each bridge keyed by its `cse_` id. A process is the owner only if it started no later than the bridge was created, so a pid the system has since given to another process reads as dead rather than as the owner running. When two identities hold the same bridge the live record wins, then the later one.
 */
export function createRcBridgeOwnerReader(deps: RcBridgeOwnerDeps): () => Promise<ReadonlyMap<string, RcBridgeOwner>> {
  return async () => {
    const placeholders = deps.identities().flatMap((identity) => placeholdersOf(deps.readConfig(path.join(identity.configDir, CONFIG_FILE))));
    const processes = await deps.readProcesses([...new Set(placeholders.map((placeholder) => placeholder.pid))]);
    const chosen = new Map<string, { readonly owner: RcBridgeOwner; readonly createdAt: number }>();
    for (const { id, pid, createdAt } of placeholders) {
      const running = processes.get(pid);
      const alive = running !== undefined && running.startedAtMs <= createdAt;
      const owner: RcBridgeOwner = { pid, ...(alive && running.agentName !== undefined ? { agentName: running.agentName } : {}), alive };
      const kept = chosen.get(id);
      if (kept === undefined || (owner.alive && !kept.owner.alive) || (owner.alive === kept.owner.alive && createdAt > kept.createdAt)) {
        chosen.set(id, { owner, createdAt });
      }
    }
    return new Map([...chosen].map(([id, { owner }]) => [id, owner]));
  };
}

/** The owner facts a row carries once its bridge's owner is known: the agent name and whether the owning process still runs. */
export interface RcRowOwnerFacts {
  readonly agentName?: string;
  readonly alive?: boolean;
}

/** Adds each row's owner: the agent name and liveness always, and the pid only where the session registry gave none (a lead's registered pid and the owner's are the same process). A row with no placeholder is returned as it was. */
export function withBridgeOwners<T extends { readonly id: string; readonly pid?: number }>(rows: readonly T[], owners: ReadonlyMap<string, RcBridgeOwner>): readonly (T & RcRowOwnerFacts)[] {
  return rows.map((row) => {
    const owner = owners.get(row.id);
    if (owner === undefined) {
      return row;
    }
    return { ...row, pid: row.pid ?? owner.pid, ...(owner.agentName === undefined ? {} : { agentName: owner.agentName }), alive: owner.alive };
  });
}
