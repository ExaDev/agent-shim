import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { UsageError } from "./cliError";
import { addIdentity, grantIdentityLogin, IdentityNotFoundError, readIdentity, removeIdentity, revokeIdentityLogin } from "./identityStore";
import { buildLayoutPaths, type LayoutPaths } from "./paths";

describe("login grants between identities", () => {
  let root: string;
  let paths: LayoutPaths;

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), "identity-store-grants-test-"));
    paths = buildLayoutPaths(root);
    addIdentity(paths, "home");
    addIdentity(paths, "work");
  });

  afterEach(() => {
    fs.rmSync(root, { recursive: true, force: true });
  });

  it("lends nothing until granted", () => {
    expect(readIdentity(paths, "home")?.grants).toBeUndefined();
  });

  it("stores a grant on the lender and removes the field once everything is revoked", () => {
    grantIdentityLogin(paths, { lender: "home", borrower: "work" }, ["connectors", "artifacts"]);
    expect(readIdentity(paths, "home")?.grants).toEqual([{ to: "work", features: ["artifacts", "connectors"] }]);
    expect(readIdentity(paths, "work")?.grants).toBeUndefined();
    revokeIdentityLogin(paths, { lender: "home", borrower: "work" }, undefined);
    expect(readIdentity(paths, "home")?.grants).toBeUndefined();
  });

  it("refuses an identity granting itself and a borrower that does not exist", () => {
    expect(() => grantIdentityLogin(paths, { lender: "home", borrower: "home" }, ["artifacts"])).toThrow(UsageError);
    expect(() => grantIdentityLogin(paths, { lender: "home", borrower: "nobody" }, ["artifacts"])).toThrow(IdentityNotFoundError);
  });

  it("refuses a Codex identity on either side", () => {
    addIdentity(paths, "codex-one", { agent: "codex" });
    expect(() => grantIdentityLogin(paths, { lender: "codex-one", borrower: "work" }, ["artifacts"])).toThrow(UsageError);
    expect(() => grantIdentityLogin(paths, { lender: "home", borrower: "codex-one" }, ["artifacts"])).toThrow(UsageError);
  });

  it("drops grants naming a removed identity, so a later identity given its id inherits none", () => {
    grantIdentityLogin(paths, { lender: "home", borrower: "work" }, ["artifacts"]);
    removeIdentity(paths, "work");
    expect(readIdentity(paths, "home")?.grants).toBeUndefined();
  });
});
