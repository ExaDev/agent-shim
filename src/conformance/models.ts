import { z } from "zod";

import { modelIdentity, namesAModel, relateModels, relateWithAssertions, withoutContextMarker } from "../models/identity";
import type { ModelsConfig } from "../../wasm/schemas.js";
import { accountRefsOf, buildFamilies, expandFamilyMembers, familyCapabilities, familyKeyOf, familyMode, familyNamed, familyOfRef, sharedFamilies } from "../models/families";
import { expandSelectorName, parseSelectorName, type SelectorLookup, type SelectorPorts, type SelectorTarget } from "../models/selectors";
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

const WorldSchema = z.strictObject({
  profiles: z.record(z.string(), z.strictObject({ provider: z.string().optional(), invalid: z.string().optional() })).default({}),
  identities: z.record(z.string(), z.strictObject({ provider: z.string().optional(), invalid: z.string().optional() })).default({}),
  pools: z.record(z.string(), z.strictObject({ invalid: z.string().optional() })).default({}),
  poolPicks: z.record(z.string(), z.strictObject({ identity: z.string().optional(), refusal: z.string().optional() })).default({}),
  providers: z.record(z.string(), z.strictObject({ invalid: z.string().optional() })).default({}),
  providerTargets: z.record(z.string(), z.strictObject({ name: z.string().optional(), refusal: z.string().optional() })).default({}),
  families: z.array(z.string()).default([]),
  sameLogin: z.record(z.string(), z.union([z.boolean(), z.strictObject({ refusal: z.string() })])).default({}),
  claudeNames: z.record(z.string(), z.string()).default({}),
  routeProvider: z.string().nullable().default(null),
});
type World = z.infer<typeof WorldSchema>;

function lookupIn<T extends { invalid?: string | undefined }>(table: Readonly<Record<string, T>>, name: string): SelectorLookup<T> {
  const entry = ownEntry(table, name);
  if (entry === undefined) return { kind: "absent" };
  return entry.invalid === undefined ? { kind: "found", value: entry } : { kind: "invalid", reason: entry.invalid };
}

function targetKey(provider: string, target: SelectorTarget): string {
  return `${provider}|${target.kind === "none" ? "none" : target.kind === "class" ? `class:${target.tier}` : `model:${target.model}`}`;
}

/** The live state a corpus case describes as plain data, answering every port the way the case's tables say. */
function portsOf(world: World): SelectorPorts {
  return {
    profile: (name) => {
      const found = lookupIn(world.profiles, name);
      return found.kind === "found" ? { kind: "found", value: { provider: found.value.provider } } : found;
    },
    identity: (name) => {
      const found = lookupIn(world.identities, name);
      return found.kind === "found" ? { kind: "found", value: { provider: found.value.provider } } : found;
    },
    pool: (name) => {
      const found = lookupIn(world.pools, name);
      return found.kind === "found" ? { kind: "found", value: undefined } : found;
    },
    poolPick: (name) => {
      const pick = ownEntry(world.poolPicks, name);
      if (pick?.identity !== undefined) return { identity: pick.identity };
      return { refusal: pick?.refusal ?? "no pick" };
    },
    provider: (name) => {
      const found = lookupIn(world.providers, name);
      return found.kind === "found" ? { kind: "found", value: undefined } : found;
    },
    providerTarget: (provider, target) => {
      const set = ownEntry(world.providerTargets, targetKey(provider, target));
      if (set?.refusal !== undefined) return { refusal: set.refusal };
      if (set?.name !== undefined) return { name: set.name };
      return { name: `${provider}/${target.kind === "none" ? "default" : target.kind === "class" ? target.tier : target.model}` };
    },
    family: (key) => world.families.includes(key),
    sameLogin: (identity, id) => ownEntry(world.sameLogin, `${identity}|${id}`) ?? false,
    claudeNameOf: (tier) => ownEntry(world.claudeNames, tier),
    routeProvider: () => world.routeProvider ?? undefined,
  };
}

const SessionSchema = z.strictObject({ identityId: z.string().optional() });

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
  parseSelectorName: (model) => {
    const parsed = parseSelectorName(text(model));
    const result: unknown = JSON.parse(JSON.stringify(parsed ?? null));
    return result;
  },
  expandSelectorName: (model, world, session) => {
    const expanded = expandSelectorName(text(model), portsOf(WorldSchema.parse(world)), SessionSchema.parse(session ?? {}));
    const result: unknown = JSON.parse(JSON.stringify(expanded ?? null));
    return result;
  },
  tierEnvVariable: (tier) => ownEntry(TIER_ENV_VARIABLES, text(tier)) ?? null,
};
