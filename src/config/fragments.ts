import { z } from "zod";

import {
  DirectoryRulesSchema,
  GlobalConfigSchema,
  IdentitySchema,
  ProviderSchema,
  StatuslineLayerSchema,
  type Anchor as WholeAnchor,
  type Catalogue,
  type CodexConfig,
  type CredentialCache as WholeCredentialCache,
  type CredentialSource as WholeCredentialSource,
  type AntigravityConfig,
  type GrantSessions,
  type Headroom,
  type IdentityGrant,
  type PickerModel as WholePickerModel,
  type Pool,
  type StatuslineLayer,
  type ToolLogins,
} from "../../wasm/schemas.js";
import type { ConfigReader } from "./configReader";

/**
 * The parts of a configuration file that other schemas embed and other code checks on their own (a pool, an anchor, a credential source): each is read by the generated schema of the file that holds it, so a rule is written once, in the Rust type, and a between-field rule of the file applies to the part as it does inside the file.
 *
 * A part is placed in the smallest document that is valid around it, read as the file's schema reads it, and picked back out; an issue is reported at the path inside the part.
 */

/** The name and credential a minimal valid document around a part holds. */
const NAME = "fragment";
const ENV_SOURCE = { env: "AGENT_SHIM_FRAGMENT" };
const PROVIDER_CREDENTIAL = { sources: [ENV_SOURCE] };

/** The value a reader returned for the part, or the invariant failure that the minimal document did not hold it. */
function present<Part>(part: Part | undefined): Part {
  if (part === undefined) {
    throw new Error("a fragment's minimal document did not return the part it was built around");
  }
  return part;
}

/**
 * A Zod schema for a part of a file: the part is wrapped in a minimal valid document, read by the file's schema, and picked out of what it returns (so defaults the file applies are applied to the part too).
 *
 * `at` is the path of the part inside the wrapped document, which is stripped from the paths of the issues the reader reports.
 */
function fragment<Whole, Part>(
  reader: Readonly<ConfigReader<Whole>>,
  wrap: (part: unknown) => unknown,
  at: readonly string[],
  pick: (whole: Whole) => Part | undefined,
): z.ZodType<Part> {
  return z.unknown().transform((value, context) => {
    const parsed = reader.safeParse(wrap(value));
    if (parsed.success) {
      return present(pick(parsed.data));
    }
    for (const issue of parsed.error.issues) {
      const inside = at.every((step, position) => issue.path[position] === step);
      context.addIssue({ code: "custom", message: issue.message, path: inside ? issue.path.slice(at.length) : [] });
    }
    return z.NEVER;
  });
}

/** The statusline settings of one configuration layer, as the front door's schemas embed them: read by the generated schema of a layer, with the language kept as its canonical tag. */
export const StatuslineSettingsSchema = fragment(
  StatuslineLayerSchema,
  (settings) => settings,
  [],
  (settings): StatuslineLayer => settings,
);

/** Whether a document a part was placed in is read and returns the part under the key it was given. */
function refusesPart(read: Readonly<{ success: boolean }>, held: boolean): boolean {
  return !read.success || !held;
}

/** One credential source: any of the kinds a credential block lists, `command` included. */
export const CredentialSourceSchema = fragment(
  IdentitySchema,
  (source) => ({ name: NAME, credential: { sources: [source] } }),
  ["credential", "sources", "0"],
  (identity): WholeCredentialSource | undefined => identity.credential?.sources[0],
);
/** One place a credential comes from: the kinds a credential block lists. */
export type CredentialSource = WholeCredentialSource;

/**
 * `CredentialSourceSchema` without the `command` kind, the sources a caller that is not at the machine's own command line may set: a `command` source runs an argv as the user at every launch, so accepting one from a network caller would be remote code execution.
 */
export const RemoteCredentialSourceSchema = CredentialSourceSchema.refine((source) => !("command" in source), {
  message: "a command credential source is not accepted from this caller",
});

/** The cache on a credential block: how long a resolved token is kept, and where. */
export const CredentialCacheSchema = fragment(
  IdentitySchema,
  (cache) => ({ name: NAME, credential: { sources: [ENV_SOURCE], cache } }),
  ["credential", "cache"],
  (identity): WholeCredentialCache | undefined => identity.credential?.cache,
);
/** The cache on a credential block: how long a resolved token is kept, and where. */
export type CredentialCache = WholeCredentialCache;

/** An identity's display label: free text drawn beside its name, never used to look the identity up, read by the generated schema of an identity. */
export const IdentityLabelSchema = fragment(
  IdentitySchema,
  (label) => ({ name: NAME, label }),
  ["label"],
  (identity): string | undefined => identity.label,
);

/** A wall-clock time on some weekdays at which an identity should have a five-hour window open. */
export const AnchorSchema = fragment(
  IdentitySchema,
  (anchor) => ({ name: NAME, anchors: [anchor] }),
  ["anchors", "0"],
  (identity): WholeAnchor | undefined => identity.anchors?.[0],
);
/** A wall-clock time on some weekdays at which an identity should have a five-hour window open. */
export type Anchor = WholeAnchor;

/** One grant on a lending identity. */
export const IdentityGrantSchema = fragment(
  IdentitySchema,
  (grant) => ({ name: NAME, grants: [grant] }),
  ["grants", "0"],
  (identity): IdentityGrant | undefined => identity.grants?.[0],
);

/** The sessions a grant covers. */
export const GrantSessionsSchema = fragment(
  IdentitySchema,
  (sessions) => ({ name: NAME, grants: [{ to: NAME, features: ["remote-control"], sessions }] }),
  ["grants", "0", "sessions"],
  (identity): GrantSessions | undefined => identity.grants?.[0]?.sessions,
);

/** Which lender serves each server-tool surface an identity borrows. */
export const ToolLoginsSchema = fragment(
  IdentitySchema,
  (toolLogins) => ({ name: NAME, toolLogins }),
  ["toolLogins"],
  (identity): ToolLogins | undefined => identity.toolLogins,
);

/** A pool of identities, with the rules between its fields the global configuration applies. */
export const PoolSchema = fragment(
  GlobalConfigSchema,
  (pool) => ({ pools: { [NAME]: pool } }),
  ["pools", NAME],
  (config): Pool | undefined => config.pools?.[NAME],
);

/** The members a pool lists: identities, or `pool:<name>` to nest another pool, each with an optional `when`. */
export const PoolMembersSchema = fragment(
  GlobalConfigSchema,
  (identities) => ({ pools: { [NAME]: { identities } } }),
  ["pools", NAME, "identities"],
  (config): Pool["identities"] | undefined => config.pools?.[NAME]?.identities,
);

/** The headroom block of the global configuration, with the rules between its fields. */
export const HeadroomGlobalConfigSchema = fragment(
  GlobalConfigSchema,
  (headroom) => ({ headroom }),
  ["headroom"],
  (config): Headroom | undefined => config.headroom,
);
/** The headroom block of the global configuration. */
export type HeadroomGlobalConfig = Headroom;

/** A model a provider lists in the `/model` picker beside the ones its tiers name. */
export const PickerModelSchema = fragment(
  ProviderSchema,
  (model) => ({ kind: "codex", displayName: NAME, credential: PROVIDER_CREDENTIAL, pickerModels: [model] }),
  ["pickerModels", "0"],
  (provider): WholePickerModel | undefined => ("pickerModels" in provider ? provider.pickerModels?.[0] : undefined),
);

/** An http provider's catalogue: where its models are listed from. */
export const ProviderCatalogueSchema = fragment(
  ProviderSchema,
  (catalogue) => ({ displayName: NAME, baseUrl: "https://example.com", credential: PROVIDER_CREDENTIAL, catalogue }),
  ["catalogue"],
  (provider): Catalogue | undefined => ("catalogue" in provider ? provider.catalogue : undefined),
);
/** An http provider's catalogue: where its models are listed from. */
export type ProviderCatalogue = Catalogue;

/** A codex provider's own settings. */
export const CodexProviderConfigSchema = fragment(
  ProviderSchema,
  (codex) => ({ kind: "codex", displayName: NAME, credential: PROVIDER_CREDENTIAL, codex }),
  ["codex"],
  (provider): CodexConfig | undefined => ("codex" in provider ? provider.codex : undefined),
);
/** A codex provider's own settings. */
export type CodexProviderConfig = CodexConfig;

/** An antigravity provider's own settings. */
export const AntigravityProviderConfigSchema = fragment(
  ProviderSchema,
  (antigravity) => ({ kind: "antigravity", displayName: NAME, credential: PROVIDER_CREDENTIAL, antigravity }),
  ["antigravity"],
  (provider): AntigravityConfig | undefined => ("antigravity" in provider ? provider.antigravity : undefined),
);
/** An antigravity provider's own settings. */
export type AntigravityProviderConfig = AntigravityConfig;
/** A model a provider lists in the `/model` picker. */
export type PickerModel = WholePickerModel;

/** The smallest valid pool, which a name or a percentage is checked inside. */
const MINIMAL_POOL = { identities: ["a"] };

/** A pool's own name: the identity alphabet minus `@`, since a pool is never an email address. The rule is the pattern of the global configuration's `pools` keys. */
export const PoolNameSchema = z.string().superRefine((name, context) => {
  const read = GlobalConfigSchema.safeParse({ pools: { [name]: MINIMAL_POOL } });
  if (refusesPart(read, read.success && Object.hasOwn(read.data.pools ?? {}, name))) {
    context.addIssue({ code: "custom", message: "is not a valid pool name" });
  }
});

/** What a directory rule, a portable config or the active-identity file may name: a concrete identity, or `pool:<name>`. The rule is the identity field of a directory rule. */
export const IdentitySelectorSchema = z.string().superRefine((selector, context) => {
  const read = DirectoryRulesSchema.safeParse({ rules: [{ path: "/fragment", identity: selector }] });
  if (refusesPart(read, read.success && read.data.rules[0]?.identity === selector)) {
    context.addIssue({ code: "custom", message: "is not a valid identity selector" });
  }
});

/** The share of a quota window at which a pool compacts a session before its limit: a whole percentage. The rule is the pool's `compactAtUtilisation`. */
export const CompactAtUtilisationSchema = z.number().superRefine((percent, context) => {
  const read = GlobalConfigSchema.safeParse({
    pools: { [NAME]: { ...MINIMAL_POOL, resumeOnLimit: true, compactBeforeLimit: true, compactAtUtilisation: percent } },
  });
  if (refusesPart(read, read.success && read.data.pools?.[NAME]?.compactAtUtilisation === percent)) {
    context.addIssue({ code: "custom", message: "is not a whole percentage from 1 to 100" });
  }
});
