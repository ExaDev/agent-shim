import { Readable } from "node:stream";
import { describe, expect, it } from "vitest";

import type { RoutedRequest } from "./route";
import { withLentWebSearch } from "./webSearchLending";
import { WEB_SEARCH_BODY_CAP_BYTES } from "../webSearchRequest";

const SEARCH_BODY = JSON.stringify({ model: "m", tools: [{ type: "web_search_20250305", name: "web_search", max_uses: 8 }], tool_choice: { type: "tool", name: "web_search" }, messages: [{ role: "user", content: "Perform a web search for the query: cats" }] });
const CONVERSATION_BODY = JSON.stringify({ model: "m", tools: [{ name: "WebSearch", input_schema: {} }], messages: [{ role: "user", content: "search for cats" }] });

/** A session on the Anthropic login: no provider selected. */
const SESSION: RoutedRequest["session"] = { identity: "b", sessionId: "s", provider: undefined, headroom: false, projectId: undefined };

/** A POST /v1/messages request carrying `body`, declaring its length as a client with a string body does unless `declared` says otherwise. */
function messages(body: string, overrides: Partial<RoutedRequest> = {}, declared: string | null = String(Buffer.byteLength(body))): RoutedRequest {
  return { method: "POST", url: "/v1/messages", headers: { authorization: "Bearer borrower", ...(declared === null ? {} : { "content-length": declared }) }, body: Readable.from([Buffer.from(body)]), signal: new AbortController().signal, session: SESSION, ...overrides };
}

/** Everything the route would read from the request's body. */
async function bodyOf(request: RoutedRequest): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of request.body) {
    chunks.push(Buffer.from(chunk as Buffer));
  }
  return Buffer.concat(chunks).toString("utf8");
}

const lend = async (identityId: string): Promise<string | undefined> => Promise.resolve(identityId === "b" ? "lender-token" : undefined);

describe("withLentWebSearch", () => {
  it("sends the web-search side call on the lender's bearer and still hands the route every byte of the body", async () => {
    const served = await withLentWebSearch(messages(SEARCH_BODY), "b", lend);
    expect(served.headers.authorization).toBe("Bearer lender-token");
    expect(await bodyOf(served)).toBe(SEARCH_BODY);
  });

  it("leaves a conversation request on the borrower's own login, body intact", async () => {
    const served = await withLentWebSearch(messages(CONVERSATION_BODY), "b", lend);
    expect(served.headers.authorization).toBe("Bearer borrower");
    expect(await bodyOf(served)).toBe(CONVERSATION_BODY);
  });

  it("leaves the side call alone when the identity chose no lender, or no identity was admitted", async () => {
    expect((await withLentWebSearch(messages(SEARCH_BODY), "other", lend)).headers.authorization).toBe("Bearer borrower");
    expect((await withLentWebSearch(messages(SEARCH_BODY), undefined, lend)).headers.authorization).toBe("Bearer borrower");
    expect((await withLentWebSearch(messages(SEARCH_BODY), "b", undefined)).headers.authorization).toBe("Bearer borrower");
  });

  it("never reads a body that declares more than the cap, declares nothing, or is not a Messages POST on the Anthropic login", async () => {
    for (const request of [
      messages(SEARCH_BODY, {}, String(WEB_SEARCH_BODY_CAP_BYTES + 1)),
      messages(SEARCH_BODY, {}, null),
      messages(SEARCH_BODY, { url: "/v1/messages/count_tokens" }),
      messages(SEARCH_BODY, { method: "GET" }),
      messages(SEARCH_BODY, { session: { ...SESSION, provider: "zai" } }),
    ]) {
      const served = await withLentWebSearch(request, "b", lend);
      expect(served).toBe(request);
      expect(served.headers.authorization).toBe("Bearer borrower");
      expect(request.body.readableFlowing).toBeNull();
    }
  });
});
