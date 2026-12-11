import type { SelectionCandidate } from "./engine";
import type { TargetObservation } from "./signals";
import { selectionCall } from "../wasm";

/** One window's facts as the candidate builder reads them: the shape `windowFacts` returns. */
export interface CandidateWindowFacts {
  readonly remaining: number;
  readonly hoursUntilReset: number;
}

/**
 * One member's signals, as the door holds them when it builds a virtual model's candidates: the quota windows its provider's recorded rate limit reports (absent when nothing has been recorded, which counts as available until a request says otherwise), what its recent requests observed, and its configured prices.
 */
export interface CandidateFacts {
  readonly quota?: Readonly<Partial<Record<"fiveHour" | "sevenDay" | "extraUsage", CandidateWindowFacts>>>;
  readonly observation?: TargetObservation;
  readonly price?: Readonly<{ input: number; output: number }>;
}

/** Builds one candidate from its member ref, its position, its signals and whether it is what the session already uses. Pure: the door reads the signals, Rust decides what they mean (Rust's, pinned by the conformance corpus to the answers the TypeScript it replaced gave). */
export function candidateOf(ref: string, order: number, facts: CandidateFacts, isCurrent: boolean): SelectionCandidate {
  const candidate = selectionCall("candidateOf", [ref, order, facts, isCurrent]);
  if (!isCandidate(candidate)) {
    throw new Error("the wasm binding returned a candidate of an unexpected shape");
  }
  return candidate;
}

/** Whether a value the binding returned is a candidate: its member, position and the two flags every candidate has. */
function isCandidate(value: unknown): value is SelectionCandidate {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  return typeof Reflect.get(value, "ref") === "string" && typeof Reflect.get(value, "order") === "number" && typeof Reflect.get(value, "available") === "boolean" && typeof Reflect.get(value, "feasible") === "boolean" && typeof Reflect.get(value, "isCurrent") === "boolean";
}
