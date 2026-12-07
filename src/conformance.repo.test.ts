import fs from "node:fs";
import path from "node:path";
import { afterAll, beforeEach, describe, expect, it } from "vitest";
import { getCurrentSuite } from "vitest/suite";
import { z } from "zod";

import { collect, decodeText, fileProblems, loadCorpus, manifestProblems, runCase, selectFiles, validatorsFrom, type CaseTable } from "../conformance/runner/run.mjs";
import { TABLE } from "./conformance/table";

/** The corpus root: the cases, their schemas and manifest, the runner and the fixtures the runner tests itself with. */
const ROOT = path.join(__dirname, "..", "conformance");
const FIXTURES = path.join(ROOT, "fixtures");

/** The cap on one runner's size, so a runner for a browser or a worker stays small enough to read through. */
const RUNNER_MAX_BYTES = 16_384;

/** The file-name prefix of the files that make up the wasm runner: the core, the host and the runner of each runtime. Every other file of `runner/` belongs to the runner that loads the corpus. */
const WASM_RUNNER_PREFIX = "wasm-";

/** UTF-16 code units the runner tests read text from: a letter, and the two halves of one astral character. */
const LETTER_B = 98;
const HIGH_SURROGATE = 55_357;
const LOW_SURROGATE = 56_832;

const ManifestSchema = z.object({ files: z.record(z.string(), z.object({ cases: z.number(), skip: z.object({ ts: z.array(z.string()), rust: z.array(z.string()) }) })) });

describe("the conformance corpus", () => {
  const { cases, executed, problems } = collect(ROOT);
  const manifest = ManifestSchema.parse(JSON.parse(fs.readFileSync(path.join(ROOT, "manifest.json"), "utf8"))).files;
  const nameOf = (entry: { readonly file: string; readonly id: string }): string => `${entry.file}: ${entry.id}`;

  // The tests that started, which must each have run their steps to the end: a body that does nothing starts and does not finish.
  const started = new Set<string>();

  beforeEach(({ task }) => {
    started.add(task.name);
  });

  it("is well formed, and holds exactly what its manifest lists", () => {
    expect(problems).toEqual([]);
  });

  for (const entry of cases) {
    (entry.skip === "ts" ? it.skip : it)(nameOf(entry), () => {
      entry.run(TABLE);
    });
  }

  // Read back from the registrations themselves, as vitest holds them before any filter, bail, retry or shuffle applies, so the count is of the tests that will run and the tests that will be skipped, not of the data they were made from: a registration changed to skip, or removed, changes it.
  const caseNames = new Set(cases.map(nameOf));
  const registered = getCurrentSuite().tasks.filter((task) => caseNames.has(task.name));

  it("registers every case the manifest counts to run, and skips exactly the ones it lists for TypeScript", () => {
    const listed = Object.values(manifest);
    const skipped = listed.flatMap((file) => file.skip.ts).sort();
    const registeredSkipped = registered.filter((task) => task.mode === "skip").map((task) => task.name);
    expect(registeredSkipped.sort()).toEqual(cases.filter((entry) => skipped.includes(entry.id)).map(nameOf).sort());
    expect(registered.filter((task) => task.mode === "run")).toHaveLength(listed.reduce((total, file) => total + file.cases, 0) - skipped.length);
  });

  afterAll(() => {
    const unfinished = cases.filter((entry) => started.has(nameOf(entry)) && !executed.has(entry.id)).map(nameOf);
    expect(unfinished).toEqual([]);
  });
});

describe("the runner", () => {
  /** A case whose step calls `echo` with `args` and expects `expect`, through a table of one function. */
  const table: CaseTable = {
    echo: (...args) => args[0],
    keys: (value) => (typeof value === "object" && value !== null ? Object.keys(value) : []),
    fail: () => {
      throw new RangeError("first part, then second part");
    },
  };
  const run = (steps: readonly unknown[], files?: Record<string, unknown>): void => {
    runCase({ id: "x", from: "x.test.ts: x > y", kind: "function", steps, ...(files === undefined ? {} : { files }) }, table);
  };

  it("passes a step whose result equals the expected value", () => {
    expect(() => {
      run([{ fn: "echo", args: [{ a: [1, "b", null] }], expect: { value: { a: [1, "b", null] } } }]);
    }).not.toThrow();
  });

  it("fails a step whose result differs, however small the difference", () => {
    for (const [given, expected] of [
      [1, 2],
      [0, { $number: "-0" }],
      [{ a: 1 }, { a: 1, b: { $undefined: true } }],
      ["a", { codeUnits: [LETTER_B] }],
    ]) {
      expect(() => {
        run([{ fn: "echo", args: [given], expect: { value: expected } }]);
      }, JSON.stringify([given, expected])).toThrow();
    }
  });

  it("reads the encodings of numbers, undefined and code units", () => {
    expect(() => {
      run([
        { fn: "echo", args: [{ $number: "-0" }], expect: { value: { $number: "-0" } } },
        { fn: "echo", args: [{ $number: "NaN" }], expect: { value: { $number: "NaN" } } },
        { fn: "echo", args: [{ $undefined: true }], expect: { value: { $undefined: true } } },
        { fn: "echo", args: [{ codeUnits: [HIGH_SURROGATE, LOW_SURROGATE] }], expect: { value: "\u{1F600}" } },
      ]);
    }).not.toThrow();
  });

  it("keeps the order of the members of an $object, which a canonical file's sorted keys cannot", () => {
    expect(() => {
      run([{ fn: "keys", args: [{ $object: [["b", 1], ["a", 2], ["c", { $object: [["z", 1], ["y", 2]] }]] }], expect: { value: ["b", "a", "c"] } }]);
    }).not.toThrow();
    expect(() => {
      run([{ fn: "keys", args: [{ $object: [["b", 1], ["a", 2]] }], expect: { value: ["a", "b"] } }]);
    }).toThrow();
  });

  it("follows `select` into the result before comparing", () => {
    expect(() => {
      run([{ fn: "echo", args: [{ a: { b: 7 } }], select: ["a", "b"], expect: { value: 7 } }]);
    }).not.toThrow();
    expect(() => {
      run([{ fn: "echo", args: [{ a: { b: 7 } }], select: ["a", "b"], expect: { value: 8 } }]);
    }).toThrow();
  });

  it("checks the name and the message of a thrown error, the fragments in order", () => {
    const throws = (name: string, message: unknown): void => {
      run([{ fn: "fail", args: [], expect: { throws: { name, message } } }]);
    };
    expect(() => {
      throws("RangeError", { startsWith: "first", contains: ["part", "second part"] });
    }).not.toThrow();
    expect(() => {
      throws("TypeError", { contains: ["part"] });
    }).toThrow();
    expect(() => {
      throws("RangeError", { startsWith: "second" });
    }).toThrow();
    expect(() => {
      throws("RangeError", { contains: ["second", "first"] });
    }).toThrow();
    expect(() => {
      run([{ fn: "echo", args: [1], expect: { throws: { name: "RangeError" } } }]);
    }).toThrow();
  });

  it("makes the file tree, expands $TMP in arguments and link targets and writes it back in results, and removes the tree", () => {
    let tree = "";
    const probing: CaseTable = {
      isLink: (target) => {
        tree = path.dirname(String(target));
        return fs.lstatSync(String(target)).isSymbolicLink();
      },
      same: (target) => target,
    };
    runCase(
      {
        id: "x",
        from: "x.test.ts: x > y",
        kind: "function",
        files: { "dir/file": "text", link: { symlink: "$TMP/dir" }, empty: { directory: true }, raw: { base64: "AAEC" } },
        steps: [
          { fn: "isLink", args: ["$TMP/link"], expect: { value: true } },
          { fn: "same", args: ["$TMP/dir/file"], expect: { value: "$TMP/dir/file" } },
        ],
      },
      probing,
    );
    expect(tree).not.toBe("");
    expect(fs.existsSync(tree)).toBe(false);
  });

  it("refuses a step that names a function the table lacks", () => {
    expect(() => {
      run([{ fn: "absent", args: [], expect: { value: 1 } }]);
    }).toThrow(/absent/u);
  });

  it("fails a wrong expectation of the real functions and passes a right one", () => {
    expect(() => {
      runCase({ id: "x", from: "x.test.ts: x > y", kind: "function", steps: [{ fn: "isFileName", args: ["client-base"], expect: { value: false } }] }, TABLE);
    }).toThrow();
    expect(() => {
      runCase({ id: "x", from: "x.test.ts: x > y", kind: "function", steps: [{ fn: "requireNewProviderName", args: [".hidden"], expect: { throws: { name: "InvalidProviderNameError" } } }] }, TABLE);
    }).not.toThrow();
  });
});

describe("the runners' size", () => {
  const runnerFiles = fs.readdirSync(path.join(ROOT, "runner")).filter((name) => name.endsWith(".mjs"));
  const bytesOf = (names: readonly string[]): number => names.reduce((total, name) => total + fs.statSync(path.join(ROOT, "runner", name)).size, 0);

  it("keeps the runner that loads the corpus within the cap, on every file of it together", () => {
    const loader = runnerFiles.filter((name) => !name.startsWith(WASM_RUNNER_PREFIX));
    expect(loader).toContain("run.mjs");
    expect(bytesOf(loader)).toBeLessThanOrEqual(RUNNER_MAX_BYTES);
  });

  it("keeps the wasm runner within the cap, on every file of it together", () => {
    const wasm = runnerFiles.filter((name) => name.startsWith(WASM_RUNNER_PREFIX));
    expect(wasm).toContain("wasm-core.mjs");
    expect(bytesOf(wasm)).toBeLessThanOrEqual(RUNNER_MAX_BYTES);
  });
});

describe("the format's fixtures", () => {
  const { caseFile, manifest } = validatorsFrom(ROOT);
  const list = (relative: string): string[] => fs.readdirSync(path.join(FIXTURES, relative)).sort();
  const read = (relative: string, name: string): Buffer => fs.readFileSync(path.join(FIXTURES, relative, name));

  it("has a repaired twin for every invalid file, and no repaired file without one", () => {
    expect(list("repaired-cases")).toEqual(list("invalid-cases"));
    expect(list("manifests/repaired")).toEqual(list("manifests/invalid"));
    expect(list("corpora/repaired")).toEqual(list("corpora/invalid"));
  });

  it.each(list("invalid-cases"))("refuses invalid-cases/%s and accepts its repaired twin", (name) => {
    expect(fileProblems(read("invalid-cases", name), caseFile)).not.toEqual([]);
    expect(fileProblems(read("repaired-cases", name), caseFile)).toEqual([]);
  });

  it.each(list("valid-cases"))("accepts valid-cases/%s", (name) => {
    expect(fileProblems(read("valid-cases", name), caseFile)).toEqual([]);
  });

  it.each(list("manifests/invalid"))("refuses manifests/invalid/%s and accepts its repaired twin", (name) => {
    expect(manifestProblems(read("manifests/invalid", name), manifest)).not.toEqual([]);
    expect(manifestProblems(read("manifests/repaired", name), manifest)).toEqual([]);
  });

  it.each(list("manifests/valid"))("accepts manifests/valid/%s", (name) => {
    expect(manifestProblems(read("manifests/valid", name), manifest)).toEqual([]);
  });

  it.each(list("corpora/invalid"))("refuses the whole corpus in corpora/invalid/%s and accepts its repaired twin", (name) => {
    expect(loadCorpus(path.join(FIXTURES, "corpora", "invalid", name), ROOT).problems).not.toEqual([]);
    expect(loadCorpus(path.join(FIXTURES, "corpora", "repaired", name), ROOT).problems).toEqual([]);
  });

  it("selects the corpus files the one rule selects, and refuses the entries it refuses", () => {
    const expected = z.object({ selected: z.array(z.string()), problems: z.array(z.string()) }).parse(JSON.parse(fs.readFileSync(path.join(FIXTURES, "loader-selection", "expected.json"), "utf8")));
    expect(selectFiles(path.join(FIXTURES, "loader-selection", "tree"))).toEqual(expected);
  });

  it("reads both forms of text into the same code units", () => {
    const { pairs } = z.object({ pairs: z.array(z.object({ codeUnits: z.array(z.number()), text: z.string() })) }).parse(JSON.parse(fs.readFileSync(path.join(FIXTURES, "text-forms", "pairs.json"), "utf8")));
    expect(pairs.length).toBeGreaterThan(0);
    for (const pair of pairs) {
      expect(decodeText({ codeUnits: pair.codeUnits }), JSON.stringify(pair)).toBe(pair.text);
      expect(decodeText(pair.text), JSON.stringify(pair)).toBe(pair.text);
    }
  });
});
