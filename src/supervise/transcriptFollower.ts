import { open, stat } from "node:fs/promises";

import { SESSION_CONTROL_PLUGIN_NAME } from "./sessionControlPlugin";
import { goalAfterLine, type TranscriptGoal } from "./sessionGoal";
import { NO_PLUGIN_TURNS, pluginTurnsAfterLine, type PluginTurns } from "./sessionPluginTurns";

/**
 * What the front door reads out of a supervised session's transcript, kept up to date by reading only what was appended since the last read: the transcript is append-only JSON Lines, and a live one grows every turn, so reading the whole file each time would put a read the size of the conversation on the door's event loop for every goal or compaction verb.
 *
 * Three facts are kept: the bridge session id the latest `bridge-session` row names, which joins a Remote Control session to its supervised launch, the goal the `goal_status` rows leave active (`sessionGoal.ts`), and the turns the control plugin submitted as the person's words (`sessionPluginTurns.ts`). A file that shrank since the last read (a transcript rewritten in place) is read again from the start. Large appends are read in bounded chunks with event-loop yields between chunks, and concurrent callers for the same path share one in-flight scan.
 */

/** The facts the transcript states as of its last read. */
interface TranscriptFacts {
  readonly bridgeSessionId: string | undefined;
  readonly goal: TranscriptGoal | null;
  readonly pluginTurns: PluginTurns;
}

/** How a follower reads a file: its size, and the bytes from an offset to the end. In production both are asynchronous file reads; tests read an in-memory file. */
export interface TranscriptReadPort {
  /** The file's size in bytes, or undefined when it does not exist. */
  readonly sizeOf: (path: string) => Promise<number | undefined>;
  /** The bytes from `start` (inclusive) to `end` (exclusive). */
  readonly readRange: (path: string, start: number, end: number) => Promise<Buffer>;
}

/** Options controlling how a transcript follower bounds and schedules multi-chunk reads. */
export interface TranscriptFollowerOptions {
  /** Maximum bytes read per range request before yielding back to the event loop. */
  readonly chunkBytes?: number;
  /** Yields between chunks while scanning a multi-chunk append; defaults to `setImmediate`. */
  readonly yieldChunk?: () => Promise<void>;
}

/** The line break JSON Lines separates rows with, as a byte. */
const NEWLINE = 0x0a;
/** Bytes per KiB, used to express the default chunk bound without magic numbers. */
const BYTES_PER_KIB = 1024;
/** Default read-range chunk size (1 MiB), keeping each synchronous scan slice bounded on the event loop. */
const DEFAULT_CHUNK_BYTES = BYTES_PER_KIB * BYTES_PER_KIB;

/** ASCII needles for lines that can change any tracked transcript fact, tested on raw bytes before decoding UTF-8. */
const BRIDGE_NEEDLE = Buffer.from('"bridge-session"', "utf8");
const GOAL_NEEDLE = Buffer.from("goal_status", "utf8");
const PLUGIN_NEEDLE = Buffer.from(SESSION_CONTROL_PLUGIN_NAME, "utf8");

/** Yields once to the event loop between chunks of a large transcript scan. */
async function yieldToEventLoop(): Promise<void> {
  await new Promise<void>((resolve) => {
    setImmediate(resolve);
  });
}

/** Whether a raw line slice contains any needle that can affect the tracked facts. */
function lineCouldAffectFacts(line: Buffer): boolean {
  return line.includes(BRIDGE_NEEDLE) || line.includes(GOAL_NEEDLE) || line.includes(PLUGIN_NEEDLE);
}

/** Reduces every complete line in `complete` into `initial`, decoding UTF-8 only on lines matching a tracked fact needle. */
function reduceCompleteLines(initial: TranscriptFacts, complete: Buffer): TranscriptFacts {
  let facts = initial;
  let start = 0;
  while (start <= complete.length) {
    const end = complete.indexOf(NEWLINE, start);
    const lineEnd = end === -1 ? complete.length : end;
    if (lineEnd > start) {
      const slice = complete.subarray(start, lineEnd);
      if (lineCouldAffectFacts(slice)) {
        facts = factsAfterLine(facts, slice.toString("utf8"));
      }
    }
    if (end === -1) {
      break;
    }
    start = end + 1;
  }
  return facts;
}

/** The bridge session id one transcript line states, when it is a `bridge-session` row; only whole rows of that type count, since the same key and value inside a tool call's input or result is text a model could have written, never the CLI's own record. Claude Code writes the row (`{"type":"bridge-session","sessionId":<local>,"bridgeSessionId":<cse_ id>,...}`) each time the bridge's sequence cursor advances, and a fresh one after a reconnect. */
function bridgeSessionIdOfLine(line: string): string | undefined {
  if (!line.includes('"bridge-session"')) {
    return undefined;
  }
  let row: unknown;
  try {
    row = JSON.parse(line);
  } catch {
    return undefined;
  }
  return typeof row === "object" && row !== null && "type" in row && row.type === "bridge-session" && "bridgeSessionId" in row && typeof row.bridgeSessionId === "string" ? row.bridgeSessionId : undefined;
}

/** One followed file: how many bytes have been read, the bytes of a last line still being written, and the facts the complete lines stated. */
interface Followed {
  readonly size: number;
  readonly carry: Buffer;
  readonly facts: TranscriptFacts;
}

/** The facts after one complete line. */
function factsAfterLine(facts: TranscriptFacts, line: string): TranscriptFacts {
  return { bridgeSessionId: bridgeSessionIdOfLine(line) ?? facts.bridgeSessionId, goal: goalAfterLine(facts.goal, line), pluginTurns: pluginTurnsAfterLine(facts.pluginTurns, line) };
}

/** The facts of an empty transcript. */
const NO_FACTS: TranscriptFacts = { bridgeSessionId: undefined, goal: null, pluginTurns: NO_PLUGIN_TURNS };

/** A transcript follower: `factsOf` reads a transcript's appended bytes since the last call for the same path and returns its facts, or undefined when the file does not exist. */
export interface TranscriptFollower {
  readonly factsOf: (path: string) => Promise<TranscriptFacts | undefined>;
}

/** Creates a follower over `port`. One per door process; it holds one small record per transcript it has read, scans appends in bounded chunks, and coalesces concurrent reads per path. */
export function createTranscriptFollower(port: TranscriptReadPort, options?: Readonly<TranscriptFollowerOptions>): TranscriptFollower {
  const chunkBytes = options?.chunkBytes ?? DEFAULT_CHUNK_BYTES;
  if (!Number.isInteger(chunkBytes) || chunkBytes <= 0) {
    throw new RangeError(`chunkBytes must be a positive integer, got ${String(chunkBytes)}`);
  }
  const yieldChunk = options?.yieldChunk ?? yieldToEventLoop;
  const followed = new Map<string, Followed>();
  const inFlight = new Map<string, Promise<TranscriptFacts | undefined>>();

  const scan = async (filePath: string): Promise<TranscriptFacts | undefined> => {
    const size = await port.sizeOf(filePath);
    if (size === undefined) {
      followed.delete(filePath);
      return undefined;
    }
    const known = followed.get(filePath);
    const from = known === undefined || size < known.size ? { size: 0, carry: Buffer.alloc(0), facts: NO_FACTS } : known;
    if (size === from.size) {
      return from.facts;
    }
    // Only complete lines are decoded; bytes before the next line break stay in raw `carryChunks` so a multi-byte UTF-8 character or JSON row never splits across chunk boundaries.
    let carryChunks: Buffer[] = from.carry.length > 0 ? [from.carry] : [];
    let facts = from.facts;
    let offset = from.size;
    while (offset < size) {
      const chunkEnd = Math.min(offset + chunkBytes, size);
      const chunk = await port.readRange(filePath, offset, chunkEnd);
      if (chunk.length === 0) {
        break;
      }
      offset += chunk.length;
      const lastBreak = chunk.lastIndexOf(NEWLINE);
      if (lastBreak === -1) {
        carryChunks.push(Buffer.from(chunk));
      } else {
        const beforeBreak = chunk.subarray(0, lastBreak);
        const complete = carryChunks.length === 0 ? beforeBreak : Buffer.concat([...carryChunks, beforeBreak]);
        const tail = chunk.subarray(lastBreak + 1);
        carryChunks = tail.length === 0 ? [] : [Buffer.from(tail)];
        if (complete.length > 0) {
          facts = reduceCompleteLines(facts, complete);
        }
      }
      if (offset < size) {
        await yieldChunk();
      }
    }
    const carry = carryChunks.length === 0 ? Buffer.alloc(0) : Buffer.concat(carryChunks);
    followed.set(filePath, { size: offset, carry, facts });
    return facts;
  };

  return {
    factsOf: async (filePath) => {
      const active = inFlight.get(filePath);
      if (active !== undefined) {
        return await active;
      }
      const promise = scan(filePath);
      inFlight.set(filePath, promise);
      try {
        return await promise;
      } finally {
        if (inFlight.get(filePath) === promise) {
          inFlight.delete(filePath);
        }
      }
    },
  };
}

/** The real read port: asynchronous size and range reads, so the door's event loop never blocks on a transcript. */
export const realTranscriptReadPort: TranscriptReadPort = {
  sizeOf: async (path) => {
    try {
      return (await stat(path)).size;
    } catch (error) {
      if (error instanceof Error && "code" in error && error.code === "ENOENT") {
        return undefined;
      }
      throw error;
    }
  },
  readRange: async (path, start, end) => {
    const handle = await open(path, "r");
    try {
      const buffer = Buffer.alloc(end - start);
      const { bytesRead } = await handle.read(buffer, 0, buffer.length, start);
      return buffer.subarray(0, bytesRead);
    } finally {
      await handle.close();
    }
  },
};
