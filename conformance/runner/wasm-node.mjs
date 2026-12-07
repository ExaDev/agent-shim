// The wasm conformance run in Node: the packed package's `agent-shim/wasm` entry, imported the way a consumer's project imports it, through its exports map.
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

import { prepare } from "./wasm-core.mjs";
import { corpusFiles, install, report } from "./wasm-host.mjs";

const directory = install(process.argv[2]);
// A file of the project that re-exports the entry by its package specifier, so that Node's own resolution (the exports map, the conditions, the `#init` import map) decides what is loaded.
const consumer = path.join(directory, "consumer.mjs");
fs.writeFileSync(consumer, 'export * from "agent-shim/wasm";\n');
const pkg = await import(pathToFileURL(consumer).href);
report("node", prepare(corpusFiles())(pkg));
