import { describe, expect, it } from "vitest";

import { isWebSearchRequestBody } from "./webSearchRequest";

describe("isWebSearchRequestBody", () => {
  it("recognises the side call by its web_search server tool, whatever its dated version", () => {
    expect(isWebSearchRequestBody(JSON.stringify({ model: "m", tools: [{ type: "web_search_20250305", name: "web_search", max_uses: 8 }], tool_choice: { type: "tool", name: "web_search" } }))).toBe(true);
    expect(isWebSearchRequestBody(JSON.stringify({ tools: [{ type: "web_search_20991231", name: "web_search" }] }))).toBe(true);
  });

  it("is not a conversation request: function tools, no tools, or text that only quotes the tool name", () => {
    expect(isWebSearchRequestBody(JSON.stringify({ tools: [{ name: "WebSearch", input_schema: {} }] }))).toBe(false);
    expect(isWebSearchRequestBody(JSON.stringify({ messages: [{ role: "user", content: "use web_search_20250305 please" }] }))).toBe(false);
    expect(isWebSearchRequestBody(JSON.stringify({ messages: [{ role: "user", content: '"type":"web_search_20250305"' }], tools: [] }))).toBe(false);
  });

  it("is not the call when the body is not JSON of that shape", () => {
    expect(isWebSearchRequestBody("not json")).toBe(false);
    expect(isWebSearchRequestBody("[]")).toBe(false);
    expect(isWebSearchRequestBody(JSON.stringify({ tools: "web_search_20250305" }))).toBe(false);
    expect(isWebSearchRequestBody("null")).toBe(false);
  });
});
