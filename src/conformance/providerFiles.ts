import { z } from "zod";

import { legacyProviderConversion, listProviderNames } from "../providersStore";
import type { CaseTable } from "../../conformance/runner/run.mjs";
import { text } from "./args";

function parsed(source: string): unknown {
  const value: unknown = JSON.parse(source);
  return value;
}

/** The provider file rules, as the corpus calls them. */
export const providerFilesTable: CaseTable = {
  legacyProviderConversion: (source) => {
    const conversion = legacyProviderConversion(parsed(text(source)));
    return conversion === undefined ? null : { fields: [...conversion.fields], replacement: JSON.stringify(conversion.replacement, null, 2) };
  },
  listProviderNames: (entries) => {
    const listed = z.array(z.string()).parse(entries);
    return [...listProviderNames(() => listed, "/providers")];
  },
};
