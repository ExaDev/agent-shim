import { execFileSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

/**
 * Generates all 22 published JSON Schema files (`schema/*.schema.json`) directly from the authoritative
 * `trilean-json-shape` Rust types via `sh scripts/rust.sh xtask schema`.
 */

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, "..");

function main(): void {
  execFileSync("sh", ["scripts/rust.sh", "xtask", "schema"], {
    cwd: rootDir,
    stdio: "inherit",
  });
}

main();
