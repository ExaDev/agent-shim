import { selectionCall } from "../wasm";

/**
 * The selection engine: how a virtual model chooses one member from its candidates.
 *
 * Every mode is a pure function of the candidates and their signals plus a rotation seed, so a choice is testable without a door, a clock or a network, and `--explain` can show the reasons a choice was made. The quota-shaped signals are computed by the caller (the door), from the same sources the antigravity translator and the pool ranking read.
 */

/** One candidate a virtual model may serve a request from, with the signals the modes read. */
export interface SelectionCandidate {
  /** The member's target ref (`z/glm-5.3`). */
  readonly ref: string;
  /** The candidate's position in the member list: the preference order, and the tie-breaker of last resort. */
  readonly order: number;
  /** Whether the candidate's quota lets it serve: unspent, or unknown, which counts as available until a request says otherwise. */
  readonly available: boolean;
  /** The smallest remaining allowance across the candidate's windows, as a fraction of one window (0 to 1). */
  readonly remainingAllowance?: number;
  /** Hours until the candidate's soonest binding window resets. */
  readonly hoursToReset?: number;
  /** The candidate's allowance divided by the share of its period still to run, taking the binding (smallest) window: the antigravity pressure idea, how much of the allowance a steady burn would leave unspent at the reset. */
  readonly pressure?: number;
  /** Whether the candidate would run dry, at the observed pace, before its window resets. */
  readonly feasible: boolean;
  /** The observed median latency of the candidate's recent requests, in milliseconds. */
  readonly latencyMs?: number;
  /** The observed share of the candidate's recent requests that succeeded, from 0 to 1. */
  readonly successRate?: number;
  /** The candidate's blended price per million tokens, from the configured prices weighted by the observed token mix; absent when either half is unknown. */
  readonly pricePerMTok?: number;
  /** Whether this candidate is the model the session is already on: switching re-sends the whole conversation uncached. */
  readonly isCurrent: boolean;
}

/** What the request being placed needs, for the modes that filter before they rank. */
export interface RequestNeeds {
  /** Whether the request carries an image, which only some models accept. */
  readonly hasImage: boolean;
  /** Whether the request carries tools, which only some models accept. */
  readonly hasTools: boolean;
  /** Whether the request asks for extended thinking. */
  readonly thinking: boolean;
  /** The size of the context the request re-sends, in tokens, for weighing a switch. */
  readonly contextTokens: number;
}

/** One candidate augmented with what the request can rule out. */
export interface EvaluatedCandidate {
  readonly candidate: SelectionCandidate;
  readonly capabilities: { readonly vision: boolean; readonly tools: boolean; readonly thinking: boolean };
}

/** The selection modes a virtual model can choose its member by. */
/** The selection modes a virtual model can choose its member by. */
export type SelectionMode = "ordered" | "most-allowance" | "soonest-reset" | "spread" | "adaptive" | "lowest-latency" | "highest-success" | "cheapest";

/** A mode's decision: the member chosen, the candidates it ruled out with why, and the reason it picked what it did. */
export interface Selection {
  readonly ref: string | undefined;
  /** Why each candidate stands where it does, in the order the mode considered them. */
  readonly reasons: readonly string[];
}

/** Whether a value the binding returned is a selection: a list of reasons, and a member chosen unless none could be. */
function isSelection(value: unknown): value is Selection {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const reasons: unknown = Reflect.get(value, "reasons");
  const ref: unknown = Reflect.get(value, "ref");
  return Array.isArray(reasons) && reasons.every((reason) => typeof reason === "string") && (ref === undefined || typeof ref === "string");
}

/**
 * Chooses one member by `mode`. Every mode skips spent candidates and falls back to `ordered`'s spent-handling when none is available; `spread` needs the caller's rotation count, which advances by one each time the mode is used.
 *
 * The choice is Rust's, pinned by the conformance corpus to the answers the TypeScript it replaced gave.
 */
export function selectMember(mode: SelectionMode, candidates: readonly EvaluatedCandidate[], options: Readonly<{ rotation?: number; needs?: RequestNeeds }> = {}): Selection {
  const selection = selectionCall("selectMember", [mode, candidates, options]);
  if (!isSelection(selection)) {
    throw new Error("the wasm binding returned a selection of an unexpected shape");
  }
  return selection;
}
