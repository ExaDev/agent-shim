import type { IncomingMessage } from "node:http";

import { CONNECT_CONNECTOR_PROXY_HOST } from "./frontdoor/connect";
import { connectorBearerLender, connectorProxyPathFor, connectorProxyServerId } from "./connectorGrants";
import { lenderLoginUsable, readLenderLogin, type LenderLoginPorts } from "./lenderLogin";
import type { IdentityGrant } from "./identityGrants";

/** How long before a lender's recorded expiry this surface stops offering its login, so a borrowed call fails over to the real, unrewritten 404 rather than racing the lender's own refresh. */
const LENDER_LOGIN_GRACE_MS = 30000;

/** What building the connector-proxy bearer swap needs: the door's own identity-from-capability lookup, every identity's grants (read fresh on every call, since a grant can change mid-session), where their directories are, and the ports a login read needs. */
export interface ConnectorProxyAuthDeps {
  readonly identityOfToken: (token: string) => string | undefined;
  /** Every identity's grants, read fresh on every call: a thin wrapper over `listIdentities` (`identityStore.ts`) at the door's edge. */
  readonly identities: () => readonly Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[] }>[];
  readonly identitiesDir: string;
  readonly loginPorts: LenderLoginPorts;
  readonly now: () => number;
}

/**
 * The `rewriteForwardedAuthorization` hook `startConnectServer` calls for every non-routed request on an intercepted host: undefined for anything but a proxy call on a connector id this swap itself encoded, for a borrower whose grant still covers it and whose lender has a usable stored login; otherwise the request reaches the real proxy exactly as the client sent it, which answers a lender id with no live grant the same `404` it would an id belonging to nobody.
 */
export function connectorProxyAuthorizationRewriter(deps: ConnectorProxyAuthDeps): (host: string, request: IncomingMessage, tunnelToken: string | undefined) => Promise<{ readonly authorization: string; readonly url: string } | undefined> {
  return async (host, request, tunnelToken) => {
    if (host !== CONNECT_CONNECTOR_PROXY_HOST || tunnelToken === undefined) {
      return undefined;
    }
    const serverId = connectorProxyServerId(request.url);
    const borrowerId = serverId === undefined ? undefined : deps.identityOfToken(tunnelToken);
    const decoded = serverId === undefined || borrowerId === undefined ? undefined : connectorBearerLender(serverId, borrowerId, deps.identities());
    if (decoded === undefined) {
      return undefined;
    }
    const login = await readLenderLogin(deps.loginPorts, deps.identitiesDir, decoded.lenderId);
    if (login === undefined || !lenderLoginUsable(login, deps.now(), LENDER_LOGIN_GRACE_MS)) {
      return undefined;
    }
    return { authorization: `Bearer ${login.token}`, url: connectorProxyPathFor(request.url ?? "", decoded.realId) };
  };
}

