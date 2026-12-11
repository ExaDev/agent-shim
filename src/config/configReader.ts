import type { z } from "zod";

import type { AgentShimSchema, ConfigIssue } from "../../wasm/schemas.js";

/** What a configuration file is read through: a generated schema, or anything that answers `safeParse` the way one does. */
export type ConfigReader<T> = Readonly<Pick<AgentShimSchema<T>, "safeParse">>;

/**
 * A Zod schema read as a configuration schema, for a document whose schema has not moved to the generated ones yet: each key its strict objects refuse is an `unexpectedProperty` issue at that key, and every other Zod issue is `other` at its own path.
 *
 * The one place Zod's issue shape is translated, which goes with the last Zod schema a configuration file is read through.
 */
export function readerOfZod<S extends z.ZodType>(schema: S): ConfigReader<z.infer<S>> {
  return {
    safeParse(value) {
      const parsed = schema.safeParse(value);
      if (parsed.success) {
        return { success: true, data: parsed.data };
      }
      const issues: ConfigIssue[] = parsed.error.issues.flatMap((issue) => {
        const path = issue.path.map(String);
        return issue.code === "unrecognized_keys"
          ? issue.keys.map((key): ConfigIssue => ({ path: [...path, key], message: issue.message, kind: "unexpectedProperty" }))
          : [{ path, message: issue.message, kind: "other" } satisfies ConfigIssue];
      });
      return { success: false, error: { issues } };
    },
  };
}
