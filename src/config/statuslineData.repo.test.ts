import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { z } from "zod";

import { statuslineKeys } from "../statusline/keys";
import { mergeStatuslineSettings, STATUSLINE_DEFAULTS, STATUSLINE_PRESETS, StatuslineSchema } from "./statusline";

/** The directory of the data files the Rust statusline settings read: the settings schema, the defaults and the preset bundles, written from the definitions in `statusline.ts` until those move to Rust. */
const DATA = path.join(__dirname, "..", "..", "rust", "crates", "agent-shim-core", "data");

/** `value` without the `description` members, which document a setting for a person and play no part in checking one. */
function withoutDescriptions(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(withoutDescriptions);
  }
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(Object.entries(value).filter(([key]) => key !== "description").map(([key, member]) => [key, withoutDescriptions(member)]));
  }
  return value;
}

/** The three files and what each should hold. */
function expected(): Readonly<Record<string, unknown>> {
  return {
    "statusline-settings.schema.json": withoutDescriptions(z.toJSONSchema(StatuslineSchema, { io: "input", unrepresentable: "any", target: "draft-2020-12" })),
    "statusline-defaults.json": STATUSLINE_DEFAULTS,
    "statusline-keys.json": statuslineKeys().map((key) => ({ ...key, defaultValue: key.defaultValue === undefined ? null : key.defaultValue })),
    "statusline-presets.json": Object.fromEntries(STATUSLINE_PRESETS.map((name) => [name, mergeStatuslineSettings(undefined, { preset: name })])),
  };
}

describe("the data the Rust statusline settings read", () => {
  for (const [file, content] of Object.entries(expected())) {
    it(`${file} is what the TypeScript definitions give`, () => {
      const text = `${JSON.stringify(content, null, 2)}\n`;
      if (process.env.WRITE_STATUSLINE_DATA === "1") {
        fs.writeFileSync(path.join(DATA, file), text);
      }
      expect(fs.readFileSync(path.join(DATA, file), "utf8")).toBe(text);
    });
  }
});
