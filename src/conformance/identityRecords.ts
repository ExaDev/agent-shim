import { z } from "zod";

import { duplicateIdentityNames, DuplicateIdentityNameError, freeIdentityId, identityIdIn, identityNameIn, isResyncFarmOf, nameOfParsed, readIdentityRecords, type IdentityNameRead, type IdentityRecord, type IdentityRecordsPort } from "../identityRecords";
import { ownEntry } from "../ownEntry";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

/**
 * A filesystem as plain data: the entries of each directory, what each `identity.json` holds (a name, `null` for no file, `false` for a file whose name cannot be read), the pairs of entries that are one directory on disk and the entries that are symlinks.
 */
const FileSystemSchema = z.strictObject({
  dirs: z.record(z.string(), z.array(z.string())).default({}),
  names: z.record(z.string(), z.union([z.string(), z.null(), z.literal(false)])).default({}),
  same: z.array(z.tuple([z.string(), z.string()])).default([]),
  symlinks: z.array(z.string()).default([]),
});

function portOf(raw: unknown): IdentityRecordsPort {
  const fs = FileSystemSchema.parse(raw);
  return {
    readdir: (directory) => ownEntry(fs.dirs, directory) ?? [],
    readName: (file): IdentityNameRead => {
      const held = ownEntry(fs.names, file);
      if (held === undefined || held === null) return "absent";
      return held === false ? "unreadable" : { name: held };
    },
    sameDirectory: (first, second) => first === second || fs.same.some(([a, b]) => (a === first && b === second) || (a === second && b === first)),
    isSymlink: (entry) => fs.symlinks.includes(entry),
  };
}

const RecordsSchema = z.array(z.strictObject({ id: z.string(), name: z.string().optional() }));

function recordsOf(raw: unknown): IdentityRecord[] {
  return RecordsSchema.parse(raw).map(({ id, name }) => ({ id, name }));
}

/** The identity records and their naming rules, as the corpus calls them. */
export const identityRecordsTable: CaseTable = {
  readIdentityRecords: (fs, directory) => {
    const records: unknown = JSON.parse(JSON.stringify(readIdentityRecords(portOf(fs), text(directory))));
    return records;
  },
  duplicateIdentityNames: (records) => duplicateIdentityNames(recordsOf(records)).map(({ name, ids }) => ({ name, ids: [...ids] })),
  identityIdIn: (records, name) => {
    try {
      return identityIdIn(recordsOf(records), text(name)) ?? null;
    } catch (error) {
      if (error instanceof DuplicateIdentityNameError) return { duplicate: error.ids, message: error.message };
      throw error;
    }
  },
  identityNameIn: (records, id) => identityNameIn(recordsOf(records), text(id)) ?? null,
  freeIdentityId: (name, taken) => {
    const held = z.array(z.string()).parse(taken);
    return freeIdentityId(text(name), (id) => held.includes(id));
  },
  nameOfParsed: (value) => {
    const read = nameOfParsed(value);
    return typeof read === "string" ? read : read.name;
  },
  isResyncFarmOf: (entry, id, kind) => isResyncFarmOf(text(entry), text(id), z.enum(["scratch", "previous"]).parse(kind)),
};
