// The wasm binding of the Rust crates, started before any of its functions is called. `#init` is the module that loads the wasm for the runtime the package runs in (see `imports` in package.json), and its import has to come first.
import "#init";

import * as binding from "../wasm/agent_shim_wasm.js";

/**
 * Whether `name` has the shape a project file may use, and a new profile, provider or identity may be given: it starts with a letter or digit, holds only letters, digits, dots, dashes, underscores and at signs, and is at most `MAX_NAME_BYTES` bytes.
 *
 * The rule is Rust's, and the conformance corpus pins it to the cases the TypeScript rule it replaced was written against.
 */
export function isFileName(name: string): boolean {
  return binding.isFileName(name);
}

/**
 * Whether `name`, as a person's own configuration or a file already stored writes it, names one file inside the directory it is looked up in: non-empty, not `.` or `..`, no path separator and no NUL, at most `MAX_NAME_BYTES` bytes. It is wider than `isFileName`, so that a name written before the stricter rule keeps working.
 *
 * The rule is Rust's, pinned by the same corpus.
 */
export function isStoredName(name: string): boolean {
  return binding.isStoredName(name);
}

/** The table, read once: it is a constant of the binary, so it is read when the module starts and handed out as it is. */
const LAYOUT_SEGMENTS = readLayoutSegments();

function readLayoutSegments(): Readonly<Record<string, readonly string[] | undefined>> {
  const table: unknown = binding.layoutSegments();
  if (typeof table !== "object" || table === null) {
    throw new Error("the wasm binding returned no layout table");
  }
  const segments: Record<string, readonly string[]> = {};
  for (const [field, parts] of Object.entries(table)) {
    if (!Array.isArray(parts) || !parts.every((part): part is string => typeof part === "string")) {
      throw new Error(`the wasm binding returned a layout entry for ${field} that is not a list of segments`);
    }
    segments[field] = parts;
  }
  return segments;
}

/**
 * Where each path of the state root's layout sits under the root: for each field of the layout, the path segments between the root and it. The host joins them with its own separators.
 *
 * The table is Rust's, and the corpus pins the layout built from it to the paths the TypeScript wrote.
 */
export function layoutSegments(): Readonly<Record<string, readonly string[] | undefined>> {
  return LAYOUT_SEGMENTS;
}
