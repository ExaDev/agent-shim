/** What is wrong with the entries the category map does not name: one entry names itself, several are counted and listed once. */
export function unclassifiedEntrySummary(names: readonly string[]): string {
  const quoted = names.map((name) => `"${name}"`).join(", ");
  return names.length === 1 ? `${quoted} is not in the category map, so it is excluded` : `${String(names.length)} entries are not in the category map, so they are excluded: ${quoted}`;
}

/** How to classify them. */
export function unclassifiedEntryFix(names: readonly string[]): string {
  return `Run \`agent-shim configure\` to classify ${names.length === 1 ? "it" : "them"}`;
}

/** The whole warning for entries the category map does not name: what is wrong, and the fix, said once whatever the count. */
export function unclassifiedEntryMessage(names: readonly string[]): string {
  return `${unclassifiedEntrySummary(names)}. ${unclassifiedEntryFix(names)}.`;
}
