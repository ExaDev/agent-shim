import { z } from "zod";

import { ConfigProfileSchema, type Launch as LaunchFlags } from "../../wasm/schemas.js";
import { categoriesPatch, entriesPatch, launchPatch, metadataPatch } from "../configProfilesStore";
import type { CaseTable } from "../../conformance/runner/run.mjs";

/** The launch flags of a patch, read as a profile reads them. */
function readLaunch(launch: unknown): LaunchFlags {
  return ConfigProfileSchema.parse({ launch }).launch ?? {};
}

const ProfileSchema = z.looseObject({});
const FlagsSchema = z.record(z.string(), z.boolean());

/** What a change leaves in a profile: the patch merged over it, a field the patch maps to undefined removed, as what is written holds it. */
function mergedWith(profile: Record<string, unknown>, patch: object): unknown {
  const result: unknown = JSON.parse(JSON.stringify({ ...profile, ...patch }));
  return result;
}

function attempt(edit: () => unknown): unknown {
  try {
    return edit();
  } catch (error) {
    return { refused: error instanceof Error ? error.message : "refused" };
  }
}

/** The profile edits `profile set` makes, as the corpus calls them. */
export const profileEditsTable: CaseTable = {
  profileCategories: (profile, patch) => attempt(() => mergedWith(ProfileSchema.parse(profile), categoriesPatch(ProfileSchema.parse(profile), FlagsSchema.parse(patch)))),
  profileEntries: (profile, patch) => mergedWith(ProfileSchema.parse(profile), entriesPatch(ProfileSchema.parse(profile), FlagsSchema.parse(patch))),
  profileLaunch: (profile, patch) => {
    // A case writes a cleared setting as null, which is the undefined the store reads.
    const flags = z.record(z.string(), z.unknown()).parse(patch);
    const set = readLaunch(Object.fromEntries(Object.entries(flags).filter(([, value]) => value !== null)));
    const cleared = Object.fromEntries(Object.entries(flags).filter(([, value]) => value === null).map(([name]) => [name, undefined]));
    return mergedWith(ProfileSchema.parse(profile), launchPatch(ProfileSchema.parse(profile), { ...set, ...cleared }));
  },
  profileMetadata: (profile, patch) => mergedWith(ProfileSchema.parse(profile), metadataPatch(z.looseObject({}).parse(patch))),
};
