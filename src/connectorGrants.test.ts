import { describe, expect, it } from "vitest";

import { connectorBearerLender, connectorProxyPathFor, connectorProxyServerId, decodeLenderConnectorId, encodeLenderConnectorId, mergeConnectorLists } from "./connectorGrants";

const OBSERVED_REAL_ID_SUFFIX_LENGTH = 24;

describe("connector id encoding", () => {
  it("round-trips, and decodes nothing for a plain id", () => {
    const encoded = encodeLenderConnectorId("home", "mcpsrv_abc123");
    expect(decodeLenderConnectorId(encoded)).toEqual({ lenderId: "home", realId: "mcpsrv_abc123" });
    expect(decodeLenderConnectorId("mcpsrv_abc123")).toBeUndefined();
  });

  it("never collides with an id naming a lender whose own id contains the separator by accident of a real id's shape", () => {
    // A real id was observed as a fixed 31-character alphabet with no ':'; a decode on one of those finds no marker and returns undefined.
    expect(decodeLenderConnectorId("mcpsrv_" + "a".repeat(OBSERVED_REAL_ID_SUFFIX_LENGTH))).toBeUndefined();
  });
});

describe("mergeConnectorLists", () => {
  it("folds each lender's list in with a re-encoded id and a suffixed display name, and leaves the borrower's own untouched", () => {
    const merged = mergeConnectorLists(
      [{ id: "mcpsrv_own", display_name: "Own" }],
      [{ identity: "home", name: "home", data: [{ id: "mcpsrv_lent", display_name: "Lent" }] }],
    );
    expect(merged).toEqual([
      { id: "mcpsrv_own", display_name: "Own" },
      { id: encodeLenderConnectorId("home", "mcpsrv_lent"), display_name: "claude.ai Lent (home)" },
    ]);
  });

  it("names every lender's name beside its own entries when there is more than one", () => {
    const merged = mergeConnectorLists([], [
      { identity: "home", name: "home", data: [{ id: "a" }] },
      { identity: "spare", name: "spare", data: [{ id: "a" }] },
    ]);
    expect(merged.map((entry) => entry.display_name)).toEqual(["claude.ai a (home)", "claude.ai a (spare)"]);
  });
});

describe("connectorBearerLender", () => {
  const identities = [{ id: "home", name: "home", grants: [{ to: "work", features: ["connectors" as const] }] }, { id: "work", name: "work" }];

  it("names the lender for an id it encoded, while the grant still covers connectors", () => {
    expect(connectorBearerLender(encodeLenderConnectorId("home", "real"), "work", identities)).toEqual({ lenderId: "home", realId: "real" });
  });

  it("is undefined for the borrower's own id, and for a lender id the grant no longer covers", () => {
    expect(connectorBearerLender("mcpsrv_own", "work", identities)).toBeUndefined();
    expect(connectorBearerLender(encodeLenderConnectorId("home", "real"), "spare", identities)).toBeUndefined();
  });
});

describe("connectorProxyServerId and connectorProxyPathFor", () => {
  it("reads the id out of a proxy call's path, and nothing from any other path", () => {
    expect(connectorProxyServerId("/v1/mcp/mcpsrv_abc")).toBe("mcpsrv_abc");
    expect(connectorProxyServerId("/v1/mcp/mcpsrv_abc?x=1")).toBe("mcpsrv_abc");
    expect(connectorProxyServerId("/v1/other")).toBeUndefined();
    expect(connectorProxyServerId(undefined)).toBeUndefined();
  });

  it("swaps only the id segment, keeping the query string and leaving a non-matching path alone", () => {
    expect(connectorProxyPathFor("/v1/mcp/encoded?x=1", "real")).toBe("/v1/mcp/real?x=1");
    expect(connectorProxyPathFor("/v1/other", "real")).toBe("/v1/other");
  });
});
