import type { Job, Pool } from "../../wasm/schemas.js";
import type { LayoutPaths } from "../paths";
import { rankPoolGraph } from "./poolPick";
import type { UsageReadFs } from "./read";

/** What resolving a job's target reads: the layout, the usage files, the pool table and the clock. */
export interface JobTargetDeps {
  readonly paths: LayoutPaths;
  readonly fs: UsageReadFs;
  readonly pools: Readonly<Record<string, Pool>>;
  readonly nowMs: number;
  /** The id of the identity of a name, or undefined when none is named so (see `RankPoolGraphInput.identityIdOf`). */
  readonly identityIdOf: (name: string) => string | undefined;
}

/**
 * The identity a job runs as: the identity it names, or the member the pool's ranking picks right now, undefined when none can be picked. Throws `PoolGraphError` for a pool that is not defined or a cycle, as a launch does.
 */
export function resolveJobIdentity(deps: Readonly<JobTargetDeps>, target: Job["target"]): string | undefined {
  if ("identity" in target) {
    return target.identity;
  }
  return rankPoolGraph({ fs: deps.fs, paths: deps.paths, pools: deps.pools, poolName: target.pool, nowMs: deps.nowMs, resuming: false, identityIdOf: deps.identityIdOf }).ranking.pick?.identity;
}
