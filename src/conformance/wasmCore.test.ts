import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

import { prepare } from "../../conformance/runner/wasm-core.mjs";
import { isFileName, isStoredName } from "../wasm";

/** The parsed `function` files of the corpus, in the form the wasm runners hand the core. */
function corpusFiles(): { readonly file: string; readonly cases: readonly unknown[] }[] {
  const directory = path.join(process.cwd(), "conformance", "function");
  return fs
    .readdirSync(directory)
    .filter((name) => name.endsWith(".json"))
    .sort()
    .map((name) => {
      const parsed: unknown = JSON.parse(fs.readFileSync(path.join(directory, name), "utf8"));
      if (typeof parsed !== "object" || parsed === null || !("cases" in parsed) || !Array.isArray(parsed.cases)) {
        throw new Error(`${name} is not a corpus file`);
      }
      return { file: name, cases: parsed.cases };
    });
}

describe("the runtime-neutral core of the wasm conformance run", () => {
  it("runs every corpus step that calls a function of the wasm entry, and passes them all", () => {
    const outcome = prepare(corpusFiles())({ isFileName, isStoredName });
    expect(outcome.failures).toEqual([]);
    expect(outcome.executed).toBeGreaterThan(0);
  });

  it("counts a step of a function the entry does not export as skipped, and runs nothing for it", () => {
    const only = prepare(corpusFiles())({ isFileName });
    const both = prepare(corpusFiles())({ isFileName, isStoredName });
    expect(only.executed).toBeLessThan(both.executed);
    expect(only.executed + only.skipped).toBe(both.executed + both.skipped);
  });

  it("skips every step of a case the Rust implementation skips, even for a function the entry exports", () => {
    const skipped = { id: "a.skipped", skip: "rust", reason: "r", steps: [{ fn: "isFileName", args: ["a"], expect: { value: false } }] };
    const kept = { id: "a.kept", steps: [{ fn: "isFileName", args: ["a"], expect: { value: true } }] };
    const outcome = prepare([{ file: "a.json", cases: [skipped, kept] }])({ isFileName: () => true });
    expect(outcome).toEqual({ executed: 1, skipped: 1, failures: [] });
  });

  it("reports a failure naming the step when a function gives the wrong answer", () => {
    const outcome = prepare(corpusFiles())({ isFileName: () => true, isStoredName });
    expect(outcome.failures.length).toBeGreaterThan(0);
    expect(outcome.failures[0]).toContain("isFileName");
  });

  it("runs no step of a function the corpus does not name", () => {
    const outcome = prepare(corpusFiles())({ notInTheCorpus: () => true });
    expect(outcome.executed).toBe(0);
  });
});
