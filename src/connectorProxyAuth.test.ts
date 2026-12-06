import { describe, expect, it, vi } from "vitest";

import { createConnectorOwners } from "./connectorOwners";
import { connectorProxyAuthorizationRewriter } from "./connectorProxyAuth";
import type { LenderLoginPorts } from "./lenderLogin";

const PROXY_HOST = "mcp-proxy.anthropic.com";
const LENT = "mcpsrv_01LentConnector";
const OWN = "mcpsrv_01OwnConnector";
const UNSEEN = "mcpsrv_01UnseenConnector";

describe("connectorProxyAuthorizationRewriter", () => {
  const identities = [{ id: "home", name: "home", grants: [{ to: "work", features: ["connectors"] as const }] }, { id: "work", name: "work" }];
  const loginPorts: LenderLoginPorts = { fs: { readFileUtf8: (p) => (p === "/identities/home/.credentials.json" ? JSON.stringify({ claudeAiOauth: { accessToken: "home-tok", expiresAt: null } }) : undefined) }, platform: "linux", account: "me" };

  function build(options: { readonly lenderIds?: ReadonlySet<string> | undefined } = {}): { readonly rewrite: ReturnType<typeof connectorProxyAuthorizationRewriter>; readonly owners: ReturnType<typeof createConnectorOwners>; readonly listed: ReturnType<typeof vi.fn> } {
    const owners = createConnectorOwners();
    owners.remember("work", new Map([[OWN, { kind: "own" }], [LENT, { kind: "lent", lenderId: "home" }]]));
    const listed = vi.fn().mockResolvedValue(options.lenderIds);
    const rewrite = connectorProxyAuthorizationRewriter({ identityOfToken: (token) => (token === "work-token" ? "work" : undefined), identities: () => identities, identitiesDir: "/identities", loginPorts, now: () => 0, owners, lenderConnectorIds: listed });
    return { rewrite, owners, listed };
  }

  it("swaps the bearer and keeps the connector's real id in the path for a lent connector call", async () => {
    const { rewrite } = build();
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${LENT}?x=1` } as never, "work-token")).toEqual({ authorization: "Bearer home-tok", url: `/v1/mcp/${LENT}?x=1` });
  });

  it("changes nothing for the borrower's own connector, another host, or no capability", async () => {
    const { rewrite } = build();
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${OWN}` } as never, "work-token")).toBeUndefined();
    expect(await rewrite("api.anthropic.com", { url: `/v1/mcp/${LENT}` } as never, "work-token")).toBeUndefined();
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${LENT}` } as never, undefined)).toBeUndefined();
  });

  it("stops swapping once the grant is gone, even for an id the door remembered", async () => {
    const owners = createConnectorOwners();
    owners.remember("work", new Map([[LENT, { kind: "lent", lenderId: "home" }]]));
    const rewrite = connectorProxyAuthorizationRewriter({ identityOfToken: () => "work", identities: () => [{ id: "home", name: "home" }, { id: "work", name: "work" }], identitiesDir: "/identities", loginPorts, now: () => 0, owners, lenderConnectorIds: vi.fn() });
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${LENT}` } as never, "work-token")).toBeUndefined();
  });

  it("finds the lender of an id the door never saw listed in the lenders' own lists, and remembers it", async () => {
    const { rewrite, owners, listed } = build({ lenderIds: new Set([UNSEEN]) });
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${UNSEEN}` } as never, "work-token")).toEqual({ authorization: "Bearer home-tok", url: `/v1/mcp/${UNSEEN}` });
    expect(owners.lookup("work", UNSEEN)).toEqual({ kind: "lent", lenderId: "home" });
    await rewrite(PROXY_HOST, { url: `/v1/mcp/${UNSEEN}` } as never, "work-token");
    expect(listed).toHaveBeenCalledTimes(1);
  });

  it("treats an unseen id no lender lists as the borrower's own, and remembers that so its calls cost nothing more", async () => {
    const { rewrite, owners, listed } = build({ lenderIds: new Set([LENT]) });
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${UNSEEN}` } as never, "work-token")).toBeUndefined();
    expect(owners.lookup("work", UNSEEN)).toEqual({ kind: "own" });
    await rewrite(PROXY_HOST, { url: `/v1/mcp/${UNSEEN}` } as never, "work-token");
    expect(listed).toHaveBeenCalledTimes(1);
  });

  it("does not remember an unseen id as the borrower's own while a lender's list cannot be read", async () => {
    const { rewrite, owners } = build({ lenderIds: undefined });
    expect(await rewrite(PROXY_HOST, { url: `/v1/mcp/${UNSEEN}` } as never, "work-token")).toBeUndefined();
    expect(owners.lookup("work", UNSEEN)).toBeUndefined();
  });
});
