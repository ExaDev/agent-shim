/**
 * The most body a request may declare and still be read as Claude Code's web-search side call. That call carries one server tool and a one-line prompt, so it is far below this; a conversation turn is not, and one that declares more (or declares nothing) is never read, which is what keeps conversation traffic from ever being mistaken for it.
 */
export const WEB_SEARCH_BODY_CAP_BYTES = 65536;

/** The Messages API's server-tool type prefix for web search, followed by a date (`web_search_20250305`): matched as a prefix so a later dated version is still the same tool. */
const WEB_SEARCH_TOOL_PREFIX = "web_search_";

/**
 * Whether a `POST /v1/messages` body is Claude Code's web-search side call: a `tools` array holding a `web_search_*` server tool. The main conversation request never carries one (its own search tool is an ordinary function tool with an input schema), so the server tool's `type` is the marker, read from the parsed `tools` array and never from a text match, so a conversation that merely quotes the name is not mistaken for it. Anything that is not valid JSON of that shape is not the call.
 */
export function isWebSearchRequestBody(bodyText: string): boolean {
  let parsed: unknown;
  try {
    parsed = JSON.parse(bodyText);
  } catch {
    return false;
  }
  if (typeof parsed !== "object" || parsed === null) {
    return false;
  }
  const tools: unknown = Reflect.get(parsed, "tools");
  return Array.isArray(tools) && tools.some((tool: unknown) => typeof tool === "object" && tool !== null && typeof Reflect.get(tool, "type") === "string" && String(Reflect.get(tool, "type")).startsWith(WEB_SEARCH_TOOL_PREFIX));
}
