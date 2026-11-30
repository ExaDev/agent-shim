import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { addIdentity, IdentityNotFoundError, readIdentity, setToolLogin } from "./identityStore";
import { buildLayoutPaths, type LayoutPaths } from "./paths";

describe("tool-login choices", () => {
  let root: string;
  let paths: LayoutPaths;

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), "identity-store-tool-logins-test-"));
    paths = buildLayoutPaths(root);
    addIdentity(paths, "home");
    addIdentity(paths, "work");
  });

  afterEach(() => {
    fs.rmSync(root, { recursive: true, force: true });
  });

  it("serves nothing from another login until chosen", () => {
    expect(readIdentity(paths, "work")?.toolLogins).toBeUndefined();
  });

  it("stores a choice by the lender's id, and removes the field once every choice is cleared", () => {
    setToolLogin(paths, "work", "design", "home");
    expect(readIdentity(paths, "work")?.toolLogins).toEqual({ design: "home" });
    setToolLogin(paths, "work", "design", false);
    expect(readIdentity(paths, "work")?.toolLogins).toBeUndefined();
  });

  it("keeps a second surface's choice when only one is cleared", () => {
    setToolLogin(paths, "work", "design", "home");
    setToolLogin(paths, "work", "pages", "home");
    setToolLogin(paths, "work", "design", false);
    expect(readIdentity(paths, "work")?.toolLogins).toEqual({ pages: "home" });
  });

  it("refuses an unknown borrower or an unknown lender", () => {
    expect(() => setToolLogin(paths, "nobody", "design", "home")).toThrow(IdentityNotFoundError);
    expect(() => setToolLogin(paths, "work", "design", "nobody")).toThrow(IdentityNotFoundError);
  });
});
