import { describe, expect, it } from "vitest";

import { lenderLoginUsable, readLenderLogin, type LenderLoginPorts } from "./lenderLogin";
import type { RunPort } from "./launcher/ports";

describe("readLenderLogin", () => {
  const fsOf = (files: Readonly<Record<string, string>>): LenderLoginPorts["fs"] => ({ readFileUtf8: (p) => files[p] });

  it("reads the credentials file off macOS", () => {
    const login = readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": JSON.stringify({ claudeAiOauth: { accessToken: "tok", expiresAt: 123 } }) }), platform: "linux" }, "/identities", "home");
    expect(login).toEqual({ token: "tok", expiresAt: 123 });
  });

  it("returns undefined for a missing or unreadable file", () => {
    expect(readLenderLogin({ fs: fsOf({}), platform: "linux" }, "/identities", "home")).toBeUndefined();
    expect(readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": "not json" }), platform: "linux" }, "/identities", "home")).toBeUndefined();
  });

  it("prefers the Keychain item on darwin, reading only its secret", () => {
    // A password holding a double quote (real stored logins are JSON) comes back from `security -g` in its hex form, never the quoted text form, which the comment on `passwordBytesOf` explains.
    const run: RunPort = { run: (command, args) => (command === "security" && args.includes("-g") ? { status: 0, stdout: "", stderr: 'password: 0x7b22616363657373546f6b656e223a226b632d746f6b222c22657870697265734174223a3939397d  "..."' } : { status: 1, stdout: "", stderr: "" }) };
    const login = readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": JSON.stringify({ claudeAiOauth: { accessToken: "file-tok", expiresAt: 1 } }) }), run, platform: "darwin" }, "/identities", "home");
    expect(login).toEqual({ token: "kc-tok", expiresAt: 999 });
  });

  it("falls back to the file when the Keychain holds nothing", () => {
    const run: RunPort = { run: () => ({ status: 44, stdout: "", stderr: "" }) };
    const login = readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": JSON.stringify({ claudeAiOauth: { accessToken: "file-tok", expiresAt: 1 } }) }), run, platform: "darwin" }, "/identities", "home");
    expect(login).toEqual({ token: "file-tok", expiresAt: 1 });
  });
});

describe("lenderLoginUsable", () => {
  const GRACE_MS = 100;
  const EXPIRES_AT_MS = 1000;
  const JUST_BEFORE_GRACE_MS = EXPIRES_AT_MS - GRACE_MS / 2;
  const FAR_FUTURE_MS = EXPIRES_AT_MS * EXPIRES_AT_MS;

  it("is usable with margin before its expiry, and always when none is recorded", () => {
    expect(lenderLoginUsable({ token: "t", expiresAt: EXPIRES_AT_MS }, 0, GRACE_MS)).toBe(true);
    expect(lenderLoginUsable({ token: "t", expiresAt: EXPIRES_AT_MS }, JUST_BEFORE_GRACE_MS, GRACE_MS)).toBe(false);
    expect(lenderLoginUsable({ token: "t", expiresAt: null }, FAR_FUTURE_MS, GRACE_MS)).toBe(true);
  });
});
