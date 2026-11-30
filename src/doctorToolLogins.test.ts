import { describe, expect, it } from "vitest";

import { runDoctor } from "./doctorReport";
import { baseParams, findingsFor, identity } from "./doctorTestFixtures";

describe("runDoctor: tool-login choices", () => {
  const covered = JSON.stringify({ name: "work", allowAmbientCredential: false, toolLogins: { design: "home" } });
  const lenderGranting = JSON.stringify({ name: "home", allowAmbientCredential: false, grants: [{ to: "work", features: ["server-tools"] }] });

  it("says nothing for a surface served by a lender that currently grants server-tools", () => {
    const report = runDoctor(baseParams({ identities: [identity("home", { raw: lenderGranting }), identity("work", { raw: covered })], platform: "linux" }));
    expect(report.findings.filter((finding) => finding.subject === "work" && finding.severity !== "pass")).toEqual([]);
  });

  it("warns of a tool login naming no identity", () => {
    const report = runDoctor(baseParams({ identities: [identity("work", { raw: covered })], platform: "linux" }));
    expect(findingsFor(report, "identity").filter((finding) => finding.severity === "warn").map((finding) => finding.message)).toEqual([
      'work serves "design" from identity id "home", which does not exist. Remove that entry from its identity.json.',
    ]);
  });

  it("warns of a tool login naming a real identity that does not currently grant server-tools", () => {
    const report = runDoctor(baseParams({ identities: [identity("home"), identity("work", { raw: covered })], platform: "linux" }));
    expect(findingsFor(report, "identity").filter((finding) => finding.severity === "warn").map((finding) => finding.message)).toEqual([
      'work serves "design" from identity id "home", which does not currently grant it "server-tools". Grant it, or remove the tool login.',
    ]);
  });
});
