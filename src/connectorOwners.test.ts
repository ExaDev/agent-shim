import { describe, expect, it } from "vitest";

import { createConnectorOwners, type ConnectorOwner } from "./connectorOwners";

const lentBy = (lenderId: string): ConnectorOwner => ({ kind: "lent", lenderId });

describe("createConnectorOwners", () => {
  it("answers undefined for an id it has not seen, and for a borrower it knows nothing of", () => {
    const owners = createConnectorOwners();
    expect(owners.lookup("work", "mcpsrv_01A")).toBeUndefined();
    owners.remember("work", new Map([["mcpsrv_01A", lentBy("home")]]));
    expect(owners.lookup("other", "mcpsrv_01A")).toBeUndefined();
  });

  it("replaces everything known about a borrower when a new list is remembered, which is how a revoked lender's ids leave it", () => {
    const owners = createConnectorOwners();
    owners.remember("work", new Map([["mcpsrv_01A", lentBy("home")], ["mcpsrv_01Own", { kind: "own" }]]));
    owners.remember("work", new Map([["mcpsrv_01Own", { kind: "own" }]]));
    expect(owners.lookup("work", "mcpsrv_01A")).toBeUndefined();
    expect(owners.lookup("work", "mcpsrv_01Own")).toEqual({ kind: "own" });
  });

  it("adds one owner found outside a list without touching the rest, and keeps borrowers apart", () => {
    const owners = createConnectorOwners();
    owners.remember("work", new Map([["mcpsrv_01Own", { kind: "own" }]]));
    owners.learn("work", "mcpsrv_01B", lentBy("home"));
    owners.learn("away", "mcpsrv_01B", lentBy("spare"));
    expect(owners.lookup("work", "mcpsrv_01B")).toEqual(lentBy("home"));
    expect(owners.lookup("work", "mcpsrv_01Own")).toEqual({ kind: "own" });
    expect(owners.lookup("away", "mcpsrv_01B")).toEqual(lentBy("spare"));
  });
});
