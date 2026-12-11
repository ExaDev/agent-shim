import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { z } from "zod";

import {
  CategoryClassificationOverlaySchema,
  CategoryClassificationSchema,
  CategoryMapSchema,
  ConfigParseError,
  ConfigProfileSchema,
  DirectoryRulesSchema,
  GlobalConfigSchema,
  IdentitySchema,
  PortableConfigSchema,
  ProviderSchema,
  type AgentShimSchema,
} from "../../wasm/schemas.js";

const SCHEMA_SUFFIX = "Schema";

/** The generated schema objects by the name of their export, which is the name of the schema followed by `Schema`. */
const exported: readonly (readonly [string, AgentShimSchema<unknown>])[] = [
  ["CategoryClassificationOverlaySchema", CategoryClassificationOverlaySchema],
  ["CategoryClassificationSchema", CategoryClassificationSchema],
  ["CategoryMapSchema", CategoryMapSchema],
  ["ConfigProfileSchema", ConfigProfileSchema],
  ["DirectoryRulesSchema", DirectoryRulesSchema],
  ["GlobalConfigSchema", GlobalConfigSchema],
  ["IdentitySchema", IdentitySchema],
  ["PortableConfigSchema", PortableConfigSchema],
  ["ProviderSchema", ProviderSchema],
];

/** A document the schema called `name` accepts, and one it refuses at a place the test names. */
const DOCUMENTS: Readonly<Record<string, { readonly valid: unknown; readonly refused: unknown; readonly at: readonly string[] }>> = {
  CategoryClassificationOverlaySchema: { valid: {}, refused: { secret: 3 }, at: ["secret"] },
  CategoryClassificationSchema: { valid: { secret: [], runtime: [], history: [], knowledge: [], settings: [] }, refused: { secret: 3, runtime: [], history: [], knowledge: [], settings: [] }, at: ["secret"] },
  CategoryMapSchema: { valid: { runtime: true }, refused: { runtime: 3 }, at: ["runtime"] },
  ConfigProfileSchema: { valid: { description: "a profile" }, refused: { description: 3 }, at: ["description"] },
  DirectoryRulesSchema: { valid: { rules: [] }, refused: { rules: 3 }, at: ["rules"] },
  GlobalConfigSchema: { valid: {}, refused: { pools: 3 }, at: ["pools"] },
  IdentitySchema: { valid: { name: "work" }, refused: { name: 3 }, at: ["name"] },
  PortableConfigSchema: { valid: {}, refused: { extends: 3 }, at: ["extends"] },
  ProviderSchema: { valid: { kind: "router", displayName: "R" }, refused: { kind: 3 }, at: ["kind"] },
};

describe("the generated configuration schemas", () => {
  it("has a document for every schema listed, and lists a schema for every document", () => {
    expect(exported.map(([name]) => name).sort()).toEqual(Object.keys(DOCUMENTS).sort());
  });

  it("gives back the keys of a document in the order it wrote them, which is what orders the entries of a file", () => {
    const entries = { "knowledge/zeta": true, "knowledge/alpha": false, "history/middle": true };
    const parsed = ConfigProfileSchema.parse({ entries, description: "d" });
    expect(Object.keys(parsed.entries ?? {})).toEqual(Object.keys(entries));
    expect(Object.keys(IdentitySchema.parse({ name: "work", label: "Work" }))).toEqual(["name", "label", "allowAmbientCredential"]);
  });

  it("tells a key a closed object does not know apart from every other refusal, and says what is wrong", () => {
    const unknownKey = IdentitySchema.safeParse({ name: "work", extra: 1 });
    expect(unknownKey.success).toBe(false);
    expect(unknownKey.success ? [] : unknownKey.error.issues.map((found) => ({ path: found.path, kind: found.kind }))).toEqual([{ path: ["extra"], kind: "unexpectedProperty" }]);

    const wrongType = IdentitySchema.safeParse({ name: 3 });
    expect(wrongType.success).toBe(false);
    const [issue] = wrongType.success ? [] : wrongType.error.issues;
    expect(issue?.kind).toBe("other");
    expect(issue?.message).not.toBe("");
  });

  describe.each(exported)("%s", (name, schema) => {
    const documents = DOCUMENTS[name];

    it("reads a valid document the same way through validate, safeParse and parse", () => {
      const validated = schema["~standard"].validate(documents?.valid);
      const parsed = schema.safeParse(documents?.valid);
      expect(parsed.success).toBe(true);
      expect(validated).toEqual({ value: parsed.success ? parsed.data : undefined });
      expect(schema.parse(documents?.valid)).toEqual(parsed.success ? parsed.data : undefined);
    });

    it("refuses a document at the place it is wrong, and parse throws what safeParse reports", () => {
      const parsed = schema.safeParse(documents?.refused);
      expect(parsed.success).toBe(false);
      const issues = parsed.success ? [] : parsed.error.issues;
      expect(issues.map((issue) => issue.path)).toContainEqual(documents?.at);
      expect(() => schema.parse(documents?.refused)).toThrow(ConfigParseError);
      expect(schema["~standard"].validate(documents?.refused)).toEqual({ issues });
    });

    it("carries the JSON Schema the repository publishes under its name", () => {
      const published = z.record(z.string(), z.unknown()).parse(JSON.parse(fs.readFileSync(path.join(__dirname, "..", "..", "schema", `${name.slice(0, -SCHEMA_SUFFIX.length)}.schema.json`), "utf8")));
      // The published file names the address it is served at; the generated schema is not served anywhere, so it has no `$id`.
      expect(schema.jsonSchema).toEqual({ ...published, $id: undefined });
    });
  });
});
