import type { Command } from "commander";

import { printJson, withExamples } from "../cli/commandDeps";
import type { LayoutPaths } from "../paths";
import type { DaemonSpawner } from "../realPorts";
import { realStartFrontDoor } from "./realFrontDoorPort";

/** Registers `frontdoor start`, kept out of `commands.ts` to stay under its line cap. */
export function registerFrontdoorStartCommand(frontdoor: Command, paths: LayoutPaths, spawnDetachedSupervisor: DaemonSpawner): void {
  withExamples(
    frontdoor
      .command("start")
      .description(
        "Start a front door when none is serving, the way a launch's own lazy start would, without spawning claude; attaches to an existing door rather than starting a second one. A watchdog uses this, never `restart`, which is a deliberate no-op with nothing already running.",
      )
      .option("--json", "Print the result as JSON.")
      .action((options: Readonly<{ json?: boolean }>) => {
        const result = realStartFrontDoor(paths, spawnDetachedSupervisor);
        if (options.json === true) {
          printJson(result);
          return;
        }
        console.log(result.action === "already-running" ? `front door already running: pid ${String(result.pid)}` : `front door started: pid ${String(result.pid)}`);
      }),
    ["agent-shim frontdoor start", "agent-shim frontdoor start --json"],
  );
}
