// What the three runtime runners of the wasm conformance run share: the corpus's `function` files read once, the packed tarball unpacked the way a consumer's install lays it out, the bundle a consumer's bundler would make from the package's `agent-shim/wasm` entry for a runtime, and the one report line every runtime prints.
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

const here = path.dirname(fileURLToPath(import.meta.url));

/** The path of the core, which every runtime imports into its bundle. */
const CORE = path.join(here, "wasm-core.mjs");

/** The name of the wasm module the package ships, which the browser fetches and workerd imports as a compiled module. */
export const WASM_FILE = "agent_shim_wasm_bg.wasm";

/**
 * The parsed `function` files of the corpus, in the form the core takes.
 * @returns {{ file: string, cases: unknown[] }[]}
 */
export function corpusFiles() {
  const directory = path.join(here, "..", "function");
  return fs
    .readdirSync(directory)
    .filter((name) => name.endsWith(".json"))
    .sort()
    .map((name) => ({ file: name, cases: JSON.parse(fs.readFileSync(path.join(directory, name), "utf8")).cases }));
}

/**
 * Unpacks the tarball `npm pack` made into a directory of its own, as `node_modules/agent-shim`, and removes the directory when the process ends, so what runs is exactly what the registry would serve.
 * @param {string | undefined} tarball
 * @returns {string} The directory a consumer's project would be.
 */
export function install(tarball) {
  if (tarball === undefined) throw new Error("usage: node wasm-<runtime>.mjs <path of the packed agent-shim tarball>");
  const directory = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "agent-shim-wasm-conformance-")));
  process.once("exit", () => fs.rmSync(directory, { recursive: true, force: true }));
  const into = path.join(directory, "node_modules", "agent-shim");
  fs.mkdirSync(into, { recursive: true });
  execFileSync("tar", ["-xzf", tarball, "-C", into, "--strip-components=1"]);
  return directory;
}

/**
 * Bundles `entry` (a script that may use `pkg`, the namespace of `agent-shim/wasm`, and `prepare`, the core's) the way a consumer's bundler would for a runtime: the package's own import map and exports decide which module loads the wasm, and the wasm file itself stays an asset the runtime provides.
 * @param {string} directory
 * @param {"node" | "browser" | "neutral"} platform
 * @param {string[]} conditions
 * @param {string} entry
 * @returns {Promise<string>}
 */
export async function bundle(directory, platform, conditions, entry) {
  const source = `import * as pkg from "agent-shim/wasm"; import { prepare } from ${JSON.stringify(CORE)}; ${entry}`;
  const { outputFiles } = await build({
    stdin: { contents: source, resolveDir: directory },
    bundle: true,
    format: "esm",
    platform,
    conditions,
    external: ["*.wasm"],
    write: false,
    outfile: path.join(directory, "bundle.js"),
  });
  const output = outputFiles[0];
  if (output === undefined) throw new Error("the bundler produced no output");
  return output.text;
}

/** The bytes of the wasm module in the unpacked package, which the browser and workerd runners hand their runtime. */
export const wasm = (directory) => fs.readFileSync(path.join(directory, "node_modules", "agent-shim", "wasm", WASM_FILE));

/**
 * Prints the report line of a runtime and sets the exit status: a failed step fails the run, and so does a run that executed no step, which would otherwise pass with nothing checked.
 * @param {string} runtime
 * @param {{ executed: number, skipped: number, failures: string[] }} outcome
 */
export function report(runtime, { executed, skipped, failures }) {
  for (const failure of failures) console.error(`FAIL ${failure}`);
  if (executed === 0) console.error(`FAIL ${runtime}: no corpus step ran`);
  console.log(`${runtime}: ${String(executed)} executed, ${String(skipped)} skipped, ${String(failures.length)} failed`);
  process.exitCode = failures.length > 0 || executed === 0 ? 1 : 0;
}
