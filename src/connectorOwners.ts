/** Whose login answers for one connector in a borrower's merged list: the borrower's own, or the lender whose list the connector came from. */
export type ConnectorOwner = { readonly kind: "own" } | { readonly kind: "lent"; readonly lenderId: string };

/**
 * What the door has learned about which login owns each connector id a borrower can call. A lent connector keeps its real id (Claude Code drops a list entry whose id is not one of the service's own), so a proxy call can only be routed back to its lender by remembering which list each id came from.
 */
export interface ConnectorOwners {
  /** Replaces everything known about `borrowerId` with the owners of the list the door has just served: an id the new list no longer holds is forgotten, which is how a lender's connectors leave the memo after a revoke. */
  readonly remember: (borrowerId: string, owners: ReadonlyMap<string, ConnectorOwner>) => void;
  /** Records one owner found outside a list merge (a call for an id the door never saw listed, resolved from the lenders' own lists). */
  readonly learn: (borrowerId: string, serverId: string, owner: ConnectorOwner) => void;
  /** Who owns `serverId` for `borrowerId`, or undefined when the door has not seen it. */
  readonly lookup: (borrowerId: string, serverId: string) => ConnectorOwner | undefined;
}

/** An empty memo, held in the door's memory only: it is rebuilt by the next list the borrower fetches, and until then the proxy path resolves an unseen id from the lenders' own lists. */
export function createConnectorOwners(): ConnectorOwners {
  const byBorrower = new Map<string, Map<string, ConnectorOwner>>();
  return {
    remember: (borrowerId, owners) => {
      byBorrower.set(borrowerId, new Map(owners));
    },
    learn: (borrowerId, serverId, owner) => {
      const owned = byBorrower.get(borrowerId) ?? new Map<string, ConnectorOwner>();
      owned.set(serverId, owner);
      byBorrower.set(borrowerId, owned);
    },
    lookup: (borrowerId, serverId) => byBorrower.get(borrowerId)?.get(serverId),
  };
}
