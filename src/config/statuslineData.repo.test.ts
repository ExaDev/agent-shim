import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

import { statuslineKeys } from "../statusline/keys";
import { mergeStatuslineSettings, STATUSLINE_DEFAULTS, STATUSLINE_PRESETS } from "./statusline";

/** The directory of the data files the Rust statusline settings read: the defaults, the keys and the preset bundles, written from the definitions in `statusline.ts` until those move to Rust. */
const DATA = path.join(__dirname, "..", "..", "rust", "crates", "agent-shim-core", "data");

/** The files and what each should hold. */
function expected(): Readonly<Record<string, unknown>> {
  return {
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
