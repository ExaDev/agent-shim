import { describe, expect, it } from "vitest";

import { rcControllersOf } from "./rcControlGrants";

describe("rcControllersOf", () => {
  const identities = [
    { id: "home", name: "home", grants: [{ to: "work", features: ["remote-control" as const] }] },
    { id: "spare", name: "spare", grants: [{ to: "work", features: ["artifacts" as const] }] },
    { id: "work", name: "work", grants: [{ to: "work", features: ["remote-control" as const] }] },
  ];

  it("names every identity granting remote-control to the session's identity, never itself", () => {
    expect(rcControllersOf(identities, "work")).toEqual([{ identityId: "home", name: "home" }]);
  });

  it("names none for an identity nobody grants to", () => {
    expect(rcControllersOf(identities, "home")).toEqual([]);
  });
});
