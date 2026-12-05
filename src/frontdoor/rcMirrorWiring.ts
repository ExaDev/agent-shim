import { listIdentities } from "../identityStore";
import { readLenderLogin, lenderLoginUsable, type LenderLoginPorts } from "../lenderLogin";
import type { LayoutPaths } from "../paths";
import { realIsProcessAlive } from "../realPorts";
import { createRcMirrorHub, type RcMirrorHub } from "./rcMirrorHub";
import { createRcSessionRegistryReader, rcRegistryIdentitiesOf } from "./rcSessionRegistry";
import { realRcSessionRegistryFs } from "./rcSessionRegistryFs";
import { realRcUpstreamPorts } from "./rcUpstreamPorts";

/** How long a controller's login must still be good for before a mirror is made under it, so a call does not race its expiry. */
const CONTROLLER_LOGIN_GRACE_MS = 60_000;
/** How long a mirror waits before reopening a read stream that ended or failed. */
const MIRROR_RETRY_MS = 3000;

/** The headers Claude Code's own session calls carry that the upstream checks: the API version and the OAuth beta that admits a claude.ai bearer. */
const UPSTREAM_CLIENT_HEADERS: Readonly<Record<string, string>> = { "anthropic-version": "2023-06-01", "anthropic-beta": "oauth-2025-04-20" };

/**
 * The hub that mirrors each self-hosted session to the logins that granted its identity `remote-control`, wired to this machine: grants read from the identity store, mirror titles from the Claude Code session registry, each controller's login read without blocking the door's event loop, calls dialled over the door's interception-proof agent. `inject` delivers a controller's client event to the session and is supplied late because the surface it targets is built with this hub's observer.
 */
export function createRealRcMirrorHub(paths: LayoutPaths, loginPorts: LenderLoginPorts, inject: (sessionId: string, payload: Readonly<Record<string, unknown>>) => void, log: (line: string) => void): RcMirrorHub {
  const readRegistry = createRcSessionRegistryReader({ fs: realRcSessionRegistryFs, identities: () => rcRegistryIdentitiesOf(paths), isRunning: realIsProcessAlive });
  return createRcMirrorHub({
    identities: () => listIdentities(paths).flatMap((entry) => (entry.problem === undefined ? [{ id: entry.id, name: entry.name, grants: entry.identity.grants }] : [])),
    controllerHeaders: async (identityId) => {
      const login = await readLenderLogin(loginPorts, paths.identitiesDir, identityId);
      return login === undefined || !lenderLoginUsable(login, Date.now(), CONTROLLER_LOGIN_GRACE_MS) ? undefined : { login: { ...UPSTREAM_CLIENT_HEADERS, authorization: `Bearer ${login.token}` }, client: UPSTREAM_CLIENT_HEADERS };
    },
    ports: realRcUpstreamPorts(),
    injectClientEvent: inject,
    sleep: async (ms) => {
      await new Promise<void>((resolve) => {
        setTimeout(resolve, ms);
      });
    },
    retryMs: MIRROR_RETRY_MS,
    now: () => Date.now(),
    titleOf: (sessionId) => readRegistry().get(sessionId)?.name,
    log,
  });
}
