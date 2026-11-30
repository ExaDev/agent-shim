/**
 * What one identity lets another do with its claude.ai login. A grant is stored on the lending identity and names the borrower by id, so a rename changes nothing it says. Pure decisions only: the files are `identityStore.ts`'s.
 */

/** The things a grant can cover. */
export const GRANT_FEATURES = ["remote-control", "artifacts", "connectors", "server-tools"] as const;
export type GrantFeature = (typeof GRANT_FEATURES)[number];

/** One borrower's grant: the borrowing identity's id and what it may use the lender's login for. */
export interface IdentityGrant {
  readonly to: string;
  readonly features: readonly GrantFeature[];
}

/** `features` once each, in the order of `GRANT_FEATURES`, so a stored grant reads the same however it was typed. */
function canonicalFeatures(features: readonly GrantFeature[]): GrantFeature[] {
  return GRANT_FEATURES.filter((feature) => features.includes(feature));
}

/** `grants` with `features` added to what `borrowerId` already holds. Grants are ordered by borrower id. */
export function withGrant(grants: readonly IdentityGrant[], borrowerId: string, features: readonly GrantFeature[]): IdentityGrant[] {
  const held = grants.find((grant) => grant.to === borrowerId)?.features ?? [];
  const added: IdentityGrant = { to: borrowerId, features: canonicalFeatures([...held, ...features]) };
  return [...grants.filter((grant) => grant.to !== borrowerId), added].sort((first, second) => first.to.localeCompare(second.to));
}

/** `grants` with `features` taken from what `borrowerId` holds, or everything it holds when `features` is undefined. A grant left with no feature is dropped. */
export function withoutGrant(grants: readonly IdentityGrant[], borrowerId: string, features: readonly GrantFeature[] | undefined): IdentityGrant[] {
  return grants.flatMap((grant) => {
    if (grant.to !== borrowerId) {
      return [grant];
    }
    const kept = features === undefined ? [] : grant.features.filter((feature) => !features.includes(feature));
    return kept.length === 0 ? [] : [{ to: grant.to, features: kept }];
  });
}

/** One login `borrowerId` may use: the lending identity and what its grant covers. */
export interface BorrowedLogin {
  readonly from: string;
  readonly features: readonly GrantFeature[];
}

/** Every login the identities among `identities` lend to `borrowerId`, in the order given, each lender named by what `identities` calls it. */
export function loginsLentTo(identities: readonly Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[] }>[], borrowerId: string): BorrowedLogin[] {
  return identities.flatMap((identity) => (identity.id === borrowerId ? [] : (identity.grants ?? []).filter((grant) => grant.to === borrowerId).map((grant) => ({ from: identity.name, features: grant.features }))));
}
