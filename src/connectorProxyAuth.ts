import type { IncomingMessage } from "node:http";

import { CONNECT_CONNECTOR_PROXY_HOST } from "./frontdoor/connect";
import { connectorLendersOf, connectorProxyServerId } from "./connectorGrants";
import type { ConnectorOwners } from "./connectorOwners";
import { lenderLoginUsable, readLenderLogin, type LenderLoginPorts } from "./lenderLogin";
import type { IdentityGrant } from "./identityGrants";

/** How long before a lender's recorded expiry this surface stops offering its login, so a borrowed call fails over to the real, unrewritten 404 rather than racing the lender's own refresh. */
const LENDER_LOGIN_GRACE_MS = 30000;

/** What building the connector-proxy bearer swap needs: the door's own identity-from-capability lookup, every identity's grants (read fresh on every call, since a grant can change mid-session), where their directories are, the ports a login read goes through, what the door remembers about who owns each connector id, and a way to read a lender's own connector ids. */
export interface ConnectorProxyAuthDeps {
  readonly identityOfToken: (token: string) => string | undefined;
  /** Every identity's grants, read fresh on every call: a thin wrapper over `listIdentities` (`identityStore.ts`) at the door's edge. */
  readonly identities: () => readonly Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[] }>[];
  readonly identitiesDir: string;
  readonly loginPorts: LenderLoginPorts;
  readonly now: () => number;
  /** Which login owns each connector id the door has served a borrower. */
  readonly owners: ConnectorOwners;
  /** The ids of a lender's own connectors, or undefined when that lender's list cannot be read right now. */
  readonly lenderConnectorIds: (lenderId: string) => Promise<ReadonlySet<string> | undefined>;
}

/**
 * The `rewriteForwardedAuthorization` hook `startConnectServer` calls for every non-routed request on an intercepted host: undefined for anything but a proxy call on a connector that a lender of the borrower owns, for a borrower whose grant still covers that lender; the same path with the lender's own bearer otherwise.
 *
 * A lent connector keeps its real id, so the owner comes from what the door remembered when it served the list. For an id it never saw listed (the door restarted while the session kept its list) the owner is found in the current lenders' own lists, and an id nobody lends is remembered as the borrower's own so its calls cost nothing further. A lender whose login cannot be used right now leaves the call to go out unchanged, which the service answers with its real refusal.
 */
export function connectorProxyAuthorizationRewriter(deps: ConnectorProxyAuthDeps): (host: string, request: IncomingMessage, tunnelToken: string | undefined) => Promise<{ readonly authorization: string; readonly url: string } | undefined> {
  const lenderOf = async (borrowerId: string, serverId: string, lenders: readonly { readonly identityId: string }[]): Promise<string | undefined> => {
    const known = deps.owners.lookup(borrowerId, serverId);
    if (known?.kind === "own") {
      return undefined;
    }
    if (known?.kind === "lent") {
      return lenders.some((lender) => lender.identityId === known.lenderId) ? known.lenderId : undefined;
    }
    let everyListRead = true;
    for (const lender of lenders) {
      const ids = await deps.lenderConnectorIds(lender.identityId);
      if (ids === undefined) {
        everyListRead = false;
      } else if (ids.has(serverId)) {
        deps.owners.learn(borrowerId, serverId, { kind: "lent", lenderId: lender.identityId });
        return lender.identityId;
      }
    }
    if (everyListRead) {
      deps.owners.learn(borrowerId, serverId, { kind: "own" });
    }
    return undefined;
  };
  return async (host, request, tunnelToken) => {
    if (host !== CONNECT_CONNECTOR_PROXY_HOST || tunnelToken === undefined) {
      return undefined;
    }
    const serverId = connectorProxyServerId(request.url);
    const borrowerId = serverId === undefined ? undefined : deps.identityOfToken(tunnelToken);
    if (serverId === undefined || borrowerId === undefined) {
      return undefined;
    }
    const lenders = connectorLendersOf(deps.identities(), borrowerId);
    const lenderId = lenders.length === 0 ? undefined : await lenderOf(borrowerId, serverId, lenders);
    if (lenderId === undefined) {
      return undefined;
    }
    const login = await readLenderLogin(deps.loginPorts, deps.identitiesDir, lenderId);
    if (login === undefined || !lenderLoginUsable(login, deps.now(), LENDER_LOGIN_GRACE_MS)) {
      return undefined;
    }
    return { authorization: `Bearer ${login.token}`, url: request.url ?? "" };
  };
}
