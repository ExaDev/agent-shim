/** The longest the door waits, on stopping, for the upstream to answer the archive calls for its Remote Control mirrors, in milliseconds. A bound on the exit, not a measure of the upstream: a mirror still unarchived when it passes stays active upstream, which is no worse than before the door archived any. */
export const RC_MIRROR_SHUTDOWN_BUDGET_MS = 5000;

/**
 * Runs the given mirror stops together and resolves when they all have, or when `budgetMs` has passed, whichever comes first. A stop that rejects rejects the result, since the hub's own stop already logs and swallows an archive failure and anything else is a defect to surface.
 */
export async function stopMirrorsWithin(stops: readonly Promise<void>[], budgetMs: number): Promise<void> {
  let timer: NodeJS.Timeout | undefined;
  const budget = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, budgetMs);
  });
  try {
    await Promise.race([Promise.all(stops), budget]);
  } finally {
    clearTimeout(timer);
  }
}
