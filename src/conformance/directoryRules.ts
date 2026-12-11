import { z } from "zod";

import { DirectoryRulesSchema, type ModelsLayer } from "../../wasm/schemas.js";
import { withAddedRule, withUpdatedRule, withoutRule, renameIdentityInRules } from "../directoryRulesStore";
import { renameAccountModelRefs } from "../modelRefs";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

/** The models block of a rule, read as a rule reads it: the one place a case hands over a block on its own. */
function readModels(models: unknown): ModelsLayer {
  const parsed = DirectoryRulesSchema.parse({ rules: [{ path: "/p", models }] }).rules[0]?.models;
  if (parsed === undefined) {
    throw new Error("a case gave no models block");
  }
  return parsed;
}

function jsonOf(value: unknown): unknown {
  const result: unknown = JSON.parse(JSON.stringify(value ?? null));
  return result;
}

const FieldSchema = z.union([z.string(), z.literal(false)]).optional();

/** An edit as the corpus describes it: the result, or the text of the refusal. */
function attempt(edit: () => unknown): unknown {
  try {
    return jsonOf(edit());
  } catch (error) {
    return { refused: error instanceof Error ? error.message : "refused" };
  }
}

/** The directory rules' edits and the model-ref renaming, as the corpus calls them. */
export const directoryRulesTable: CaseTable = {
  addDirectoryRule: (rules, rulePath, options) => {
    const given = z.strictObject({ configProfile: z.string().optional(), identity: z.string().optional() }).parse(options);
    return attempt(() => withAddedRule(DirectoryRulesSchema.parse(rules), text(rulePath), given));
  },
  updateDirectoryRule: (rules, rulePath, options) => {
    const given = z.strictObject({ configProfile: FieldSchema, identity: FieldSchema }).parse(options);
    return attempt(() => withUpdatedRule(DirectoryRulesSchema.parse(rules), text(rulePath), given));
  },
  removeDirectoryRule: (rules, rulePath) => attempt(() => withoutRule(DirectoryRulesSchema.parse(rules), text(rulePath))),
  renameIdentityInRules: (rules, from, to) => jsonOf(renameIdentityInRules(DirectoryRulesSchema.parse(rules), text(from), text(to))),
  renameAccountModelRefs: (models, from, to) => jsonOf(renameAccountModelRefs(readModels(models), text(from), text(to))),
};
