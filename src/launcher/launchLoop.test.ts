import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { realSpawnPort } from "../realPorts";
import { realSupervisedSpawnPort } from "../supervise/realPorts";
import { LAUNCHER_PID_VARIABLE, LaunchLoopError, markLaunchedChild, refuseLaunchLoop } from "./launchLoop";

describe("refuseLaunchLoop", () => {
  const launcher = 4100;

  it("refuses a launch whose parent is the launcher named in the environment", () => {
    expect(() => {
      refuseLaunchLoop(markLaunchedChild({}, launcher), launcher);
    }).toThrow(LaunchLoopError);
  });

  it("allows a launch made from inside a session, which inherits the name but has another parent", () => {
    expect(() => {
      refuseLaunchLoop(markLaunchedChild({}, launcher), launcher + 1);
    }).not.toThrow();
  });

  it("allows a launch no launcher started", () => {
    expect(() => {
      refuseLaunchLoop({}, launcher);
    }).not.toThrow();
  });
});

// A wrapper script that replaces itself with another program is the loop's shape, so the check is exercised through real processes: the program the script becomes must see this process named, and as its parent.
describe.skipIf(process.platform === "win32")("a launch port", () => {
  let directory = "";
  beforeEach(() => {
    directory = fs.mkdtempSync(path.join(os.tmpdir(), "agent-shim-loop-"));
  });
  afterEach(() => {
    fs.rmSync(directory, { recursive: true, force: true });
  });

  function wrapper(): { readonly script: string; readonly seen: () => unknown } {
    const report = path.join(directory, "report.json");
    const program = `require("node:fs").writeFileSync(${JSON.stringify(report)}, JSON.stringify([process.env.${LAUNCHER_PID_VARIABLE}, String(process.ppid)]))`;
    const script = path.join(directory, "claude");
    fs.writeFileSync(script, `#!/bin/sh\nexec '${process.execPath}' -e '${program}'\n`, { mode: 0o755 });
    return { script, seen: () => JSON.parse(fs.readFileSync(report, "utf8")) as unknown };
  }

  const ownPid = String(process.pid);

  it("names this process to the program a blocking launch starts, as its parent", () => {
    const { script, seen } = wrapper();
    expect(realSpawnPort.spawnSync(script, [], { stdio: "inherit", env: process.env }).status).toBe(0);
    expect(seen()).toEqual([ownPid, ownPid]);
  });

  it("names this process to the program a supervised launch starts, as its parent", async () => {
    const { script, seen } = wrapper();
    await expect(realSupervisedSpawnPort.spawn(script, [], { stdio: "inherit", env: process.env }).exit).resolves.toEqual({ status: 0, signal: null });
    expect(seen()).toEqual([ownPid, ownPid]);
  });
});
