/** The host and path prefixes of the artifact service, as `docs/claude-code-service-contracts.md` records them. */
const FRAME_PREFIX = "/api/frame/";
/** The artifacts MCP server's path. */
export const ARTIFACTS_MCP_PATH = "/api/artifacts/mcp";

/**
 * The first path segments under `/api/frame/` that name an operation rather than an artifact, so `GET /api/frame/contract/latest` is never read as a slug. The segments `content` and `perm` are followed by the slug (the content route and the sharing route), and `read` likewise.
 */
const SLUG_AFTER_SEGMENTS: ReadonlySet<string> = new Set(["read", "content", "perm"]);
const OPERATION_SEGMENTS: ReadonlySet<string> = new Set(["contract", "deploy", "track", "db", "sync", ...SLUG_AFTER_SEGMENTS]);

/** The one MCP tool that lists artifacts, whose answer is merged across the borrower and its lenders. */
export const LIST_ARTIFACTS_TOOL = "list_artifacts";

/** What an artifact-service request is, decided from its method and target alone. */
export type ArtifactRoute =
  /** The slug is in the path, so the owner's bearer can be chosen without reading the body. */
  | { readonly kind: "path"; readonly slug: string }
  /** The slug is in a JSON body field, so the body must be read to choose the bearer. */
  | { readonly kind: "body" }
  /** A JSON-RPC call to the artifacts MCP server, whose tool and arguments are in the body. */
  | { readonly kind: "mcp" };

/** The path of `target` without its query. */
function pathOf(target: string): string {
  const query = target.indexOf("?");
  return query === -1 ? target : target.slice(0, query);
}

/** One path segment decoded, or undefined when it is not valid percent-encoding. */
function decodedSegment(segment: string): string | undefined {
  try {
    return decodeURIComponent(segment);
  } catch {
    return undefined;
  }
}

/**
 * How the artifact service is called with `method` and `target` (path and query), or undefined for anything that is not about one artifact's data: the contract downloads, a fresh slug's preparation and the sync upgrade (whose token comes from the owner's read, not from a bearer on the socket) are all left as the client sent them.
 */
export function artifactRouteOf(method: string | undefined, target: string | undefined): ArtifactRoute | undefined {
  if (target === undefined) {
    return undefined;
  }
  const path = pathOf(target);
  if (path === ARTIFACTS_MCP_PATH) {
    return method === "POST" ? { kind: "mcp" } : undefined;
  }
  if (!path.startsWith(FRAME_PREFIX)) {
    return undefined;
  }
  const segments = path.slice(FRAME_PREFIX.length).split("/");
  const first = segments[0];
  if (first === undefined || first === "") {
    return undefined;
  }
  if (!OPERATION_SEGMENTS.has(first)) {
    const slug = decodedSegment(first);
    return slug === undefined || slug === "" ? undefined : { kind: "path", slug };
  }
  if (SLUG_AFTER_SEGMENTS.has(first)) {
    const second = segments[1];
    const slug = second === undefined ? undefined : decodedSegment(second);
    return slug === undefined || slug === "" ? undefined : { kind: "path", slug };
  }
  const second = segments[1];
  const bodyRoute = (first === "deploy" && second === "direct") || (first === "db" && second === "agent") || (first === "track" && second === undefined);
  return method === "POST" && bodyRoute ? { kind: "body" } : undefined;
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

/** The `slug` string a JSON body names at its top level, or undefined. */
export function slugOfFrameBody(text: string): string | undefined {
  const slug = fieldOf(parsedJson(text), "slug");
  return typeof slug === "string" && slug !== "" ? slug : undefined;
}

/** What a JSON-RPC body asks of the artifacts MCP server. */
export type McpCall =
  /** A `tools/call` of `list_artifacts`. */
  | { readonly kind: "list" }
  /** A `tools/call` whose arguments carry a `slug`. Almost every tool the service has takes one (read, edit, files, database, comments, assets, pinning, watching), so the tool's name is never consulted; a slug that no login lists as an artifact (a type's slug, as `create_from_type` and `describe_type` take) simply stays with the session's own login. */
  | { readonly kind: "slug"; readonly slug: string }
  /** Anything else (initialize, tools/list, a tool with no slug argument), left on the session's own login. */
  | { readonly kind: "other" };

/** Reads a JSON-RPC body sent to the artifacts MCP server. */
export function mcpCallOf(text: string): McpCall {
  const body = parsedJson(text);
  if (fieldOf(body, "method") !== "tools/call") {
    return { kind: "other" };
  }
  const params = fieldOf(body, "params");
  const name = fieldOf(params, "name");
  if (name === LIST_ARTIFACTS_TOOL) {
    return { kind: "list" };
  }
  const slug = fieldOf(fieldOf(params, "arguments"), "slug");
  return typeof name === "string" && typeof slug === "string" && slug !== "" ? { kind: "slug", slug } : { kind: "other" };
}
