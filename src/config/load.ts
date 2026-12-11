import fs from "node:fs";

import { CliError } from "../cliError";
import type { ConfigIssue } from "../../wasm/schemas.js";
import type { ConfigReader } from "./configReader";
import { parseIgnoringUnrecognisedKeys, noteIgnoredKeys } from "./unrecognisedKeys";

/**
 * A configuration file that has been read, parsed, and validated.
 *
 * `entryOrder` and `ruleEntryOrders` capture each `entries` object's own key insertion order as an explicit ordinal array, taken from the *raw* parsed value before Zod ever sees it. This is not paranoia about JSON key ordering: `schema.parse()` returns a fresh deep clone, and relying on key order implicitly surviving that clone would make the resolver's same-layer source-order tie-break depend on an implementation detail of a third-party library. Capturing it explicitly at load time makes it data.
 */
export interface LoadedFile<T> {
  readonly filepath: string;
  readonly config: T;
  /** Key insertion order of the file's own top-level `entries` object; empty when the file has none. */
  readonly entryOrder: readonly string[];
  /** For a directory-rules file: the key insertion order of each rule's `entries` object, indexed the same as `rules[]`. Empty for every other file shape. */
  readonly ruleEntryOrders: readonly (readonly string[])[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Reads the key insertion order of `value.entries`, when `value` is an object carrying an `entries` object. */
export function captureEntryOrder(value: unknown): readonly string[] {
  if (!isRecord(value)) {
    return [];
  }
  const entries = value.entries;
  if (!isRecord(entries)) {
    return [];
  }
  return Object.keys(entries);
}

/** Reads the per-rule key insertion order of a directory-rules file's `rules[].entries` objects. */
export function captureRuleEntryOrders(value: unknown): readonly (readonly string[])[] {
  if (!isRecord(value)) {
    return [];
  }
  const rules = value.rules;
  if (!Array.isArray(rules)) {
    return [];
  }
  return rules.map((rule) => captureEntryOrder(rule));
}

/** Raised when a config file exists but fails Zod validation, so the caller can report the offending path alongside the issue list. */
export class ConfigValidationError extends CliError {
  constructor(
    readonly filepath: string,
    readonly issues: readonly ConfigIssue[],
  ) {
    const detail = issues.map((issue) => `  ${issue.path.join(".") || "(root)"}: ${issue.message}`).join("\n");
    super(`Invalid configuration in ${filepath}:\n${detail}`);
    this.name = "ConfigValidationError";
  }
}

/** Raised when a config file exists but is not JSON, which every file this project reads is. It names the file and says nothing of its text, which the parser's own message would quote either side of the failure, and which may be a secret. */
export class ConfigFileNotJsonError extends CliError {
  constructor(readonly filepath: string) {
    super(`${filepath} is not valid JSON.`);
    this.name = "ConfigFileNotJsonError";
  }
}

/** Injected reader for a single config file, so tests never touch a real filesystem. Returns undefined when the file does not exist. */
export type ConfigFileReader = (filepath: string) => unknown;

/**
 * Reads and parses one config file by exact path, returning undefined when it is missing, blank or holds `null`. A file that is not JSON, a byte-order mark included, throws `ConfigFileNotJsonError`; any other read failure propagates, so a transient one is never taken for absence.
 *
 * Blank is judged as `String.prototype.trim` judges it, the whitespace JavaScript knows, which is wider than JSON's own four characters.
 */
export function jsonFileReader(): ConfigFileReader {
  return (filepath: string): unknown => {
    let text: string;
    try {
      text = fs.readFileSync(filepath, "utf8");
    } catch (error) {
      const code = isRecord(error) ? error.code : undefined;
      if (code === "ENOENT") {
        return undefined;
      }
      throw error;
    }
    if (text.trim() === "") {
      return undefined;
    }
    let value: unknown;
    try {
      value = JSON.parse(text);
    } catch (error) {
      throw error instanceof SyntaxError ? new ConfigFileNotJsonError(filepath) : error;
    }
    return value === null ? undefined : value;
  };
}

/**
 * Loads one config file by exact path, validates it against `schema`, and captures its entries key order.
 *
 * Returns undefined when the file does not exist or is empty. Throws ConfigValidationError when it exists but does not validate — a malformed config is never silently ignored or half-applied. A key the schema does not know is the one exception: it is dropped with a warning, so a file written by a newer release still loads.
 */
export function loadConfigFile<T>(
  filepath: string,
  schema: Readonly<ConfigReader<T>>,
  read: ConfigFileReader = jsonFileReader(),
): LoadedFile<T> | undefined {
  const raw = read(filepath);
  if (raw === undefined) {
    return undefined;
  }
  const parsed = parseIgnoringUnrecognisedKeys(schema, raw);
  if (!parsed.success) {
    throw new ConfigValidationError(filepath, parsed.issues);
  }
  noteIgnoredKeys(filepath, parsed.ignored);
  return {
    filepath,
    config: parsed.data,
    entryOrder: captureEntryOrder(raw),
    ruleEntryOrders: captureRuleEntryOrders(raw),
  };
}

/**
 * Why a configuration file could not be used, for a message another party reads (a session's client, a refusal): the keys a file of another shape got wrong with what was expected at each, "not valid JSON" for one that does not parse, or the read failure's code or class. Never the error's own message, which names the file's path, and never the values the file holds.
 */
export function configFaultOf(error: unknown): string {
  if (error instanceof ConfigValidationError) {
    return error.issues.map((issue) => `${issue.path.join(".") || "(root)"}: ${issue.message}`).join("; ");
  }
  if (error instanceof ConfigFileNotJsonError) {
    return "not valid JSON";
  }
  const code: unknown = error instanceof Error && "code" in error ? error.code : undefined;
  return typeof code === "string" && /^[A-Z0-9_]{1,32}$/u.test(code) ? code : error instanceof Error ? error.name : "an error";
}
