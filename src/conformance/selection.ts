import { z } from "zod";

import { candidateOf } from "../selection/candidates";
import { selectMember } from "../selection/engine";
import { blendedPricePerMTok, observationOf } from "../selection/signals";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

const CandidateSchema = z.strictObject({
  ref: z.string(),
  order: z.number(),
  available: z.boolean(),
  remainingAllowance: z.number().optional(),
  hoursToReset: z.number().optional(),
  pressure: z.number().optional(),
  feasible: z.boolean(),
  latencyMs: z.number().optional(),
  successRate: z.number().optional(),
  pricePerMTok: z.number().optional(),
  isCurrent: z.boolean(),
});

const EvaluatedSchema = z.strictObject({
  candidate: CandidateSchema,
  capabilities: z.strictObject({ vision: z.boolean(), tools: z.boolean(), thinking: z.boolean() }),
});

const ModeSchema = z.enum(["ordered", "most-allowance", "soonest-reset", "spread", "adaptive", "lowest-latency", "highest-success", "cheapest"]);

const OptionsSchema = z.strictObject({
  rotation: z.number().optional(),
  needs: z.strictObject({ hasImage: z.boolean(), hasTools: z.boolean(), thinking: z.boolean(), contextTokens: z.number() }).optional(),
});

const WindowSchema = z.strictObject({ remaining: z.number(), hoursUntilReset: z.number() });

const FactsSchema = z.strictObject({
  quota: z.strictObject({ fiveHour: WindowSchema.optional(), sevenDay: WindowSchema.optional(), extraUsage: WindowSchema.optional() }).optional(),
  observation: z
    .strictObject({
      latencyMs: z.number().optional(),
      successRate: z.number().optional(),
      tokenMix: z.strictObject({ input: z.number(), output: z.number(), cacheRead: z.number() }).optional(),
    })
    .optional(),
  price: z.strictObject({ input: z.number(), output: z.number() }).optional(),
});

const RecordSchema = z.strictObject({
  outcome: z.enum(["completed", "aborted"]),
  latencyMs: z.number(),
  usage: z.strictObject({ inputTokens: z.number().optional(), outputTokens: z.number().optional(), cacheCreationInputTokens: z.number().optional(), cacheReadInputTokens: z.number().optional() }).optional(),
});

/** The selection engine and its signals, as the corpus calls them. A result is what JSON keeps of it: a member left undefined is absent. */
export const selectionTable: CaseTable = {
  selectMember: (mode, candidates, options) => {
    const selection = selectMember(ModeSchema.parse(mode), z.array(EvaluatedSchema).parse(candidates), OptionsSchema.parse(options ?? {}));
    const result: unknown = JSON.parse(JSON.stringify(selection));
    return result;
  },
  candidateOf: (ref, order, facts, isCurrent) => {
    const parsed = FactsSchema.parse(facts);
    const observation = parsed.observation === undefined ? undefined : { latencyMs: parsed.observation.latencyMs, successRate: parsed.observation.successRate, tokenMix: parsed.observation.tokenMix };
    const candidate = candidateOf(text(ref), z.number().parse(order), { ...(parsed.quota === undefined ? {} : { quota: parsed.quota }), ...(observation === undefined ? {} : { observation }), ...(parsed.price === undefined ? {} : { price: parsed.price }) }, z.boolean().parse(isCurrent));
    const result: unknown = JSON.parse(JSON.stringify(candidate));
    return result;
  },
  observationOf: (records) => {
    const observation = observationOf(z.array(RecordSchema).parse(records));
    const result: unknown = JSON.parse(JSON.stringify(observation));
    return result;
  },
  blendedPricePerMTok: (prices, mix) => {
    const price = blendedPricePerMTok(z.strictObject({ input: z.number(), output: z.number() }).parse(prices), z.strictObject({ input: z.number(), output: z.number(), cacheRead: z.number() }).parse(mix));
    return price ?? null;
  },
};
