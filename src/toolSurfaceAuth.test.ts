import { describe, expect, it } from "vitest";

import type { LenderLoginPorts } from "./lenderLogin";
import { toolSurfaceAuthorizationRewriter, toolSurfaceOfPath, type LentRequest, type ToolSurfaceAuthDeps } from "./toolSurfaceAuth";

describe("toolSurfaceOfPath", () => {
  it("names each first-party surface by its path, ignoring the query", () => {
    expect(toolSurfaceOfPath("/v1/design/mcp")).toBe("design");
    expect(toolSurfaceOfPath("/v1/claude/test/mcp?x=1")).toBe("claude-test");
    expect(toolSurfaceOfPath("/v1/pages/mcp")).toBe("pages");
    expect(toolSurfaceOfPath("/v1/code/triggers/abc/run")).toBe("triggers");
    expect(toolSurfaceOfPath("/v1/code/webhook-triggers")).toBe("triggers");
  });

  it("leaves inference and lookalike paths alone", () => {
    expect(toolSurfaceOfPath("/v1/messages")).toBeUndefined();
    expect(toolSurfaceOfPath("/v1/designs")).toBeUndefined();
    expect(toolSurfaceOfPath("/v1/code/sessions")).toBeUndefined();
    expect(toolSurfaceOfPath(undefined)).toBeUndefined();
  });
});

describe("toolSurfaceAuthorizationRewriter", () => {
  const loginPorts: LenderLoginPorts = { fs: { readFileUtf8: (p) => (p === "/identities/home/.credentials.json" ? JSON.stringify({ claudeAiOauth: { accessToken: "home-tok", expiresAt: null } }) : undefined) }, platform: "linux", account: "me" };
  const build = (identities: ReturnType<ToolSurfaceAuthDeps["identities"]>, onLent?: (lent: LentRequest) => void) => toolSurfaceAuthorizationRewriter({ identityOfToken: (token) => (token === "work-token" ? "work" : undefined), identities: () => identities, identitiesDir: "/identities", loginPorts, now: () => 0, ...(onLent === undefined ? {} : { onLent }) });
  const lent = [{ id: "home", name: "home", grants: [{ to: "work", features: ["server-tools"] as const }] }, { id: "work", name: "work", toolLogins: { design: "home" } as const }];
  const request = (url: string) => ({ url }) as never;

  it("swaps the bearer, keeping the path, for a surface the borrower chose to lend from a granted lender", async () => {
    expect(await build(lent)("api.anthropic.com", request("/v1/design/mcp?x=1"), "work-token")).toEqual({ authorization: "Bearer home-tok", url: "/v1/design/mcp?x=1" });
  });

  it("changes nothing for a surface with no choice, another host, no capability or inference", async () => {
    const rewrite = build(lent);
    expect(await rewrite("api.anthropic.com", request("/v1/pages/mcp"), "work-token")).toBeUndefined();
    expect(await rewrite("mcp-proxy.anthropic.com", request("/v1/design/mcp"), "work-token")).toBeUndefined();
    expect(await rewrite("api.anthropic.com", request("/v1/design/mcp"), undefined)).toBeUndefined();
    expect(await rewrite("api.anthropic.com", request("/v1/messages"), "work-token")).toBeUndefined();
  });

  it("reports each lent request by surface and identity names, and none that stayed on the borrower's login", async () => {
    const events: LentRequest[] = [];
    const rewrite = build(lent, (event) => {
      events.push(event);
    });
    await rewrite("api.anthropic.com", request("/v1/design/mcp"), "work-token");
    await rewrite("api.anthropic.com", request("/v1/pages/mcp"), "work-token");
    await rewrite("api.anthropic.com", request("/v1/messages"), "work-token");
    expect(events).toEqual([{ surface: "design", borrower: "work", lender: "home" }]);
    expect(JSON.stringify(events)).not.toContain("home-tok");
  });

  it("changes nothing once the grant no longer covers server-tools", async () => {
    const revoked = [{ id: "home", name: "home", grants: [{ to: "work", features: ["connectors"] as const }] }, { id: "work", name: "work", toolLogins: { design: "home" } as const }];
    expect(await build(revoked)("api.anthropic.com", request("/v1/design/mcp"), "work-token")).toBeUndefined();
  });
});
