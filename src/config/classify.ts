import { z } from "zod";

import categoriesDefaultJson from "./categories.default.json";
import { CATEGORY_NAMES, type CategoryName } from "./schema";
import { CategoryClassificationOverlaySchema, CategoryClassificationSchema, type CategoryClassification, type CategoryClassificationOverlay } from "../../wasm/schemas.js";
import { readJson } from "./store";
import type { LayoutPaths } from "../paths";
import { classifyEntries as classifyEntriesInRust } from "../wasm";

/** The outcome of classifying a set of real top-level `~/.claude` entry names. */
export interface ClassifyResult {
  /** Every input name mapped to its category, or to null when nothing in either map recognises it. */
  readonly classification: ReadonlyMap<string, CategoryName | null>;
  /** The input names that nothing recognised, in input order. These are the names `agent-shim configure` prompts about. */
  readonly unclassified: readonly string[];
}

const GLOB_METACHARACTERS = /[*?[\]{}!()]/;

/** Encodes a filename as an exact classification pattern, including literal glob metacharacters and backslashes. */
export function literalClassificationPattern(name: string): string {
  return GLOB_METACHARACTERS.test(name) ? name.replace(/[\\*?[\]{}!()]/g, "\\$&") : name;
}

/** The classification input every real call site needs: the shipped defaults plus this user's own local overlay, when one exists. */
export interface LoadedClassification {
  readonly defaults: CategoryClassification;
  readonly overlay?: CategoryClassificationOverlay;
}

/**
 * Loads the classification input `classifyEntries` needs — the shipped `categories.default.json`, plus `categories.local.json` when the user has answered at least one "unclassified entry" prompt.
 *
 * Real-wired convenience over reading and validating the two files. Every command that classifies anything (`cli.ts`'s farm runtime, `check`, `configure`, `identity resolve-conflicts`) was independently repeating this exact pair of `readJson`/`.parse()` calls before this existed; centralising it here means the four command files stay thin call sites rather than each holding its own copy of a validation step that never varies between them.
 */
export function loadClassification(paths: LayoutPaths): LoadedClassification {
  const overlay = readJson(paths.categoriesLocalFile, CategoryClassificationOverlaySchema);
  return {
    defaults: CategoryClassificationSchema.parse(categoriesDefaultJson),
    ...(overlay === undefined ? {} : { overlay }),
  };
}

/** The classification the Rust classifier returned, checked: a failure naming the binding when it is not one. */
const ClassificationWireSchema = z.strictObject({
  classification: z.array(z.tuple([z.string(), z.enum(CATEGORY_NAMES).nullable()])),
  unclassified: z.array(z.string()),
});

/**
 * Classifies a list of real top-level `~/.claude` entry names against the shipped category map plus an optional local overlay.
 *
 * An unrecognised name maps to `null` rather than being silently assumed safe or silently dropped: the resolver treats it as not-shared and reports it, and `agent-shim configure` prompts for an answer that is then written to the local overlay.
 */
export function classifyEntries(
  names: readonly string[],
  options: { defaults: CategoryClassification; overlay?: CategoryClassificationOverlay },
): ClassifyResult {
  const wire = ClassificationWireSchema.parse(classifyEntriesInRust([...names], options));
  return { classification: new Map(wire.classification), unclassified: wire.unclassified };
}
