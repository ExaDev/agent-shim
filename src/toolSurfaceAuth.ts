import type { IncomingMessage } from "node:http";

import { CONNECT_INTERCEPT_HOST } from "./frontdoor/connect";
import type { IdentityGrant } from "./identityGrants";
import { lenderLoginUsable, readLenderLogin, type LenderLoginPorts } from "./lenderLogin";
import type { ToolSurface } from "./toolLogins";

/** How long before a lender's recorded expiry this surface stops offering its login, so a borrowed call fails over to the borrower's own request rather than racing the lender's own refresh. */
const LENDER_LOGIN_GRACE_MS = 30000;

/** Each first-party surface's path prefix on the API host, matched on a segment boundary so `/v1/designs` is not `/v1/design`. */
const SURFACE_PATHS: readonly (readonly [ToolSurface, string])[] = [
  ["design", "/v1/design"],
  ["claude-test", "/v1/claude/test"],
  ["pages", "/v1/pages"],
  ["triggers", "/v1/code/triggers"],
  ["triggers", "/v1/code/webhook-triggers"],
];

/** Which borrowable surface a request path on the API host belongs to, undefined for inference and everything else. */
export function toolSurfaceOfPath(url: string | undefined): ToolSurface | undefined {
  const path = url?.split("?", 1)[0];
  if (path === undefined) {
    return undefined;
  }
  return SURFACE_PATHS.find(([, prefix]) => path === prefix || path.startsWith(`${prefix}/`))?.[0];
}

/** What building the tool-surface bearer swap needs: the same shape the connector swap takes, with each identity's chosen lenders added. */
export interface ToolSurfaceAuthDeps {
  readonly identityOfToken: (token: string) => string | undefined;
  /** Every identity's grants and tool-login choices, read fresh on every call, since either can change mid-session. */
  readonly identities: () => readonly Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[]; toolLogins?: Readonly<Partial<Record<ToolSurface, string>>> }>[];
  readonly identitiesDir: string;
  readonly loginPorts: LenderLoginPorts;
  readonly now: () => number;
  /** Told each time a request is put on a lender's login, with who and what: the one record that a lent call went out on the lender's bearer rather than the borrower's own, since the response is the same either way. Never given the bearer. */
  readonly onLent?: (lent: LentRequest) => void;
}

/** One request moved onto a lender's login: the surface (a server-provided tool surface, or `artifacts` for the artifact service), the borrower whose session made it and the lender whose login served it, by identity name. */
export interface LentRequest {
  readonly surface: ToolSurface | "artifacts";
  readonly borrower: string;
  readonly lender: string;
}

/**
 * The bearer of the lender a borrower chose for `surface`, when that lender still grants `server-tools` to the borrower and its stored login is usable; undefined otherwise, so the caller leaves the request on the borrower's own login. Grants and choices are read fresh on every call, since either can change mid-session.
 */
export async function lendingBearer(deps: Omit<ToolSurfaceAuthDeps, "identityOfToken">, borrowerId: string, surface: ToolSurface): Promise<string | undefined> {
  const identities = deps.identities();
  const borrower = identities.find((identity) => identity.id === borrowerId);
  const lenderId = borrower?.toolLogins?.[surface];
  const granted = lenderId !== undefined && identities.find((identity) => identity.id === lenderId)?.grants?.some((grant) => grant.to === borrowerId && grant.features.includes("server-tools")) === true;
  const login = granted ? await readLenderLogin(deps.loginPorts, deps.identitiesDir, lenderId) : undefined;
  if (borrower === undefined || lenderId === undefined || login === undefined || !lenderLoginUsable(login, deps.now(), LENDER_LOGIN_GRACE_MS)) {
    return undefined;
  }
  deps.onLent?.({ surface, borrower: borrower.name, lender: identities.find((identity) => identity.id === lenderId)?.name ?? lenderId });
  return login.token;
}

/**
 * The `rewriteForwardedAuthorization` hook for the first-party tool surfaces: the lender's bearer, with the path unchanged, for a launch whose identity chose that lender for the surface and is still granted `server-tools` by it; undefined otherwise, so the request keeps its own login exactly as it does with no choice made.
 */
export function toolSurfaceAuthorizationRewriter(deps: ToolSurfaceAuthDeps): (host: string, request: IncomingMessage, tunnelToken: string | undefined) => Promise<{ readonly authorization: string; readonly url: string } | undefined> {
  return async (host, request, tunnelToken) => {
    const surface = host === CONNECT_INTERCEPT_HOST && tunnelToken !== undefined ? toolSurfaceOfPath(request.url) : undefined;
    const borrowerId = surface === undefined || tunnelToken === undefined ? undefined : deps.identityOfToken(tunnelToken);
    const token = surface === undefined || borrowerId === undefined || request.url === undefined ? undefined : await lendingBearer(deps, borrowerId, surface);
    return token === undefined || request.url === undefined ? undefined : { authorization: `Bearer ${token}`, url: request.url };
  };
}
