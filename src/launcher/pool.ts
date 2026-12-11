import type { Pool } from "../../wasm/schemas.js";
import { identityIdResolver } from "./identity";
import type { LayoutPaths } from "../paths";
import type { Candidate, StickyPick } from "../usage/pick";
import { formatAge } from "../usage/preflight";
import { PoolGraphError, rankPoolGraph, readStickyPick, recordStickyPick, type PoolPickFs, type ProviderOf } from "../usage/poolPick";
import type { FarmFs, FsPort, LogPort } from "./ports";
import { ownEntry } from "../ownEntry";

/** The flags that continue or resume an earlier conversation, which belongs on the account it started on. */
const RESUME_FLAGS: ReadonlySet<string> = new Set(["--continue", "-c", "--resume", "-r"]);

/** The token that ends agent-shim's own flag recognition and begins what claude (or a command it runs) receives. */
const TERMINATOR = "--";

/** How many of the chosen member's reasons the launch's log line carries. */
const REASONS_LOGGED = 3;

/** Everything one pool pick needs, injected so it runs against the same fakes as the rest of the launcher. */
export interface ResolvePoolParams {
  readonly poolName: string;
  /** Which precedence rule selected the pool, for the refusal messages. */
  readonly selectedVia: string;
  readonly pools: Readonly<Record<string, Pool>> | undefined;
  readonly paths: LayoutPaths;
  readonly fs: FsPort;
  readonly usageFs: PoolPickFs & Pick<FarmFs, "writeFilePrivate" | "mkdirPrivate">;
  /** The launch directory: the key of the last-pick record. */
  readonly cwd: string;
  readonly now: () => number;
  readonly sleep: (ms: number) => void;
  /** The arguments claude itself will receive. */
  readonly passthrough: readonly string[];
  /** The size in tokens of the context a resumed conversation continues with, when the launch resumes one whose transcript was read. */
  readonly resumeContextTokens?: number;
  /** The context tokens already moving onto each member, by identity, for a pick made while other sessions are being placed: the pick must leave room for them. */
  readonly committedContextTokens?: Readonly<Record<string, number>>;
  /** The provider a launch of each member routes through, so the ranking reads that provider's quota in place of the member's Claude account's. Absent for a pick that spends the Claude account of every member, as a supervisor's move does. */
  readonly providerOf?: ProviderOf;
  /** Sleep until the earliest member returns, instead of refusing, when every member is refused. */
  readonly wait: boolean;
  /** Whether the chosen member is recorded as this directory's last pick. A caller that only reports what a launch would pick passes false, so the report leaves the next launch's keep-warm preference as it was. */
  readonly recordPick: boolean;
  readonly log: LogPort;
}

/** The pick, or why none could be made. */
export type PoolResolution =
  | {
      readonly ok: true;
      readonly identity: string;
      /** The pool and the chosen member's leading reasons, for the supervisor's account of a move. */
      readonly explanation: string;
      /** Every reason the ranking gave for choosing the member, in the ranking's order. */
      readonly reasons: readonly string[];
      /** Every member the pick ranked, best first, for a launch that explains its choice. */
      readonly candidates: readonly Candidate[];
      /** The member a resumed conversation left, and why the ranking could not keep it. */
      readonly movedOff?: { readonly identity: string; readonly reason: string };
      /** The provider the ranking read for the chosen member, when its launch spends one in place of its Claude account. */
      readonly provider?: string;
      /** The pick this directory's record held before this one replaced it: who it last ran as, and when. Absent when the directory had no record. */
      readonly lastRanAs?: StickyPick;
    }
  | { readonly ok: false; readonly message: string };

/** Whether the arguments claude will receive continue or resume a conversation. Only tokens before a `--` terminator count: after it they belong to a command claude runs. */
export function isResuming(passthrough: readonly string[]): boolean {
  const end = passthrough.indexOf(TERMINATOR);
  return (end === -1 ? passthrough : passthrough.slice(0, end)).some((token) => RESUME_FLAGS.has(token));
}

/**
 * Picks the identity a launch of pool `poolName` runs as.
 *
 * The pool is ranked with everything it nests, each pool under its own preference, each member on the quota of the provider its launch spends (`providerOf`) or else of its Claude account. Members without an `identity.json` are skipped with a warning, since a pool may outlive an identity it names; a nested member naming an undefined pool or a cycle (config edited since it was written) refuses the launch. When every remaining member is refused right now the launch is refused, naming the earliest return, unless `wait` is set, which sleeps until then and ranks again; `wait` also holds a pick that would only continue on extra usage because its plan ran out, until that plan window resets, and a pick projected to run dry before its window resets while a refused member returns sooner, until that member returns. The chosen member is recorded as this directory's last pick so the next launch here keeps its warm prompt cache.
 */
export function resolvePoolLaunch(params: ResolvePoolParams): PoolResolution {
  const { poolName, log } = params;
  const pool = ownEntry(params.pools, poolName);
  if (pool === undefined) {
    return { ok: false, message: `agent-shim: no pool named "${poolName}" (selected via ${params.selectedVia}). Run \`agent-shim pool add ${poolName} --identity <name>...\` first.` };
  }

  const resuming = isResuming(params.passthrough);
  const stickyRead = readStickyPick(params.usageFs, params.paths.usagePicksFile, params.cwd);
  if (stickyRead.problem !== undefined) {
    log.warn(`agent-shim: ${stickyRead.problem}; ignoring the last-pick record`);
  }

  const warned = new Set<string>();
  for (;;) {
    const nowMs = params.now();
    let graph;
    try {
      graph = rankPoolGraph({
        fs: params.usageFs,
        paths: params.paths,
        pools: params.pools ?? {},
        poolName,
        nowMs,
        resuming,
        ...(params.resumeContextTokens === undefined ? {} : { resumeContextTokens: params.resumeContextTokens }),
        ...(params.committedContextTokens === undefined ? {} : { committedContextTokens: params.committedContextTokens }),
        ...(params.providerOf === undefined ? {} : { providerOf: params.providerOf }),
        identityIdOf: identityIdResolver(params.paths.identitiesDir, params.fs),
        ...(stickyRead.sticky === undefined ? {} : { sticky: stickyRead.sticky }),
      });
    } catch (error) {
      if (error instanceof PoolGraphError) {
        return { ok: false, message: `agent-shim: ${error.message}` };
      }
      throw error;
    }
    for (const gone of graph.missing) {
      const key = `${gone.pool}:${gone.identity}`;
      if (!warned.has(key)) {
        warned.add(key);
        log.warn(`agent-shim: pool "${gone.pool}" names identity "${gone.identity}", which does not exist; skipping it`);
      }
    }
    // Only identity entries can fail to contribute (a nested entry always contributes a pick or a refusal), so an empty ranking means every member named an identity that does not exist.
    if (graph.ranking.candidates.length === 0) {
      return { ok: false, message: `agent-shim: no member of pool "${poolName}" is an existing identity.` };
    }
    const { pick, earliestReturn, movedOff, planReturn, holdForReturn } = graph.ranking;
    // Under --wait the person has said they will sit out a reset, so a pick that would spend extra usage because its plan ran out is held for the plan's return instead.
    if (pick !== undefined && params.wait && planReturn !== undefined) {
      log.info(`agent-shim: pool "${poolName}" would continue ${planReturn.identity} on extra usage; waiting until ${new Date(planReturn.atMs).toISOString()} for its plan window`);
      params.sleep(Math.max(planReturn.atMs - nowMs, 0));
      continue;
    }
    // Likewise a pick that would run dry before its window resets, while a refused member comes back before that: the session started now would end partway, so under --wait the launch holds for the member.
    if (pick !== undefined && params.wait && holdForReturn !== undefined) {
      log.info(`agent-shim: pool "${poolName}" pick ${pick.identity} would run dry before its window resets; waiting until ${new Date(holdForReturn.atMs).toISOString()} for ${holdForReturn.identity}`);
      params.sleep(Math.max(holdForReturn.atMs - nowMs, 0));
      continue;
    }
    if (pick !== undefined) {
      if (params.recordPick) {
        recordStickyPick(params.usageFs, params.paths.usagePicksFile, params.cwd, pick.identity, nowMs);
      }
      // The move a resumed conversation made, one sentence beside the pick's own reasons: which member it left and why the ranking could not keep it.
      const move = movedOff === undefined ? "" : `moved off ${movedOff.identity} (${movedOff.reason}); `;
      return {
        ok: true,
        identity: pick.identity,
        explanation: `pool ${poolName}: ${move}${pick.reasons.slice(0, REASONS_LOGGED).join("; ")}`,
        reasons: pick.reasons,
        candidates: graph.ranking.candidates,
        ...(pick.provider === undefined ? {} : { provider: pick.provider }),
        ...(movedOff === undefined ? {} : { movedOff }),
        ...(stickyRead.sticky === undefined ? {} : { lastRanAs: stickyRead.sticky }),
      };
    }
    if (earliestReturn === undefined) {
      return { ok: false, message: `agent-shim: no member of pool "${poolName}" can be picked.` };
    }
    const until = new Date(earliestReturn.atMs).toISOString();
    if (!params.wait) {
      return {
        ok: false,
        message: `agent-shim: every member of pool "${poolName}" is refused right now; the earliest, ${earliestReturn.identity}, returns at ${until} (in ${formatAge(earliestReturn.atMs - nowMs)}). Pass --wait to sleep until then.`,
      };
    }
    log.info(`agent-shim: every member of pool "${poolName}" is refused; waiting until ${until} for ${earliestReturn.identity}`);
    params.sleep(Math.max(earliestReturn.atMs - nowMs, 0));
  }
}
