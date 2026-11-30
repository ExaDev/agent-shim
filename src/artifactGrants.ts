import type { GrantFeature } from "./identityGrants";

/** One artifact entry a `frames` list answers with, kept to the fields an owner decision needs; a caller passes the rest through untouched. */
export interface ArtifactFrameEntry {
  readonly slug: string;
  readonly owner_account?: string;
  readonly [key: string]: unknown;
}

/** What one identity's own, already-read artifact list answered, and the grants it currently gives this borrower. */
export interface ArtifactSource {
  readonly identityId: string;
  readonly frames: readonly ArtifactFrameEntry[];
}

/** `borrower`'s merged artifact list: its own frames first, then each lender's, in the order `lenders` is given. Claude Code's own list carries no identity marker of its own, so nothing here needs to rewrite a slug the way a connector id is rewritten; what a later request needs is the owner, which `artifactOwnerOf` answers from the same sources. */
export function mergeArtifactFrames(borrowerFrames: readonly ArtifactFrameEntry[], lenders: readonly ArtifactSource[]): ArtifactFrameEntry[] {
  return [...borrowerFrames, ...lenders.flatMap((lender) => lender.frames)];
}

/** Which identity a request naming `slug` should be sent under: the borrower itself if its own list carries the slug, else the first lender (in `lenders`' order) whose list does, else undefined (an unknown slug stays the borrower's, exactly as it would with no grant in play at all). */
export function artifactOwnerOf(slug: string, borrowerId: string, borrowerFrames: readonly ArtifactFrameEntry[], lenders: readonly ArtifactSource[]): string | undefined {
  if (borrowerFrames.some((frame) => frame.slug === slug)) {
    return borrowerId;
  }
  return lenders.find((lender) => lender.frames.some((frame) => frame.slug === slug))?.identityId;
}

/** Whether `feature` grants cover reaching `lenderId`'s artifacts for `borrowerId`, from the identities `lendersOf`-shaped data already carries. Mirrors the connector grant check (`connectorGrants.ts`'s `connectorBearerLender`); kept separate since the two features are granted and revoked independently. */
export function artifactGrantCovers(lenderId: string, borrowerId: string, identities: readonly Readonly<{ id: string; grants?: readonly { to: string; features: readonly GrantFeature[] }[] }>[]): boolean {
  const lender = identities.find((identity) => identity.id === lenderId);
  return lender?.grants?.some((grant) => grant.to === borrowerId && grant.features.includes("artifacts")) === true;
}
