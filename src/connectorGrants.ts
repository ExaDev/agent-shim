import type { GrantFeature } from "./identityGrants";

/** The separator a lender-encoded connector id carries between its marker and the lender's id, chosen to be one `GET /v1/mcp_servers` and the proxy's `{server_id}` path segment both carry unescaped (observed ids are `mcpsrv_<22 base62 characters>`, with no `:` of their own). */
const LENDER_ID_SEPARATOR = ":";
const LENDER_ID_MARKER = "agent-shim-lend";

/** One claude.ai connector entry, kept to the fields a merge or an id rewrite touches; a caller passes the rest through untouched. */
export interface ConnectorEntry {
  readonly id: string;
  readonly display_name?: string;
  readonly [key: string]: unknown;
}

/** `id` as it reaches a borrower's connector list: unreadable by anything but this module, and never colliding with a real connector id, which this scheme's marker and separator cannot appear inside (observed ids are a fixed alphabet with no `:`). */
export function encodeLenderConnectorId(lenderId: string, realId: string): string {
  return [LENDER_ID_MARKER, lenderId, realId].join(LENDER_ID_SEPARATOR);
}

/** The lender id and the real connector id inside an encoded id, or undefined when `id` was never encoded (every connector of the borrower's own). */
export function decodeLenderConnectorId(id: string): { readonly lenderId: string; readonly realId: string } | undefined {
  if (!id.startsWith(`${LENDER_ID_MARKER}${LENDER_ID_SEPARATOR}`)) {
    return undefined;
  }
  const rest = id.slice(LENDER_ID_MARKER.length + LENDER_ID_SEPARATOR.length);
  const splitAt = rest.indexOf(LENDER_ID_SEPARATOR);
  return splitAt === -1 ? undefined : { lenderId: rest.slice(0, splitAt), realId: rest.slice(splitAt + 1) };
}

/**
 * `borrowerData` (the borrower's own `GET /v1/mcp_servers` list) with each lending identity's own list folded in, each entry's id re-encoded so a later tool call can be routed back to its owner, and its display name marked with the lending identity's name so two logins' rows never collide on Claude Code's own `(url, display_name)` deduplication.
 *
 * `lenders` is every identity the caller already knows lends `borrowerId` the `connectors` feature (`lendersOf`), each with the list its own `GET /v1/mcp_servers` answered; a lender whose list could not be read is the caller's own concern (a refused request, say), never silently dropped here.
 */
export function mergeConnectorLists(borrowerData: readonly ConnectorEntry[], lenders: readonly { readonly identity: string; readonly name: string; readonly data: readonly ConnectorEntry[] }[]): ConnectorEntry[] {
  return [
    ...borrowerData,
    ...lenders.flatMap((lender) =>
      lender.data.map((entry) => ({
        ...entry,
        id: encodeLenderConnectorId(lender.identity, entry.id),
        display_name: `claude.ai ${entry.display_name ?? entry.id} (${lender.name})`,
      })),
    ),
  ];
}

const PROXY_PATH = /^(\/v1\/mcp\/)([^/?]+)(.*)$/;

/** The connector id in a `POST /v1/mcp/{server_id}` proxy call's path, or undefined for anything else on that host. */
export function connectorProxyServerId(path: string | undefined): string | undefined {
  const [, , id] = PROXY_PATH.exec(path ?? "") ?? [];
  return id === undefined ? undefined : decodeURIComponent(id);
}

/** The path a proxy call reaches the real connector `realId` on, carrying the rest of `path` (its query string) unchanged; `path` unchanged when it does not match the proxy's path shape. */
export function connectorProxyPathFor(path: string, realId: string): string {
  const [, prefix, , rest] = PROXY_PATH.exec(path) ?? [];
  return prefix === undefined || rest === undefined ? path : `${prefix}${encodeURIComponent(realId)}${rest}`;
}

/**
 * Which login a proxy call for connector `serverId` should carry, given what `borrowerId` currently holds a `connectors` grant for (`identities`, as `lendersOf` reads it). Undefined for the borrower's own connector (the id was never encoded) or an id naming a lender the grant no longer covers, so the request keeps the borrower's own bearer and the proxy answers for an id that login does not own, exactly as it does today.
 */
export function connectorBearerLender(serverId: string, borrowerId: string, identities: readonly Readonly<{ id: string; name: string; grants?: readonly { to: string; features: readonly GrantFeature[] }[] }>[]): { readonly lenderId: string; readonly realId: string } | undefined {
  const decoded = decodeLenderConnectorId(serverId);
  if (decoded === undefined) {
    return undefined;
  }
  const lender = identities.find((identity) => identity.id === decoded.lenderId);
  const granted = lender?.grants?.some((grant) => grant.to === borrowerId && grant.features.includes("connectors")) === true;
  return granted ? decoded : undefined;
}
