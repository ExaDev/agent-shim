import { Readable } from "node:stream";
import { describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";
import { editingHttpRequest } from "./httpRequestEdits";
import type { FrontDoorRoute, RoutedRequest, RoutedResponse } from "./route";

const KIB = 1024;
/** The body limit the wrapper is given, in KiB: small enough that a body past it is cheap to build. */
const LIMIT_KIB = 64;
const LIMIT = LIMIT_KIB * KIB;
/** How many requests one session sends in the log-once test: more than one, so a second log line would show. */
const REQUESTS = 3;

/** A Messages body a login session's replayed history carries: the tool_result of a ToolSearch, whose content holds one tool_reference item, beside the fetched tool in `tools`. */
function historyBody(toolName = "mcp__rigtools__rig_echo"): string {
  return JSON.stringify({
    model: "claude-sonnet-4-5",
    tools: [{ name: toolName, description: "Echoes its input.", input_schema: { type: "object", properties: { text: { type: "string" } } } }],
    messages: [
      { role: "assistant", content: [{ type: "tool_use", id: "tu_1", name: "ToolSearch", input: { query: "rig" } }] },
      { role: "user", content: [{ type: "tool_result", tool_use_id: "tu_1", content: [{ type: "tool_reference", tool_name: toolName }, { type: "text", text: "Tool loaded." }] }] },
    ],
  });
}

function request(body: string): RoutedRequest {
  return { method: "POST", url: "/v1/messages", headers: {}, body: Readable.from([Buffer.from(body)]), signal: new AbortController().signal, session: { identity: undefined, sessionId: "s", provider: "spark", headroom: false, projectId: undefined } };
}

function recordingResponse(): { readonly response: RoutedResponse; readonly status: () => number | undefined; readonly text: () => string } {
  let status: number | undefined;
  const chunks: Buffer[] = [];
  const response: RoutedResponse = {
    headersSent: false,
    start: (code) => {
      status = code;
    },
    flush: () => undefined,
    write: async (chunk) => {
      chunks.push(Buffer.from(chunk));
      await Promise.resolve();
    },
    end: () => undefined,
    destroy: () => undefined,
  };
  return { response, status: () => status, text: () => Buffer.concat(chunks).toString("utf8") };
}

/** The wrapper over a route that records the body it was served, for a provider with the given settings. */
function wrapping(definition: { readonly serverTools?: "forward" | "drop"; readonly toolReferences?: "forward" | "text" }, log: (message: string) => void = () => undefined): { readonly route: FrontDoorRoute; readonly servedBody: () => string; readonly servedCount: () => number } {
  let servedBody = "";
  let servedCount = 0;
  const inner: FrontDoorRoute = {
    name: "http:spark",
    headroomEligible: true,
    headroomUpstream: undefined,
    serve: async (served) => {
      servedCount += 1;
      const chunks: Buffer[] = [];
      for await (const chunk of served.body) {
        chunks.push(Buffer.from(chunk as Buffer));
      }
      servedBody = Buffer.concat(chunks).toString("utf8");
      await Promise.resolve();
    },
  };
  const route = editingHttpRequest(inner, {
    provider: "spark",
    definition: { baseUrl: "http://127.0.0.1:1", ...definition },
    served: undefined,
    credential: async () => await Promise.resolve({ ok: false, message: "unused" } as const),
    droppedLogged: new Set<string>(),
    droppedLoggedLimit: 2,
    log,
    bodyLimitBytes: LIMIT,
  });
  return { route, servedBody: () => servedBody, servedCount: () => servedCount };
}

describe("a replayed history reaching a backend that rejects tool_reference items", () => {
  it("reaches it with the reference as a text item naming the tool, when the provider rewrites them", async () => {
    const { route, servedBody } = wrapping({ toolReferences: "text" });
    await route.serve(request(historyBody()), recordingResponse().response);
    expect(servedBody()).not.toContain("tool_reference");
    expect(JSON.parse(servedBody())).toEqual({
      model: "claude-sonnet-4-5",
      tools: [{ name: "mcp__rigtools__rig_echo", description: "Echoes its input.", input_schema: { type: "object", properties: { text: { type: "string" } } } }],
      messages: [
        { role: "assistant", content: [{ type: "tool_use", id: "tu_1", name: "ToolSearch", input: { query: "rig" } }] },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "tu_1", content: [{ type: "text", text: "Loaded deferred tool: mcp__rigtools__rig_echo" }, { type: "text", text: "Tool loaded." }] }] },
      ],
    });
  });

  it("is forwarded byte for byte, with the setting unset or forwarding", async () => {
    for (const definition of [{}, { toolReferences: "forward" as const }]) {
      const body = historyBody();
      const { route, servedBody } = wrapping(definition);
      await route.serve(request(body), recordingResponse().response);
      expect(servedBody()).toBe(body);
    }
  });

  it("is read whole even though it names a model other than auto, which the head-only shortcut would have forwarded unread", async () => {
    const { route, servedBody, servedCount } = wrapping({ toolReferences: "text" });
    const recorded = recordingResponse();
    await route.serve(request(historyBody()), recorded.response);
    expect(servedCount()).toBe(1);
    expect(servedBody()).not.toContain("tool_reference");
  });

  it("is refused with a 413 past the body limit, the same bound the tool removal uses", async () => {
    const { route, servedCount } = wrapping({ toolReferences: "text" });
    const recorded = recordingResponse();
    await route.serve(request(`{"model":"m","messages":[],"pad":"${"x".repeat(LIMIT)}"}`), recorded.response);
    expect(recorded.status()).toBe(HTTP_STATUS.payloadTooLarge);
    expect(servedCount()).toBe(0);
  });

  it("refuses an ambiguous body rather than forwarding a history whose shape cannot be decided", async () => {
    const { route, servedCount } = wrapping({ toolReferences: "text" });
    const recorded = recordingResponse();
    await route.serve(request('{"model":"m","messages":[{"role":"user","content":[],"content":[{"type":"tool_reference","tool_name":"a"}]}]}'), recorded.response);
    expect(recorded.status()).toBe(HTTP_STATUS.badRequest);
    expect(recorded.text()).toContain('messages[0]: \\"content\\"');
    expect(servedCount()).toBe(0);
  });

  it("is logged once per provider and session, naming the tools it rewrote", async () => {
    const lines: string[] = [];
    const { route } = wrapping({ toolReferences: "text" }, (message) => {
      lines.push(message);
    });
    for (let attempt = 0; attempt < REQUESTS; attempt += 1) {
      await route.serve(request(historyBody()), recordingResponse().response);
    }
    expect(lines).toEqual(['provider spark rewrites tool_reference items its server cannot take (toolReferences is text): "mcp__rigtools__rig_echo"']);
  });

  it("applies both edits to one body without disturbing the other, when server tools drop and references rewrite", async () => {
    const body = JSON.stringify({
      model: "m",
      tools: [{ type: "web_search_20250305", name: "web_search" }, { name: "Bash", input_schema: { type: "object", properties: {} } }],
      messages: [{ role: "user", content: [{ type: "tool_result", tool_use_id: "tu_1", content: [{ type: "tool_reference", tool_name: "Bash" }] }] }],
    });
    const { route, servedBody } = wrapping({ serverTools: "drop", toolReferences: "text" });
    await route.serve(request(body), recordingResponse().response);
    expect(JSON.parse(servedBody())).toEqual({
      model: "m",
      tools: [{ name: "Bash", input_schema: { type: "object", properties: {} } }],
      messages: [{ role: "user", content: [{ type: "tool_result", tool_use_id: "tu_1", content: [{ type: "text", text: "Loaded deferred tool: Bash" }] }] }],
    });
  });

  it("sends no tools member at all when every tool drops and the references still rewrite", async () => {
    const body = JSON.stringify({ model: "m", tools: [{ type: "web_search_20250305", name: "web_search" }], messages: [{ role: "user", content: [{ type: "tool_reference", tool_name: "a" }] }] });
    const { route, servedBody } = wrapping({ serverTools: "drop", toolReferences: "text" });
    await route.serve(request(body), recordingResponse().response);
    expect(JSON.parse(servedBody())).toEqual({ model: "m", messages: [{ role: "user", content: [{ type: "text", text: "Loaded deferred tool: a" }] }] });
  });

  it("rewrites the references of a non-JSON body never: an encoded body is refused before any read, as it is for the tool removal", async () => {
    const { route, servedCount } = wrapping({ toolReferences: "text" });
    const recorded = recordingResponse();
    const encoded = { ...request('{"messages":[]}'), headers: { "content-encoding": "gzip" } };
    await route.serve(encoded, recorded.response);
    expect(recorded.status()).toBe(HTTP_STATUS.unsupportedMediaType);
    expect(servedCount()).toBe(0);
  });
});
