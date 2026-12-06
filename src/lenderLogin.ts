import path from "node:path";

import { passwordBytesOf } from "./keychainLogin";
import { claudeCodeKeychainService } from "./usage/signIn";
import type { FarmFs } from "./launcher/ports";
import type { AsyncCredentialPort } from "./credential";

/** A lender's claude.ai login as the door reads it to attach to a borrowed request: the bearer and when it stops being usable. `expiresAt` is null when the stored login carries no expiry (a token minted with none, or a scheme that never reported one), which this module reads as "usable until a request is refused", never as permanent. */
export interface LenderLogin {
  readonly token: string;
  readonly expiresAt: number | null;
}

/** What reading a lender's login needs from the machine. `run` is an asynchronous command runner, never a blocking one: the front door's event loop answers every session, so a lender's login is read without holding it. It is asked for the macOS Keychain item only on `darwin`; a `KeychainLoginError` or a read that cannot be parsed is reported by returning undefined, never thrown, since a missing or stale lender login refuses the borrowed request rather than the launch that reads it. */
export interface LenderLoginPorts {
  readonly fs: Pick<FarmFs, "readFileUtf8">;
  readonly run?: AsyncCredentialPort["runCommand"];
  readonly platform: NodeJS.Platform;
  /** The operating system user Claude Code files its Keychain items under. A configuration directory can hold an older item under another account (renewal writes a new one beside it), and a read without the account returns whichever the Keychain lists first, which can be the expired one. */
  readonly account: string;
}

const CREDENTIALS_FILE = ".credentials.json";

/** How long `security find-generic-password -g` may take before this read gives up, chosen short because the item was written by Claude Code itself (unlike a rename's copy, `security` is already on its access list) and a borrowed request should fail fast rather than hold the door's event loop. */
const KEYCHAIN_READ_TIMEOUT_MS = 5000;

/** `value`'s `key` property, or undefined when `value` is not an object or carries nothing under that name. */
function fieldOf(value: unknown, key: string): unknown {
  return typeof value === "object" && value !== null && key in value ? Reflect.get(value, key) : undefined;
}

/** Parses the `claudeAiOauth` object Claude Code stores (in `.credentials.json`, or the same shape read from the Keychain), or undefined when `raw` is not that shape. */
function parseStoredLogin(raw: string): LenderLogin | undefined {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return undefined;
  }
  const oauth = fieldOf(parsed, "claudeAiOauth") ?? parsed;
  const token = fieldOf(oauth, "accessToken");
  if (typeof token !== "string") {
    return undefined;
  }
  const expiresAt = fieldOf(oauth, "expiresAt");
  return { token, expiresAt: typeof expiresAt === "number" ? expiresAt : null };
}

/**
 * Reads identity `id`'s stored claude.ai login from its own directory (`identitiesDir/<id>`): the macOS Keychain item Claude Code files it under on `darwin` when `ports.run` can ask, else `.credentials.json` in the directory. Returns undefined when neither holds a readable login, so a caller never attaches a token it could not really read.
 *
 * Reading the Keychain item's secret (`security find-generic-password -g`) can wait on a person (an access prompt, an unlock), which this is never called expecting: a door reading a lender's login does so only to answer a request already in flight, so a caller on a time budget should prefer `.credentials.json` identities or accept that latency as the lender's own.
 */
export async function readLenderLogin(ports: LenderLoginPorts, identitiesDir: string, id: string): Promise<LenderLogin | undefined> {
  const directory = path.join(identitiesDir, id);
  if (ports.platform === "darwin" && ports.run !== undefined) {
    const service = claudeCodeKeychainService(directory);
    const read = await ports.run(["security", "find-generic-password", "-s", service, "-a", ports.account, "-g"], { timeoutMs: KEYCHAIN_READ_TIMEOUT_MS, interactive: false });
    const bytes = read.status === 0 ? passwordBytesOf(read.stderr) : undefined;
    const parsed = bytes === undefined ? undefined : parseStoredLogin(bytes.toString("utf8"));
    if (parsed !== undefined) {
      return parsed;
    }
  }
  const fromFile = ports.fs.readFileUtf8(path.join(directory, CREDENTIALS_FILE));
  return fromFile === undefined ? undefined : parseStoredLogin(fromFile);
}

/** Whether `login` is still usable right now, with `graceMs` of margin before its expiry so a request does not race it. A login with no recorded expiry is always usable, until the caller's own request is refused. */
export function lenderLoginUsable(login: LenderLogin, nowMs: number, graceMs: number): boolean {
  return login.expiresAt === null || login.expiresAt - graceMs > nowMs;
}

