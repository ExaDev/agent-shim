import type * as ChildProcess from "node:child_process";
import { spawnSync } from "node:child_process";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const psRuns = vi.hoisted(() => ({ count: 0, active: 0, mostActive: 0, throwNext: false }));

vi.mock("node:child_process", async (importOriginal) => {
  const actual = await importOriginal<typeof ChildProcess>();
  return {
    ...actual,
    execFile: ((command: string, ...rest: readonly unknown[]) => {
      if (command === "ps") {
        if (psRuns.throwNext) {
          psRuns.throwNext = false;
          throw new Error("spawn refused");
        }
        psRuns.count += 1;
        psRuns.active += 1;
        psRuns.mostActive = Math.max(psRuns.mostActive, psRuns.active);
        const callback = rest[rest.length - 1] as (...args: readonly unknown[]) => void;
        const wrapped = (...args: readonly unknown[]): void => {
          psRuns.active -= 1;
          callback(...args);
        };
        return (actual.execFile as (...args: readonly unknown[]) => unknown)(command, ...rest.slice(0, -1), wrapped);
      }
      return (actual.execFile as (...args: readonly unknown[]) => unknown)(command, ...rest);
    }) as typeof actual.execFile,
  };
});

import { PROCESS_STATE_READ_MIN_INTERVAL_MS, realRunningAmong } from "./realPorts";

/** Whole intervals between one test's clock start and the next, far more than any test advances its clock. */
const CLOCK_GAP_INTERVALS = 10;
/** More callers than any one tick has, all asking at once. */
const CONCURRENT_CALLERS = 40;
/** One read in flight when the callers ask, and one read for everyone who asked while it ran. */
const MOST_READS_FOR_ONE_BURST = 2;

describe.skipIf(process.platform === "win32")("realRunningAmong process-table reads", () => {
  // Fake timers and clock only: the ps runs themselves are real child processes, whose completion is I/O and needs no timer.
  // The module remembers when the last read began, so each test starts its clock a whole interval span after the previous one ended; a clock restarting at the real time would sit before that start and make the next read wait longer than the helper advances.
  let clockStart = 0;
  beforeEach(() => {
    clockStart += CLOCK_GAP_INTERVALS * PROCESS_STATE_READ_MIN_INTERVAL_MS;
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"], now: clockStart });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  /** Lets the minimum interval since the previous read pass, so the read the caller is waiting for can start. */
  async function afterInterval<T>(answer: Readonly<Promise<T>>): Promise<T> {
    await vi.advanceTimersByTimeAsync(PROCESS_STATE_READ_MIN_INTERVAL_MS);
    return await answer;
  }

  /** A pid that has exited and been reaped, so nothing holds it. */
  function exitedPid(): number {
    return spawnSync(process.execPath, ["-e", "0"]).pid;
  }

  it("shares one process-table read among callers that ask while another is running, and runs one at a time", async () => {
    const gone = exitedPid();
    psRuns.count = 0;
    psRuns.mostActive = 0;
    const answers = await afterInterval(Promise.all(Array.from({ length: CONCURRENT_CALLERS }, async () => await realRunningAmong([process.pid, gone]))));
    expect(psRuns.count).toBeLessThanOrEqual(MOST_READS_FOR_ONE_BURST);
    expect(psRuns.mostActive).toBe(1);
    for (const answer of answers) {
      expect(answer).toEqual(new Set([process.pid]));
    }
  });

  it("answers each caller for its own pids when callers ask about different pids at once", async () => {
    const gone = exitedPid();
    const [mine, theirs] = await afterInterval(Promise.all([realRunningAmong([process.pid]), realRunningAmong([process.ppid, gone])]));
    expect(mine).toEqual(new Set([process.pid]));
    expect(theirs.has(gone)).toBe(false);
    expect(theirs.has(process.ppid)).toBe(true);
  });

  it("reports nothing for a read that cannot be started and reads again for the next caller", async () => {
    psRuns.throwNext = true;
    expect(await afterInterval(realRunningAmong([process.pid]))).toEqual(new Set([process.pid]));
    expect(await afterInterval(realRunningAmong([process.pid]))).toEqual(new Set([process.pid]));
  });

  it("is not made to fail by a pid ps cannot read, and still answers for the others asking at once", async () => {
    const [, good] = await afterInterval(Promise.all([realRunningAmong([0, -1]), realRunningAmong([process.pid, exitedPid()])]));
    expect(good).toEqual(new Set([process.pid]));
  });

  it("starts no second process-table read before the minimum interval since the last one began", async () => {
    // The first read of a test starts at once, since its clock begins a whole interval span after the last read, and the clock stays where it began.
    await realRunningAmong([process.pid]);
    psRuns.count = 0;
    const second = realRunningAmong([process.pid]);
    await vi.advanceTimersByTimeAsync(PROCESS_STATE_READ_MIN_INTERVAL_MS - 1);
    expect(psRuns.count).toBe(0);
    expect(await afterInterval(second)).toEqual(new Set([process.pid]));
    expect(psRuns.count).toBe(1);
  });
});
