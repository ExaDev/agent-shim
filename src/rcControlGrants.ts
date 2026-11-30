import type { IdentityGrant } from "./identityGrants";

/** One identity that may remote-control a session running on another identity: its id (what a worker-half client authenticates its own CONNECT and session calls as) and display name (what a controller's own session list would show, once the worker-half client exists to register under it). */
export interface RcController {
  readonly identityId: string;
  readonly name: string;
}

/**
 * Every identity that currently grants `sessionIdentityId` the `remote-control` feature, in the order `identities` is given: the controllers a Remote Control mirror would register this session's worker under, alongside the session's own login. An identity never controls its own session through a grant (it already can, directly), so `sessionIdentityId` itself is never returned even if it names a grant to itself.
 */
export function rcControllersOf(identities: readonly Readonly<{ id: string; name: string; grants?: readonly IdentityGrant[] }>[], sessionIdentityId: string): RcController[] {
  return identities.flatMap((identity) =>
    identity.id !== sessionIdentityId && identity.grants?.some((grant) => grant.to === sessionIdentityId && grant.features.includes("remote-control")) === true
      ? [{ identityId: identity.id, name: identity.name }]
      : [],
  );
}
