import type { ProcPort } from "./ports";

/** A refusal on its way out of a launch: `proc.exit`'s code, carried up as an exception. */
class LaunchRefused extends Error {
  constructor(readonly code: number) {
    super(`the launch was refused with exit code ${String(code)}`);
  }
}

/**
 * Runs `work` with a `proc` whose `exit` unwinds as an exception, and calls the real `proc.exit` once `work` has been left. The real `process.exit` runs no `finally` or `catch`, so a refusal that called it directly would leave behind whatever the launch held at that point: the identity names lock, the launch record.
 */
export function exitAfterUnwinding<T>(proc: ProcPort, work: (unwinding: ProcPort) => T): T {
  try {
    return work({
      ...proc,
      exit: (code): never => {
        throw new LaunchRefused(code);
      },
    });
  } catch (error) {
    if (error instanceof LaunchRefused) {
      return proc.exit(error.code);
    }
    throw error;
  }
}
