import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

// A merge made with the workflow token starts no push run, so it is released only if the auto-merge dispatches ci.yml and ci.yml accepts the dispatch.
const workflow = (name: string): string => readFileSync(`.github/workflows/${name}`, "utf-8");

describe("releasing a bot-merged commit", () => {
  it("dispatches ci.yml after an auto-merge, with the permission to do so", () => {
    expect(workflow("dependabot-auto-merge.yml")).toContain("gh workflow run ci.yml --ref main");
    expect(workflow("dependabot-auto-merge.yml")).toMatch(/^\s+actions: write/m);
  });

  it("accepts the dispatch", () => {
    expect(workflow("ci.yml")).toMatch(/^\s+workflow_dispatch:/m);
  });
});
