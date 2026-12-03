import { declaredLength } from "./contentLength";
import type { RoutedRequest } from "./route";
import { scanRequestHead } from "./requestScan";
import { isWebSearchRequestBody, WEB_SEARCH_BODY_CAP_BYTES } from "../webSearchRequest";

/** The one inference path Claude Code's web-search side call is made on. */
const MESSAGES_PATH = "/v1/messages";

/**
 * `request` as the route should receive it: on a lender's bearer when it is Claude Code's web-search side call from a launch whose identity chose a lender for web search, else unchanged.
 *
 * Only a Messages POST from a session on the Anthropic login (no provider) is ever read, and only when it declares a body within `WEB_SEARCH_BODY_CAP_BYTES`: a conversation turn declares far more and a chunked request declares nothing, so neither is buffered or swapped. The body is read whole and handed on as a replay, so the route sees every byte. `lend` answers the borrower's chosen lender's bearer, or undefined when it has none or the grant has gone, which leaves the request on the borrower's own login.
 */
export async function withLentWebSearch(request: RoutedRequest, identityId: string | undefined, lend: ((identityId: string) => Promise<string | undefined>) | undefined): Promise<RoutedRequest> {
  if (lend === undefined || identityId === undefined || request.method !== "POST" || request.url.split("?", 1)[0] !== MESSAGES_PATH || request.session.provider !== undefined || !(declaredLength(request.headers) <= WEB_SEARCH_BODY_CAP_BYTES)) {
    return request;
  }
  const scanned = await scanRequestHead(request, true, undefined, WEB_SEARCH_BODY_CAP_BYTES);
  if (scanned.tooLarge === true) {
    throw new Error("a request declared a body within the web-search read cap and then sent more");
  }
  const bearer = scanned.text !== undefined && isWebSearchRequestBody(scanned.text) ? await lend(identityId) : undefined;
  return bearer === undefined ? scanned.replayed : { ...scanned.replayed, headers: { ...scanned.replayed.headers, authorization: `Bearer ${bearer}` } };
}
