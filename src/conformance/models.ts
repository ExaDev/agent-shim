import { z } from "zod";

import { modelIdentity, namesAModel, relateModels, relateWithAssertions, withoutContextMarker } from "../models/identity";
import type { ModelsConfig } from "../config/schema";
import { accountRefsOf, buildFamilies, expandFamilyMembers, familyCapabilities, familyKeyOf, familyMode, familyNamed, familyOfRef, sharedFamilies } from "../models/families";
import { claudeNameTier, claudeTierOf, isBareClaudeName, TIER_ENV_VARIABLES } from "../models/tiers";
import { ownEntry } from "../ownEntry";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

const ModelsSchema = z.strictObject({
  same: z.array(z.array(z.string())).optional(),
  distinct: z.array(z.tuple([z.string(), z.string()])).optional(),
  families: z.record(z.string(), z.looseObject({})).optional(),
});

function modelsOf(value: unknown): ModelsConfig | undefined {
  return value === null || value === undefined ? undefined : ModelsSchema.parse(value);
}

function refsOf(value: unknown): string[] {
  return z.array(z.string()).parse(value);
}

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
  familyKeyOf: (model) => familyKeyOf(text(model)),
  buildFamilies: (refs, models) => {
    const families: unknown = JSON.parse(JSON.stringify(buildFamilies(refsOf(refs), modelsOf(models))));
    return families;
  },
  familyRefsNamed: (refs, models, member) => familyNamed(buildFamilies(refsOf(refs), modelsOf(models)), text(member))?.refs ?? null,
  sharedFamilyKeys: (refs, models) => sharedFamilies(buildFamilies(refsOf(refs), modelsOf(models))).map((family) => family.key),
  expandFamilyMembers: (members, refs, models) => [...expandFamilyMembers(refsOf(members), buildFamilies(refsOf(refs), modelsOf(models)))],
  familyKeyOfRef: (refs, models, ref) => familyOfRef(buildFamilies(refsOf(refs), modelsOf(models)), text(ref))?.key ?? null,
  familyCapabilities: (settings) => {
    const result: unknown = JSON.parse(JSON.stringify(familyCapabilities(z.looseObject({}).parse(settings))));
    return result;
  },
  familyMode: (settings) => familyMode(z.looseObject({}).parse(settings)),
  accountRefsOf: (models) => [...accountRefsOf(modelsOf(models))],
  tierEnvVariable: (tier) => ownEntry(TIER_ENV_VARIABLES, text(tier)) ?? null,
};
