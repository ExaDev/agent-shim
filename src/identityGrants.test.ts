import { describe, expect, it } from "vitest";

import { describeGrantFeatures, grantCoversSession, grantScopeProblem, loginsLentTo, withGrant, withoutGrant, withoutGrantSessions } from "./identityGrants";

describe("withGrant", () => {
  it("adds features to what a borrower holds, once each and in the declared order", () => {
    const granted = withGrant([{ to: "work", features: ["connectors"] }], "work", ["artifacts", "connectors"]);
    expect(granted).toEqual([{ to: "work", features: ["artifacts", "connectors"] }]);
  });

  it("keeps other borrowers' grants, ordered by borrower", () => {
    const granted = withGrant([{ to: "work", features: ["artifacts"] }], "home", ["remote-control"], "all");
    expect(granted).toEqual([
      { to: "home", features: ["remote-control"], sessions: "all" },
      { to: "work", features: ["artifacts"] },
    ]);
  });

  it("joins named sessions to those already held, sorted and once each", () => {
    const granted = withGrant([{ to: "work", features: ["remote-control"], sessions: ["cse_b"] }], "work", ["remote-control"], ["cse_c", "cse_a", "cse_b"]);
    expect(granted).toEqual([{ to: "work", features: ["remote-control"], sessions: ["cse_a", "cse_b", "cse_c"] }]);
  });

  it("lets every session absorb named ones, and keeps the scope when another feature is added", () => {
    expect(withGrant([{ to: "work", features: ["remote-control"], sessions: ["cse_a"] }], "work", ["remote-control"], "all")).toEqual([{ to: "work", features: ["remote-control"], sessions: "all" }]);
    expect(withGrant([{ to: "work", features: ["remote-control"], sessions: "all" }], "work", ["remote-control"], ["cse_a"])).toEqual([{ to: "work", features: ["remote-control"], sessions: "all" }]);
    expect(withGrant([{ to: "work", features: ["remote-control"], sessions: ["cse_a"] }], "work", ["artifacts"])).toEqual([{ to: "work", features: ["remote-control", "artifacts"], sessions: ["cse_a"] }]);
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

  it("takes the scope with the remote-control feature, and keeps it while the feature stays", () => {
    const scoped = [{ to: "work", features: ["remote-control", "artifacts"] as const, sessions: ["cse_a"] }];
    expect(withoutGrant(scoped, "work", ["remote-control"])).toEqual([{ to: "work", features: ["artifacts"] }]);
    expect(withoutGrant(scoped, "work", ["artifacts"])).toEqual([{ to: "work", features: ["remote-control"], sessions: ["cse_a"] }]);
  });
});

describe("withoutGrantSessions", () => {
  const scoped = [{ to: "work", features: ["remote-control", "artifacts"] as const, sessions: ["cse_a", "cse_b"] }];

  it("takes the named sessions out and keeps the rest of the scope", () => {
    expect(withoutGrantSessions(scoped, "work", ["cse_a"])).toEqual([{ to: "work", features: ["remote-control", "artifacts"], sessions: ["cse_b"] }]);
  });

  it("takes the remote-control feature with the last session, and drops a grant left with nothing", () => {
    expect(withoutGrantSessions(scoped, "work", ["cse_a", "cse_b"])).toEqual([{ to: "work", features: ["artifacts"] }]);
    expect(withoutGrantSessions([{ to: "work", features: ["remote-control"], sessions: ["cse_a"] }], "work", ["cse_a"])).toEqual([]);
  });

  it("leaves a grant covering every session, and another borrower's grant, alone", () => {
    const all = [{ to: "work", features: ["remote-control"] as const, sessions: "all" as const }];
    expect(withoutGrantSessions(all, "work", ["cse_a"])).toEqual(all);
    expect(withoutGrantSessions(scoped, "home", ["cse_a"])).toEqual(scoped);
  });
});

describe("grantCoversSession", () => {
  it("covers a session only through the remote-control feature with a scope that is every session or names it", () => {
    expect(grantCoversSession({ to: "w", features: ["remote-control"], sessions: "all" }, "cse_a")).toBe(true);
    expect(grantCoversSession({ to: "w", features: ["remote-control"], sessions: ["cse_a"] }, "cse_a")).toBe(true);
    expect(grantCoversSession({ to: "w", features: ["remote-control"], sessions: ["cse_a"] }, "cse_b")).toBe(false);
    expect(grantCoversSession({ to: "w", features: ["remote-control"] }, "cse_a")).toBe(false);
    expect(grantCoversSession({ to: "w", features: ["artifacts"], sessions: "all" }, "cse_a")).toBe(false);
  });
});

describe("grantScopeProblem", () => {
  it("names a remote-control grant with no scope and a scope with no feature, and nothing for a consistent grant", () => {
    expect(grantScopeProblem({ to: "w", features: ["remote-control"] })).toBe("missing-scope");
    expect(grantScopeProblem({ to: "w", features: ["artifacts"], sessions: "all" })).toBe("scope-without-feature");
    expect(grantScopeProblem({ to: "w", features: ["remote-control"], sessions: ["cse_a"] })).toBeUndefined();
    expect(grantScopeProblem({ to: "w", features: ["artifacts"] })).toBeUndefined();
  });
});

describe("describeGrantFeatures", () => {
  it("shows the remote-control scope beside the feature", () => {
    expect(describeGrantFeatures({ features: ["remote-control", "artifacts"], sessions: ["cse_a", "cse_b"] })).toBe("remote-control (cse_a, cse_b), artifacts");
    expect(describeGrantFeatures({ features: ["remote-control"], sessions: "all" })).toBe("remote-control (all sessions)");
    expect(describeGrantFeatures({ features: ["remote-control"] })).toBe("remote-control (no scope: not usable)");
  });
});

describe("loginsLentTo", () => {
  it("names each lender of a borrower with what it lends", () => {
    const identities = [
      { id: "h", name: "home", grants: [{ to: "w", features: ["remote-control", "artifacts"] as const, sessions: ["cse_a"] }] },
      { id: "w", name: "work" },
    ];
    expect(loginsLentTo(identities, "w")).toEqual([{ from: "home", features: ["remote-control", "artifacts"], sessions: ["cse_a"] }]);
    expect(loginsLentTo(identities, "h")).toEqual([]);
  });
});
