import type { IncomingHttpHeaders, IncomingMessage, ServerResponse } from "node:http";

import { HTTP_STATUS } from "../codex/http";
import { CLIENT_SESSION_ID_PATTERN, type RequestClass } from "../usage/schema";
import type { HeadroomDecision } from "./headroomDecision";
import { applyHeadroomHop, headroomReady, type HeadroomHopDeps } from "./headroomHop";
import { requestClassOf } from "./mainLoopRoute";
import type { Lineage } from "./lineage";
import type { FrontDoorLaunch } from "./state";
import { CLIENT_SESSION_HEADER, SERVED_MODEL_HEADER, identifyRequest, withCanonicalProviderTarget, type FrontDoorRoute, type ModelChoice, type RoutedRequest, type RoutedResponse, type SessionIdentity } from "./route";
import { isTransientReadError } from "../readableConfig";
import { configFaultOf } from "../config/load";
import { quietLog } from "../keepTicking";
import { bufferingRoutedResponse } from "./bufferingRoutedResponse";
import { withLentWebSearch } from "./webSearchLending";

/** The one path `mergeConnectorList` ever applies to. */
const MCP_SERVERS_PATH = "/v1/mcp_servers";

/** What one routed response looked like as it started back to the client: the typed event response middleware observes. */
export interface RoutedResponseEvent {
  readonly session: SessionIdentity;
  /** The route that served the response. */
  readonly route: string;
  /** The request's method. */
  readonly method: string;
  /** The request target's path, without its query string. */
  readonly path: string;
  /** The path the request was actually served on, without its query string: the target a routing layer resolved, when it rewrote the request, and the request's own path otherwise. Usage attribution reads this, so a request a provider's `routes` sent to another provider is recorded against the provider that served it. */
  readonly servedPath: string;
  /** When the pipeline received the request, in epoch milliseconds from the injected clock. */
  readonly receivedAt: number;
  /** Whether the request crossed the headroom hop on its way upstream, as decided by the pipeline for this request (a session's headroom flag alone does not say: the route may be ineligible or no daemon wired). */
  readonly viaHeadroom: boolean;
  /** Where the request sits in its conversation thread, known once the hop has read the body. Undefined for a request that did not cross the hop or was not a messages request. */
  readonly lineage: Lineage | undefined;
  /** The model choice this response answers, when a routing layer chose among alternatives for the request's model name (a virtual model's or a tier alias's selection): the name the session asked for and the providers it could have landed on. Filled before the head is written, by the resolution or by the serving route, so middleware reading it at the head always sees it. */
  readonly modelChoice: ModelChoice | undefined;
  /** The model name the request's own body carried, when it crossed the headroom hop (whose reading of the body is the only client-facing look at it) and named a model. The record builder pairs it with the model the response body was served under to recognise a choice the serving translator made behind the hop, whose own noting cannot reach this pipeline through the daemon. */
  readonly requestedModel: string | undefined;
  /** Claude Code's own id for the conversation, from the request's `x-claude-code-session-id` header; undefined when the client sent none. Unlike the launch's session id it changes when the conversation is cleared, so it is what ties a request to the client's per-conversation cost. */
  readonly clientSessionId: string | undefined;
  /** The request's class as Claude Code stated it in `x-claude-code-request-class` (`main`, `subagent`, `workflow`, `compaction`, `auxiliary`, `side_reply`); `subagent` for a request that states no class but carries `x-claude-code-agent-id` (a launch not asked for the class header); undefined when the client sent neither. */
  readonly requestClass: RequestClass | undefined;
  readonly status: number;
  readonly headers: Readonly<Record<string, string>>;
}

/** How a routed response's body finished: written to the end, or cut short (the client went away, or the route destroyed the response after an upstream failure). */
export type ResponseOutcome = "completed" | "aborted";

/**
 * Follows one response's body as the client receives it. `chunk` sees each chunk after it has been handed to the client's socket, so observing never holds a byte back; `end` is called exactly once, when the body has finished either way. Like the observer that returned it, a body observer that throws is logged and dropped for the rest of that response, never allowed to break it.
 */
export interface ResponseBodyObserver {
  readonly chunk: (chunk: Uint8Array) => void;
  readonly end: (outcome: ResponseOutcome) => void;
}

/**
 * Response middleware: called once per routed response, in registration order, once the route's response head is known and before any of it is written to the client. It returns a body observer when it wants to follow the body, or undefined when the head was all it needed. Observing must be side-effect-only: an observer that throws is logged and skipped, never allowed to break routing, and an observer must not block the response.
 *
 * Usage tracking registers here (see `src/usage/middleware.ts`): the head carries the rate-limit headers, and the body carries the token usage.
 */
export type ResponseObserver = (event: RoutedResponseEvent) => ResponseBodyObserver | undefined;

/** The channel a route reports the model it sends over (see `RouteResolution.servedModelReport`): a holder the resolver creates and the route's consumer fills in, since the route is built before anything has said who listens. */
export interface ServedModelReport {
  listener?: (model: string) => void;
}

/** The outcome of resolving a request's target to a route. */
export type RouteResolution =
  | { readonly ok: true; readonly route: FrontDoorRoute; /** The request this resolution serves, when resolving it rewrote the original (a routed request carries a body the route's own scan replayed): consumers that read the body again, the headroom hop above all, must read this one, because the original's remainder is teed into the replay and stalls once the replay's buffer fills. Absent when the resolution serves the original request as received. */ readonly request?: RoutedRequest; /** The model choice this resolution made, when resolving the request's model name chose among alternatives (a virtual model's or a family's selection through its mode) and served it under a member's own name. */ readonly modelChoice?: ModelChoice; /** The model name the request's own body carried, when resolving it read the body: the name the session asked for, before any rewrite. */ readonly requestedModel?: string; /** The model the provider the request is routed to is sent, as far as resolving it can tell: the one a qualified name, a bare provider name's default or the member a virtual model or family selected names, or the one a `routes` entry rewrote it to. The model `auto` is named as `auto` here, which is no sent model: the route's `servedModelReport` carries the one it sends. Absent when the request chose no model. */ readonly servedModel?: string; /** Where the model an `http` provider's route finally sends is reported, once it is known: for the model `auto` the route reads the server's list when it serves the request, and serves a retry under another model when the server refuses the first, so what was sent is known only then. The consumer that records the resolution sets `listener`; the route calls it with each model it sends. Absent when no route of the resolution reports one. */ readonly servedModelReport?: ServedModelReport }
  | { readonly ok: false; readonly status: number; readonly message: string };

/** Everything the ordered pipeline depends on, injected so it runs against fakes in tests. */
export interface PipelineDeps {
  /** Resolves the route a request's target names, reading whatever configuration the route needs. */
  readonly resolveRoute: (request: RoutedRequest) => Promise<RouteResolution>;
  /** The response middleware chain, run in order at each response head. This is where usage capture registers. */
  readonly responseObservers: readonly ResponseObserver[];
  /**
   * The headroom hop, applied BEFORE a route whose declaration admits it whenever the session's launch resolved headroom on: headroom needs the Anthropic-shaped request, so it always sits in front of a translator, never behind one. Omitted by a listener that serves routes directly (the direct listener headroom forwards an in-process route back to), or when no headroom is wired.
   */
  readonly headroom?: HeadroomHopDeps;
  /** Decides per session whether a request crosses the hop, keeping a session's choice while its prompt cache could be warm. The session's launch flag is only the choice it asks for. */
  readonly headroomDecision: HeadroomDecision;
  /** Whether this pipeline's responses go to this door's own headroom hop (the direct listener's do, and nothing else's): it then carries the model its route reported sending in the response head (`SERVED_MODEL_HEADER`), which the client-facing pipeline's hop reads, since the client-facing resolution that has a listener for it is not the route that sends. */
  readonly answersHeadroomHop?: boolean;
  /** The provider a name stands for, so a session launched under a provider's former name is served by the provider now called something else: applied to the session's provider and to a provider-scoped target before anything is routed, so every later step, the usage records included, sees the current name. */
  readonly canonicalProvider: (name: string) => string;
  /** The clock response middleware times requests by, in epoch milliseconds. */
  readonly now: () => number;
  readonly log: (line: string) => void;
  /**
   * The listener's admission step, run after identification and before anything is routed: it decides whether the request may be routed at all and with which headers. A client-facing listener admits a request carrying the per-launch capability of a live registered session, unchanged; the direct listener admits only what this process's own headroom hop sent back (the generation's hop secret plus a live custody id for the provider the path names) and swaps the hop's placeholder credentials for the real ones. A refused request is answered 401 without ever reaching a route, so a loopback process that never launched through agent-shim cannot spend a session's credentials or quota.
   */
  readonly admit: (request: AdmissionRequest) => Admission;
  /**
   * Merges each lender's own connector list into a borrower session's `GET /v1/mcp_servers` answer, given the session's identity id (undefined when none resolved, in which case the body passes through unchanged) and the body the route actually wrote. Absent on a listener that never serves this path meaningfully (the direct hop's own resolution, say) or when nothing in the configuration lends connectors to anyone, so the common case buffers nothing.
   */
  readonly mergeConnectorList?: (identityId: string | undefined, bodyText: string) => Promise<string>;
  /**
   * The bearer of the lender the admitting launch's identity chose to serve web search, given that identity's id (taken from the admission, never from a client header), or undefined when it chose none or the lender no longer grants it. Claude Code's web-search side call is then sent on that bearer instead of the borrower's own. Absent when nothing in the configuration lends web search to anyone, so no request is read for it.
   */
  readonly lendWebSearch?: (identityId: string) => Promise<string | undefined>;
}

/** What the admission step sees of one request. */
interface AdmissionRequest {
  /** The request target exactly as received. */
  readonly url: string;
  /** Every header as received, internal ones included: the capability and hop headers live here. */
  readonly headers: Readonly<IncomingHttpHeaders>;
  /** The headers the identity step judged forwardable, internal ones stripped. */
  readonly forwardable: Readonly<IncomingHttpHeaders>;
}

/** The admission step's verdict: route with these headers, or refuse with this message. */
type Admission =
  | {
      readonly ok: true;
      readonly headers: IncomingHttpHeaders;
      /** The identity id the admitting launch runs as, when the admission knows it: it stands for a request that carries no identity header of its own. */
      readonly identity?: string;
      /** The live launch holding the capability the request presented, when the admission knows it. */
      readonly launch?: FrontDoorLaunch;
    }
  | { readonly ok: false; readonly message: string };

/** One request as a transport hands it to the pipeline, before anything has been identified or routed. */
export interface PipelineRequest {
  readonly method: string;
  /** The request target exactly as received, path and query together. */
  readonly url: string;
  readonly headers: IncomingHttpHeaders;
  /** The request's body stream. */
  readonly body: IncomingMessage;
  /** Aborted the moment the client goes away. */
  readonly signal: AbortSignal;
  readonly response: ServerResponse;
}

/** The Anthropic error type for an HTTP status, so Claude Code classifies a front-door failure the way it would one from the real API. */
function errorTypeFor(status: number): string {
  switch (status) {
    case HTTP_STATUS.badRequest:
      return "invalid_request_error";
    case HTTP_STATUS.unauthorized:
      return "authentication_error";
    case HTTP_STATUS.forbidden:
      return "permission_error";
    case HTTP_STATUS.notFound:
      return "not_found_error";
    case HTTP_STATUS.payloadTooLarge:
      return "request_too_large";
    case HTTP_STATUS.tooManyRequests:
      return "rate_limit_error";
    default:
      return "api_error";
  }
}

/** The body of an Anthropic-shaped error answer for `status`: the shape the pipeline answers its own refusals with, which the Messages-path edit wrapper answers its refusals with too. */
export function errorBody(status: number, message: string): string {
  return JSON.stringify({ type: "error", error: { type: errorTypeFor(status), message } });
}

/** What the response middleware learns about the request a routed response answers. */
interface ObservedRequest {
  readonly method: string;
  /** The request target's path, without its query string. */
  readonly path: string;
  readonly receivedAt: number;
  readonly viaHeadroom: boolean;
  /** Filled by the hop once it has read the body; read when the response head is written, which is after. */
  readonly thread: { lineage: Lineage | undefined };
  /** The model choice a routing layer made for this request, when it made one: filled by the resolution or by the serving route before the head is written, and read by the observers the head invokes. */
  readonly modelChoice: { value: ModelChoice | undefined };
  /** The model name the request body carried, filled by the hop when it reads the body, and read by the observers the head invokes alongside the choice. */
  readonly requestedModel: { value: string | undefined };
  /** The client's own conversation id, as the request carried it. */
  readonly clientSessionId: string | undefined;
  /** The request's class, as the request carried it. */
  readonly requestClass: RequestClass | undefined;
}

/** The conversation id Claude Code stamps on its requests, or undefined when the request carries none (an older client) or carries something that is not a single id: Node joins a header sent twice into one comma-separated string, which the id pattern refuses. */
function clientSessionIdOf(headers: IncomingHttpHeaders): string | undefined {
  const value = headers[CLIENT_SESSION_HEADER];
  return typeof value === "string" && CLIENT_SESSION_ID_PATTERN.test(value) ? value : undefined;
}

/** The request target's path without its query string: the query is the client's business, and middleware has no use for it. */
function pathOf(url: string): string {
  const query = url.indexOf("?");
  return query === -1 ? url : url.slice(0, query);
}

/** Describes a thrown value for the door's log. */
function describeThrown(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * Builds the response half a route writes through. The head is what runs the response middleware: `start` invokes every observer, in order, with the session, the request and the route's name before a byte reaches the client, and keeps the body observers they return. Each body chunk reaches those observers only after it has been handed to the client's socket, and their `end` runs once when the response ends, is destroyed, or the client goes away first, so following the body never holds a byte back and never misses how it finished. Body writes apply backpressure by waiting for the socket to drain, and resolve without writing once the client is gone, so a route streaming to a dead client finishes promptly rather than filling a buffer.
 */
export function createRoutedResponse(
  response: ServerResponse,
  context: { readonly deps: PipelineDeps; readonly session: SessionIdentity; readonly route: string; readonly request: ObservedRequest; readonly servedPath: string; /** The model the route reported sending, filled before the head is written: a retry under a refreshed model replaces it, so the head carries the last. */ readonly servedModel?: { value: string | undefined } },
): RoutedResponse {
  const { deps, session, route, request } = context;
  let headersSent = false;
  let bodyObservers: ResponseBodyObserver[] = [];
  let finished = false;
  const observeBody = (call: (observer: ResponseBodyObserver) => void): void => {
    bodyObservers = bodyObservers.filter((observer) => {
      try {
        call(observer);
        return true;
      } catch (error) {
        // Middleware must observe, never break routing: a throwing body observer is a bug in the observer, reported and dropped for the rest of this response.
        deps.log(`front door: response body observer threw for ${route}: ${describeThrown(error)}`);
        return false;
      }
    });
  };
  const finish = (outcome: ResponseOutcome): void => {
    if (finished) {
      return;
    }
    finished = true;
    observeBody((observer) => {
      observer.end(outcome);
    });
    bodyObservers = [];
  };
  // A client that goes away before the route ends the response leaves the route returning early without calling end or destroy, so the socket's close is what tells the body observers the body was cut short.
  response.once("close", () => {
    finish(response.writableFinished ? "completed" : "aborted");
  });
  const settle = async (): Promise<void> => {
    await new Promise<void>((resolve) => {
      const done = (): void => {
        response.off("drain", done);
        response.off("close", done);
        resolve();
      };
      response.once("drain", done);
      response.once("close", done);
    });
  };

  return {
    get headersSent(): boolean {
      return headersSent;
    },
    start: (status, headers) => {
      for (const observe of deps.responseObservers) {
        try {
          const body = observe({ session, route, method: request.method, path: request.path, servedPath: context.servedPath, receivedAt: request.receivedAt, viaHeadroom: request.viaHeadroom, lineage: request.thread.lineage, modelChoice: request.modelChoice.value, requestedModel: request.requestedModel.value, clientSessionId: request.clientSessionId, requestClass: request.requestClass, status, headers });
          if (body !== undefined) {
            bodyObservers.push(body);
          }
        } catch (error) {
          // Middleware must observe, never break routing: a throwing observer is a bug in the observer, reported and dropped.
          deps.log(`front door: response observer threw for ${route}: ${describeThrown(error)}`);
        }
      }
      // No response this door writes carries `SERVED_MODEL_HEADER` it did not set itself: a copy from an upstream server is dropped, whatever its case.
      const written = Object.fromEntries(Object.entries(headers).filter(([name]) => name.toLowerCase() !== SERVED_MODEL_HEADER));
      const reported = deps.answersHeadroomHop === true ? context.servedModel?.value : undefined;
      response.writeHead(status, reported === undefined ? written : { ...written, [SERVED_MODEL_HEADER]: encodeURIComponent(reported) });
      headersSent = true;
    },
    noteModelChoice: (choice) => {
      request.modelChoice.value = choice;
    },
    flush: () => {
      response.flushHeaders();
    },
    write: async (chunk) => {
      if (response.destroyed || response.writableEnded) {
        return;
      }
      const accepted = response.write(chunk);
      // Observed only once the socket has the chunk: what the client receives is never waiting on middleware.
      if (bodyObservers.length > 0) {
        const bytes = typeof chunk === "string" ? Buffer.from(chunk, "utf8") : chunk;
        observeBody((observer) => {
          observer.chunk(bytes);
        });
      }
      if (!accepted) {
        await settle();
      }
    },
    end: () => {
      // Ending a response whose client already went away delivers nothing more: the body was cut short whatever the route thinks.
      const outcome = response.destroyed ? "aborted" : "completed";
      response.end();
      finish(outcome);
    },
    destroy: () => {
      response.destroy();
      finish("aborted");
    },
  };
}

/**
 * The ordered pipeline every routed session's request runs through: identify the session (splitting the launcher-injected headers out of what may leave the machine), then route, with the response middleware running at each response head. A route that cannot be resolved is answered as an Anthropic-shaped error, and the observers see that error like any other response, since quota and rate-limit state lives in exactly those.
 */
export async function serveRouted(incoming: PipelineRequest, givenDeps: PipelineDeps): Promise<void> {
  // Every line the pipeline logs is about a request it is answering, so the log goes through `quietLog`: a log that throws (EMFILE, ENOSPC) must not take the answer with it.
  const deps: PipelineDeps = { ...givenDeps, log: quietLog(givenDeps.log) };
  const request: PipelineRequest = { ...incoming, url: withCanonicalProviderTarget(incoming.url, deps.canonicalProvider) };
  const observed: ObservedRequest = { method: request.method, path: pathOf(request.url), receivedAt: deps.now(), viaHeadroom: false, thread: { lineage: undefined }, modelChoice: { value: undefined }, requestedModel: { value: undefined }, clientSessionId: clientSessionIdOf(incoming.headers), requestClass: requestClassOf(incoming.headers) };
  const identity = identifyRequest(request.headers);
  const identified = { ...identity, session: { ...identity.session, provider: identity.session.provider === undefined ? undefined : deps.canonicalProvider(identity.session.provider) } };
  let admission: ReturnType<PipelineDeps["admit"]>;
  try {
    admission = deps.admit({ url: request.url, headers: request.headers, forwardable: identified.forwardableHeaders });
  } catch (error) {
    // Admission reads the launch registry; a read that failed for the moment is logged and answered as retryable, never as the launch not being live, and nothing is kept of it.
    if (!isTransientReadError(error)) {
      throw error;
    }
    deps.log(`front door: a request could not be admitted because its launch registry read failed for the moment (${configFaultOf(error)}); it was answered as retryable`);
    const response = createRoutedResponse(request.response, { deps, session: identified.session, route: "(unadmitted)", request: observed, servedPath: observed.path });
    response.start(HTTP_STATUS.serviceUnavailable, { "Content-Type": "application/json" });
    await response.write(errorBody(HTTP_STATUS.serviceUnavailable, `the front door could not read its launch registry just now (${configFaultOf(error)}); try the request again`));
    response.end();
    return;
  }
  if (!admission.ok) {
    const response = createRoutedResponse(request.response, { deps, session: identified.session, route: "(unauthorized)", request: observed, servedPath: observed.path });
    response.start(HTTP_STATUS.unauthorized, { "Content-Type": "application/json" });
    await response.write(errorBody(HTTP_STATUS.unauthorized, admission.message));
    response.end();
    return;
  }
  const unlent: RoutedRequest = {
    method: request.method,
    url: request.url,
    headers: admission.headers,
    body: request.body,
    signal: request.signal,
    session: {
      ...identified.session,
      ...(identified.session.identity === undefined && admission.identity !== undefined ? { identity: admission.identity } : {}),
      ...(admission.launch === undefined ? {} : { launch: admission.launch }),
    },
  };
  const routed = await withLentWebSearch(unlent, admission.identity, deps.lendWebSearch);
  const resolution = await deps.resolveRoute(routed);
  if (!resolution.ok) {
    const response = createRoutedResponse(request.response, { deps, session: identified.session, route: "(unrouted)", request: observed, servedPath: observed.path });
    response.start(resolution.status, { "Content-Type": "application/json" });
    await response.write(errorBody(resolution.status, resolution.message));
    response.end();
    return;
  }
  const { headroom } = deps;
  // The direct pipeline answers this door's own hop: what its route reports sending is carried back in the response head, since the resolution that has a listener for it is the client-facing one.
  const servedModel: { value: string | undefined } = { value: undefined };
  if (deps.answersHeadroomHop === true && resolution.servedModelReport !== undefined) {
    resolution.servedModelReport.listener = (model) => {
      servedModel.value = model;
    };
  }
  // The resolution's model choice reaches the observers the same way a serving route's does: stashed on the observed request before any head is written.
  if (resolution.modelChoice !== undefined) {
    observed.modelChoice.value = resolution.modelChoice;
  }
  // Likewise the name the request asked for, so a request that never crosses the hop (whose own reading of the body would otherwise be the only one) still records it, on an error response too.
  if (resolution.requestedModel !== undefined) {
    observed.requestedModel.value = resolution.requestedModel;
  }
  // Only the client-facing pipeline decides: a request coming back on the direct listener has already been through that decision, and asking again from there would let a daemon-less pipeline overwrite the session's choice.
  const wantsHeadroom =
    headroom !== undefined &&
    (await deps.headroomDecision.decide(identified.session.sessionId, identified.session.headroom, deps.now(), async () => await headroomReady(headroom, request.signal)));
  const viaHeadroom = wantsHeadroom && resolution.route.headroomEligible && deps.headroom !== undefined;
  const response = createRoutedResponse(request.response, { deps, session: identified.session, route: resolution.route.name, request: { ...observed, viaHeadroom }, servedPath: pathOf(resolution.request?.url ?? request.url), servedModel });
  try {
    resolution.route.observeDispatch?.(routed);
    const { mergeConnectorList } = deps;
    const servedResponse =
      mergeConnectorList !== undefined && request.method === "GET" && pathOf(request.url) === MCP_SERVERS_PATH
        ? bufferingRoutedResponse(response, async (_status, _headers, body) => await mergeConnectorList(identified.session.identity, body))
        : response;
    if (viaHeadroom) {
      // The ordering the whole design turns on: headroom first, on the Anthropic-shaped request, then the route (a translator receives what headroom compressed). A route that opts out, or a listener that serves routes directly, falls through to serving.
      await applyHeadroomHop(resolution.request ?? routed, servedResponse, resolution.route.headroomUpstream, deps.headroom, (facts) => {
        observed.thread.lineage = facts.lineage;
        observed.requestedModel.value = facts.requestedModel;
      }, (model) => {
        resolution.servedModelReport?.listener?.(model);
      });
    } else {
      await resolution.route.serve(routed, servedResponse);
    }
  } catch (error) {
    if (request.signal.aborted) {
      return;
    }
    deps.log(`front door: route ${resolution.route.name} failed: ${error instanceof Error ? `${error.name}: ${error.message}` : String(error)}`);
    if (!response.headersSent) {
      response.start(HTTP_STATUS.internalServerError, { "Content-Type": "application/json" });
      await response.write(errorBody(HTTP_STATUS.internalServerError, "internal error in the agent-shim front door"));
      response.end();
      return;
    }
    response.destroy();
  }
}
