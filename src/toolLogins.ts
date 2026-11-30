/** The server-provided tool surfaces a borrower may ask a granted lender to serve instead of its own login, named the way the live probe found them (`docs/claude-code-service-contracts.md`): three first-party MCP endpoints, routines, and the two server tools that ride the main inference request under whichever login sends it. */
export const TOOL_SURFACES = ["design", "claude-test", "pages", "triggers", "web-search", "web-fetch"] as const;
export type ToolSurface = (typeof TOOL_SURFACES)[number];

/** `current` with `surface` set to lend from `lenderId` (its id, so a rename changes nothing this records), replacing anything it already named. */
export function withToolLogin(current: Readonly<Partial<Record<ToolSurface, string>>> | undefined, surface: ToolSurface, lenderId: string): Partial<Record<ToolSurface, string>> {
  return { ...current, [surface]: lenderId };
}

/** `current` with `surface` taken out, or everything taken out when `surface` is undefined. */
export function withoutToolLogin(current: Readonly<Partial<Record<ToolSurface, string>>> | undefined, surface: ToolSurface | undefined): Partial<Record<ToolSurface, string>> {
  if (surface === undefined) {
    return {};
  }
  return Object.fromEntries(Object.entries(current ?? {}).filter(([key]) => key !== surface));
}
