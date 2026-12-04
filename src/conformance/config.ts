import { FileNameSchema, isFileName, isStoredName, profileFilePath, providerFilePath, requireNewProviderName, StoredNameSchema } from "../config/names";
import { CategoryMapSchema, ConfigProfileSchema, DirectoryRulesSchema, EntriesSchema, GlobalConfigSchema, IdentitySchema, PortableConfigSchema } from "../config/schema";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { captureEntryOrder, captureRuleEntryOrders, ConfigFileNotJsonError, cosmiconfigReader } from "../config/load";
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
      value = cosmiconfigReader()(file);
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
export const configTable: CaseTable = {
  isFileName: (name) => isFileName(text(name)),
  isStoredName: (name) => isStoredName(text(name)),
  "FileNameSchema.accepts": (name) => FileNameSchema.safeParse(name).success,
  "StoredNameSchema.accepts": (name) => StoredNameSchema.safeParse(name).success,
  "CategoryMapSchema.parse": (value) => {
    const result = CategoryMapSchema.safeParse(value);
    const read: unknown = result.success ? JSON.parse(JSON.stringify({ data: result.data })) : { refused: true };
    return read;
  },
  "EntriesSchema.accepts": (value) => EntriesSchema.safeParse(value).success,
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
  isInvokedAsClaude: (name) => isInvokedAsClaude(text(name)),
  readConfigText: (contents) => readConfigText(text(contents)),
  profileFilePath: (directory, name, from) => profileFilePath(text(directory), text(name), optionalText(from)),
  providerFilePath: (directory, name, from) => providerFilePath(text(directory), text(name), optionalText(from)),
  requireNewProviderName: (name) => {
    requireNewProviderName(text(name));
  },
};
