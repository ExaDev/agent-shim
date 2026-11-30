import { describe, expect, it } from "vitest";

import { loginsLentTo, withGrant, withoutGrant } from "./identityGrants";

describe("withGrant", () => {
  it("adds features to what a borrower holds, once each and in the declared order", () => {
    const granted = withGrant([{ to: "work", features: ["connectors"] }], "work", ["artifacts", "connectors"]);
    expect(granted).toEqual([{ to: "work", features: ["artifacts", "connectors"] }]);
  });

  it("keeps other borrowers' grants, ordered by borrower", () => {
    const granted = withGrant([{ to: "work", features: ["artifacts"] }], "home", ["remote-control"]);
    expect(granted).toEqual([
      { to: "home", features: ["remote-control"] },
      { to: "work", features: ["artifacts"] },
    ]);
  });
});

describe("withoutGrant", () => {
  const grants = [{ to: "work", features: ["artifacts", "connectors"] as const }];

  it("takes only the named features", () => {
    expect(withoutGrant(grants, "work", ["artifacts"])).toEqual([{ to: "work", features: ["connectors"] }]);
  });

  it("drops a grant left with nothing, and everything when no feature is named", () => {
    expect(withoutGrant(grants, "work", ["artifacts", "connectors"])).toEqual([]);
    expect(withoutGrant(grants, "work", undefined)).toEqual([]);
  });

  it("leaves another borrower's grant alone", () => {
    expect(withoutGrant(grants, "home", undefined)).toEqual(grants);
  });
});

describe("loginsLentTo", () => {
  it("names each lender of a borrower with what it lends", () => {
    const identities = [
      { id: "h", name: "home", grants: [{ to: "w", features: ["artifacts"] as const }] },
      { id: "w", name: "work" },
    ];
    expect(loginsLentTo(identities, "w")).toEqual([{ from: "home", features: ["artifacts"] }]);
    expect(loginsLentTo(identities, "h")).toEqual([]);
  });
});
