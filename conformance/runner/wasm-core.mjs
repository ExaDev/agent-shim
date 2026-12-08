// The runtime-neutral core of the wasm conformance run: it takes the parsed `function` files of the corpus and the exports of the package under test, and runs the steps that call a function the package exports, reporting what it ran, what it skipped and what failed. It imports nothing, so Node, a browser page and a Worker all run this same file. The Node runner (`run.mjs`) stays the one that checks the corpus against its format and runs every case through the tables of the TypeScript and Rust sides.

/** Text as the corpus writes it: a string, or for text that is not well formed an object listing its UTF-16 code units. */
const decodeText = (text) => (typeof text === "string" ? text : String.fromCharCode(...text.codeUnits));

/**
 * The JSON value with the encodings of the corpus README read back: `$number`, `$undefined`, `$object` and code-unit text. A case's temporary directory (`$TMP`) is not decoded here: a case that needs files is skipped.
 * @param {unknown} value
 * @returns {unknown}
 */
function decode(value) {
  if (Array.isArray(value)) return value.map(decode);
  if (value === null || typeof value !== "object") return value;
  if ("$number" in value) return Number(value.$number);
  if ("$undefined" in value) return undefined;
  if ("$object" in value) return Object.fromEntries(value.$object.map(([key, item]) => [key, decode(item)]));
  if ("codeUnits" in value) return decodeText(value);
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, decode(item)]));
}

/** Whether two decoded values are the same value: primitives as `Object.is` compares them (so `NaN` equals itself and `-0` is not `0`), arrays and plain objects member by member. */
function same(left, right) {
  if (Object.is(left, right)) return true;
  if (Array.isArray(left) && Array.isArray(right)) return left.length === right.length && left.every((item, index) => same(item, right[index]));
  if (left === null || right === null || typeof left !== "object" || typeof right !== "object" || Array.isArray(left) || Array.isArray(right)) return false;
  const keys = Object.keys(left);
  return keys.length === Object.keys(right).length && keys.every((key) => key in right && same(left[key], right[key]));
}

/**
 * What the run did: how many steps ran to the end, how many were left out (a function the package does not export, a case that needs a directory tree, an expectation that a function throws), and a line for each step that gave a wrong answer or threw.
 * @typedef {{ executed: number, skipped: number, failures: string[] }} Outcome
 */

/** Whether a text names an IANA time zone, as the host's own time zone data says. */
function isTimeZone(name) {
  try {
    new Intl.DateTimeFormat("en", { timeZone: name });
    return true;
  } catch {
    return false;
  }
}

/** The parts of a text the host's own URL constructor reports, and nothing for one it refuses. */
function parseUrl(text) {
  try {
    const url = new URL(text);
    return { protocol: url.protocol, port: url.port };
  } catch {
    return null;
  }
}

/**
 * The export that answers a `<Schema>.parseResult` step: the one `validateConfig`, told which schema, and the host's time zone and URL checks. Such a function name is not an export of its own, so a step that names one runs through it.
 * @param {Readonly<Record<string, unknown>>} exports
 * @param {string} name
 * @returns {((value: unknown) => unknown) | undefined}
 */
function configParser(exports, name) {
  const suffix = ".parseResult";
  if (!name.endsWith(suffix) || typeof exports.validateConfig !== "function") return undefined;
  const schema = name.slice(0, -suffix.length);
  return (value) => exports.validateConfig(schema, value, isTimeZone, parseUrl);
}

/**
 * Binds the corpus, so a runner reads it once and runs it against the exports of a package it has loaded.
 * @param {readonly { file: string, cases: readonly unknown[] }[]} files The parsed `function` files, in corpus order.
 * @returns {(exports: Readonly<Record<string, unknown>>) => Outcome}
 */
export function prepare(files) {
  return (exports) => {
    const outcome = { executed: 0, skipped: 0, failures: [] };
    for (const { file, cases } of files) {
      for (const entry of cases) {
        for (const [index, step] of entry.steps.entries()) {
          const fn = Object.hasOwn(exports, step.fn) ? exports[step.fn] : configParser(exports, step.fn);
          // A case the Rust implementation skips is skipped in every build of it, this one included (the corpus README: the axis is the implementation, never the host).
          if (typeof fn !== "function" || entry.skip === "rust" || entry.files !== undefined || "throws" in step.expect) {
            outcome.skipped += 1;
            continue;
          }
          const label = `${file}: ${entry.id} step ${String(index + 1)}: ${step.fn}(${JSON.stringify(step.args)})`;
          try {
            let actual = fn(...step.args.map(decode));
            for (const key of step.select ?? []) actual = actual[key];
            if (same(actual, decode(step.expect.value))) outcome.executed += 1;
            else outcome.failures.push(`${label} gave ${JSON.stringify(actual)}, expected ${JSON.stringify(decode(step.expect.value))}`);
          } catch (error) {
            outcome.failures.push(`${label} threw ${String(error)}`);
          }
        }
      }
    }
    return outcome;
  };
}
