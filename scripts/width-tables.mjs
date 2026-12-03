// Writes rust/crates/agent-shim-core/src/unicode_tables.rs: the Unicode data the display-width port needs, read from this Node's ICU so the Rust code agrees with string-width as the TypeScript runs it. Run it from the repository root with `node scripts/width-tables.mjs`; `--check` compares instead of writing.
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const MAX_CODE_POINT = 0x10ffff;
const FIRST_SURROGATE = 0xd800;
const LAST_SURROGATE = 0xdfff;
const HEX = 16;
/** The digits of a `\\uXXXX` and of a `\\xXX` escape, and the length of the `(?:` that opens a group. */
const UNICODE_ESCAPE_DIGITS = 4;
const HEX_ESCAPE_DIGITS = 2;
const GROUP_OPENER = 3;
const output = path.join(root, "rust/crates/agent-shim-core/src/unicode_tables.rs");

/** The code points `test` accepts, as inclusive ranges. Surrogates are not scalar values, so they are never part of a range. */
function rangesOf(test) {
  const ranges = [];
  let start = -1;
  for (let cp = 0; cp <= MAX_CODE_POINT; cp += 1) {
    const hit = cp >= FIRST_SURROGATE && cp <= LAST_SURROGATE ? false : test(cp);
    if (hit && start < 0) start = cp;
    if (!hit && start >= 0) {
      ranges.push([start, cp - 1]);
      start = -1;
    }
  }
  if (start >= 0) ranges.push([start, MAX_CODE_POINT]);
  return ranges;
}

const matching = (pattern) => (cp) => pattern.test(String.fromCodePoint(cp));

/** The strings an `emoji-regex` source matches, expanded from its alternation, groups, character classes and optional parts. */
function expand(source) {
  let pos = 0;
  const escape = () => {
    pos += 1;
    const kind = source[pos];
    if (kind === "u") {
      const unit = Number.parseInt(source.slice(pos + 1, pos + 1 + UNICODE_ESCAPE_DIGITS), HEX);
      pos += 1 + UNICODE_ESCAPE_DIGITS;
      return unit;
    }
    if (kind === "x") {
      const unit = Number.parseInt(source.slice(pos + 1, pos + 1 + HEX_ESCAPE_DIGITS), HEX);
      pos += 1 + HEX_ESCAPE_DIGITS;
      return unit;
    }
    pos += 1;
    return kind.charCodeAt(0);
  };
  const unit = () => (source[pos] === "\\" ? escape() : source.charCodeAt((pos += 1) - 1));
  const characterClass = () => {
    pos += 1;
    const members = [];
    while (source[pos] !== "]") {
      const low = unit();
      if (source[pos] === "-" && source[pos + 1] !== "]") {
        pos += 1;
        const high = unit();
        for (let code = low; code <= high; code += 1) members.push(String.fromCharCode(code));
      } else members.push(String.fromCharCode(low));
    }
    pos += 1;
    return members;
  };
  const alternation = () => {
    const branches = [[]];
    while (pos < source.length && source[pos] !== ")") {
      if (source[pos] === "|") {
        pos += 1;
        branches.push([]);
        continue;
      }
      let atom;
      if (source[pos] === "(") {
        pos += GROUP_OPENER;
        atom = alternation();
        pos += 1;
      } else if (source[pos] === "[") atom = characterClass();
      else if (source[pos] === "\\") atom = [String.fromCharCode(escape())];
      else {
        atom = [source[pos]];
        pos += 1;
      }
      if (source[pos] === "?") {
        pos += 1;
        atom = ["", ...atom];
      }
      branches.at(-1).push(atom);
    }
    return branches.flatMap((sequence) => sequence.reduce((prefixes, atom) => prefixes.flatMap((prefix) => atom.map((tail) => prefix + tail)), [""]));
  };
  return [...new Set(alternation())];
}

/** The newest installed copy of a package that pnpm keeps below `node_modules/.pnpm` rather than at the top level, because the repository depends on it only through string-width and the package that carries the emoji list. */
function installed(name, file) {
  const store = path.join(root, "node_modules/.pnpm");
  const copies = fs.readdirSync(store).filter((entry) => entry.startsWith(`${name}@`)).sort((left, right) => left.localeCompare(right, "en", { numeric: true }));
  const newest = copies.at(-1);
  if (newest === undefined) throw new Error(`${name} is not installed: run pnpm install`);
  return path.join(store, newest, "node_modules", name, file);
}

const { default: emojiRegex } = await import(installed("emoji-regex", "index.mjs"));
const rgiEmoji = expand(emojiRegex().source)
  .filter((sequence) => /^\p{RGI_Emoji}$/v.test(sequence))
  .sort((left, right) => Buffer.compare(Buffer.from(left), Buffer.from(right)));

const { eastAsianWidth } = await import(installed("get-east-asian-width", "index.js"));

const tables = {
  INVISIBLE: rangesOf(matching(/[\p{Default_Ignorable_Code_Point}\p{Control}\p{Format}\p{Nonspacing_Mark}\p{Enclosing_Mark}]/u)),
  SPACING_MARK: rangesOf(matching(/\p{Spacing_Mark}/u)),
  EXTENDED_PICTOGRAPHIC: rangesOf(matching(/\p{Extended_Pictographic}/u)),
  SPACE_SEPARATOR: rangesOf(matching(/\p{Zs}/u)),
  FORMAT: rangesOf(matching(/\p{Cf}/u)),
  CONTROL_OR_SEPARATOR: rangesOf(matching(/[\p{C}\p{Z}]/u)),
  WIDE: rangesOf((cp) => eastAsianWidth(cp, { ambiguousAsWide: false }) === 2),
};

const hex = (cp) => `0x${cp.toString(HEX).toUpperCase()}`;
const rustString = (text) => `"${[...text].map((ch) => `\\u{${ch.codePointAt(0).toString(HEX)}}`).join("")}"`;
const docs = {
  INVISIBLE: "Code points string-width gives no cell: Default_Ignorable_Code_Point, Control, Format, Nonspacing_Mark and Enclosing_Mark.",
  SPACING_MARK: "Code points with the general category Spacing_Mark.",
  EXTENDED_PICTOGRAPHIC: "Code points with the Extended_Pictographic property.",
  SPACE_SEPARATOR: "Code points with the general category Space_Separator.",
  FORMAT: "Code points with the general category Format.",
  CONTROL_OR_SEPARATOR: "Code points in the general categories Other (control, format, private use, unassigned) and Separator.",
  WIDE: "Code points that get-east-asian-width gives two columns, with ambiguous characters narrow.",
};
const body = [
  `//! The Unicode data the display width is computed from. Generated by \`scripts/width-tables.mjs\` from Node's own ICU (Unicode ${process.versions.unicode}), so the Rust code agrees with string-width as the TypeScript runs it; edit the script, never this file.`,
  "",
  ...Object.entries(tables).flatMap(([name, ranges]) => [`/// ${docs[name]}`, `pub static ${name}: &[(u32, u32)] = &[${ranges.map(([low, high]) => `(${hex(low)}, ${hex(high)})`).join(", ")}];`, ""]),
  "/// Every sequence of the RGI_Emoji property that the emoji-regex package lists, sorted by bytes so a lookup is a binary search.",
  `pub static RGI_EMOJI: &[&str] = &[${rgiEmoji.map(rustString).join(", ")}];`,
  "",
].join("\n");

if (process.argv.includes("--check")) {
  if (fs.readFileSync(output, "utf8") !== body) {
    console.error(`${output} differs from what this Node's Unicode data gives`);
    process.exit(1);
  }
} else {
  fs.mkdirSync(path.dirname(output), { recursive: true });
  fs.writeFileSync(output, body);
}
