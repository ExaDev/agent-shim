import { CliError } from "../cliError";

/** Set in the environment of a program a launch starts, to the process id of the launcher that started it. */
export const LAUNCHER_PID_VARIABLE = "AGENT_SHIM_LAUNCHER_PID";

/** Raised when the program a launch started turned into agent-shim again. */
export class LaunchLoopError extends CliError {
  constructor() {
    super(
      "the program agent-shim started as the real binary started agent-shim again, which would repeat without end. " +
        "It is a script or link that leads back here: remove it from PATH, or point PATH at the real binary ahead of it.",
    );
    this.name = "LaunchLoopError";
  }
}

/** The environment to start a launched program with, naming `launcherPid` as the launcher that started it. */
export function markLaunchedChild(env: Readonly<Record<string, string | undefined>>, launcherPid: number): Record<string, string | undefined> {
  return { ...env, [LAUNCHER_PID_VARIABLE]: String(launcherPid) };
}

/**
 * Refuses a launch made by the very program the parent launcher started. A script reaches agent-shim by replacing itself (`exec`), which keeps its process id and so its parent: the launcher named in the environment. A launch made from inside a session has some other parent, however deep the environment was inherited.
 *
 * Throws `LaunchLoopError` for such a launch.
 */
export function refuseLaunchLoop(env: Readonly<Record<string, string | undefined>>, parentPid: number): void {
  if (env[LAUNCHER_PID_VARIABLE] === String(parentPid)) {
    throw new LaunchLoopError();
  }
}
