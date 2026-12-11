import { z } from "zod";

import categoriesDefaultJson from "../config/categories.default.json";
import { classifyEntries } from "../config/classify";
import { FileNameSchema, profileFilePath, providerFilePath, requireNewProviderName, StoredNameSchema } from "../config/names";
import { CategoryClassificationOverlaySchema, CategoryClassificationSchema, CategoryMapSchema, ConfigProfileSchema, DirectoryRulesSchema, GlobalConfigSchema, IdentitySchema, PortableConfigSchema, ProviderSchema, validateDocument } from "../../wasm/schemas.js";
import { isFileName, isStoredName } from "../wasm";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { captureEntryOrder, captureRuleEntryOrders, ConfigFileNotJsonError, jsonFileReader } from "../config/load";
import { describeIgnoredKeys, noteIgnoredKeys, restoreIgnoredKeys, type IgnoredKeys } from "../config/unrecognisedKeys";
import { aliasLegacyEnv, aliasLegacyWireHeaders } from "../legacy";
import { isInvokedAsClaude } from "../claudeShim";
import { environment, optionalText, text } from "./args";

/** What the configuration reader makes of the exact text of a file: nothing, the reason it is not JSON, or the value it holds with the order its entries were written in. */
function readConfigText(contents: string): unknown {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "agent-shim-config-read-"));
  try {
    const file = path.join(directory, "config.json");
    fs.writeFileSync(file, contents);
    let value: unknown;
    try {
      value = jsonFileReader()(file);
    } catch (error) {
      if (error instanceof ConfigFileNotJsonError) {
        return { notJson: true };
      }
      throw error;
    }
    if (value === undefined) {
      return { absent: true };
    }
    const held: unknown = JSON.parse(JSON.stringify({ value, entryOrder: captureEntryOrder(value), ruleEntryOrders: captureRuleEntryOrders(value) }));
    return held;
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
}
import type { CaseTable } from "../../conformance/runner/run.mjs";

/** The functions of the configuration names (what a name may hold, and the file a name stands for), by the name a `function` case gives. */
function parseText(source: string): unknown {
  try {
    const parsed: unknown = JSON.parse(source);
    return parsed;
  } catch {
    return undefined;
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function pretty(value: unknown): string {
  return `${JSON.stringify(value, null, 2)}\n`;
}

function prettyOf(source: string): string | null {
  const parsed = parseText(source);
  return parsed === undefined ? null : pretty(parsed);
}

function ignoredOf(value: unknown): IgnoredKeys[] {
  return Array.isArray(value)
    ? value.filter(isPlainObject).map((entry) => ({
        path: Array.isArray(entry.path) ? entry.path.map(String) : [],
        keys: Array.isArray(entry.keys) ? entry.keys.map(String) : [],
        values: isPlainObject(entry.values) ? entry.values : {},
      }))
    : [];
}

/** What a case gives for the options of `classifyEntries`: `defaults`, the shipped map when absent, and a local `overlay`. */
function classificationOptionsOf(value: unknown): { readonly defaults: ReturnType<typeof CategoryClassificationSchema.parse>; readonly overlay?: ReturnType<typeof CategoryClassificationOverlaySchema.parse> } {
  const given = isPlainObject(value) ? value : {};
  const defaults = CategoryClassificationSchema.parse(given.defaults ?? categoriesDefaultJson);
  return given.overlay === undefined ? { defaults } : { defaults, overlay: CategoryClassificationOverlaySchema.parse(given.overlay) };
}

/** What a schema makes of a document, as a case records it: the value it returns, or the paths it refuses it at (each issue's path joined with dots, the root as the empty text, the set sorted), and never an issue's wording. */
function parseResultOf(schema: { readonly safeParse: (value: unknown) => { readonly success: true; readonly data: unknown } | { readonly success: false; readonly error: { readonly issues: readonly { readonly path: readonly string[] }[] } } }, value: unknown): unknown {
  const result = schema.safeParse(value);
  if (result.success) {
    const data: unknown = JSON.parse(JSON.stringify(result.data));
    return { ok: true, data };
  }
  return { ok: false, paths: [...new Set(result.error.issues.map((issue) => issue.path.map(String).join(".")))].sort() };
}

export const configTable: CaseTable = {
  "CategoryMapSchema.parseResult": (value) => parseResultOf(CategoryMapSchema, value),
  "EntriesSchema.parseResult": (value) => validateDocument("EntriesSchema", value),
  "CategoryClassificationSchema.parseResult": (value) => parseResultOf(CategoryClassificationSchema, value),
  "CategoryClassificationOverlaySchema.parseResult": (value) => parseResultOf(CategoryClassificationOverlaySchema, value),
  "ConfigProfileSchema.parseResult": (value) => parseResultOf(ConfigProfileSchema, value),
  "DirectoryRulesSchema.parseResult": (value) => parseResultOf(DirectoryRulesSchema, value),
  "GlobalConfigSchema.parseResult": (value) => parseResultOf(GlobalConfigSchema, value),
  "IdentitySchema.parseResult": (value) => parseResultOf(IdentitySchema, value),
  "PortableConfigSchema.parseResult": (value) => parseResultOf(PortableConfigSchema, value),
  "ProviderSchema.parseResult": (value) => parseResultOf(ProviderSchema, value),
  classifyEntries: (names, options) => {
    const result = classifyEntries(z.array(z.string()).parse(names), classificationOptionsOf(options));
    return { classification: [...result.classification], unclassified: result.unclassified };
  },
  isFileName: (name) => isFileName(text(name)),
  isStoredName: (name) => isStoredName(text(name)),
  "FileNameSchema.accepts": (name) => FileNameSchema.safeParse(name).success,
  "StoredNameSchema.accepts": (name) => StoredNameSchema.safeParse(name).success,
  "CategoryMapSchema.parse": (value) => {
    const result = CategoryMapSchema.safeParse(value);
    const read: unknown = result.success ? JSON.parse(JSON.stringify({ data: result.data })) : { refused: true };
    return read;
  },
  "EntriesSchema.accepts": (value) => (z.object({ ok: z.boolean() }).parse(validateDocument("EntriesSchema", value))).ok,
  "ConfigProfileSchema.accepts": (value) => ConfigProfileSchema.safeParse(value).success,
  "DirectoryRulesSchema.accepts": (value) => DirectoryRulesSchema.safeParse(value).success,
  "GlobalConfigSchema.accepts": (value) => GlobalConfigSchema.safeParse(value).success,
  "IdentitySchema.accepts": (value) => IdentitySchema.safeParse(value).success,
  "PortableConfigSchema.accepts": (value) => PortableConfigSchema.safeParse(value).success,
  aliasLegacyEnv: (env) => {
    const held = environment(env);
    const aliased = aliasLegacyEnv(held);
    const result: unknown = JSON.parse(JSON.stringify({ aliased, env: held }));
    return result;
  },
  aliasLegacyWireHeaders: (headers) => {
    const held: Record<string, string | string[]> = {};
    if (typeof headers === "object" && headers !== null && !Array.isArray(headers)) {
      for (const [name, value] of Object.entries(headers)) {
        held[name] = Array.isArray(value) ? value.map(text) : text(value);
      }
    }
    const result: unknown = JSON.parse(JSON.stringify(aliasLegacyWireHeaders(held)));
    return result;
  },
  rewritePretty: (source) => prettyOf(text(source)),
  mergePatchText: (existing, patch) => {
    const base = parseText(text(existing));
    const over = parseText(text(patch));
    return isPlainObject(base) && isPlainObject(over) ? pretty({ ...base, ...over }) : null;
  },
  restoreIgnoredText: (value, ignored) => {
    const file = "/corpus/restore-ignored.json";
    noteIgnoredKeys(file, ignoredOf(ignored));
    const parsed = parseText(text(value));
    const restored = parsed === undefined ? null : pretty(restoreIgnoredKeys(file, parsed));
    noteIgnoredKeys(file, []);
    return restored;
  },
  describeIgnoredKeys: (file, ignored) => describeIgnoredKeys(text(file), ignoredOf(ignored)),
  isInvokedAsClaude: (name) => isInvokedAsClaude(text(name)),
  readConfigText: (contents) => readConfigText(text(contents)),
  profileFilePath: (directory, name, from) => profileFilePath(text(directory), text(name), optionalText(from)),
  providerFilePath: (directory, name, from) => providerFilePath(text(directory), text(name), optionalText(from)),
  requireNewProviderName: (name) => {
    requireNewProviderName(text(name));
  },
};
