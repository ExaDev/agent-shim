import { z } from "zod";

import { CATEGORY_NAMES } from "../config/schema";
import { CategoryMapSchema, ConfigProfileSchema, WhenConditionSchema as WhenSchema, type When as WhenCondition } from "../../wasm/schemas.js";
import { patternMatcher } from "../wasm";
import { DECISION_VIAS, DIAGNOSTIC_CODES, DIAGNOSTIC_SEVERITIES, LAYER_KINDS, type CompiledRule, type Decision, type Diagnostic, type FarmPlan, type Layer } from "./types";

// What the Rust resolver returns, checked before anything relies on it: a binding that returned another shape is a defect to fail on, never to read around.

/** Whether `value` is an object that is not a list, so its members can be read with `member`. */
export const isRecord = (value: unknown): value is object => typeof value === "object" && value !== null && !Array.isArray(value);

/** A member of an object read as `unknown`, so a guard narrows it before anything relies on it. */
export const member = (value: object, key: string): unknown => Reflect.get(value, key);

const isText = (value: unknown): value is string => typeof value === "string";

/** Whether `value` is absent or satisfies `holds`. */
const absentOr = (value: unknown, holds: (candidate: unknown) => boolean): boolean => value === undefined || holds(value);

/** Whether `value` is absent or text. */
export const isAbsentOrText = (value: unknown): boolean => absentOr(value, isText);

const isTextList = (value: unknown): boolean => Array.isArray(value) && value.every(isText);

const holdsSchema = (schema: Readonly<{ safeParse: (value: unknown) => { success: boolean } }>) => (value: unknown): boolean => schema.safeParse(value).success;

/** Whether `value` is what a profile may hold under `key`: the member is read as the profile reads it, so its own rules apply and nothing is repeated here. */
const holdsInProfile = (key: "entries" | "launch" | "models") => (value: unknown): boolean => ConfigProfileSchema.safeParse({ [key]: value }).success;

/** Whether `value` is a layer of the cascade. */
export const isLayer = (value: unknown): value is Layer =>
  isRecord(value) &&
  typeof member(value, "id") === "number" &&
  LAYER_KINDS.some((kind) => kind === member(value, "kind")) &&
  isText(member(value, "source")) &&
  absentOr(member(value, "categories"), holdsSchema(CategoryMapSchema)) &&
  absentOr(member(value, "entries"), holdsInProfile("entries")) &&
  absentOr(member(value, "entryOrder"), isTextList) &&
  absentOr(member(value, "launch"), holdsInProfile("launch")) &&
  absentOr(member(value, "models"), holdsInProfile("models"));

/** Whether `value` is a diagnostic. */
const isDiagnostic = (value: unknown): value is Diagnostic =>
  isRecord(value) &&
  DIAGNOSTIC_CODES.some((code) => code === member(value, "code")) &&
  DIAGNOSTIC_SEVERITIES.some((severity) => severity === member(value, "severity")) &&
  isText(member(value, "message")) &&
  isAbsentOrText(member(value, "subject")) &&
  absentOr(member(value, "layer"), (layer) => typeof layer === "number");

/** The diagnostics a list holds, or a failure naming `what` when it is not a list of diagnostics. */
export function diagnosticsOf(value: unknown, what: string): Diagnostic[] {
  if (!Array.isArray(value) || !value.every(isDiagnostic)) {
    throw new Error(`the wasm binding returned ${what} of an unexpected shape`);
  }
  return value;
}

/** The `[name, value]` pairs a list holds, or a failure naming `what` when it is not a list of pairs. */
export function pairsOf(value: unknown, what: string): [string, unknown][] {
  if (!Array.isArray(value)) {
    throw new Error(`the wasm binding returned ${what} of an unexpected shape`);
  }
  return value.map((pair): [string, unknown] => {
    if (!Array.isArray(pair) || pair.length !== 2 || !isText(pair[0])) {
      throw new Error(`the wasm binding returned ${what} of an unexpected shape`);
    }
    return [pair[0], pair[1]];
  });
}

const RuleWireSchema = z.strictObject({
  rawKey: z.string(),
  declaredCategory: z.enum(CATEGORY_NAMES),
  canonicalPattern: z.string(),
  value: z.boolean(),
  when: z.custom<WhenCondition>((value) => WhenSchema.safeParse(value).success).optional(),
  layer: z.number(),
  ordinal: z.number(),
  isExact: z.boolean(),
  literalPrefix: z.string(),
  segmentCount: z.number(),
});

/** A rule as the resolver gives it, with the matcher compiled from its pattern. */
export function compiledRuleOf(wire: unknown): CompiledRule {
  const { when, ...rule } = RuleWireSchema.parse(wire);
  return { ...rule, ...(when === undefined ? {} : { when }), matches: patternMatcher(rule.canonicalPattern) };
}

const DecisionWireSchema = z.strictObject({
  relPath: z.string(),
  shared: z.boolean(),
  via: z.enum(DECISION_VIAS),
  category: z.enum(CATEGORY_NAMES).nullable(),
  rule: RuleWireSchema.optional(),
  eliminated: z.array(z.strictObject({ rule: RuleWireSchema, failed: z.array(z.string()) })).optional(),
});

/** A decision as the resolver gives it, its rules being the very objects `rules` holds under their patterns. */
export function decisionOf(wire: unknown, rules: ReadonlyMap<string, CompiledRule>): Decision {
  const parsed = DecisionWireSchema.parse(wire);
  const ruleFor = (pattern: string): CompiledRule => {
    const rule = rules.get(pattern);
    if (rule === undefined) {
      throw new Error(`the wasm binding returned a decision naming a rule on "${pattern}" that the flattened cascade does not hold`);
    }
    return rule;
  };
  return {
    relPath: parsed.relPath,
    shared: parsed.shared,
    via: parsed.via,
    category: parsed.category,
    ...(parsed.rule === undefined ? {} : { rule: ruleFor(parsed.rule.canonicalPattern) }),
    ...(parsed.eliminated === undefined ? {} : { eliminated: parsed.eliminated.map((entry) => ({ rule: ruleFor(entry.rule.canonicalPattern), failed: entry.failed })) }),
  };
}

const FarmPlanSchema = z.strictObject({
  entries: z.array(
    z.discriminatedUnion("kind", [
      z.strictObject({ kind: z.literal("link"), rel: z.string(), target: z.string() }),
      z.strictObject({ kind: z.literal("materialise"), rel: z.string(), reason: z.enum(["split-decision", "conditional-rule"]) }),
      z.strictObject({ kind: z.literal("omit"), rel: z.string() }),
    ]),
  ),
  materialised: z.array(z.string()),
  links: z.array(z.strictObject({ rel: z.string(), target: z.string() })),
  dangling: z.array(z.string()),
});

/** A farm plan as the resolver gives it. */
export function farmPlanOf(wire: unknown): FarmPlan {
  return FarmPlanSchema.parse(wire);
}
