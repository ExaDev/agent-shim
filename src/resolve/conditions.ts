import { z } from "zod";

import type { When as WhenCondition } from "../../wasm/schemas.js";
import type { EntryFact } from "./types";
import { evaluateWhen as evaluateWhenInRust, isDuration as durationText, matchBranch as branchMatched, parseDuration as parsedDuration, referencesFact as referencesFactInRust } from "../wasm";

/** Parses a duration literal like `90d` or `500ms` into milliseconds. Throws on anything the schema's own regex would already have rejected, so a malformed value can never be silently treated as zero. */
export function parseDuration(value: string): number {
  return parsedDuration(value);
}

/** True when the value would satisfy the schema's duration regex. */
export function isDuration(value: string): boolean {
  return durationText(value);
}

/** One quota window's pool-selection facts, in the units a policy reads: fractions of the window, and hours until it resets. */
export interface PoolWindowFacts {
  /** The fraction of the window still unused, between zero and one. */
  readonly remaining: number;
  /** The fraction of the window already used, between zero and one. */
  readonly utilization: number;
  /** How long until the window resets, in hours. */
  readonly hoursUntilReset: number;
}

/** Everything a `when` condition can be evaluated against, injected rather than read. */
export interface ConditionContext {
  readonly nowMs: number;
  /** Facts about the specific entry being decided. Absent when evaluating a rule-level condition that has no single entry (a directory rule's own `when`). */
  readonly fact?: EntryFact;
  /** The branch checked out at `cwd`, or undefined when `cwd` is not in a repository. */
  readonly branch?: string;
  /** True when the repository is in detached-HEAD state, in which case no `branch` condition can match. */
  readonly branchDetached?: boolean;
  readonly env: Readonly<Record<string, string | undefined>>;
  /**
   * The pool-selection facts a member entry's policy condition reads. Present only when the condition guards a pool member, so the same reference namespace serves the cascade and the pool: `quota.fiveHour.remaining`, `quota.fiveHour.utilization`, `quota.fiveHour.hoursUntilReset`, the same three under `quota.sevenDay`, and under `quota.extraUsage` for an account metered by extra usage alone (an Enterprise one with no plan windows), `quota.burnPerHour` (the five-hour window's observed utilisation pace, in fractions per hour, so absent for an account without that window), `session.resuming` (this launch resumes or continues a conversation) and `session.lastPickHoursAgo` (how long ago this directory last picked this member). Conversation context is deliberately not provided: nothing the door holds knows it, so a condition referencing it is indeterminate, naming the missing fact, rather than guessed. A window the account does not have is absent in the same way, never a guessed zero: a verified Ultra account reports no five-hour window, so a condition reading `quota.fiveHour.*` or `quota.burnPerHour` is indeterminate for it on every evaluation, which `doctor` reports.
   */
  readonly pool?: { readonly fiveHour?: PoolWindowFacts; readonly sevenDay?: PoolWindowFacts; readonly extraUsage?: PoolWindowFacts; readonly burnPerHour?: number; readonly resuming?: boolean; readonly lastPickHoursAgo?: number };
  /**
   * The request facts a provider's route condition reads, present only when the condition routes a request the door is resolving: `request.model` (the Messages body's own model field) and `request.hasImage`, `request.toolsPresent`, `request.thinking` and `request.maxTokens` (textual matches anywhere in the text the door read: the whole body for a Messages request whose routes name one of them, else the head, where an absence is no answer). A fact the door could not decide is carried by none, so a condition naming it is indeterminate and the routing falls through, never to a cheaper provider by accident.
   */
  readonly request?: { readonly model?: string; readonly hasImage?: boolean; readonly toolsPresent?: boolean; readonly thinking?: boolean; readonly maxTokens?: number; readonly isCountTokens?: boolean };
  /** Per-provider quota facts for request routing, keyed by provider name, from the session identity's usage snapshot: a route condition names a target's windows (`provider.<name>.fiveHour.utilization` and kin, and `provider.<name>.extraUsage.*` for an account metered by extra usage alone) to skip one that is exhausted or nearly spent. The windows are the same shape the pool facts read. */
  readonly providerQuota?: Readonly<Record<string, { readonly fiveHour?: PoolWindowFacts; readonly sevenDay?: PoolWindowFacts; readonly extraUsage?: PoolWindowFacts }>>;
}

/**
 * The result of evaluating one `when`: definite, with which condition fields were present and which of those did not hold, or indeterminate, when a datum the condition needed is missing. Indeterminate is not false: a missing fact has not failed the condition, it has left it undecided, and the consumer decides what an undecided entry does (the resolver keeps today's behaviour of not passing it, so nothing changes for existing configurations; the pool ranking of #258 instead keeps such a member but ranks it last, naming the missing fact).
 */
export type WhenEvaluation =
  | { readonly status: "definite"; readonly passed: boolean; /** Which condition fields were present and evaluated. */ readonly checked: readonly string[]; /** Which of those fields did not hold. Empty when `passed` is true. */ readonly failed: readonly string[] }
  | { readonly status: "indeterminate"; /** What was missing or wrong, in the evaluation's own words. */ readonly reason: string; readonly checked: readonly string[] };

/** True when `branch` matches `pattern`. The pattern is glob-capable (`client/*`); a detached HEAD or a non-repository directory never matches. */
export function matchBranch(pattern: string, branch: string | undefined, detached = false): boolean {
  return branchMatched(pattern, branch, detached);
}

/** The evaluation the Rust resolver returned, checked: a failure naming the binding when it is neither a definite nor an indeterminate result. */
const WhenEvaluationSchema = z.discriminatedUnion("status", [
  z.strictObject({ status: z.literal("definite"), passed: z.boolean(), checked: z.array(z.string()), failed: z.array(z.string()) }),
  z.strictObject({ status: z.literal("indeterminate"), reason: z.string(), checked: z.array(z.string()) }),
]);

/**
 * Evaluates a `when`, in either of its two forms.
 *
 * The object form (`newerThan`, `olderThan`, `maxSizeBytes`, `branch`, `env`) is the original configuration sugar: every present field must hold, which is the AND of the field predicates above. It is kept unchanged, so no configuration migrates, and its per-field reporting (`checked`, `failed`) survives exactly as before.
 *
 * The predicate form is a trilean predicate tree, evaluated by the package's own synchronous evaluator over the reference namespace `resolversOf` documents: `and`/`or`/`not` compose, comparisons and text matches read the facts, and a reference the context cannot answer makes the evaluation indeterminate rather than false. A predicate form is reported as one condition (`checked: ["predicate"]`), because a tree has no per-field breakdown to give.
 *
 * `newerThan`, `olderThan`, and `maxSizeBytes` read the subtree-aggregated facts (`latestMtimeMs`, `totalSizeBytes`), never the entry's own inode stat: a directory's own mtime does not change when a file three levels beneath it is rewritten, and its own size is a ~4KB inode figure that says nothing about what it contains.
 */
export function evaluateWhen(when: WhenCondition | undefined, context: ConditionContext): WhenEvaluation {
  return WhenEvaluationSchema.parse(evaluateWhenInRust(when, context));
}

/** Whether a `when` references the named fact, by walking the predicate tree for reference nodes with that key. The object form references no request fact (its fields read entry and repo facts), so it answers false for those. The routing layer uses this to decide how far a request must be scanned: a condition that names `request.hasImage` needs the whole body, because an image anywhere in the conversation is the fact, and the head cannot see it. */
export function referencesFact(when: WhenCondition | undefined, key: string): boolean {
  return referencesFactInRust(when, key);
}
