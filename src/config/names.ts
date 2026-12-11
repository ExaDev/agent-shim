import path from "node:path";

import { CliError } from "../cliError";
import { isFileName, isStoredName } from "../wasm";

/** A filesystem allows a path component up to 255 bytes. */
const FILESYSTEM_COMPONENT_BYTES = 255;

/** The most digits a process id can have: 32-bit ids are the widest in use. */
const MAX_PID_DIGITS = 10;

/** The characters of a UUID in its usual text form. */
const UUID_CHARS = 36;

/**
 * What the atomic write of `<name>.json` adds to a name in the temporary file it writes beside it: `.<name>.json.<pid>.<uuid>.tmp`, a leading dot, the `.json` suffix, a dot, the pid, a dot, the UUID and `.tmp`.
 */
const ATOMIC_WRITE_OVERHEAD_BYTES = ".".length + ".json".length + ".".length + MAX_PID_DIGITS + ".".length + UUID_CHARS + ".tmp".length;

/**
 * What a launch adds to an identity's name in the directories it keeps beside the identity while it swaps the farm: `.<name>.previous.<pid>.<uuid>` (the longer of it and `.<name>.scratch.<pid>.<uuid>`). The lock file, `.<name>.lock`, adds less.
 */
const FARM_SWAP_OVERHEAD_BYTES = ".".length + ".previous.".length + MAX_PID_DIGITS + ".".length + UUID_CHARS;

/**
 * The longest a name may be, in bytes of its UTF-8 encoding (the limit is on bytes, and a name the contained rule allows can hold any characters): a component of 255 bytes less the most a file derived from a name adds to it, the atomic write's temporary file or the farm swap's directory. The credential cache's file adds less (`identity_` or `provider_`, and `.json`), and its write's temporary file is named apart from the name, so neither bounds it. A longer name would pass the shape only to fail on creation or on the first launch with a raw system error from a derived file.
 */
export const MAX_NAME_BYTES = FILESYSTEM_COMPONENT_BYTES - Math.max(ATOMIC_WRITE_OVERHEAD_BYTES, FARM_SWAP_OVERHEAD_BYTES);

/** The characters a name may start with, as the body of a bracket expression that a regular expression and a POSIX shell pattern read alike: ASCII letters and digits. */
export const FILE_NAME_FIRST_CHARS = "A-Za-z0-9";

/** The characters a name may hold after its first, as the body of a bracket expression that a regular expression and a POSIX shell pattern read alike (the `-` last, so both read it as itself): ASCII letters, digits and `.`, `_`, `@`, `-`. */
export const FILE_NAME_CHARS = "A-Za-z0-9._@-";

/** What a name that fails `isFileName` is told. */
export const FILE_NAME_RULE = `must start with a letter or digit, contain only letters, digits, dots, dashes, underscores and at signs, and be at most ${String(MAX_NAME_BYTES)} bytes`;

/** What a name that fails `isStoredName` is told. */
export const STORED_NAME_RULE = `must be non-empty, at most ${String(MAX_NAME_BYTES)} bytes, not "." or "..", and contain no path separator or NUL`;

/** What a label that fails the identity schema's label rule is told. */
export const IDENTITY_LABEL_RULE = `must be non-empty single-line text of at most ${String(MAX_NAME_BYTES)} characters, with no control characters and no leading or trailing whitespace`;

/** Raised when a name about to be joined into a path would leave its directory, or (for a name being created) does not have the shape new names are given. Names the file or source that referred to it when the caller knows it. */
export class UnsafeNameError extends CliError {
  constructor(
    readonly attemptedName: string,
    readonly kind: string,
    readonly rule: string = STORED_NAME_RULE,
    readonly source?: string,
  ) {
    super(`${source === undefined ? "" : `${source}: `}${JSON.stringify(attemptedName)} is not a valid ${kind} name: a name ${rule}.`);
    this.name = "UnsafeNameError";
  }
}

/** Raised for a provider name that is not usable, with the rule that applied: `FILE_NAME_RULE` for a name being created, the containment rule for one being looked up. */
export class InvalidProviderNameError extends UnsafeNameError {
  constructor(attemptedName: string, rule: string = STORED_NAME_RULE, source?: string) {
    super(attemptedName, "provider", rule, source);
    this.name = "InvalidProviderNameError";
  }
}

/** Throws `InvalidProviderNameError` unless `name` has the shape a new provider is given. */
export function requireNewProviderName(name: string): void {
  if (!isFileName(name)) {
    throw new InvalidProviderNameError(name, FILE_NAME_RULE);
  }
}

/** The path of `<name><extension>` directly inside `directory`, for a configuration profile; throws `UnsafeNameError`, naming `source` (the file or layer that referred to the name) when given, for a name that would leave `directory`. */
export function profileFilePath(directory: string, name: string, source?: string): string {
  if (!isStoredName(name)) {
    throw new UnsafeNameError(name, "configuration profile", STORED_NAME_RULE, source);
  }
  return path.join(directory, `${name}.json`);
}

/** The path of `<name>.json` directly inside `directory`, for a provider; throws `InvalidProviderNameError` for a name that would leave it. */
export function providerFilePath(directory: string, name: string, source?: string): string {
  if (!isStoredName(name)) {
    throw new InvalidProviderNameError(name, STORED_NAME_RULE, source);
  }
  return path.join(directory, `${name}.json`);
}
