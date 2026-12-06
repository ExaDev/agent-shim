import { z } from "zod";

import { modelIdentity, namesAModel, relateModels, relateWithAssertions, withoutContextMarker } from "../models/identity";
import { claudeNameTier, claudeTierOf, isBareClaudeName, TIER_ENV_VARIABLES } from "../models/tiers";
import { ownEntry } from "../ownEntry";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

const AssertionsSchema = z.strictObject({
  same: z.array(z.array(z.string())),
  distinct: z.array(z.tuple([z.string(), z.string()])),
});

/** Model identity and tiers, as the corpus calls them. */
export const modelsTable: CaseTable = {
  modelIdentity: (name) => {
    const identity: unknown = JSON.parse(JSON.stringify(modelIdentity(text(name))));
    return identity;
  },
  relateModels: (left, right) => relateModels(text(left), text(right)),
  relateWithAssertions: (left, right, assertions) => relateWithAssertions(text(left), text(right), AssertionsSchema.parse(assertions)),
  withoutContextMarker: (model) => withoutContextMarker(text(model)),
  namesAModel: (value) => namesAModel(text(value)),
  claudeTierOf: (model) => claudeTierOf(text(model)) ?? null,
  claudeNameTier: (model) => claudeNameTier(text(model)) ?? null,
  isBareClaudeName: (model) => isBareClaudeName(text(model)),
  tierEnvVariable: (tier) => ownEntry(TIER_ENV_VARIABLES, text(tier)) ?? null,
};
