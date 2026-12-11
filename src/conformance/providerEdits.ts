import { z } from "zod";

import { PROVIDER_CREDENTIAL_TARGETS, PROVIDER_KINDS, SERVER_TOOLS_MODES, TOOL_REFERENCES_MODES } from "../config/schema";
import { AntigravityProviderConfigSchema, CodexProviderConfigSchema, CredentialCacheSchema, CredentialSourceSchema, PickerModelSchema, ProviderCatalogueSchema } from "../config/fragments";
import { ProviderSchema } from "../../wasm/schemas.js";
import { addProviderCandidate, updateProviderCandidate } from "../providersStore";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

function attempt(build: () => unknown): unknown {
  try {
    const candidate: unknown = JSON.parse(JSON.stringify(build()));
    return candidate;
  } catch (error) {
    return { refused: error instanceof Error ? error.message : "refused" };
  }
}

const AddSchema = z.strictObject({
  kind: z.enum(PROVIDER_KINDS).optional(),
  displayName: z.string(),
  baseUrl: z.string().optional(),
  sources: z.array(CredentialSourceSchema),
  target: z.enum(PROVIDER_CREDENTIAL_TARGETS).optional(),
  env: z.record(z.string(), z.string()).optional(),
  pickerModels: z.array(PickerModelSchema).optional(),
  catalogue: ProviderCatalogueSchema.optional(),
  connectTimeoutMs: z.number().optional(),
  serverTools: z.enum(SERVER_TOOLS_MODES).optional(),
  toolReferences: z.enum(TOOL_REFERENCES_MODES).optional(),
  codex: CodexProviderConfigSchema.optional(),
  antigravity: AntigravityProviderConfigSchema.optional(),
});

const UpdateSchema = z.strictObject({
  displayName: z.string().optional(),
  baseUrl: z.string().optional(),
  sources: z.array(CredentialSourceSchema).optional(),
  target: z.enum(PROVIDER_CREDENTIAL_TARGETS).optional(),
  cache: z.union([CredentialCacheSchema, z.literal(false)]).optional(),
  env: z.record(z.string(), z.string()).optional(),
  unsetEnv: z.array(z.string()).optional(),
  pickerModels: z.array(PickerModelSchema).optional(),
  unsetPickerModels: z.array(z.string()).optional(),
  catalogue: z.union([ProviderCatalogueSchema, z.literal(false)]).optional(),
  connectTimeoutMs: z.union([z.number(), z.literal(false)]).optional(),
  serverTools: z.enum(SERVER_TOOLS_MODES).optional(),
  toolReferences: z.enum(TOOL_REFERENCES_MODES).optional(),
  codex: CodexProviderConfigSchema.optional(),
  antigravity: AntigravityProviderConfigSchema.optional(),
});

/** The definitions `provider add` and `provider update` build before they are validated, as the corpus calls them. */
export const providerEditsTable: CaseTable = {
  addProviderCandidate: (input) => attempt(() => addProviderCandidate(AddSchema.parse(input))),
  updateProviderCandidate: (existing, name, input) => attempt(() => updateProviderCandidate(ProviderSchema.parse(existing), text(name), UpdateSchema.parse(input))),
};
