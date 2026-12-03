import type { HeadroomSocketTarget } from "../headroom/socket";
import type { HeadroomDecision } from "./headroomDecision";
import { restoreCredentials, type CredentialCustody } from "./custody";
import type { FrontDoorLaunch } from "./state";
import type { PipelineDeps, ResponseObserver, RouteResolution } from "./pipeline";
import { AUTH_HEADER, HOP_ID_HEADER, HOP_SECRET_HEADER, PROVIDER_HEADER, internalHeaderValue, parseProviderPath, type RoutedRequest } from "./route";

/** Everything the two listeners' pipelines are assembled from. */
export interface DoorPipelineDeps {
  readonly resolveRoute: (request: RoutedRequest) => Promise<RouteResolution>;
  /** Whether a presented capability belongs to a live registered launch, read fresh on every request since launches come and go. */
  readonly isLiveToken: (token: string) => boolean;
  /** The id of the identity the live launch holding a token runs as, when it recorded one. */
  readonly identityOfToken: (token: string) => string | undefined;
  /** The live launch holding a token, which the request's session carries so per-launch state is keyed on the launch that sent it. */
  readonly launchOfToken: (token: string) => FrontDoorLaunch | undefined;
  /** The headroom daemon's socket as it stands right now, authenticated: undefined while the daemon is down, a refusal when the recorded socket fails the owner-only check. */
  readonly headroomSocket: () => HeadroomSocketTarget | undefined;
  /** This generation's hop secret: held only in this process's memory, set on what the hop sends headroom and demanded back on the direct listener. */
  readonly hopSecret: string;
  /** The per-session headroom decision both pipelines consult, shared so a session's choice is one fact across listeners. */
  readonly headroomDecision: HeadroomDecision;
  /** Where the hop parks a provider session's real credentials while its request crosses headroom. */
  readonly custody: CredentialCustody;
  /** The response middleware the client-facing pipeline runs at every response head: usage tracking registers here. */
  readonly responseObservers: readonly ResponseObserver[];
  /** The provider a name stands for; see `PipelineDeps.canonicalProvider`. */
  readonly canonicalProvider: (name: string) => string;
  readonly now: () => number;
  readonly log: (line: string) => void;
  /** See `PipelineDeps.mergeConnectorList`; absent carries the client-facing pipeline's field as absent too, so a door with no connector grants wired adds nothing to this path. */
  readonly mergeConnectorList?: (identityId: string | undefined, bodyText: string) => Promise<string>;
  /** See `PipelineDeps.lendWebSearch`; absent carries the client-facing pipeline's field as absent too. */
  readonly lendWebSearch?: (identityId: string) => Promise<string | undefined>;
}

/** One header's single value: a repeated internal header is malformed, and admission refuses rather than guessing which copy counts. */
function singleValue(value: string | readonly string[] | undefined): string | undefined {
  return typeof value === "string" ? value : undefined;
}

/** The client-facing listeners' admission: the request must present a live launch's capability, and is routed with its headers unchanged; it also states the identity the launch recorded, which stands for a request carrying no identity header of its own. */
export function admitLaunch(isLiveToken: (token: string) => boolean, identityOfToken: (token: string) => string | undefined, launchOfToken: (token: string) => FrontDoorLaunch | undefined): PipelineDeps["admit"] {
  return (request) => {
    const token = singleValue(request.headers[AUTH_HEADER]);
    if (token === undefined || !isLiveToken(token)) {
      return { ok: false, message: "agent-shim front door: this request carries no capability from a live agent-shim launch" };
    }
    const identity = identityOfToken(token);
    const launch = launchOfToken(token);
    return { ok: true, headers: { ...request.forwardable }, ...(identity === undefined ? {} : { identity }), ...(launch === undefined ? {} : { launch }) };
  };
}

/**
 * The direct listener's admission: only what this door's own headroom hop sent back gets through. The request must carry this generation's hop secret and a custody id that is live for the provider its path or session names (a provider session's hop may carry either form, since its request's path can be a bare API path the door rewrites by provider header); the hop's placeholder credentials are then swapped for the real ones the client sent. Anything else (a forged or stale id, an id for another provider, a missing secret) is refused before any route sees it, so nothing that reaches this plain-HTTP port can spend a credential it was never handed.
 */
function admitHop(hopSecret: string, custody: CredentialCustody): PipelineDeps["admit"] {
  return (request) => {
    if (singleValue(request.headers[HOP_SECRET_HEADER]) !== hopSecret) {
      return { ok: false, message: "agent-shim front door: the direct listener serves only this door's own headroom hop" };
    }
    const hopId = singleValue(request.headers[HOP_ID_HEADER]);
    const provider = parseProviderPath(new URL(request.url, "http://127.0.0.1").pathname)?.provider ?? internalHeaderValue(request.headers, PROVIDER_HEADER);
    const credentials = hopId === undefined || provider === undefined ? undefined : custody.redeem(hopId, provider);
    if (credentials === undefined) {
      return { ok: false, message: "agent-shim front door: this request names no live headroom hop for its provider" };
    }
    return { ok: true, headers: restoreCredentials(request.forwardable, credentials) };
  };
}

/**
 * Assembles the pipelines the door's listeners serve: the client-facing one (the provider listener and the CONNECT surface's routed paths), which applies the headroom hop and admits live launches; and the direct one headroom forwards back to, which never hops again and admits only the hop's own requests. Both production and the end-to-end tests build their door from this, so the tests exercise the same admission and custody wiring the daemon runs.
 */
export function createDoorPipelines(deps: DoorPipelineDeps): { readonly clientFacing: PipelineDeps; readonly direct: PipelineDeps } {
  return {
    clientFacing: {
      resolveRoute: deps.resolveRoute,
      // The response middleware hook point, where usage tracking registers. The direct listener registers none, because its responses are consumed by headroom, not by the client: the entry the client sees is where observation belongs, and observing both would record every hopped request twice.
      responseObservers: deps.responseObservers,
      admit: admitLaunch(deps.isLiveToken, deps.identityOfToken, deps.launchOfToken),
      headroom: { headroomSocket: deps.headroomSocket, hopSecret: deps.hopSecret, custody: deps.custody, log: deps.log },
      headroomDecision: deps.headroomDecision,
      canonicalProvider: deps.canonicalProvider,
      now: deps.now,
      log: deps.log,
      ...(deps.mergeConnectorList === undefined ? {} : { mergeConnectorList: deps.mergeConnectorList }),
      ...(deps.lendWebSearch === undefined ? {} : { lendWebSearch: deps.lendWebSearch }),
    },
    direct: {
      resolveRoute: deps.resolveRoute,
      responseObservers: [],
      admit: admitHop(deps.hopSecret, deps.custody),
      answersHeadroomHop: true,
      headroomDecision: deps.headroomDecision,
      canonicalProvider: deps.canonicalProvider,
      now: deps.now,
      log: deps.log,
    },
  };
}
