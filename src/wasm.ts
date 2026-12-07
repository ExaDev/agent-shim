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
