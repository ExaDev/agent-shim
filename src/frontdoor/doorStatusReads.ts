import { collectCodexStatus, type CodexStatus } from "../codex/commands";
import type { LayoutPaths } from "../paths";
import { realFarmFs, realHeadroomSocketTrust, realRunningAmong } from "../realPorts";
import { collectFrontDoorStatus, type FrontDoorStatus } from "./status";

/** The two status reads the serving door answers about itself, as `frontdoor status` and `codex status` collect them. */
export interface DoorStatusReads {
  readonly frontDoorStatus: () => Promise<FrontDoorStatus>;
  readonly codexStatus: () => Promise<CodexStatus>;
}

/**
 * Runs a synchronous collector from inside the door. Zombie-aware liveness needs a process-table read, and the synchronous one is refused in the door, so the collector runs twice: once to learn which pids it asks about, then again with the answers one non-blocking read gave (`realRunningAmong`). A pid that appears only on the second pass registered during the read, and counts as running. The read is shared with the supervisor's tick and starts at most once per `PROCESS_STATE_READ_MIN_INTERVAL_MS`, so an answer can wait that long.
 */
async function collectWithoutBlocking<T>(collect: (isRunning: (pid: number) => boolean) => T): Promise<T> {
  const asked = new Set<number>();
  collect((pid) => {
    asked.add(pid);
    return true;
  });
  const running = await realRunningAmong([...asked]);
  return collect((pid) => !asked.has(pid) || running.has(pid));
}

/** The status reads over this machine's state at `paths`. */
export function createDoorStatusReads(paths: LayoutPaths): DoorStatusReads {
  return {
    frontDoorStatus: async () => await collectWithoutBlocking((isRunning) => collectFrontDoorStatus(realFarmFs, realHeadroomSocketTrust, paths, isRunning)),
    codexStatus: async () => await collectWithoutBlocking((isRunning) => collectCodexStatus(realFarmFs, paths, isRunning)),
  };
}
