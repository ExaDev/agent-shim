import { appendFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { describe, expect, it } from "vitest";

import { createTranscriptFollower, realTranscriptReadPort, type TranscriptReadPort } from "./transcriptFollower";
import { SESSION_CONTROL_PLUGIN_NAME } from "./sessionControlPlugin";
import { NO_PLUGIN_TURNS } from "./sessionPluginTurns";

/** Number of concurrent readers in the single-flight coalescing test. */
const CONCURRENT_READERS = 8;
/** Prime chunk size small enough to split JSON lines and multi-byte UTF-8 sequences across chunk boundaries. */
const SMALL_CHUNK_BYTES = 23;
/** Filler size exceeding several chunks to exercise non-matching line skipping across chunks. */
const FILLER_CHARS = 180;

function goalRow(attachment: Record<string, unknown>): string {
  return `${JSON.stringify({ type: "attachment", attachment: { type: "goal_status", ...attachment } })}\n`;
}

function bridgeRow(bridgeSessionId: string): string {
  return `${JSON.stringify({ type: "bridge-session", sessionId: "local", bridgeSessionId, lastSequenceNum: 1 })}\n`;
}

function pluginTurnRow(uuid: string, text: string): string {
  return `${JSON.stringify({ type: "user", uuid, origin: { kind: "plugin", name: SESSION_CONTROL_PLUGIN_NAME, asUser: true }, message: { role: "user", content: text } })}\n`;
}

/** The real read port with every range it reads recorded, so a case can check that only the appended bytes were read. */
function recordingPort(): { readonly port: TranscriptReadPort; readonly ranges: [number, number][] } {
  const ranges: [number, number][] = [];
  return {
    ranges,
    port: {
      sizeOf: realTranscriptReadPort.sizeOf,
      readRange: async (file, start, end) => {
        ranges.push([start, end]);
        return await realTranscriptReadPort.readRange(file, start, end);
      },
    },
  };
}

describe("following a supervised session's transcript", () => {
  it("reads only the bytes appended since its last read, and nothing when the file has not grown", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "agent-shim-follow-"));
    try {
      const file = path.join(dir, "t.jsonl");
      const first = bridgeRow("cse_a") + goalRow({ met: false, sentinel: true, condition: "tests pass" });
      writeFileSync(file, first);
      const { port, ranges } = recordingPort();
      const follower = createTranscriptFollower(port);
      expect(await follower.factsOf(file)).toEqual({ bridgeSessionId: "cse_a", goal: { condition: "tests pass", iterations: 0 }, pluginTurns: NO_PLUGIN_TURNS });
      expect(await follower.factsOf(file)).toEqual({ bridgeSessionId: "cse_a", goal: { condition: "tests pass", iterations: 0 }, pluginTurns: NO_PLUGIN_TURNS });
      appendFileSync(file, goalRow({ met: false, condition: "tests pass", reason: "two fail" }) + bridgeRow("cse_b") + pluginTurnRow("turn-1", "carry on"));
      expect(await follower.factsOf(file)).toEqual({ bridgeSessionId: "cse_b", goal: { condition: "tests pass", iterations: 1, lastCheck: "two fail" }, pluginTurns: { count: 1, last: { uuid: "turn-1", text: "carry on" } } });
      const firstLength = Buffer.byteLength(first);
      expect(ranges[0]).toEqual([0, firstLength]);
      expect(ranges).toHaveLength(2);
      expect(ranges[1]?.[0]).toBe(firstLength);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("holds a line still being written, multi-byte characters included, until its line break arrives", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "agent-shim-follow-"));
    try {
      const file = path.join(dir, "t.jsonl");
      const row = goalRow({ met: false, sentinel: true, condition: "the café opens" });
      const bytes = Buffer.from(row, "utf8");
      // Cut inside the two-byte "é", so a decoder that read each chunk on its own would mangle it.
      const cut = bytes.indexOf(Buffer.from("é", "utf8")) + 1;
      writeFileSync(file, bytes.subarray(0, cut));
      const follower = createTranscriptFollower(realTranscriptReadPort);
      expect(await follower.factsOf(file)).toEqual({ bridgeSessionId: undefined, goal: null, pluginTurns: NO_PLUGIN_TURNS });
      appendFileSync(file, bytes.subarray(cut));
      expect(await follower.factsOf(file)).toEqual({ bridgeSessionId: undefined, goal: { condition: "the café opens", iterations: 0 }, pluginTurns: NO_PLUGIN_TURNS });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("reads the whole file again when it shrank, and forgets one that is gone", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "agent-shim-follow-"));
    try {
      const file = path.join(dir, "t.jsonl");
      writeFileSync(file, bridgeRow("cse_long_old_identifier") + goalRow({ met: false, sentinel: true, condition: "old" }));
      const follower = createTranscriptFollower(realTranscriptReadPort);
      expect((await follower.factsOf(file))?.goal?.condition).toBe("old");
      writeFileSync(file, bridgeRow("cse_new"));
      expect(await follower.factsOf(file)).toEqual({ bridgeSessionId: "cse_new", goal: null, pluginTurns: NO_PLUGIN_TURNS });
      rmSync(file);
      expect(await follower.factsOf(file)).toBeUndefined();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("coalesces concurrent reads of the same path into one scan and clears failed scans for retry", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "agent-shim-follow-"));
    try {
      const file = path.join(dir, "t.jsonl");
      writeFileSync(file, bridgeRow("cse_first") + goalRow({ met: false, sentinel: true, condition: "tests pass" }));
      let sizeCalls = 0;
      let rangeCalls = 0;
      let releaseFirstRead: (() => void) | undefined;
      let failNextRead = false;
      const firstReadPaused = new Promise<void>((resolve) => {
        releaseFirstRead = resolve;
      });
      const follower = createTranscriptFollower({
        sizeOf: async (target) => {
          sizeCalls += 1;
          return await realTranscriptReadPort.sizeOf(target);
        },
        readRange: async (target, start, end) => {
          rangeCalls += 1;
          if (rangeCalls === 1) {
            await firstReadPaused;
          }
          if (failNextRead) {
            failNextRead = false;
            throw new Error("transient read failure");
          }
          return await realTranscriptReadPort.readRange(target, start, end);
        },
      });
      const pending = Promise.all(Array.from({ length: CONCURRENT_READERS }, async () => await follower.factsOf(file)));
      releaseFirstRead?.();
      const settled = await pending;
      expect(sizeCalls).toBe(1);
      expect(rangeCalls).toBe(1);
      for (const result of settled) {
        expect(result).toEqual({ bridgeSessionId: "cse_first", goal: { condition: "tests pass", iterations: 0 }, pluginTurns: NO_PLUGIN_TURNS });
      }
      appendFileSync(file, bridgeRow("cse_second"));
      expect((await follower.factsOf(file))?.bridgeSessionId).toBe("cse_second");
      expect(sizeCalls).toBe(2);
      expect(rangeCalls).toBe(2);

      // An in-flight failure rejects its coalesced callers and removes itself so the next call retries cleanly.
      const failingFile = path.join(dir, "retry.jsonl");
      writeFileSync(failingFile, bridgeRow("cse_retry"));
      failNextRead = true;
      const failed = await Promise.allSettled([follower.factsOf(failingFile), follower.factsOf(failingFile)]);
      expect(failed.every((entry) => entry.status === "rejected")).toBe(true);
      expect((await follower.factsOf(failingFile))?.bridgeSessionId).toBe("cse_retry");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("scans large appends in bounded chunks, keeps split UTF-8 intact, and yields between chunks", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "agent-shim-follow-"));
    try {
      const file = path.join(dir, "chunked.jsonl");
      const filler = `${JSON.stringify({ type: "assistant", message: { content: "x".repeat(FILLER_CHARS) } })}\n`;
      const content = filler + goalRow({ met: false, sentinel: true, condition: "café 🚀 builds" }) + bridgeRow("cse_chunked") + pluginTurnRow("turn-utf8", "ship café 🚀");
      writeFileSync(file, content);
      const { port, ranges } = recordingPort();
      let yieldCalls = 0;
      let eventLoopRanBetweenChunks = false;
      let scanDone = false;
      const follower = createTranscriptFollower(port, {
        chunkBytes: SMALL_CHUNK_BYTES,
        yieldChunk: async () => {
          yieldCalls += 1;
          await new Promise<void>((resolve) => {
            setImmediate(resolve);
          });
        },
      });
      setImmediate(() => {
        if (!scanDone) {
          eventLoopRanBetweenChunks = true;
        }
      });
      const facts = await follower.factsOf(file);
      scanDone = true;
      expect(yieldCalls).toBeGreaterThan(1);
      expect(eventLoopRanBetweenChunks).toBe(true);
      expect(ranges.every(([start, end]) => end - start <= SMALL_CHUNK_BYTES)).toBe(true);
      expect(facts).toEqual({
        bridgeSessionId: "cse_chunked",
        goal: { condition: "café 🚀 builds", iterations: 0 },
        pluginTurns: { count: 1, last: { uuid: "turn-utf8", text: "ship café 🚀" } },
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
