import { describe, expect, it } from "vitest";

import type { IdentityGrant } from "./identityGrants";
import { rcControllersOf } from "./rcControlGrants";

const remoteControl = (to: string, sessions?: IdentityGrant["sessions"]): IdentityGrant => ({ to, features: ["remote-control"], ...(sessions === undefined ? {} : { sessions }) });

describe("rcControllersOf", () => {
  const identities = [
    { id: "home", name: "home", grants: [remoteControl("work", "all")] },
    { id: "spare", name: "spare", grants: [{ to: "work", features: ["artifacts" as const] }] },
    { id: "work", name: "work", grants: [remoteControl("work", "all")] },
  ];

  it("names every identity granting remote-control for every session to the session's identity, never itself", () => {
    expect(rcControllersOf(identities, "work", "cse_a")).toEqual([{ identityId: "home", name: "home" }]);
  });

  it("names none for an identity nobody grants to", () => {
    expect(rcControllersOf(identities, "home", "cse_a")).toEqual([]);
  });

  it("names a controller for a session its grant lists, and for no other session", () => {
    const scoped = [{ id: "home", name: "home", grants: [remoteControl("work", ["cse_a", "cse_b"])] }];
    expect(rcControllersOf(scoped, "work", "cse_a")).toEqual([{ identityId: "home", name: "home" }]);
    expect(rcControllersOf(scoped, "work", "cse_c")).toEqual([]);
  });

  it("names no controller for a remote-control grant that names no scope", () => {
    expect(rcControllersOf([{ id: "home", name: "home", grants: [remoteControl("work")] }], "work", "cse_a")).toEqual([]);
  });

  it("combines grants from several identities, each by its own scope", () => {
    const mixed = [
      { id: "home", name: "home", grants: [remoteControl("work", ["cse_a"])] },
      { id: "away", name: "away", grants: [remoteControl("work", "all")] },
    ];
    expect(rcControllersOf(mixed, "work", "cse_a").map((controller) => controller.identityId)).toEqual(["home", "away"]);
    expect(rcControllersOf(mixed, "work", "cse_z").map((controller) => controller.identityId)).toEqual(["away"]);
  });
});
