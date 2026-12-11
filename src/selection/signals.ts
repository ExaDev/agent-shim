import { selectionCall } from "../wasm";
import type { UsageRecord } from "../usage/schema";

/** What has been observed about one target (`provider/model` or `acct:identity/model`), as the ranked and adaptive modes read it. */
export interface TargetObservation {
  /** The median latency of the target's completed requests, in milliseconds. */
  readonly latencyMs: number | undefined;
  /** The share of the target's requests that completed, from 0 to 1. */
  readonly successRate: number | undefined;
  /** The observed token mix: input, output and cache-read tokens the target has served, for weighing a price. */
  readonly tokenMix: { readonly input: number; readonly output: number; readonly cacheRead: number } | undefined;
}

/** The key an observation is held under: the record's provider and model together. */
export function targetOf(record: Readonly<Pick<UsageRecord, "provider"> & { readonly model?: string }>): string | undefined {
  return record.model === undefined ? undefined : `${record.provider}/${record.model}`;
}

/** How many recent records per target the observation carries: enough to be stable, few enough that one bad minute ages out. */
export const OBSERVATION_WINDOW = 20;

/**
 * Folds one finished record into the per-target observations. A record without a model (a count-tokens call, a refused request) leaves everything unchanged, because it says nothing about a target's speed or reliability.
 */
export function observeRecord(observations: ReadonlyMap<string, readonly UsageRecord[]>, record: Readonly<UsageRecord>): Map<string, readonly UsageRecord[]> {
  const target = targetOf(record);
  if (target === undefined) {
    return new Map(observations);
  }
  const kept = [...(observations.get(target) ?? []), record].slice(-OBSERVATION_WINDOW);
  return new Map(observations).set(target, kept);
}

/** What an observation reads of a record: how it ended, how long it took and the tokens it carried. */
export type ObservedRecord = Readonly<Pick<UsageRecord, "outcome" | "latencyMs" | "usage">>;

/** The observation a target's recent records give: its median latency, its success rate and the tokens it has served. The reading is Rust's, pinned by the conformance corpus to the answers the TypeScript it replaced gave. */
export function observationOf(records: readonly ObservedRecord[]): TargetObservation {
  const observation = selectionCall("observationOf", [records]);
  if (typeof observation !== "object" || observation === null) {
    throw new Error("the wasm binding returned an observation of an unexpected shape");
  }
  const latencyMs: unknown = Reflect.get(observation, "latencyMs");
  const successRate: unknown = Reflect.get(observation, "successRate");
  const tokenMix: unknown = Reflect.get(observation, "tokenMix");
  return {
    latencyMs: typeof latencyMs === "number" ? latencyMs : undefined,
    successRate: typeof successRate === "number" ? successRate : undefined,
    tokenMix: isTokenMix(tokenMix) ? tokenMix : undefined,
  };
}

/** Whether a value the binding returned is a token mix: the input, output and cache-read tokens served. */
function isTokenMix(value: unknown): value is NonNullable<TargetObservation["tokenMix"]> {
  return typeof value === "object" && value !== null && typeof Reflect.get(value, "input") === "number" && typeof Reflect.get(value, "output") === "number" && typeof Reflect.get(value, "cacheRead") === "number";
}

/** Blends a target's input and output prices into the per-million-token figure the `cheapest` mode ranks by, weighted by the tokens the session has actually been sending; undefined when the mix is empty. Rust's, pinned by the corpus. */
export function blendedPricePerMTok(prices: Readonly<{ input: number; output: number }>, mix: Readonly<{ input: number; output: number; cacheRead: number }>): number | undefined {
  const price = selectionCall("blendedPricePerMTok", [prices, mix]);
  return typeof price === "number" ? price : undefined;
}
