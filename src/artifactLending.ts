import type { IncomingMessage } from "node:http";

import { ARTIFACTS_MCP_PATH, LIST_ARTIFACTS_TOOL, artifactRouteOf, mcpCallOf, slugOfFrameBody } from "./artifactRoutes";
import type { ForwardedAnswer, ForwardedRewrite } from "./frontdoor/connect";
import { HTTP_STATUS } from "./codex/http";
import type { LentRequest } from "./toolSurfaceAuth";

/** The host the artifact service lives on, the one intercepted host whose non-`/v1/` paths this module reads. */
const ARTIFACT_HOST = "api.anthropic.com";

/** The units the body cap is stated in. */
const BYTES_PER_KIB = 1024;
const BODY_CAP_MIB = 8;

/** The most of one request's body this module reads to find the artifact it names: a publish carries a whole page, so the cap is generous, and a request past it is refused rather than forwarded half read. */
export const ARTIFACT_BODY_CAP_BYTES = BODY_CAP_MIB * BYTES_PER_KIB * BYTES_PER_KIB;

/** How many slug-to-owner decisions one borrower keeps; the oldest is dropped first. */
const OWNER_CACHE_PER_BORROWER = 1024;

/** How long the door waits on one lender's own answer before leaving that lender out of a merged list. */
const LENDER_CALL_TIMEOUT_MS = 8000;

/** The biggest unpaged page `list_artifacts` gives, and so the size of the unfiltered listing the door asks every login for to learn who owns what. An artifact past it is not found, so it stays with the session's own login. */
const DISCOVERY_LIST_LIMIT = 500;

/** What the door's own `list_artifacts` calls send when the client's request carries no such header (a REST request has no MCP headers at all). */
const DISCOVERY_MCP_PROTOCOL = "2025-06-18";
const DISCOVERY_ANTHROPIC_VERSION = "2023-06-01";
const DISCOVERY_ANTHROPIC_BETA = "oauth-2025-04-20";

/** The `Accept` the MCP route insists on: it answers 400 unless both types are named. */
const DISCOVERY_ACCEPT = "application/json, text/event-stream";

/** The call that asks one login for its whole artifact list. */
const DISCOVERY_LIST_BODY = JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: LIST_ARTIFACTS_TOOL, arguments: { limit: DISCOVERY_LIST_LIMIT } } });

/** The request headers an artifact call is replayed with to a lender: the client's own descriptive headers, never its credential, its framing or its connection. */
const REPLAYED_HEADERS: readonly string[] = ["accept", "anthropic-beta", "anthropic-version", "content-type", "user-agent"];
const REPLAYED_HEADER_PREFIXES: readonly string[] = ["x-frame-", "mcp-"];
/** The one MCP header never replayed: a session id names a session on the borrower's own login, which a lender's service does not know. */
const UNREPLAYED_HEADER = "mcp-session-id";

/** One call the door makes to the artifact service itself, with the replayed headers and one login's bearer. */
export interface ArtifactHttpRequest {
  readonly method: "GET" | "POST";
  readonly path: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly body?: string;
}

/** What one such call answered: the status, the response headers (lower-cased, joined) and the whole body text. */
interface ArtifactHttpResponse {
  readonly status: number;
  readonly headers: Readonly<Record<string, string>>;
  readonly text: string;
}

/** The outbound port: an HTTPS call to the artifact service under an abort signal. */
export type ArtifactHttp = (request: ArtifactHttpRequest, signal: AbortSignal) => Promise<ArtifactHttpResponse>;

/** An identity that lends its artifacts, by id and name. */
export interface ArtifactLender {
  readonly id: string;
  readonly name: string;
}

/** What lending artifacts needs from the door's edge. */
export interface ArtifactLendingDeps {
  readonly identityOfToken: (token: string) => string | undefined;
  /** Every identity that currently lends `artifacts` to `borrowerId`, read fresh on every call so a revoke takes effect on the next request. */
  readonly lenders: (borrowerId: string) => readonly ArtifactLender[];
  /** The bearer of an identity's stored login, or undefined when it cannot be read or has run out. */
  readonly bearerOf: (identityId: string) => Promise<string | undefined>;
  readonly http: ArtifactHttp;
  /** The borrower's own name, for the log line. */
  readonly nameOf: (identityId: string) => string;
  readonly onLent?: (lent: LentRequest) => void;
  readonly log?: (line: string) => void;
}

/** `value`'s `key` property, or undefined when `value` is not an object. */
function fieldOf(value: unknown, key: string): unknown {
  return typeof value === "object" && value !== null && key in value ? Reflect.get(value, key) : undefined;
}

/** `text` parsed as JSON, or undefined when it is not. */
function parsedJson(text: string): unknown {
  try {
    const parsed: unknown = JSON.parse(text);
    return parsed;
  } catch {
    return undefined;
  }
}

/** The headers a call to the artifact service is replayed with, under `authorization`. */
function replayedHeaders(request: IncomingMessage, authorization: string): Readonly<Record<string, string>> {
  const headers: Record<string, string> = { authorization };
  for (const [name, value] of Object.entries(request.headers)) {
    if (typeof value === "string" && name !== UNREPLAYED_HEADER && (REPLAYED_HEADERS.includes(name) || REPLAYED_HEADER_PREFIXES.some((prefix) => name.startsWith(prefix)))) {
      headers[name] = value;
    }
  }
  return headers;
}

/** The headers of a `list_artifacts` call the door makes for itself under `authorization`: the client's descriptive headers, but the MCP headers always describe this call, since the client's may name another tool or be absent. */
function discoveryHeaders(request: IncomingMessage, authorization: string): Readonly<Record<string, string>> {
  return {
    "anthropic-version": DISCOVERY_ANTHROPIC_VERSION,
    "anthropic-beta": DISCOVERY_ANTHROPIC_BETA,
    "mcp-protocol-version": DISCOVERY_MCP_PROTOCOL,
    ...replayedHeaders(request, authorization),
    accept: DISCOVERY_ACCEPT,
    "content-type": "application/json",
    "mcp-method": "tools/call",
    "mcp-name": LIST_ARTIFACTS_TOOL,
  };
}

/** The body of `request` read whole, or "too-large" once it passes `capBytes`. */
async function readBoundedBody(request: IncomingMessage, capBytes: number): Promise<Buffer | "too-large"> {
  const declared = Number(request.headers["content-length"]);
  if (Number.isFinite(declared) && declared > capBytes) {
    request.resume();
    return "too-large";
  }
  return await new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    let size = 0;
    request.on("data", (chunk: Buffer) => {
      size += chunk.length;
      if (size > capBytes) {
        chunks.length = 0;
        return;
      }
      chunks.push(chunk);
    });
    request.on("end", () => {
      resolve(size > capBytes ? "too-large" : Buffer.concat(chunks));
    });
    request.on("error", reject);
  });
}

/** A JSON answer the door writes itself. */
function jsonAnswer(status: number, value: unknown): ForwardedAnswer {
  return { answer: { status, headers: { "content-type": "application/json" }, body: Buffer.from(JSON.stringify(value), "utf8") } };
}

/** Where a `list_artifacts` answer holds its list: the service sends no `structuredContent`, so the list is the JSON text of one `content` block, under `artifacts`, beside a banner block that is not JSON. */
interface ListedFrames {
  readonly content: readonly unknown[];
  readonly index: number;
  readonly holder: object;
  readonly frames: readonly unknown[];
}

/** The list a `list_artifacts` answer carries, or undefined when no `content` block parses to an object holding an `artifacts` array. */
function framesOf(body: unknown): ListedFrames | undefined {
  const content = fieldOf(fieldOf(body, "result"), "content");
  if (!Array.isArray(content)) {
    return undefined;
  }
  for (const [index, block] of content.entries()) {
    const text = fieldOf(block, "text");
    const holder = typeof text === "string" ? parsedJson(text) : undefined;
    const frames = fieldOf(holder, "artifacts");
    if (typeof holder === "object" && holder !== null && Array.isArray(frames)) {
      return { content, index, holder, frames };
    }
  }
  return undefined;
}

/** Whether a listed frame is one its lister owns, as opposed to one shared with it. */
function ownedByLister(frame: unknown): boolean {
  return fieldOf(frame, "rel") === "mine";
}

/** The slug a listed frame carries, or undefined. */
function slugOfFrame(frame: unknown): string | undefined {
  const slug = fieldOf(frame, "slug");
  return typeof slug === "string" ? slug : undefined;
}

/** `listBody` with every frame in `lenderFrames` that it does not already hold appended to the `artifacts` of its list block, the rest of the answer (the banner block, the other fields) untouched; the borrower's own entry wins a duplicated slug. Undefined when `listBody` is not a `list_artifacts` answer. */
export function mergedArtifactList(listBody: unknown, lenderFrames: readonly unknown[]): unknown {
  const found = framesOf(listBody);
  if (found === undefined) {
    return undefined;
  }
  const held = new Set(found.frames.map(slugOfFrame));
  const added = lenderFrames.filter((frame) => !held.has(slugOfFrame(frame)));
  const block: unknown = found.content[found.index];
  const mergedBlock = { ...(typeof block === "object" && block !== null ? block : {}), text: JSON.stringify({ ...found.holder, artifacts: [...found.frames, ...added] }) };
  const result = fieldOf(listBody, "result");
  return {
    ...(typeof listBody === "object" && listBody !== null ? listBody : {}),
    result: { ...(typeof result === "object" && result !== null ? result : {}), content: found.content.map((other, index) => (index === found.index ? mergedBlock : other)) },
  };
}

/** The decisions of who owns which artifact, per borrower, bounded. */
class OwnerCache {
  private readonly byBorrower = new Map<string, Map<string, string>>();

  get(borrowerId: string, slug: string): string | undefined {
    return this.byBorrower.get(borrowerId)?.get(slug);
  }

  set(borrowerId: string, slug: string, ownerId: string): void {
    const owners = this.byBorrower.get(borrowerId) ?? new Map<string, string>();
    owners.delete(slug);
    owners.set(slug, ownerId);
    while (owners.size > OWNER_CACHE_PER_BORROWER) {
      const oldest = owners.keys().next();
      if (oldest.done === true) {
        break;
      }
      owners.delete(oldest.value);
    }
    this.byBorrower.set(borrowerId, owners);
  }
}

/** The `rewriteForwardedAuthorization` hook's result for an artifact call. */
export type ArtifactRewriteResult = ForwardedRewrite | ForwardedAnswer | undefined;

/**
 * The hook `startConnectServer` calls for every non-routed request on an intercepted host, answering only for the artifact service on a launch whose identity holds an `artifacts` grant from at least one lender; undefined for everything else, with no body read, so a session with no lender is untouched.
 *
 * For a request that names one artifact (in its path, its JSON body or any artifacts MCP tool's `slug` argument) the artifact's owner decides the bearer: the session's own login for its own artifacts, a lender's for the lender's, found from the logins' own artifact lists (the frame routes answer only the real client, so they cannot be asked) and remembered. A `list_artifacts` call is answered with the lenders' lists folded into the session's own, the borrower's entry winning a duplicated slug. Anything that creates an artifact (`deploy/prepare`, a publish of an unseen slug) stays on the session's own login. A lender whose login cannot be read refuses a request for that lender's artifact (naming it) and is left out of a list, each logged by name.
 */
export function artifactAuthorizationRewriter(deps: ArtifactLendingDeps): (host: string, request: IncomingMessage, tunnelToken: string | undefined) => Promise<ArtifactRewriteResult> {
  const owners = new OwnerCache();
  const discovering = new Map<string, Promise<void>>();

  const lend = (borrowerId: string, lender: ArtifactLender): void => {
    deps.onLent?.({ surface: "artifacts", borrower: deps.nameOf(borrowerId), lender: lender.name });
  };

  const call = async (request: ArtifactHttpRequest): Promise<ArtifactHttpResponse | undefined> => {
    const controller = new AbortController();
    const timeout = setTimeout(() => {
      controller.abort();
    }, LENDER_CALL_TIMEOUT_MS);
    try {
      return await deps.http(request, controller.signal);
    } catch {
      return undefined;
    } finally {
      clearTimeout(timeout);
    }
  };

  const bearerHeader = async (identityId: string): Promise<string | undefined> => {
    const bearer = await deps.bearerOf(identityId);
    return bearer === undefined ? undefined : `Bearer ${bearer}`;
  };

  /** The frames of one login's own unfiltered artifact list, or undefined when the call failed or answered another shape. */
  const listedFrames = async (request: IncomingMessage, authorization: string): Promise<readonly unknown[] | undefined> => {
    const answered = await call({ method: "POST", path: ARTIFACTS_MCP_PATH, headers: discoveryHeaders(request, authorization), body: DISCOVERY_LIST_BODY });
    return framesOf(answered?.status === HTTP_STATUS.ok ? parsedJson(answered.text) : undefined)?.frames;
  };

  /**
   * Learns who owns what from the logins' own lists, never from the frame routes (they answer only the real client): an artifact on the session's own list is its own; otherwise the lender that lists it as its own, else any lender that lists it (one it was shared with). Every slug found is remembered.
   */
  const discover = async (borrowerId: string, lenders: readonly ArtifactLender[], request: IncomingMessage, ownAuthorization: string): Promise<void> => {
    const own = await listedFrames(request, ownAuthorization);
    if (own === undefined) {
      deps.log?.(`artifacts: ${deps.nameOf(borrowerId)}'s own artifact list could not be read, so an artifact it asked for is taken to be its own`);
      return;
    }
    const claimed = new Map<string, string>();
    for (const frame of own) {
      const slug = slugOfFrame(frame);
      if (slug !== undefined) {
        claimed.set(slug, borrowerId);
      }
    }
    const listings = await Promise.all(
      lenders.map(async (lender) => {
        const authorization = await bearerHeader(lender.id);
        if (authorization === undefined) {
          deps.log?.(`artifacts: ${lender.name}'s login cannot be read right now, so its artifacts are not looked for in ${deps.nameOf(borrowerId)}'s requests`);
          return { lender, frames: [] };
        }
        const frames = await listedFrames(request, authorization);
        if (frames === undefined) {
          deps.log?.(`artifacts: ${lender.name}'s artifact list could not be read, so its artifacts are not looked for in ${deps.nameOf(borrowerId)}'s requests`);
        }
        return { lender, frames: frames ?? [] };
      }),
    );
    for (const onlyOwned of [true, false]) {
      for (const { lender, frames } of listings) {
        for (const frame of frames) {
          const slug = slugOfFrame(frame);
          if (slug !== undefined && !claimed.has(slug) && (!onlyOwned || ownedByLister(frame))) {
            claimed.set(slug, lender.id);
          }
        }
      }
    }
    for (const [slug, owner] of claimed) {
      owners.set(borrowerId, slug, owner);
    }
  };

  /** The identity id that owns `slug`: the remembered owner while it is still the session or a lender, else whoever the logins' lists say owns it, else the session itself. One listing at a time per borrower serves every request waiting on an unknown slug. */
  const ownerOf = async (borrowerId: string, lenders: readonly ArtifactLender[], slug: string, request: IncomingMessage, ownAuthorization: string): Promise<string> => {
    const usable = (owner: string | undefined): owner is string => owner !== undefined && (owner === borrowerId || lenders.some((lender) => lender.id === owner));
    const cached = owners.get(borrowerId, slug);
    if (usable(cached)) {
      return cached;
    }
    const running = discovering.get(borrowerId);
    const listing =
      running ??
      discover(borrowerId, lenders, request, ownAuthorization).finally(() => {
        discovering.delete(borrowerId);
      });
    if (running === undefined) {
      discovering.set(borrowerId, listing);
    }
    await listing;
    const found = owners.get(borrowerId, slug);
    const owner = usable(found) ? found : borrowerId;
    owners.set(borrowerId, slug, owner);
    return owner;
  };

  /** The rewrite that sends `request` (with `body`, when it was read) under `ownerId`'s login. */
  const underOwner = async (borrowerId: string, lenders: readonly ArtifactLender[], ownerId: string, request: IncomingMessage, body: Buffer | undefined): Promise<ArtifactRewriteResult> => {
    const url = request.url ?? "/";
    if (ownerId === borrowerId) {
      return body === undefined ? undefined : { authorization: String(request.headers.authorization), url, body };
    }
    const lender = lenders.find((candidate) => candidate.id === ownerId);
    const authorization = await bearerHeader(ownerId);
    if (lender === undefined || authorization === undefined) {
      deps.log?.(`artifacts: ${lender?.name ?? ownerId} owns an artifact ${deps.nameOf(borrowerId)} asked for, and its login cannot be read right now`);
      return jsonAnswer(HTTP_STATUS.badGateway, { error: `agent-shim: the login that owns this artifact (${lender?.name ?? ownerId}) cannot be read right now` });
    }
    lend(borrowerId, lender);
    return { authorization, url, ...(body === undefined ? {} : { body }) };
  };

  /** A `list_artifacts` answer with every usable lender's list folded in. */
  const listAnswer = async (borrowerId: string, lenders: readonly ArtifactLender[], request: IncomingMessage, body: Buffer): Promise<ArtifactRewriteResult> => {
    const text = body.toString("utf8");
    const own = await call({ method: "POST", path: request.url ?? "/", headers: replayedHeaders(request, String(request.headers.authorization)), body: text });
    if (own === undefined) {
      return undefined;
    }
    const verbatim: ForwardedAnswer = { answer: { status: own.status, headers: { "content-type": own.headers["content-type"] ?? "application/json" }, body: Buffer.from(own.text, "utf8") } };
    const ownBody = own.status === HTTP_STATUS.ok ? parsedJson(own.text) : undefined;
    const ownListed = framesOf(ownBody);
    if (ownListed === undefined) {
      return verbatim;
    }
    const ownSlugs = new Set<string>();
    for (const frame of ownListed.frames) {
      const slug = slugOfFrame(frame);
      if (slug !== undefined) {
        ownSlugs.add(slug);
        owners.set(borrowerId, slug, borrowerId);
      }
    }
    const lenderFrames: unknown[] = [];
    await Promise.all(
      lenders.map(async (lender) => {
        const authorization = await bearerHeader(lender.id);
        if (authorization === undefined) {
          deps.log?.(`artifacts: ${lender.name}'s login cannot be read right now, so its artifacts are left out of ${deps.nameOf(borrowerId)}'s list`);
          return;
        }
        const answered = await call({ method: "POST", path: request.url ?? "/", headers: replayedHeaders(request, authorization), body: text });
        const listed = framesOf(answered?.status === HTTP_STATUS.ok ? parsedJson(answered.text) : undefined)?.frames;
        if (listed === undefined) {
          deps.log?.(`artifacts: ${lender.name}'s artifact list ${answered === undefined ? "got no answer" : `answered ${String(answered.status)} in a shape the door cannot read`}, so its artifacts are left out of ${deps.nameOf(borrowerId)}'s list`);
        }
        const frames = listed ?? [];
        for (const frame of frames) {
          const slug = slugOfFrame(frame);
          // Only a frame the lender owns fixes the owner: one shared with the lender may belong to anyone, the session included, and is settled by `discover`.
          if (slug !== undefined && ownedByLister(frame) && !ownSlugs.has(slug)) {
            owners.set(borrowerId, slug, lender.id);
          }
        }
        if (frames.length > 0) {
          lend(borrowerId, lender);
        }
        lenderFrames.push(...frames);
      }),
    );
    const merged = mergedArtifactList(ownBody, lenderFrames);
    return merged === undefined ? verbatim : { answer: { status: own.status, headers: { "content-type": "application/json" }, body: Buffer.from(JSON.stringify(merged), "utf8") } };
  };

  return async (host, request, tunnelToken) => {
    const route = host === ARTIFACT_HOST && tunnelToken !== undefined ? artifactRouteOf(request.method, request.url) : undefined;
    const borrowerId = route === undefined || tunnelToken === undefined ? undefined : deps.identityOfToken(tunnelToken);
    const ownAuthorization = request.headers.authorization;
    if (route === undefined || borrowerId === undefined || ownAuthorization === undefined) {
      return undefined;
    }
    const lenders = deps.lenders(borrowerId);
    if (lenders.length === 0) {
      return undefined;
    }
    if (route.kind === "path") {
      return await underOwner(borrowerId, lenders, await ownerOf(borrowerId, lenders, route.slug, request, ownAuthorization), request, undefined);
    }
    const body = await readBoundedBody(request, ARTIFACT_BODY_CAP_BYTES);
    if (body === "too-large") {
      return jsonAnswer(HTTP_STATUS.payloadTooLarge, { error: `agent-shim: a request to the artifact service passed ${String(ARTIFACT_BODY_CAP_BYTES)} bytes while a lender's artifacts are in use` });
    }
    const text = body.toString("utf8");
    if (route.kind === "body") {
      const slug = slugOfFrameBody(text);
      return await underOwner(borrowerId, lenders, slug === undefined ? borrowerId : await ownerOf(borrowerId, lenders, slug, request, ownAuthorization), request, body);
    }
    const mcp = mcpCallOf(text);
    if (mcp.kind === "list") {
      return await listAnswer(borrowerId, lenders, request, body);
    }
    return await underOwner(borrowerId, lenders, mcp.kind === "slug" ? await ownerOf(borrowerId, lenders, mcp.slug, request, ownAuthorization) : borrowerId, request, body);
  };
}
