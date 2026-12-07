// The wasm conformance run in workerd, through Miniflare: the package bundled for Workers, with the wasm module handed over as the compiled module the `workerd` condition's `#init` imports.
import fs from "node:fs";
import path from "node:path";

import { Miniflare } from "miniflare";

import { bundle, corpusFiles, install, report, WASM_FILE, wasm } from "./wasm-host.mjs";

const directory = install(process.argv[2]);
fs.writeFileSync(path.join(directory, "corpus.json"), JSON.stringify(corpusFiles()));
const worker = await bundle(
  directory,
  "neutral",
  ["workerd", "worker", "browser"],
  'import corpus from "./corpus.json"; const run = prepare(corpus); export default { fetch: async () => Response.json(run(pkg)) };',
);
const miniflare = new Miniflare({
  modulesRoot: directory,
  modules: [
    { type: "ESModule", path: path.join(directory, "bundle.js"), contents: worker },
    { type: "CompiledWasm", path: path.join(directory, WASM_FILE), contents: wasm(directory) },
  ],
  compatibilityDate: "2026-01-01",
});
try {
  report("workerd", await (await miniflare.dispatchFetch("http://runner.test/")).json());
} finally {
  await miniflare.dispose();
}
