import { descendPolicyFor as descendPolicyForInRust, resolveDecisions as resolveDecisionsInRust } from "../wasm";
import type { CategoryClassification, CategoryClassificationOverlay } from "../../wasm/schemas.js";
import { flattenedOf } from "./flatten";
import type { DescendPolicy } from "./walkPolicy";
import { assembledCascadeOf, cascadeSpecOf, profileSourceFor, type AssembledCascade, type CascadeInput } from "./walk";
import type { Decision, Diagnostic, EntryFacts, FarmPlan, FlattenedCascade } from "./types";
import { decisionOf, diagnosticsOf, farmPlanOf, isRecord, member, pairsOf } from "./wire";

/** Everything one launch needs resolved, in one call. */
export interface ResolveDecisionsInput {
  readonly facts: EntryFacts;
  readonly cascade: CascadeInput;
  readonly classification: { readonly defaults: CategoryClassification; readonly overlay?: CategoryClassificationOverlay };
}

/** The fully resolved state of one launch: the layers that composed it, every entry's decision, the farm layout, and everything worth reporting. */
export interface ResolvedState {
  readonly assembled: AssembledCascade;
  readonly flattened: FlattenedCascade;
  readonly decisions: ReadonlyMap<string, Decision>;
  readonly farm: FarmPlan;
  readonly diagnostics: readonly Diagnostic[];
}

/** The top-level `~/.claude` entry names present in a fact manifest, in sorted order. */
export function topLevelNames(facts: EntryFacts): string[] {
  const names = new Set<string>();
  for (const rel of facts.entries.keys()) {
    const head = rel.split("/")[0];
    if (head !== undefined && head !== "") {
      names.add(head);
    }
  }
  return [...names].sort();
}

/** The walk policy `buildEntryFacts` needs for `cascade`: which directories of `~/.claude` the fact walk must enter, derived from the flattened rules (see `descendPolicy`). */
export function descendPolicyFor(cascade: CascadeInput, home: string): DescendPolicy {
  const policy = descendPolicyForInRust(cascadeSpecOf(cascade), home, profileSourceFor(cascade));
  return (dirRel) => policy.enters(dirRel);
}

/**
 * Runs the whole pipeline for one launch: assemble the ordered layer sequence, flatten it, classify the real `~/.claude` entries, decide every path, and plan the resulting farm.
 */
export function resolveDecisions(input: ResolveDecisionsInput): ResolvedState {
  const wire = resolveDecisionsInRust(cascadeSpecOf(input.cascade), factsOf(input.facts), input.classification, profileSourceFor(input.cascade));
  if (!isRecord(wire)) {
    throw new Error("the wasm binding returned a resolved state of an unexpected shape");
  }
  const flattened = flattenedOf(member(wire, "flattened"));
  return {
    assembled: assembledCascadeOf(member(wire, "assembled")),
    flattened,
    decisions: new Map(pairsOf(member(wire, "decisions"), "the decisions of a resolved state").map(([relPath, decision]) => [relPath, decisionOf(decision, flattened.rules)])),
    farm: farmPlanOf(member(wire, "farm")),
    diagnostics: diagnosticsOf(member(wire, "diagnostics"), "the diagnostics of a resolved state"),
  };
}

/** The entry facts as the JSON-shaped object the Rust resolver takes: the entries as `[relPath, fact]` pairs in listing order. */
function factsOf(facts: EntryFacts): object {
  return { ...facts, entries: [...facts.entries] };
}
