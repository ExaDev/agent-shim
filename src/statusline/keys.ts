import { statuslineKeyRecords, type StatuslineKeyRecord } from "../wasm";

/** One statusline setting, as the schemas declare it. */
export type StatuslineKey = StatuslineKeyRecord;

/** Every statusline setting in declaration order, derived in Rust from the schemas themselves, so the listing, the command line and the typed API can never disagree with what the configuration files accept. */
export function statuslineKeys(): readonly StatuslineKey[] {
  return statuslineKeyRecords();
}

/** What the listing says of a setting's default: that it has none, and that `none` unsets it, or its value, and, where a layer may write null for it, that `none` returns it to that value. */
function defaultText(key: StatuslineKey): string {
  if (key.optional) {
    return "no default; none unsets it over shallower layers";
  }
  const value = `default ${JSON.stringify(key.defaultValue)}`;
  return key.unsettable ? `${value}; none returns it to the default over shallower layers` : value;
}

/** The listing `statusline keys` prints: each setting's path, then its kind with the choices it takes and its default (or that it has none, being optional), then what it does. */
export function formatStatuslineKeys(keys: readonly StatuslineKey[]): string {
  return keys
    .map((key) => {
      const takes = key.kind === "choice" || key.kind === "list" || key.kind === "groups" || key.kind === "colour" ? `${key.kind} of ${key.choices.join(", ")}` : key.kind;
      return `${key.path}  (${takes}; ${defaultText(key)})\n    ${key.description}`;
    })
    .join("\n");
}
