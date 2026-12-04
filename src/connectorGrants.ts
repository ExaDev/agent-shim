import type { ConnectorOwner } from "./connectorOwners";
import type { GrantFeature } from "./identityGrants";

/** One claude.ai connector entry, kept to the fields a merge touches; a caller passes the rest through untouched. */
export interface ConnectorEntry {
  readonly id: string;
  readonly display_name?: string;
  readonly [key: string]: unknown;
}

/** What `mergeConnectorLists` makes of a borrower's list and its lenders': the merged `data` array, and who owns each id in it. */
export interface MergedConnectors {
  readonly data: ConnectorEntry[];
  readonly owners: ReadonlyMap<string, ConnectorOwner>;
}

/**
 * `borrowerData` (the borrower's own `GET /v1/mcp_servers` list) with each lending identity's own list folded in. A lender's entry keeps its real id, because Claude Code silently drops a list entry whose id is not one of the service's own; only its display name is marked with the lending identity's name, so the two logins' connectors read apart. An entry whose id the list already holds is left out, so an id never has two owners, and the borrower's own entry wins.
 *
 * `lenders` is every identity the caller already knows lends `borrowerId` the `connectors` feature (`connectorLendersOf`), each with the list its own `GET /v1/mcp_servers` answered; a lender whose list could not be read is the caller's own concern (a refused request, a log line). `owners` names who answers for each id of `data`, which the proxy path needs to send a call on the right login.
 */
export function mergeConnectorLists(borrowerData: readonly ConnectorEntry[], lenders: readonly { readonly identity: string; readonly name: string; readonly data: readonly ConnectorEntry[] }[]): MergedConnectors {
  const owners = new Map<string, ConnectorOwner>(borrowerData.map((entry) => [entry.id, { kind: "own" }]));
  const added: ConnectorEntry[] = [];
  for (const lender of lenders) {
    for (const entry of lender.data) {
      if (!owners.has(entry.id)) {
        owners.set(entry.id, { kind: "lent", lenderId: lender.identity });
        added.push({ ...entry, display_name: `${entry.display_name ?? entry.id} (${lender.name})` });
      }
    }
  }
  return { data: [...borrowerData, ...added], owners };
}

/** Every identity that currently lends `borrowerId` its `connectors` feature, in the order `identities` is given. An identity never lends to itself. */
export function connectorLendersOf(identities: readonly Readonly<{ id: string; name: string; grants?: readonly { to: string; features: readonly GrantFeature[] }[] }>[], borrowerId: string): readonly { readonly identityId: string; readonly name: string }[] {
  return identities.filter((identity) => identity.id !== borrowerId && identity.grants?.some((grant) => grant.to === borrowerId && grant.features.includes("connectors")) === true).map((identity) => ({ identityId: identity.id, name: identity.name }));
}

const PROXY_PATH = /^(\/v1\/mcp\/)([^/?]+)(.*)$/;

/** The connector id in a `POST /v1/mcp/{server_id}` proxy call's path, or undefined for anything else on that host. */
export function connectorProxyServerId(path: string | undefined): string | undefined {
  const [, , id] = PROXY_PATH.exec(path ?? "") ?? [];
  return id === undefined ? undefined : decodeURIComponent(id);
}
