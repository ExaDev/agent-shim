import { describe, expect, it } from "vitest";

import { runDoctor } from "./doctorReport";
import { baseParams, findingsFor, identity } from "./doctorTestFixtures";

describe("runDoctor: login grants", () => {
  const lender = JSON.stringify({ name: "home", allowAmbientCredential: false, grants: [{ to: "work", features: ["artifacts"] }] });

  it("says nothing for a signed-in lender whose borrower exists", () => {
    const report = runDoctor(baseParams({ identities: [identity("home", { raw: lender }), identity("work")], platform: "linux" }));
    expect(report.findings.filter((finding) => finding.subject === "home" && finding.severity !== "pass")).toEqual([]);
  });

  it("warns of a grant naming no identity", () => {
    const report = runDoctor(baseParams({ identities: [identity("home", { raw: lender })], platform: "linux" }));
    expect(findingsFor(report, "identity").filter((finding) => finding.severity === "warn").map((finding) => finding.message)).toEqual([
      'home lends its login to identity id "work", which does not exist. Remove that entry from its identity.json.',
    ]);
  });

  it("warns of a lender with no stored login", () => {
    const report = runDoctor(baseParams({ identities: [identity("home", { raw: lender, credentialsFilePresent: false }), identity("work")], platform: "linux" }));
    expect(findingsFor(report, "sign-in").some((finding) => finding.subject === "home" && finding.message.startsWith("home lends its login but has none stored"))).toBe(true);
  });
});

