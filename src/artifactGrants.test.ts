import { describe, expect, it } from "vitest";

import { artifactGrantCovers, artifactOwnerOf, mergeArtifactFrames } from "./artifactGrants";

describe("mergeArtifactFrames", () => {
  it("puts the borrower's own frames first, then each lender's in order", () => {
    const merged = mergeArtifactFrames(
      [{ slug: "own" }],
      [{ identityId: "home", frames: [{ slug: "home-a" }] }, { identityId: "spare", frames: [{ slug: "spare-a" }] }],
    );
    expect(merged.map((frame) => frame.slug)).toEqual(["own", "home-a", "spare-a"]);
  });
});

describe("artifactOwnerOf", () => {
  const lenders = [{ identityId: "home", frames: [{ slug: "shared-doc" }] }];

  it("names the borrower for its own slug, a lender for one only it lists, and nothing for an unknown slug", () => {
    expect(artifactOwnerOf("own-doc", "work", [{ slug: "own-doc" }], lenders)).toBe("work");
    expect(artifactOwnerOf("shared-doc", "work", [{ slug: "own-doc" }], lenders)).toBe("home");
    expect(artifactOwnerOf("nowhere", "work", [{ slug: "own-doc" }], lenders)).toBeUndefined();
  });

  it("prefers the borrower's own slug over a lender's when the same slug appears in both, since a true collision cannot happen but a stale read could coincide", () => {
    expect(artifactOwnerOf("shared-doc", "work", [{ slug: "shared-doc" }], lenders)).toBe("work");
  });
});

describe("artifactGrantCovers", () => {
  const identities = [{ id: "home", grants: [{ to: "work", features: ["artifacts" as const] }] }, { id: "work" }];

  it("is true only for the borrower the grant names and the artifacts feature", () => {
    expect(artifactGrantCovers("home", "work", identities)).toBe(true);
    expect(artifactGrantCovers("home", "spare", identities)).toBe(false);
    expect(artifactGrantCovers("work", "home", identities)).toBe(false);
  });
});
