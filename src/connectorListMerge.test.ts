import { describe, expect, it, vi } from "vitest";

const HTTP_OK = 200;
const HTTP_UNAUTHORIZED = 401;
const HTTP_INTERNAL_ERROR = 500;

import { createConnectorOwners, type ConnectorOwner } from "./connectorOwners";
import { createLenderConnectorIdLookup, fetchLenderConnectors, mergedConnectorListBody, wiredMergeConnectorList } from "./connectorListMerge";

const OWN_ID = "mcpsrv_01OwnConnector";
const LENT_ID = "mcpsrv_01LentConnector";
const LENT_ENTRY = { id: LENT_ID, display_name: "Lent" };
const LENT_LIST = JSON.stringify({ data: [LENT_ENTRY] });
/** Longer than the lookup keeps one lender's ids. */
const PAST_LOOKUP_TTL_MS = 120000;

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
  const deps = { httpGet: vi.fn().mockResolvedValue({ status: HTTP_OK, text: LENT_LIST }), apiBase: "https://api.example" };

  it("merges each lender's list in, re-serialising the rest of the body unchanged", async () => {
    const body = JSON.stringify({ data: [{ id: OWN_ID }], next_page: "abc" });
    const merged = parsedBody(await mergedConnectorListBody(body, [{ identityId: "home", name: "home", bearer: "tok" }], deps));
    expect(merged.next_page).toBe("abc");
    expect(merged.data).toEqual([{ id: OWN_ID }, { id: LENT_ID, display_name: "Lent (home)" }]);
  });

  it("leaves the body untouched with no lenders, or when it does not parse as the documented shape", async () => {
    const body = JSON.stringify({ data: [{ id: OWN_ID }] });
    expect(await mergedConnectorListBody(body, [], deps)).toBe(body);
    expect(await mergedConnectorListBody("not json", [{ identityId: "home", name: "home", bearer: "tok" }], deps)).toBe("not json");
    expect(await mergedConnectorListBody(JSON.stringify({ no_data_here: true }), [{ identityId: "home", name: "home", bearer: "tok" }], deps)).toBe(JSON.stringify({ no_data_here: true }));
  });

  it("drops a lender whose own fetch failed, keeping the borrower's own list", async () => {
    const failing = { httpGet: vi.fn().mockResolvedValue({ status: HTTP_INTERNAL_ERROR, text: "" }), apiBase: "https://api.example" };
    const body = JSON.stringify({ data: [{ id: OWN_ID }] });
    const merged = parsedBody(await mergedConnectorListBody(body, [{ identityId: "home", name: "home", bearer: "tok" }], failing));
    expect(merged.data).toEqual([{ id: OWN_ID }]);
  });
});

describe("wiredMergeConnectorList", () => {
  it("passes the body through unchanged with no identity or no lenders, and otherwise merges only the lenders with a readable login", async () => {
    const httpGet = vi.fn().mockResolvedValue({ status: HTTP_OK, text: LENT_LIST });
    const wired = wiredMergeConnectorList({
      httpGet,
      apiBase: "https://api.example",
      connectorLenders: (borrowerId) => (borrowerId === "work" ? [{ identityId: "home", name: "home" }, { identityId: "spare", name: "spare" }] : []),
      lenderBearer: async (id) => Promise.resolve(id === "home" ? "home-tok" : undefined),
      nameOf: (id) => id,
      owners: createConnectorOwners(),
    });
    const body = JSON.stringify({ data: [{ id: OWN_ID }] });
    expect(await wired(undefined, body)).toBe(body);
    expect(await wired("other", body)).toBe(body);
    const merged = parsedBody(await wired("work", body));
    expect(merged.data.map((entry) => entry.id)).toEqual([OWN_ID, LENT_ID]);
    expect(httpGet).toHaveBeenCalledTimes(1);
  });
});

describe("what the merge reports to the door's log", () => {
  const OWN = JSON.stringify({ data: [{ id: OWN_ID }] });

  /** The lines logged when `own` is merged for borrower `work` with lender `home` (readable login) and `spare` (unreadable), `home` answering with `lenderBody`. */
  async function logged(own: string, lenderBody: string): Promise<string[]> {
    const lines: string[] = [];
    const wired = wiredMergeConnectorList({
      httpGet: vi.fn().mockResolvedValue({ status: HTTP_OK, text: lenderBody }),
      apiBase: "https://api.example",
      connectorLenders: () => [{ identityId: "home", name: "home" }, { identityId: "spare", name: "spare" }],
      lenderBearer: async (id) => Promise.resolve(id === "home" ? "home-tok" : undefined),
      nameOf: (id) => id,
      owners: createConnectorOwners(),
      log: (line) => {
        lines.push(line);
      },
    });
    await wired("work", own);
    return lines;
  }

  it("names a lender whose login could not be read, and a lender that served its list", async () => {
    expect(await logged(OWN, LENT_LIST)).toEqual(["connectors: spare's login cannot be read right now, so its connectors are left out of work's list", "lent connectors for work on home's login"]);
  });

  it("names a lender whose list came back empty or unreadable instead of dropping it silently", async () => {
    expect(await logged(OWN, "not json")).toContain("connectors: home's connector list could not be read or is empty, so nothing of it was added to work's list");
  });

  it("names a borrower list it could not merge", async () => {
    expect(await logged("not json", LENT_LIST)).toContain("connectors: work's own connector list is not JSON, so no lender's connectors were added to it");
    expect(await logged(JSON.stringify({ data: "no" }), LENT_LIST)).toContain("connectors: work's own connector list has no data array of connectors, so no lender's connectors were added to it");
  });
});

describe("what the merge tells the door about owners", () => {
  it("reports who owns each id it served: the borrower for its own, the lender for the ids it lent", async () => {
    const seen: ReadonlyMap<string, ConnectorOwner>[] = [];
    const deps = { httpGet: vi.fn().mockResolvedValue({ status: HTTP_OK, text: LENT_LIST }), apiBase: "https://api.example", onOwners: (owners: ReadonlyMap<string, ConnectorOwner>) => seen.push(owners) };
    await mergedConnectorListBody(JSON.stringify({ data: [{ id: OWN_ID }] }), [{ identityId: "home", name: "home", bearer: "tok" }], deps);
    expect(seen).toEqual([new Map<string, ConnectorOwner>([[OWN_ID, { kind: "own" }], [LENT_ID, { kind: "lent", lenderId: "home" }]])]);
  });

  it("remembers them per borrower through the wired merge, so a later merge replaces what the last one knew", async () => {
    const owners = createConnectorOwners();
    const wired = wiredMergeConnectorList({
      httpGet: vi.fn().mockResolvedValue({ status: HTTP_OK, text: LENT_LIST }),
      apiBase: "https://api.example",
      connectorLenders: (borrowerId) => (borrowerId === "work" ? [{ identityId: "home", name: "home" }] : []),
      lenderBearer: async () => Promise.resolve("tok"),
      nameOf: (id) => id,
      owners,
    });
    await wired("work", JSON.stringify({ data: [{ id: OWN_ID }] }));
    expect(owners.lookup("work", LENT_ID)).toEqual({ kind: "lent", lenderId: "home" });
    expect(owners.lookup("work", OWN_ID)).toEqual({ kind: "own" });
    expect(owners.lookup("other", LENT_ID)).toBeUndefined();
  });
});

describe("createLenderConnectorIdLookup", () => {
  const entries = JSON.stringify({ data: [LENT_ENTRY] });

  it("reads a lender's connector ids with the lender's own bearer and keeps them for a while", async () => {
    const httpGet = vi.fn().mockResolvedValue({ status: HTTP_OK, text: entries });
    let clock = 0;
    const lookup = createLenderConnectorIdLookup({ httpGet, apiBase: "https://api.example", lenderBearer: async (id) => Promise.resolve(`${id}-tok`), now: () => clock });
    expect(await lookup("home")).toEqual(new Set([LENT_ID]));
    expect(httpGet).toHaveBeenCalledWith(expect.stringContaining("/v1/mcp_servers"), expect.objectContaining({ authorization: "Bearer home-tok" }), expect.anything());
    expect(await lookup("home")).toEqual(new Set([LENT_ID]));
    expect(httpGet).toHaveBeenCalledTimes(1);
    clock += PAST_LOOKUP_TTL_MS;
    await lookup("home");
    expect(httpGet).toHaveBeenCalledTimes(2);
  });

  it("answers undefined, and remembers nothing, for a lender whose login or list cannot be read", async () => {
    const httpGet = vi.fn().mockResolvedValue({ status: HTTP_INTERNAL_ERROR, text: "" });
    const lookup = createLenderConnectorIdLookup({ httpGet, apiBase: "https://api.example", lenderBearer: async (id) => Promise.resolve(id === "home" ? "tok" : undefined), now: () => 0 });
    expect(await lookup("spare")).toBeUndefined();
    expect(httpGet).not.toHaveBeenCalled();
    expect(await lookup("home")).toBeUndefined();
    expect(await lookup("home")).toBeUndefined();
    expect(httpGet).toHaveBeenCalledTimes(2);
  });
});
