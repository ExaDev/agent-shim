import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { buildLayoutPaths, type LayoutPaths } from "../paths";
import { enterProcessRole } from "../processRole";
import { realFarmFs } from "../realPorts";
import { createDoorStatusReads } from "./doorStatusReads";
import { markFrontDoorDraining, writeFrontDoorSession, writeFrontDoorState } from "./state";

/** A pid that has exited and been reaped, so nothing answers for it. */
async function exitedPid(): Promise<number> {
  const child = spawn(process.execPath, ["-e", ""]);
  await new Promise((resolve) => {
    child.once("exit", resolve);
  });
  if (child.pid === undefined) {
    throw new Error("the child never started");
  }
  return child.pid;
}

describe("the serving door's status reads", () => {
  let root: string;
  let paths: LayoutPaths;
  let gone: number;
  let leave: () => void;

  beforeEach(async () => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), "door-status-"));
    paths = buildLayoutPaths(root);
    gone = await exitedPid();
    writeFrontDoorState(realFarmFs, paths.frontdoorStateFile, { supervisorPid: process.pid });
    for (const pid of [process.pid, gone]) {
      writeFrontDoorSession(realFarmFs, paths.frontdoorSessionsDir, { pid, startedAt: 0, token: "test-token" });
      markFrontDoorDraining(realFarmFs, paths.frontdoorDrainingDir, pid);
    }
    leave = enterProcessRole("frontdoor-supervisor");
  });

  afterEach(() => {
    leave();
    fs.rmSync(root, { recursive: true, force: true });
  });

  it("answers the front door's status from inside the door, telling live processes from gone ones", async () => {
    const status = await createDoorStatusReads(paths).frontDoorStatus();
    expect(status.supervisorAlive).toBe(true);
    expect(status.draining).toEqual([process.pid]);
    expect(Object.fromEntries(status.sessions.map((session) => [session.pid, session.alive]))).toEqual({ [process.pid]: true, [gone]: false });
  });

  it("answers the codex status from inside the door, telling live processes from gone ones", async () => {
    const status = await createDoorStatusReads(paths).codexStatus();
    expect(status.supervisorAlive).toBe(true);
    expect(Object.fromEntries(status.sessions.map((session) => [session.pid, session.alive]))).toEqual({ [process.pid]: true, [gone]: false });
  });
});
