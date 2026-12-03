import { describe, expect, it } from "vitest";

import { encodeLenderConnectorId } from "./connectorGrants";
import { connectorProxyAuthorizationRewriter } from "./connectorProxyAuth";
import type { LenderLoginPorts } from "./lenderLogin";

describe("connectorProxyAuthorizationRewriter", () => {
  const identities = [{ id: "home", name: "home", grants: [{ to: "work", features: ["connectors"] as const }] }, { id: "work", name: "work" }];
  const loginPorts: LenderLoginPorts = { fs: { readFileUtf8: (p) => (p === "/identities/home/.credentials.json" ? JSON.stringify({ claudeAiOauth: { accessToken: "home-tok", expiresAt: null } }) : undefined) }, platform: "linux" };
  const rewrite = connectorProxyAuthorizationRewriter({ identityOfToken: (token) => (token === "work-token" ? "work" : undefined), identities: () => identities, identitiesDir: "/identities", loginPorts, now: () => 0 });

  it("swaps the bearer and the path for a borrowed connector call", async () => {
    const encoded = encodeLenderConnectorId("home", "real-id");
    const request = { url: `/v1/mcp/${encoded}?x=1` } as { url?: string };
    expect(await rewrite("mcp-proxy.anthropic.com", request as never, "work-token")).toEqual({ authorization: "Bearer home-tok", url: "/v1/mcp/real-id?x=1" });
  });

  it("changes nothing for the borrower's own connector, another host, or no capability", async () => {
    const own = { url: "/v1/mcp/mcpsrv_own" } as { url?: string };
    expect(await rewrite("mcp-proxy.anthropic.com", own as never, "work-token")).toBeUndefined();
    const encoded = encodeLenderConnectorId("home", "real-id");
    expect(await rewrite("api.anthropic.com", { url: `/v1/mcp/${encoded}` } as never, "work-token")).toBeUndefined();
    expect(await rewrite("mcp-proxy.anthropic.com", { url: `/v1/mcp/${encoded}` } as never, undefined)).toBeUndefined();
  });
});
