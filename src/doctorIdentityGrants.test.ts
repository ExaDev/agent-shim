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

  it("names the command that scopes a remote-control grant stored without sessions", () => {
    const unscoped = JSON.stringify({ name: "home", allowAmbientCredential: false, grants: [{ to: "work", features: ["remote-control"] }] });
    const report = runDoctor(baseParams({ identities: [identity("home", { raw: unscoped }), identity("work")], platform: "linux" }));
    const warnings = findingsFor(report, "identity").filter((finding) => finding.severity === "warn").map((finding) => finding.message);
    expect(warnings).toHaveLength(1);
    expect(warnings[0]).toContain("covers none");
    expect(warnings[0]).toContain("agent-shim identity grant home --to work --feature remote-control --session <id>");
    expect(warnings[0]).toContain("--all-sessions");
  });

  it("says nothing for a remote-control grant that names its sessions or every session", () => {
    for (const sessions of [["cse_a"], "all"]) {
      const scoped = JSON.stringify({ name: "home", allowAmbientCredential: false, grants: [{ to: "work", features: ["remote-control"], sessions }] });
      const report = runDoctor(baseParams({ identities: [identity("home", { raw: scoped }), identity("work")], platform: "linux" }));
      expect(report.findings.filter((finding) => finding.subject === "home" && finding.severity !== "pass")).toEqual([]);
    }
  });

  it("warns of a session scope on a grant without the remote-control feature", () => {
    const stray = JSON.stringify({ name: "home", allowAmbientCredential: false, grants: [{ to: "work", features: ["artifacts"], sessions: "all" }] });
    const report = runDoctor(baseParams({ identities: [identity("home", { raw: stray }), identity("work")], platform: "linux" }));
    expect(findingsFor(report, "identity").filter((finding) => finding.severity === "warn").map((finding) => finding.message)).toEqual([
      'home names remote-control sessions for identity id "work" without granting the remote-control feature, so they cover nothing. Remove `sessions` from that entry in its identity.json.',
    ]);
  });
});
