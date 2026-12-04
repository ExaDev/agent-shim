import { describe, expect, it, vi } from "vitest";

const HTTP_OK = 200;
const HTTP_UNAUTHORIZED = 401;
const HTTP_INTERNAL_ERROR = 500;

import { encodeLenderConnectorId } from "./connectorGrants";
import { fetchLenderConnectors, mergedConnectorListBody, wiredMergeConnectorList } from "./connectorListMerge";

/** Narrows a JSON.parse of one of this test's own bodies, which it always controls, to the shape its assertions read. */
function parsedBody(text: string): { readonly next_page?: string; readonly data: readonly Readonly<{ id: string; display_name?: string }>[]; readonly no_data_here?: boolean } {
  const parsed: unknown = JSON.parse(text);
  if (typeof parsed !== "object" || parsed === null) {
    throw new Error("expected an object");
  }
  return parsed as { readonly next_page?: string; readonly data: readonly Readonly<{ id: string; display_name?: string }>[]; readonly no_data_here?: boolean };
}

describe("fetchLenderConnectors", () => {
  it("returns the data array on a 200 answer in the documented shape", async () => {
    const httpGet = vi.fn().mockResolvedValue({ status: HTTP_OK, text: JSON.stringify({ data: [{ id: "a" }], next_page: null }) });
    expect(await fetchLenderConnectors(httpGet, "https://api.example", "tok")).toEqual([{ id: "a" }]);
    expect(httpGet).toHaveBeenCalledWith("https://api.example/v1/mcp_servers?limit=1000&include_additional_installs=true", { authorization: "Bearer tok", "anthropic-beta": "mcp-servers-2025-12-04", "mcp-protocol-version": "2025-11-25", "anthropic-version": "2023-06-01" }, expect.anything());
  });

  it("returns undefined for a non-200 answer, an unparseable body, or a thrown error, never throwing itself", async () => {
    expect(await fetchLenderConnectors(vi.fn().mockResolvedValue({ status: HTTP_UNAUTHORIZED, text: "" }), "https://api.example", "tok")).toBeUndefined();
    expect(await fetchLenderConnectors(vi.fn().mockResolvedValue({ status: HTTP_OK, text: "not json" }), "https://api.example", "tok")).toBeUndefined();
    expect(await fetchLenderConnectors(vi.fn().mockRejectedValue(new Error("network")), "https://api.example", "tok")).toBeUndefined();
  });
});

describe("mergedConnectorListBody", () => {
  const deps = { httpGet: vi.fn().mockResolvedValue({ status: HTTP_OK, text: JSON.stringify({ data: [{ id: "lent" }] }) }), apiBase: "https://api.example" };

  it("merges each lender's list in, re-serialising the rest of the body unchanged", async () => {
    const body = JSON.stringify({ data: [{ id: "own" }], next_page: "abc" });
    const merged = parsedBody(await mergedConnectorListBody(body, [{ identityId: "home", name: "home", bearer: "tok" }], deps));
    expect(merged.next_page).toBe("abc");
    expect(merged.data).toEqual([{ id: "own" }, { id: encodeLenderConnectorId("home", "lent"), display_name: "claude.ai lent (home)" }]);
  });

  it("leaves the body untouched with no lenders, or when it does not parse as the documented shape", async () => {
    const body = JSON.stringify({ data: [{ id: "own" }] });
    expect(await mergedConnectorListBody(body, [], deps)).toBe(body);
    expect(await mergedConnectorListBody("not json", [{ identityId: "home", name: "home", bearer: "tok" }], deps)).toBe("not json");
    expect(await mergedConnectorListBody(JSON.stringify({ no_data_here: true }), [{ identityId: "home", name: "home", bearer: "tok" }], deps)).toBe(JSON.stringify({ no_data_here: true }));
  });

  it("drops a lender whose own fetch failed, keeping the borrower's own list", async () => {
    const failing = { httpGet: vi.fn().mockResolvedValue({ status: HTTP_INTERNAL_ERROR, text: "" }), apiBase: "https://api.example" };
    const body = JSON.stringify({ data: [{ id: "own" }] });
    const merged = parsedBody(await mergedConnectorListBody(body, [{ identityId: "home", name: "home", bearer: "tok" }], failing));
    expect(merged.data).toEqual([{ id: "own" }]);
  });
});

describe("wiredMergeConnectorList", () => {
  it("passes the body through unchanged with no identity or no lenders, and otherwise merges only the lenders with a readable login", async () => {
    const httpGet = vi.fn().mockResolvedValue({ status: HTTP_OK, text: JSON.stringify({ data: [{ id: "lent" }] }) });
    const wired = wiredMergeConnectorList({
      httpGet,
      apiBase: "https://api.example",
      connectorLenders: (borrowerId) => (borrowerId === "work" ? [{ identityId: "home", name: "home" }, { identityId: "spare", name: "spare" }] : []),
      lenderBearer: async (id) => Promise.resolve(id === "home" ? "home-tok" : undefined),
      nameOf: (id) => id,
    });
    const body = JSON.stringify({ data: [{ id: "own" }] });
    expect(await wired(undefined, body)).toBe(body);
    expect(await wired("other", body)).toBe(body);
    const merged = parsedBody(await wired("work", body));
    expect(merged.data.map((entry) => entry.id)).toEqual(["own", encodeLenderConnectorId("home", "lent")]);
    expect(httpGet).toHaveBeenCalledTimes(1);
  });
});

describe("what the merge reports to the door's log", () => {
  const OWN = JSON.stringify({ data: [{ id: "own" }] });

  /** The lines logged when `own` is merged for borrower `work` with lender `home` (readable login) and `spare` (unreadable), `home` answering with `lenderBody`. */
  async function logged(own: string, lenderBody: string): Promise<string[]> {
    const lines: string[] = [];
    const wired = wiredMergeConnectorList({
      httpGet: vi.fn().mockResolvedValue({ status: HTTP_OK, text: lenderBody }),
      apiBase: "https://api.example",
      connectorLenders: () => [{ identityId: "home", name: "home" }, { identityId: "spare", name: "spare" }],
      lenderBearer: async (id) => Promise.resolve(id === "home" ? "home-tok" : undefined),
      nameOf: (id) => id,
      log: (line) => {
        lines.push(line);
      },
    });
    await wired("work", own);
    return lines;
  }

  it("names a lender whose login could not be read, and a lender that served its list", async () => {
    expect(await logged(OWN, JSON.stringify({ data: [{ id: "lent" }] }))).toEqual(["connectors: spare's login cannot be read right now, so its connectors are left out of work's list", "lent connectors for work on home's login"]);
  });

  it("names a lender whose list came back empty or unreadable instead of dropping it silently", async () => {
    expect(await logged(OWN, "not json")).toContain("connectors: home's connector list could not be read or is empty, so nothing of it was added to work's list");
  });

  it("names a borrower list it could not merge", async () => {
    expect(await logged("not json", JSON.stringify({ data: [{ id: "lent" }] }))).toContain("connectors: work's own connector list is not JSON, so no lender's connectors were added to it");
    expect(await logged(JSON.stringify({ data: "no" }), JSON.stringify({ data: [{ id: "lent" }] }))).toContain("connectors: work's own connector list has no data array of connectors, so no lender's connectors were added to it");
  });
});
