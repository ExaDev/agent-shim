import { describe, expect, it } from "vitest";

import type { CredentialCommandResult } from "./credential";
import { lenderLoginUsable, readLenderLogin, type LenderLoginPorts } from "./lenderLogin";

describe("readLenderLogin", () => {
  const fsOf = (files: Readonly<Record<string, string>>): LenderLoginPorts["fs"] => ({ readFileUtf8: (p) => files[p] });

  it("reads the credentials file off macOS", async () => {
    const login = await readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": JSON.stringify({ claudeAiOauth: { accessToken: "tok", expiresAt: 123 } }) }), platform: "linux", account: "me" }, "/identities", "home");
    expect(login).toEqual({ token: "tok", expiresAt: 123 });
  });

  it("returns undefined for a missing or unreadable file", async () => {
    expect(await readLenderLogin({ fs: fsOf({}), platform: "linux", account: "me" }, "/identities", "home")).toBeUndefined();
    expect(await readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": "not json" }), platform: "linux", account: "me" }, "/identities", "home")).toBeUndefined();
  });

  it("prefers the Keychain item on darwin, reading only its secret", async () => {
    // A password holding a double quote (real stored logins are JSON) comes back from `security -g` in its hex form, never the quoted text form, which the comment on `passwordBytesOf` explains.
    const reply = (status: number, stderr: string): CredentialCommandResult => ({ status, stdout: "", stderr, timedOut: false });
    const run: NonNullable<LenderLoginPorts["run"]> = async (argv) => Promise.resolve(argv[0] === "security" && argv.includes("-g") ? reply(0, 'password: 0x7b22616363657373546f6b656e223a226b632d746f6b222c22657870697265734174223a3939397d  "..."') : reply(1, ""));
    const login = await readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": JSON.stringify({ claudeAiOauth: { accessToken: "file-tok", expiresAt: 1 } }) }), run, platform: "darwin", account: "me" }, "/identities", "home");
    expect(login).toEqual({ token: "kc-tok", expiresAt: 999 });
  });

  it("reads the item filed under the operating system user, never an older one beside it", async () => {
    // Renewal writes a fresh item under the OS user and leaves the earlier one under another account; without `-a` the Keychain answers with the earlier one.
    const reply = (stderr: string): CredentialCommandResult => ({ status: 0, stdout: "", stderr, timedOut: false });
    const hexOf = (text: string): string => `password: 0x${Buffer.from(text).toString("hex")}  "..."`;
    const stale = hexOf(JSON.stringify({ claudeAiOauth: { accessToken: "stale-tok", expiresAt: 1 } }));
    const fresh = hexOf(JSON.stringify({ claudeAiOauth: { accessToken: "fresh-tok", expiresAt: 2 } }));
    const run: NonNullable<LenderLoginPorts["run"]> = async (argv) => Promise.resolve(reply(argv.includes("-a") && argv[argv.indexOf("-a") + 1] === "me" ? fresh : stale));
    const login = await readLenderLogin({ fs: fsOf({}), run, platform: "darwin", account: "me" }, "/identities", "home");
    expect(login).toEqual({ token: "fresh-tok", expiresAt: 2 });
  });

  it("falls back to the file when the Keychain holds nothing", async () => {
    const run: NonNullable<LenderLoginPorts["run"]> = async () => Promise.resolve({ status: 44, stdout: "", stderr: "", timedOut: false });
    const login = await readLenderLogin({ fs: fsOf({ "/identities/home/.credentials.json": JSON.stringify({ claudeAiOauth: { accessToken: "file-tok", expiresAt: 1 } }) }), run, platform: "darwin", account: "me" }, "/identities", "home");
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
