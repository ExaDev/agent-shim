import { isOverridableCategory, type OverridableCategory } from "../config/schema";
import { ConfigProfileSchema, GlobalConfigSchema } from "../../wasm/schemas.js";
import { flattenLayers as flattenLayersInRust } from "../wasm";
import type { FlattenedCascade, Layer } from "./types";
import { compiledRuleOf, diagnosticsOf, isRecord, member, pairsOf } from "./wire";

/**
 * Cascade phase one: walk the ordered layer sequence once, spreading each layer's `categories` and `entries` over an accumulator. A later layer's value for the exact same category name, or the exact same key, replaces an earlier layer's value for that identical key. No path-specificity reasoning happens here — that is phase two's job.
 *
 * The entries accumulator is keyed by the **canonical** pattern, not the raw written key, so two differently-spelled but equivalent keys (`history/projects/~/work/x` and `history/projects/$HOME/work/x` after expansion) collapse into one rule here instead of racing as two separate candidates in phase two. Every surviving rule carries its own `{ layer, ordinal }`, which is what lets phase two tell a same-layer conflict from a cross-layer one without a separate provenance side-table.
 *
 * A key written under the `secret/` prefix is rejected outright with its own diagnostic and contributes no rule at all: `secret` is the one category no layer may open, and a deliberate attempt to name a secret path deserves a clearer error than the silent neutralisation the resolve-time floor check applies to a glob that reaches one incidentally.
 */
export function flattenLayers(layers: readonly Layer[], options: Readonly<{ home: string }>): FlattenedCascade {
  return flattenedOf(flattenLayersInRust(layers, options.home));
}

/** The flattened cascade the Rust resolver returned, checked: a failure naming the binding when it is not one. Each rule gets its matcher, compiled once from its pattern. */
export function flattenedOf(wire: unknown): FlattenedCascade {
  if (!isRecord(wire)) {
    throw new Error("the wasm binding returned a flattened cascade of an unexpected shape");
  }
  const categories = new Map<OverridableCategory, boolean>();
  for (const [name, value] of pairsOf(member(wire, "categories"), "the categories of a flattened cascade")) {
    if (!isOverridableCategory(name) || typeof value !== "boolean") {
      throw new Error("the wasm binding returned a category of a flattened cascade of an unexpected shape");
    }
    categories.set(name, value);
  }
  const rules = new Map(pairsOf(member(wire, "rules"), "the rules of a flattened cascade").map(([pattern, rule]) => [pattern, compiledRuleOf(rule)]));
  const models = member(wire, "models");
  return {
    categories,
    rules,
    launch: ConfigProfileSchema.parse({ launch: member(wire, "launch") }).launch ?? {},
    ...(models === undefined ? {} : { models: GlobalConfigSchema.parse({ models }).models }),
    diagnostics: diagnosticsOf(member(wire, "diagnostics"), "the diagnostics of a flattened cascade"),
  };
}
