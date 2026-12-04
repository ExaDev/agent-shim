/**
 * What one identity lets another do with its claude.ai login. A grant is stored on the lending identity and names the borrower by id, so a rename changes nothing it says. Pure decisions only: the files are `identityStore.ts`'s.
 */

/** The things a grant can cover. */
export const GRANT_FEATURES = ["remote-control", "artifacts", "connectors", "server-tools"] as const;
export type GrantFeature = (typeof GRANT_FEATURES)[number];

/** Which sessions a `remote-control` grant covers: every session of the borrower (`"all"`, chosen explicitly) or the named session ids only, as `frontdoor rc list` shows them. */
export type GrantSessions = "all" | readonly string[];

/** One borrower's grant: the borrowing identity's id and what it may use the lender's login for. `sessions` is the scope of the `remote-control` feature and is held exactly when that feature is: a grant never mirrors a session it does not name unless it says `"all"`. */
export interface IdentityGrant {
  readonly to: string;
  readonly features: readonly GrantFeature[];
  readonly sessions?: GrantSessions;
}

/** Why a grant's remote-control scope cannot be used: it has the feature without a scope, or a scope without the feature. Undefined when the grant is consistent. */
export function grantScopeProblem(grant: IdentityGrant): "missing-scope" | "scope-without-feature" | undefined {
  const holdsRemoteControl = grant.features.includes("remote-control");
  if (holdsRemoteControl && grant.sessions === undefined) {
    return "missing-scope";
  }
  return !holdsRemoteControl && grant.sessions !== undefined ? "scope-without-feature" : undefined;
}

/** Whether `grant` covers the `remote-control` feature for the session `sessionId`: held with an explicit scope that is every session or names it. A grant with no scope covers nothing. */
export function grantCoversSession(grant: IdentityGrant, sessionId: string): boolean {
  if (!grant.features.includes("remote-control") || grant.sessions === undefined) {
    return false;
  }
  return grant.sessions === "all" || grant.sessions.includes(sessionId);
}

/** The grant's features as a person reads them: the remote-control feature carries its scope, such as `remote-control (all sessions)` or `remote-control (cse_a, cse_b)`, and one without a scope says so. */
export function describeGrantFeatures(grant: Pick<IdentityGrant, "features" | "sessions">): string {
  return grant.features
    .map((feature) => {
      if (feature !== "remote-control") {
        return feature;
      }
      const scope = grant.sessions === undefined ? "no scope: not usable" : grant.sessions === "all" ? "all sessions" : grant.sessions.join(", ");
      return `remote-control (${scope})`;
    })
    .join(", ");
}

/** `held` and `added` joined: either being every session makes it every session, otherwise the union of the named ids, sorted so a stored scope reads the same however it was typed. */
function mergeSessions(held: GrantSessions | undefined, added: GrantSessions | undefined): GrantSessions | undefined {
  if (held === undefined || added === undefined) {
    return held ?? added;
  }
  if (held === "all" || added === "all") {
    return "all";
  }
  return [...new Set([...held, ...added])].sort((first, second) => first.localeCompare(second));
}

/** `features` once each, in the order of `GRANT_FEATURES`, so a stored grant reads the same however it was typed. */
function canonicalFeatures(features: readonly GrantFeature[]): GrantFeature[] {
  return GRANT_FEATURES.filter((feature) => features.includes(feature));
}

/** `grants` with `features` added to what `borrowerId` already holds, and `sessions` joined to the remote-control scope it holds. Grants are ordered by borrower id. The caller guarantees `sessions` is given exactly when `features` names `remote-control`. */
export function withGrant(grants: readonly IdentityGrant[], borrowerId: string, features: readonly GrantFeature[], sessions?: GrantSessions): IdentityGrant[] {
  const existing = grants.find((grant) => grant.to === borrowerId);
  const merged = mergeSessions(existing?.sessions, sessions);
  const added: IdentityGrant = { to: borrowerId, features: canonicalFeatures([...(existing?.features ?? []), ...features]), ...(merged === undefined ? {} : { sessions: merged }) };
  return [...grants.filter((grant) => grant.to !== borrowerId), added].sort((first, second) => first.to.localeCompare(second.to));
}

/** `grants` with `features` taken from what `borrowerId` holds, or everything it holds when `features` is undefined. A grant left with no feature is dropped, and taking `remote-control` takes its scope with it. */
export function withoutGrant(grants: readonly IdentityGrant[], borrowerId: string, features: readonly GrantFeature[] | undefined): IdentityGrant[] {
  return grants.flatMap((grant) => {
    if (grant.to !== borrowerId) {
      return [grant];
    }
    const kept = features === undefined ? [] : grant.features.filter((feature) => !features.includes(feature));
    if (kept.length === 0) {
      return [];
    }
    return [{ to: grant.to, features: kept, ...(kept.includes("remote-control") && grant.sessions !== undefined ? { sessions: grant.sessions } : {}) }];
  });
}

/** `grants` with the sessions `sessionIds` taken out of the remote-control scope `borrowerId` holds. A scope left empty takes the `remote-control` feature with it. A grant with no named-session scope (none held, or every session) is left as it is: the caller refuses that case beforehand. */
export function withoutGrantSessions(grants: readonly IdentityGrant[], borrowerId: string, sessionIds: readonly string[]): IdentityGrant[] {
  return grants.flatMap((grant) => {
    if (grant.to !== borrowerId || grant.sessions === undefined || grant.sessions === "all") {
      return [grant];
    }
    const remaining = grant.sessions.filter((id) => !sessionIds.includes(id));
    if (remaining.length > 0) {
      return [{ to: grant.to, features: grant.features, sessions: remaining }];
    }
    const kept = grant.features.filter((feature) => feature !== "remote-control");
    return kept.length === 0 ? [] : [{ to: grant.to, features: kept }];
  });
}

/** One login `borrowerId` may use: the lending identity and what its grant covers. */
export interface BorrowedLogin {
  readonly from: string;
  readonly features: readonly GrantFeature[];
  /** The remote-control scope, held exactly when `features` holds `remote-control` (and the stored grant has one). */
  readonly sessions?: GrantSessions;
}

/** Every login the identities among `identities` lend to `borrowerId`, in the order given, each lender named by what `identities` calls it. */
export function loginsLentTo(identities: readonly Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[] }>[], borrowerId: string): BorrowedLogin[] {
  return identities.flatMap((identity) => (identity.id === borrowerId ? [] : (identity.grants ?? []).filter((grant) => grant.to === borrowerId).map((grant) => ({ from: identity.name, features: grant.features, ...(grant.sessions === undefined ? {} : { sessions: grant.sessions }) }))));
}
