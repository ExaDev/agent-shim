import { describe, expect, it } from "vitest";

import { connectorLendersOf, connectorProxyServerId, mergeConnectorLists } from "./connectorGrants";

const REAL_ID_SHAPE = /^mcpsrv_[0-9A-Za-z]+$/;

describe("mergeConnectorLists", () => {
  it("keeps a lender's own id and marks only its display name, leaving the borrower's own untouched", () => {
    const { data } = mergeConnectorLists(
      [{ id: "mcpsrv_01Own", display_name: "Own" }],
      [{ identity: "home", name: "home", data: [{ id: "mcpsrv_01Lent", display_name: "Lent" }] }],
    );
    expect(data).toEqual([
      { id: "mcpsrv_01Own", display_name: "Own" },
      { id: "mcpsrv_01Lent", display_name: "Lent (home)" },
    ]);
    expect(data.every((entry) => REAL_ID_SHAPE.test(entry.id))).toBe(true);
  });

  it("names every lender's name beside its own entries when there is more than one", () => {
    const { data } = mergeConnectorLists([], [
      { identity: "home", name: "home", data: [{ id: "mcpsrv_01A", display_name: "a" }] },
      { identity: "spare", name: "spare", data: [{ id: "mcpsrv_01B", display_name: "a" }] },
    ]);
    expect(data.map((entry) => entry.display_name)).toEqual(["a (home)", "a (spare)"]);
  });

  it("names who owns each id, the borrower for its own and the lender for what it lent", () => {
    const { owners } = mergeConnectorLists(
      [{ id: "mcpsrv_01Own" }],
      [{ identity: "home", name: "home", data: [{ id: "mcpsrv_01Lent" }] }],
    );
    expect(owners.get("mcpsrv_01Own")).toEqual({ kind: "own" });
    expect(owners.get("mcpsrv_01Lent")).toEqual({ kind: "lent", lenderId: "home" });
  });

  it("leaves out an entry whose id the list already holds, so an id never has two owners and the borrower's wins", () => {
    const { data, owners } = mergeConnectorLists(
      [{ id: "mcpsrv_01Same", display_name: "Own" }],
      [
        { identity: "home", name: "home", data: [{ id: "mcpsrv_01Same", display_name: "Lent" }, { id: "mcpsrv_01Only", display_name: "Only" }] },
        { identity: "spare", name: "spare", data: [{ id: "mcpsrv_01Only", display_name: "Only" }] },
      ],
    );
    expect(data.map((entry) => entry.id)).toEqual(["mcpsrv_01Same", "mcpsrv_01Only"]);
    expect(owners.get("mcpsrv_01Same")).toEqual({ kind: "own" });
    expect(owners.get("mcpsrv_01Only")).toEqual({ kind: "lent", lenderId: "home" });
  });
});

describe("connectorLendersOf", () => {
  const identities = [
    { id: "home", name: "home", grants: [{ to: "work", features: ["connectors" as const] }] },
    { id: "spare", name: "spare", grants: [{ to: "work", features: ["artifacts" as const] }] },
    { id: "work", name: "work", grants: [{ to: "work", features: ["connectors" as const] }] },
  ];

  it("names the identities whose grant to the borrower covers connectors, never the borrower itself or a lender of another feature", () => {
    expect(connectorLendersOf(identities, "work")).toEqual([{ identityId: "home", name: "home" }]);
  });

  it("is empty for a borrower no grant names", () => {
    expect(connectorLendersOf(identities, "stranger")).toEqual([]);
  });
});

describe("connectorProxyServerId", () => {
  it("reads the id out of a proxy call's path, and nothing from any other path", () => {
    expect(connectorProxyServerId("/v1/mcp/mcpsrv_abc")).toBe("mcpsrv_abc");
    expect(connectorProxyServerId("/v1/mcp/mcpsrv_abc?x=1")).toBe("mcpsrv_abc");
    expect(connectorProxyServerId("/v1/other")).toBeUndefined();
    expect(connectorProxyServerId(undefined)).toBeUndefined();
  });
});
