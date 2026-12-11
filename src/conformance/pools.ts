import { z } from "zod";

import { POOL_PREFERENCES } from "../config/schema";
import { CompactAtUtilisationSchema, PoolMembersSchema, PoolNameSchema, PoolSchema } from "../config/fragments";
import { isPoolChange, poolCycleOf, poolPolicyOf, renameIdentityInPools, validateMembers } from "../poolStore";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

/** A pool as a case gives it: its members, each an identity name or `{ identity, when? }`, and whatever else the case sets, which these rules do not read. */
const PoolsSchema = z.record(z.string(), PoolSchema);

const PreferenceSchema = z.enum(POOL_PREFERENCES);

const PolicySchema = z.object({
  preference: PreferenceSchema.optional(),
  resumeOnLimit: z.boolean().optional(),
  compactBeforeLimit: z.boolean().optional(),
  compactAtUtilisation: CompactAtUtilisationSchema.optional(),
});

const ChangeSchema = z.object({
  identities: PoolMembersSchema.optional(),
  preference: z.union([PreferenceSchema, z.literal(false)]).optional(),
  resumeOnLimit: z.boolean().optional(),
  compactBeforeLimit: z.boolean().optional(),
  compactAtUtilisation: z.union([CompactAtUtilisationSchema, z.literal(false)]).optional(),
});

function jsonOf(value: unknown): unknown {
  const result: unknown = JSON.parse(JSON.stringify(value ?? null));
  return result;
}

/** The pool rules that read a whole set of pools, as the corpus calls them. */
export const poolsTable: CaseTable = {
  poolCycleOf: (pools, name) => jsonOf(poolCycleOf(PoolsSchema.parse(pools), text(name))),
  validatePoolMembers: (pools, name, members) => {
    try {
      validateMembers(PoolsSchema.parse(pools), text(name), PoolMembersSchema.parse(members));
      return { ok: true };
    } catch (error) {
      return { refused: error instanceof Error ? error.message : "refused" };
    }
  },
  poolPolicyOf: (policy) => jsonOf(poolPolicyOf(PolicySchema.parse(policy))),
  isPoolChange: (change) => isPoolChange(ChangeSchema.parse(change)),
  renameIdentityInPools: (pools, from, to) => jsonOf(renameIdentityInPools(PoolsSchema.parse(pools), text(from), text(to))),
  isPoolName: (name) => PoolNameSchema.safeParse(name).success,
};
