import { describe, expect, it } from "vitest";

import { artifactRouteOf, mcpCallOf, slugOfFrameBody } from "./artifactRoutes";

describe("artifactRouteOf", () => {
  it("reads the slug from the path of the routes that carry it there", () => {
    expect(artifactRouteOf("GET", "/api/frame/abc123?via=cli")).toEqual({ kind: "path", slug: "abc123" });
    expect(artifactRouteOf("GET", "/api/frame/read/abc123")).toEqual({ kind: "path", slug: "abc123" });
    expect(artifactRouteOf("GET", "/api/frame/content/abc123/index.html")).toEqual({ kind: "path", slug: "abc123" });
    expect(artifactRouteOf("PUT", "/api/frame/perm/abc123")).toEqual({ kind: "path", slug: "abc123" });
    expect(artifactRouteOf("GET", "/api/frame/a%2Db")).toEqual({ kind: "path", slug: "a-b" });
  });

  it("marks the routes that name the slug in a JSON body", () => {
    expect(artifactRouteOf("POST", "/api/frame/deploy/direct?attempt_id=1")).toEqual({ kind: "body" });
    expect(artifactRouteOf("POST", "/api/frame/db/agent")).toEqual({ kind: "body" });
    expect(artifactRouteOf("POST", "/api/frame/track")).toEqual({ kind: "body" });
  });

  it("marks the artifacts MCP server", () => {
    expect(artifactRouteOf("POST", "/api/artifacts/mcp")).toEqual({ kind: "mcp" });
    expect(artifactRouteOf("GET", "/api/artifacts/mcp")).toBeUndefined();
  });

  it("leaves operations that name no artifact, and everything else, alone", () => {
    expect(artifactRouteOf("GET", "/api/frame/contract/latest")).toBeUndefined();
    expect(artifactRouteOf("GET", "/api/frame/contract/2/db.d.ts")).toBeUndefined();
    expect(artifactRouteOf("POST", "/api/frame/deploy/prepare")).toBeUndefined();
    expect(artifactRouteOf("GET", "/api/frame/sync?slug=abc&vn=passive")).toBeUndefined();
    expect(artifactRouteOf("GET", "/api/frame/deploy/direct")).toBeUndefined();
    expect(artifactRouteOf("GET", "/api/frame/")).toBeUndefined();
    expect(artifactRouteOf("GET", "/api/frame/read/")).toBeUndefined();
    expect(artifactRouteOf("GET", "/api/frame/%E0%A4%A")).toBeUndefined();
    expect(artifactRouteOf("GET", "/v1/messages")).toBeUndefined();
    expect(artifactRouteOf("GET", undefined)).toBeUndefined();
  });
});

describe("slugOfFrameBody", () => {
  it("reads a top-level slug string", () => {
    expect(slugOfFrameBody('{"slug":"abc","verb":"read"}')).toBe("abc");
  });

  it("answers undefined for a body without one", () => {
    expect(slugOfFrameBody('{"slug":3}')).toBeUndefined();
    expect(slugOfFrameBody('{"slug":""}')).toBeUndefined();
    expect(slugOfFrameBody("not json")).toBeUndefined();
  });
});

describe("mcpCallOf", () => {
  const call = (name: string, args: unknown): string => JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } });

  it("recognises the list call", () => {
    expect(mcpCallOf(call("list_artifacts", { limit: 5 }))).toEqual({ kind: "list" });
  });

  it("reads the slug of each tool that names one artifact", () => {
    expect(mcpCallOf(call("publish_version", { slug: "abc", content: "x" }))).toEqual({ kind: "slug", slug: "abc" });
    expect(mcpCallOf(call("pin_artifact", { slug: "abc" }))).toEqual({ kind: "slug", slug: "abc" });
    expect(mcpCallOf(call("unpin_artifact", { slug: "abc" }))).toEqual({ kind: "slug", slug: "abc" });
  });

  it("reads the slug of any tool that carries one, whatever its name", () => {
    for (const tool of ["read_artifact", "get_artifact", "edit_version", "list_files", "db_write", "read_comments", "delete_artifact", "watch", "create_from_type"]) {
      expect(mcpCallOf(call(tool, { slug: "abc" })), tool).toEqual({ kind: "slug", slug: "abc" });
    }
  });

  it("leaves a publish with no slug, other tools and other methods on the session's own login", () => {
    expect(mcpCallOf(call("publish_version", { content: "x" }))).toEqual({ kind: "other" });
    expect(mcpCallOf(call("list_types", {}))).toEqual({ kind: "other" });
    expect(mcpCallOf(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }))).toEqual({ kind: "other" });
    expect(mcpCallOf("nope")).toEqual({ kind: "other" });
  });
});
