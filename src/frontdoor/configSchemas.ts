import { z } from "zod";

import { CREDENTIAL_TARGETS, DURATION_RE, POOL_PREFERENCES, PROVIDER_CREDENTIAL_TARGETS, PROVIDER_KINDS } from "../config/schema";
import { AnchorSchema, CodexProviderConfigSchema, IdentityGrantSchema, ToolLoginsSchema, CredentialCacheSchema, CompactAtUtilisationSchema, PoolSchema, RemoteCredentialSourceSchema } from "../config/fragments";
import { ConfigProfileSchema, DirectoryRuleSchema, type ConfigProfile, type DirectoryRule } from "../../wasm/schemas.js";
import { IdentityLabelSchema } from "../config/fragments";
import { KEEP_KEYCHAIN_LOGIN_DESCRIPTION } from "../keychainLogin";
import { STATUSLINE_EXTRA_GROUP } from "../config/statusline";
import { TOOL_SURFACES } from "../toolLogins";

/**
 * The Zod schemas of the door's configuration-management procedures: the inputs `config.identity.*`, `config.profile.*`, `config.pool.*`, `config.provider.*` and `config.rule.*` accept and the stored objects they answer with, one shape each so the API's contract and the stores it writes through validate against the same definitions.
 *
 * Four rules shape the inputs. A credential source of the `command` kind is not accepted (`RemoteCredentialSourceSchema`), because it runs a program as the user at every launch. A provider's `env` block is not accepted, because an entry such as `NODE_OPTIONS` or `PATH` changes what code a launch runs. A statusline patch may not set the `extra` group, whose `command` likewise runs a program as the user at every launch. And a removal states `confirm: true`, the API's form of the CLI's `--yes`.
 */

/** The confirmation a removal carries, the API's form of `--yes`: a removal that omits it or states `false` is refused rather than defaulted, so deleting is always something the caller said. */
const RemovalConfirmationSchema = z.boolean();

/** A credential block as a write supplies it: the ordered sources (set as a whole, since their order is their meaning), where the token goes, and the cache. `false` for `cache` removes it; an object enables it with the `ttl` and `store` it names, merged over any existing block. */
const CredentialWriteSchema = <Target extends readonly [string, ...string[]]>(targets: Target) =>
  z.strictObject({
    sources: z.array(RemoteCredentialSourceSchema).min(1).optional(),
    target: z.enum(targets).optional(),
    cache: z.union([z.literal(false), CredentialCacheSchema]).optional(),
  });

/** A credential block as every response reports it: the effective target, each source's kind and its identifying detail, in order, and the cache setting. Never a value: a `literal` source reports only its kind. */
export const CredentialSummarySchema = z.strictObject({
  target: z.enum(CREDENTIAL_TARGETS),
  sources: z.readonly(z.array(
    z.discriminatedUnion("kind", [
      z.strictObject({ kind: z.literal("env"), variable: z.string() }),
      z.strictObject({ kind: z.literal("file"), path: z.string() }),
      z.strictObject({ kind: z.literal("command"), program: z.string() }),
      z.strictObject({ kind: z.literal("op"), reference: z.string() }),
      z.strictObject({ kind: z.literal("keychain"), service: z.string(), account: z.string().optional() }),
      z.strictObject({ kind: z.literal("literal") }),
    ]),
  )),
  cache: CredentialCacheSchema.optional(),
});

/** The shape a management procedure answers with when it leaves nothing stored to report (a removal, a selection): what it did, to which noun and name. The `--json` object of the CLI's mutating verbs, so a consumer reads one result shape from either surface. */
const mutationOutput = <Kind extends string, Action extends "removed" | "selected">(kind: Kind, action: Action) =>
  z.strictObject({ action: z.literal(action), kind: z.literal(kind), name: z.string() });

/** The same shape for a creation or update, carrying the stored object after the change. */
const storedMutationOutput = <Kind extends string, Action extends "created" | "updated", Value extends z.ZodType>(kind: Kind, action: Action, value: Value) =>
  z.strictObject({ action: z.literal(action), kind: z.literal(kind), name: z.string(), value });

/** One identity as a write reports it. The stored credential block is reported as its summary, never its sources' values. */
const IdentityValueSchema = z.strictObject({
  agent: z.enum(["claude", "codex"]).optional(),
  name: z.string(),
  label: z.string().optional(),
  defaultConfigProfile: z.string().optional(),
  provider: z.string().optional(),
  allowAmbientCredential: z.boolean(),
  credential: CredentialSummarySchema.optional(),
  anchors: z.array(AnchorSchema).optional(),
  /** Read only here: a grant is made and revoked from the command line alone, so a program driving the door cannot widen what it may reach. */
  grants: z.array(IdentityGrantSchema).optional(),
  toolLogins: ToolLoginsSchema.optional(),
});

/** One configuration profile as a write reports it: the file's own content, less its editor-only `$schema` pointer. */
const ProfileValueSchema = z.custom<Omit<ConfigProfile, "$schema">>((value) => typeof value === "object" && value !== null && !("$schema" in value) && ConfigProfileSchema.safeParse(value).success);

/** One directory rule as a write reports it: read as the rules file reads each of its rules. */
const DirectoryRuleValueSchema = z.custom<DirectoryRule>((value) => DirectoryRuleSchema.safeParse(value).success);

/** One provider as a write reports it: its name, kind and display name, the endpoint it fronts, its credential block summarised, and its extra environment entries. */
const ProviderValueSchema = z.strictObject({
  name: z.string(),
  kind: z.enum(PROVIDER_KINDS),
  displayName: z.string(),
  baseUrl: z.string().optional(),
  codex: CodexProviderConfigSchema.optional(),
  credential: CredentialSummarySchema.optional(),
  env: z.record(z.string(), z.string()).optional(),
});

/** The input of the procedures that act on one named identity, profile or pool and take nothing else (`add` for an identity, `use` for each). The stores' own naming rules refuse a malformed name with the rule it broke. */
export const ConfigNameInputSchema = z.strictObject({ name: z.string().min(1) });

/** The input of `config.identity.add`: the name, and `keepKeychainLogin`, the API's form of `identity add --keep-keychain-login`: the caller's statement that a login the macOS Keychain holds for the identity's directory is wanted, which is otherwise refused because the new identity would start signed in as that account. */
export const ConfigIdentityAddInputSchema = z.strictObject({ name: z.string().min(1), keepKeychainLogin: z.boolean().optional().describe(KEEP_KEYCHAIN_LOGIN_DESCRIPTION) });

export const ConfigIdentityAddOutputSchema = storedMutationOutput("identity", "created", IdentityValueSchema);

/** `defaultConfigProfile: false` clears it; `credential: false` removes the credential block, returning the identity to its stored login. At least one field must be present. */
export const ConfigIdentitySetInputSchema = z.strictObject({
  name: z.string().min(1),
  /** The identity's display label; `false` clears it. */
  label: z.union([IdentityLabelSchema, z.literal(false)]).optional(),
  defaultConfigProfile: z.union([z.string().min(1), z.literal(false)]).optional(),
  /** The provider the identity exists for; `false` clears it. */
  provider: z.union([z.string().min(1), z.literal(false)]).optional(),
  allowAmbientCredential: z.boolean().optional(),
  credential: z.union([z.literal(false), CredentialWriteSchema(CREDENTIAL_TARGETS)]).optional(),
  /** `false` removes the anchors; a list replaces them. */
  anchors: z.union([z.literal(false), z.array(AnchorSchema).min(1)]).optional(),
  /** Each assignment replaces whatever that surface already named. */
  toolLogin: z.array(z.strictObject({ surface: z.enum(TOOL_SURFACES), lender: z.string().min(1) })).optional(),
  /** Surfaces to return to the identity's own login. */
  clearToolLogin: z.array(z.enum(TOOL_SURFACES)).optional(),
});
export const ConfigIdentitySetOutputSchema = storedMutationOutput("identity", "updated", IdentityValueSchema);

export const ConfigIdentityRemoveInputSchema = z.strictObject({ name: z.string().min(1), confirm: RemovalConfirmationSchema });
export const ConfigIdentityRemoveOutputSchema = mutationOutput("identity", "removed");

/**
 * The statusline settings a config write through the API may set: any dotted key except the `extra` group. The extra segment's command runs a program the caller chooses with the person's privileges at every refresh, so a delegated writer (an MCP agent or the web client with the writes grant) must not be able to store one in a profile; the person sets it in their own files, the same boundary the project-file refusal in `schema.ts` draws. The refusal is on setting, not unsetting: removing an extra command through the API is safe, because it takes a program away.
 */
const ConfigStatuslineSetSchema = z.record(z.string(), z.unknown()).superRefine((settings, context) => {
  for (const key of Object.keys(settings)) {
    if (key === STATUSLINE_EXTRA_GROUP || key.startsWith(`${STATUSLINE_EXTRA_GROUP}.`)) {
      context.addIssue({ code: "custom", path: [key], message: `a config write through the API cannot set "${key}": the extra segment's command runs a program, so only your own configuration (the global config, a profile you edit yourself, a directory rule or a command-line assignment) may set it` });
    }
  }
});

export const ConfigIdentityUseOutputSchema = mutationOutput("identity", "selected");

export const ConfigProfileAddInputSchema = z.strictObject({
  name: z.string().min(1),
  extends: z.array(z.string().min(1)).optional(),
  description: z.string().optional(),
});
export const ConfigProfileAddOutputSchema = storedMutationOutput("profile", "created", ProfileValueSchema);

/** `category` and `entry` merge toggles into the profile's own maps; `extends` replaces the list (`false` clears it); `description` replaces the text (`false` clears it); `launch` merges the launch settings, each `provider` and `claudeVersion` clearable with `false`. At least one field must be present. */
export const ConfigProfileSetInputSchema = z.strictObject({
  name: z.string().min(1),
  category: z.record(z.string(), z.boolean()).optional(),
  entry: z.record(z.string(), z.boolean()).optional(),
  extends: z.union([z.array(z.string().min(1)), z.literal(false)]).optional(),
  description: z.union([z.string(), z.literal(false)]).optional(),
  launch: z
    .strictObject({
      skipPermissions: z.boolean().optional(),
      remoteControl: z.boolean().optional(),
      headroom: z.boolean().optional(),
      trackUsage: z.boolean().optional(),
      provider: z.union([z.string().min(1), z.literal(false)]).optional(),
      claudeVersion: z.union([z.string().min(1), z.literal(false)]).optional(),
      delay: z.union([z.string().regex(DURATION_RE), z.literal(false)]).optional(),
      pause: z.boolean().optional(),
      explain: z.boolean().optional(),
      proxyBypass: z.union([z.array(z.string().min(1)), z.literal(false)]).optional(),
      statusline: z
        .strictObject({
          set: ConfigStatuslineSetSchema.optional(),
          unset: z.array(z.string()).optional(),
        })
        .optional(),
    })
    .optional(),
});
export const ConfigProfileSetOutputSchema = storedMutationOutput("profile", "updated", ProfileValueSchema);

export const ConfigProfileRemoveInputSchema = z.strictObject({ name: z.string().min(1), confirm: RemovalConfirmationSchema });
export const ConfigProfileRemoveOutputSchema = mutationOutput("profile", "removed");

export const ConfigProfileUseOutputSchema = mutationOutput("profile", "selected");

/** A pool's members are identity names or `pool:<name>` selectors; an existing member's condition is kept by `set` when the list is not restated. */
const PoolMembersInputSchema = z.array(z.string().min(1)).min(1);

export const ConfigPoolAddInputSchema = z.strictObject({
  name: z.string().min(1),
  identities: PoolMembersInputSchema,
  preference: z.enum(POOL_PREFERENCES).optional(),
  resumeOnLimit: z.boolean().optional(),
  compactBeforeLimit: z.boolean().optional(),
  compactAtUtilisation: CompactAtUtilisationSchema.optional(),
});
export const ConfigPoolAddOutputSchema = storedMutationOutput("pool", "created", PoolSchema);

/** `identities` replaces the full member list; `preference: false` clears it back to the default, score; `resumeOnLimit` and `compactBeforeLimit` switch resuming on a spent quota and compacting before it on or off; `compactAtUtilisation: false` clears the threshold. At least one field must be present. */
export const ConfigPoolSetInputSchema = z.strictObject({
  name: z.string().min(1),
  identities: PoolMembersInputSchema.optional(),
  preference: z.union([z.enum(POOL_PREFERENCES), z.literal(false)]).optional(),
  resumeOnLimit: z.boolean().optional(),
  compactBeforeLimit: z.boolean().optional(),
  compactAtUtilisation: z.union([CompactAtUtilisationSchema, z.literal(false)]).optional(),
});
export const ConfigPoolSetOutputSchema = storedMutationOutput("pool", "updated", PoolSchema);

export const ConfigPoolRemoveInputSchema = z.strictObject({ name: z.string().min(1), confirm: RemovalConfirmationSchema });
export const ConfigPoolRemoveOutputSchema = mutationOutput("pool", "removed");

export const ConfigPoolUseOutputSchema = mutationOutput("pool", "selected");

/** A new provider: an `http` one names `baseUrl`, a `codex` one names none and may carry `codex` settings. `env` is deliberately absent: set it from the CLI. */
export const ConfigProviderAddInputSchema = z.strictObject({
  name: z.string().min(1),
  kind: z.enum(PROVIDER_KINDS).optional(),
  displayName: z.string().min(1),
  baseUrl: z.string().min(1).optional(),
  credential: CredentialWriteSchema(PROVIDER_CREDENTIAL_TARGETS).required({ sources: true }),
  codex: CodexProviderConfigSchema.optional(),
});
export const ConfigProviderAddOutputSchema = storedMutationOutput("provider", "created", ProviderValueSchema);

/** The fields to change; `credential.sources` replaces the whole ordered list, `codex.models` entries merge per tier. At least one field must be present. */
export const ConfigProviderSetInputSchema = z.strictObject({
  name: z.string().min(1),
  displayName: z.string().min(1).optional(),
  baseUrl: z.string().min(1).optional(),
  credential: CredentialWriteSchema(PROVIDER_CREDENTIAL_TARGETS).optional(),
  codex: CodexProviderConfigSchema.optional(),
});
export const ConfigProviderSetOutputSchema = storedMutationOutput("provider", "updated", ProviderValueSchema);

export const ConfigProviderRemoveInputSchema = z.strictObject({ name: z.string().min(1), confirm: RemovalConfirmationSchema });
export const ConfigProviderRemoveOutputSchema = mutationOutput("provider", "removed");

/** A rule's `name` in a response is its path, as the CLI reports it. */
export const ConfigRuleAddInputSchema = z.strictObject({
  path: z.string().min(1),
  configProfile: z.string().min(1).optional(),
  identity: z.string().min(1).optional(),
});
export const ConfigRuleAddOutputSchema = storedMutationOutput("rule", "created", DirectoryRuleValueSchema);

/** `configProfile` and `identity` each replace the rule's target, `false` stops pinning it. At least one field must be present. */
export const ConfigRuleSetInputSchema = z.strictObject({
  path: z.string().min(1),
  configProfile: z.union([z.string().min(1), z.literal(false)]).optional(),
  identity: z.union([z.string().min(1), z.literal(false)]).optional(),
});
export const ConfigRuleSetOutputSchema = storedMutationOutput("rule", "updated", DirectoryRuleValueSchema);

export const ConfigRuleRemoveInputSchema = z.strictObject({ path: z.string().min(1), confirm: RemovalConfirmationSchema });
export const ConfigRuleRemoveOutputSchema = mutationOutput("rule", "removed");

/** The scope a route override is set in: `global`, or one session, identity or provider by name, as the CLI's `--session`, `--identity` and `--provider` say. */
const RouteScopeInputSchema = z.union([
  z.strictObject({ kind: z.literal("global") }),
  z.strictObject({ kind: z.enum(["session", "identity", "provider"]), name: z.string().min(1) }),
]);

/** One route override: a Claude model name or class in one scope, routed to a target name. */
export const ConfigRouteSetInputSchema = z.strictObject({ scope: RouteScopeInputSchema, model: z.string().min(1), target: z.string().min(1) });
export const ConfigRouteSetOutputSchema = storedMutationOutput("route", "updated", z.strictObject({ scope: z.string(), model: z.string(), target: z.string() }));

/** Removing an override states its confirmation, as every removal does (the API's form of `route remove --yes`). */
export const ConfigRouteRemoveInputSchema = z.strictObject({ scope: RouteScopeInputSchema, model: z.string().min(1), confirm: RemovalConfirmationSchema });
/** A route override's removal: `name` is the key as `route set` stores it, and `removed` each key the file held, as stored, which a hand edit may have spelt in more than one case. */
export const ConfigRouteRemoveOutputSchema = z.strictObject({ action: z.literal("removed"), kind: z.literal("route"), name: z.string(), removed: z.array(z.string()) });
