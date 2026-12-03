import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

import { CATALOGUES } from "./catalogues";

/** The file the Rust statusline reads its catalogues from, written from the TypeScript catalogues until those move to Rust. */
const FILE = path.join(__dirname, "..", "..", "..", "rust", "crates", "agent-shim-core", "data", "statusline-messages.json");

describe("the data the Rust statusline's messages are read from", () => {
  it("statusline-messages.json is what the TypeScript catalogues hold", () => {
    const text = `${JSON.stringify(CATALOGUES, null, 2)}\n`;
    if (process.env.WRITE_STATUSLINE_DATA === "1") {
      fs.writeFileSync(FILE, text);
    }
    expect(fs.readFileSync(FILE, "utf8")).toBe(text);
  });
});
