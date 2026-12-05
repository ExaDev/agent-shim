import { Readable } from "node:stream";

import { HTTP_STATUS } from "./codex/http";

import { describe, expect, it } from "vitest";

import { ARTIFACT_BODY_CAP_BYTES, artifactAuthorizationRewriter, mergedArtifactList, type ArtifactHttp, type ArtifactHttpRequest, type ArtifactLender } from "./artifactLending";
import type { LentRequest } from "./toolSurfaceAuth";

const HOST = "api.anthropic.com";
const TOKEN = "work-token";
const OWN_AUTH = "Bearer own-tok";
const HOME_AUTH = "Bearer home-tok";
const AWAY_AUTH = "Bearer away-tok";
const HOME: ArtifactLender = { id: "home", name: "home" };
const AWAY: ArtifactLender = { id: "away", name: "away" };

/** A request as the connect surface hands it to the hook: a body stream carrying the headers, method and target. */
class FakeRequest extends Readable {
  readonly method: string;
  readonly url: string;
  readonly headers: Readonly<Record<string, string>>;

  constructor(method: string, url: string, body: string | undefined, headers: Readonly<Record<string, string>>) {
    super();
    this.method = method;
    this.url = url;
    this.headers = { authorization: OWN_AUTH, "content-type": "application/json", ...headers };
    if (body !== undefined) {
      this.push(Buffer.from(body, "utf8"));
    }
    this.push(null);
  }

  override _read(): void {
    // Every byte was pushed in the constructor, so there is nothing to read on demand.
  }
}

function request(method: string, url: string, body?: string, headers: Readonly<Record<string, string>> = {}): never {
  return new FakeRequest(method, url, body, headers) as never;
}

/** A recording outbound port answering from `answers` by `<method> <path> <authorization>`. */
function fakeHttp(answers: Readonly<Record<string, { status: number; text: string }>>): { readonly http: ArtifactHttp; readonly calls: ArtifactHttpRequest[] } {
  const calls: ArtifactHttpRequest[] = [];
  const http: ArtifactHttp = async (call) => {
    calls.push(call);
    const answer = answers[`${call.method} ${call.path} ${call.headers.authorization ?? ""}`];
    return await Promise.resolve({ status: answer?.status ?? HTTP_STATUS.notFound, headers: { "content-type": "application/json" }, text: answer?.text ?? "{}" });
  };
  return { http, calls };
}

function build(options: { readonly lenders?: readonly ArtifactLender[]; readonly answers?: Readonly<Record<string, { status: number; text: string }>>; readonly unreadable?: readonly string[]; readonly events?: LentRequest[] }) {
  const fake = fakeHttp(options.answers ?? {});
  const rewrite = artifactAuthorizationRewriter({
    identityOfToken: (token) => (token === TOKEN ? "work" : undefined),
    lenders: (borrowerId) => (borrowerId === "work" ? (options.lenders ?? [HOME]) : []),
    bearerOf: async (id) => await Promise.resolve(options.unreadable?.includes(id) === true ? undefined : id === "home" ? "home-tok" : id === "away" ? "away-tok" : undefined),
    http: fake.http,
    nameOf: (id) => id,
    onLent: (event) => {
      options.events?.push(event);
    },
  });
  return { rewrite, calls: fake.calls };
}

const mcpCall = (name: string, args: unknown): string => JSON.stringify({ jsonrpc: "2.0", id: 7, method: "tools/call", params: { name, arguments: args } });
/** A `list_artifacts` answer as the service sends it: a banner block, then one text block holding the list as JSON under `artifacts`, and no `structuredContent`. */
const liveListResult = (frames: readonly unknown[]): { readonly content: readonly { readonly type: string; readonly text: string }[] } => ({
  content: [
    { type: "text", text: "<artifact-content-authored-by-others/>\nThis result includes Artifact content written by people other than the user." },
    { type: "text", text: JSON.stringify({ artifacts: frames, note: "An entry you pinned says pinned: true." }) },
  ],
});
const listBody = (frames: readonly unknown[]): string => JSON.stringify({ jsonrpc: "2.0", id: 7, result: liveListResult(frames) });
/** What a login answers when the door asks it for its whole artifact list. */
const served = (frames: readonly unknown[]): { status: number; text: string } => ({ status: 200, text: listBody(frames) });
const MCP_LIST = "POST /api/artifacts/mcp";
/** The slugs a list answer's list block names, in order. */
const listedSlugs = (answerBody: unknown): unknown => {
  const content: unknown = typeof answerBody === "object" && answerBody !== null && "result" in answerBody && typeof answerBody.result === "object" && answerBody.result !== null && "content" in answerBody.result ? answerBody.result.content : undefined;
  const block: unknown = Array.isArray(content) ? content[1] : undefined;
  const text: unknown = typeof block === "object" && block !== null && "text" in block ? block.text : undefined;
  const parsed: unknown = typeof text === "string" ? JSON.parse(text) : undefined;
  const frames: unknown = typeof parsed === "object" && parsed !== null && "artifacts" in parsed ? parsed.artifacts : undefined;
  return Array.isArray(frames) ? frames.map((frame: unknown) => (typeof frame === "object" && frame !== null && "slug" in frame ? frame.slug : undefined)) : undefined;
};

describe("artifactAuthorizationRewriter", () => {
  it("does nothing for a launch with no lender, another host, or a route that names no artifact", async () => {
    const none = build({ lenders: [] });
    expect(await none.rewrite(HOST, request("GET", "/api/frame/abc"), TOKEN)).toBeUndefined();
    const some = build({});
    expect(await some.rewrite("platform.claude.com", request("GET", "/api/frame/abc"), TOKEN)).toBeUndefined();
    expect(await some.rewrite(HOST, request("GET", "/api/frame/contract/latest"), TOKEN)).toBeUndefined();
    expect(await some.rewrite(HOST, request("GET", "/api/frame/abc"), undefined)).toBeUndefined();
    expect(await some.rewrite(HOST, request("GET", "/api/frame/abc"), "stranger")).toBeUndefined();
    expect(none.calls).toEqual([]);
  });

  it("sends a path-named artifact the lender owns on the lender's bearer, and tells the lend log by names", async () => {
    const events: LentRequest[] = [];
    const { rewrite } = build({ events, answers: { [`${MCP_LIST} ${OWN_AUTH}`]: served([]), [`${MCP_LIST} ${HOME_AUTH}`]: served([{ slug: "abc", rel: "mine" }]) } });
    expect(await rewrite(HOST, request("GET", "/api/frame/abc?via=cli"), TOKEN)).toEqual({ authorization: HOME_AUTH, url: "/api/frame/abc?via=cli" });
    expect(events).toEqual([{ surface: "artifacts", borrower: "work", lender: "home" }]);
    expect(JSON.stringify(events)).not.toContain("home-tok");
  });

  it("leaves the session's own artifact untouched and asks no lender twice about a slug it has decided", async () => {
    const { rewrite, calls } = build({ answers: { [`${MCP_LIST} ${OWN_AUTH}`]: served([{ slug: "mine", rel: "mine" }]), [`${MCP_LIST} ${HOME_AUTH}`]: served([]) } });
    expect(await rewrite(HOST, request("GET", "/api/frame/mine"), TOKEN)).toBeUndefined();
    const asked = calls.length;
    expect(await rewrite(HOST, request("GET", "/api/frame/mine"), TOKEN)).toBeUndefined();
    expect(calls.length).toBe(asked);
  });

  it("keeps a slug nobody owns on the session's own login", async () => {
    const { rewrite } = build({ answers: { [`${MCP_LIST} ${OWN_AUTH}`]: served([]), [`${MCP_LIST} ${HOME_AUTH}`]: served([]) } });
    expect(await rewrite(HOST, request("GET", "/api/frame/unknown"), TOKEN)).toBeUndefined();
  });

  it("stops lending once the grant is gone, even for a slug it had decided", async () => {
    let granted = true;
    const fake = fakeHttp({ [`${MCP_LIST} ${OWN_AUTH}`]: served([]), [`${MCP_LIST} ${HOME_AUTH}`]: served([{ slug: "abc", rel: "mine" }]) });
    const rewrite = artifactAuthorizationRewriter({ identityOfToken: () => "work", lenders: () => (granted ? [HOME] : []), bearerOf: async () => await Promise.resolve("home-tok"), http: fake.http, nameOf: (id) => id });
    expect(await rewrite(HOST, request("GET", "/api/frame/abc"), TOKEN)).toEqual({ authorization: HOME_AUTH, url: "/api/frame/abc" });
    granted = false;
    expect(await rewrite(HOST, request("GET", "/api/frame/abc"), TOKEN)).toBeUndefined();
  });

  it("refuses a request for a lender's artifact when the lender's login cannot be read, naming it", async () => {
    const lines: string[] = [];
    const fake = fakeHttp({ [`${MCP_LIST} ${OWN_AUTH}`]: served([]), [`${MCP_LIST} ${HOME_AUTH}`]: served([{ slug: "abc", rel: "mine" }]) });
    let usable = true;
    const rewrite = artifactAuthorizationRewriter({ identityOfToken: () => "work", lenders: () => [HOME], bearerOf: async () => await Promise.resolve(usable ? "home-tok" : undefined), http: fake.http, nameOf: (id) => id, log: (line) => {
        lines.push(line);
      } });
    await rewrite(HOST, request("GET", "/api/frame/abc"), TOKEN);
    usable = false;
    const refused = await rewrite(HOST, request("GET", "/api/frame/abc"), TOKEN);
    expect(refused).toMatchObject({ answer: { status: 502 } });
    expect(lines.join("\n")).toContain("home");
    expect(lines.join("\n")).not.toContain("home-tok");
  });

  it("reads a JSON body for the slug and hands the body back with the owner's bearer", async () => {
    const { rewrite } = build({ answers: { [`${MCP_LIST} ${OWN_AUTH}`]: served([]), [`${MCP_LIST} ${HOME_AUTH}`]: served([{ slug: "abc", rel: "mine" }]) } });
    const body = JSON.stringify({ slug: "abc", verb: "write", args: { path: "x" } });
    const rewritten = await rewrite(HOST, request("POST", "/api/frame/db/agent", body), TOKEN);
    expect(rewritten).toMatchObject({ authorization: HOME_AUTH, url: "/api/frame/db/agent" });
    expect(rewritten !== undefined && "body" in rewritten ? rewritten.body?.toString("utf8") : undefined).toBe(body);
  });

  it("hands a body it read back unchanged when the session owns the artifact or the body names none", async () => {
    const { rewrite } = build({});
    const body = JSON.stringify({ entrypoint: "cli" });
    const rewritten = await rewrite(HOST, request("POST", "/api/frame/deploy/direct", body), TOKEN);
    expect(rewritten).toMatchObject({ authorization: OWN_AUTH, url: "/api/frame/deploy/direct" });
    expect(rewritten !== undefined && "body" in rewritten ? rewritten.body?.toString("utf8") : undefined).toBe(body);
  });

  it("routes an MCP tool that names a lender's artifact to the lender, and the others to the session", async () => {
    const { rewrite } = build({ answers: { [`${MCP_LIST} ${OWN_AUTH}`]: served([]), [`${MCP_LIST} ${HOME_AUTH}`]: served([{ slug: "abc", rel: "mine" }]) } });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("publish_version", { slug: "abc", content: "c" })), TOKEN)).toMatchObject({ authorization: HOME_AUTH });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize" })), TOKEN)).toMatchObject({ authorization: OWN_AUTH });
  });

  it("refuses a body past the cap with 413 instead of forwarding half of it", async () => {
    const { rewrite } = build({});
    const over = request("POST", "/api/frame/deploy/direct", "x", { "content-length": String(ARTIFACT_BODY_CAP_BYTES + 1) });
    expect(await rewrite(HOST, over, TOKEN)).toMatchObject({ answer: { status: 413 } });
  });

  it("answers a list with the lenders' artifacts folded in, remembering who owns each", async () => {
    const own = { slug: "mine", title: "Mine", rel: "mine" };
    const theirs = { slug: "abc", title: "Theirs", rel: "mine" };
    const body = mcpCall("list_artifacts", { limit: 50 });
    const { rewrite, calls } = build({
      answers: {
        [`POST /api/artifacts/mcp ${OWN_AUTH}`]: { status: 200, text: listBody([own]) },
        [`POST /api/artifacts/mcp ${HOME_AUTH}`]: { status: 200, text: listBody([theirs]) },
      },
    });
    const answered = await rewrite(HOST, request("POST", "/api/artifacts/mcp", body), TOKEN);
    expect(answered).toMatchObject({ answer: { status: 200 } });
    const merged: unknown = answered !== undefined && "answer" in answered ? JSON.parse(answered.answer.body.toString("utf8")) : undefined;
    expect(merged).toMatchObject({ id: 7 });
    expect(listedSlugs(merged)).toEqual(["mine", "abc"]);
    expect(calls.filter((call) => call.path === "/api/artifacts/mcp").map((call) => call.body)).toEqual([body, body]);
    // The listing told the door who owns "abc", so a later call about it asks nobody.
    const before = calls.length;
    expect(await rewrite(HOST, request("GET", "/api/frame/abc"), TOKEN)).toMatchObject({ authorization: HOME_AUTH });
    expect(calls.length).toBe(before);
  });

  it("replays every MCP request header to a lender except the borrower's session id", async () => {
    const { rewrite, calls } = build({
      answers: { [`POST /api/artifacts/mcp ${OWN_AUTH}`]: { status: 200, text: listBody([]) }, [`POST /api/artifacts/mcp ${HOME_AUTH}`]: { status: 200, text: listBody([]) } },
    });
    await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("list_artifacts", {}), { "mcp-method": "tools/call", "mcp-name": "list_artifacts", "mcp-session-id": "borrower-session" }), TOKEN);
    const lent = calls.find((call) => call.headers.authorization === HOME_AUTH);
    expect(lent?.headers).toMatchObject({ "mcp-method": "tools/call", "mcp-name": "list_artifacts" });
    expect(lent?.headers).not.toHaveProperty("mcp-session-id");
  });

  it("leaves a lender out of a list when its login cannot be read, and answers the session's own list as it was", async () => {
    const lines: string[] = [];
    const own = { slug: "mine" };
    const fake = fakeHttp({ [`POST /api/artifacts/mcp ${OWN_AUTH}`]: { status: 200, text: listBody([own]) } });
    const rewrite = artifactAuthorizationRewriter({ identityOfToken: () => "work", lenders: () => [HOME], bearerOf: async () => await Promise.resolve<string | undefined>(undefined), http: fake.http, nameOf: (id) => id, log: (line) => {
        lines.push(line);
      } });
    const answered = await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("list_artifacts", {})), TOKEN);
    const merged: unknown = answered !== undefined && "answer" in answered ? JSON.parse(answered.answer.body.toString("utf8")) : undefined;
    expect(listedSlugs(merged)).toEqual(["mine"]);
    expect(lines.join("\n")).toContain("home");
  });

  it("passes a list answer that is not the documented shape through as it came", async () => {
    const { rewrite } = build({ answers: { [`POST /api/artifacts/mcp ${OWN_AUTH}`]: { status: 200, text: "event: message\n" } } });
    const answered = await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("list_artifacts", {})), TOKEN);
    expect(answered).toMatchObject({ answer: { status: 200 } });
    expect(answered !== undefined && "answer" in answered ? answered.answer.body.toString("utf8") : undefined).toBe("event: message\n");
  });

  const lendersLists = (home: readonly unknown[], own: readonly unknown[] = [], away?: readonly unknown[]): Record<string, { status: number; text: string }> => ({
    [`${MCP_LIST} ${OWN_AUTH}`]: served(own),
    [`${MCP_LIST} ${HOME_AUTH}`]: served(home),
    ...(away === undefined ? {} : { [`${MCP_LIST} ${AWAY_AUTH}`]: served(away) }),
  });

  it("routes every artifact MCP tool that carries a slug to the artifact's owner, whatever the tool is called", async () => {
    const { rewrite } = build({ answers: lendersLists([{ slug: "abc", rel: "mine" }]) });
    for (const tool of ["read_artifact", "get_artifact", "edit_version", "list_files", "read_file", "db_write", "db_query", "read_comments", "delete_artifact", "watch"]) {
      expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall(tool, { slug: "abc" })), TOKEN), tool).toMatchObject({ authorization: HOME_AUTH });
    }
  });

  it("finds a lender's artifact from the logins' own lists and never asks the frame routes", async () => {
    const { rewrite, calls } = build({ answers: lendersLists([{ slug: "abc", rel: "mine" }]) });
    await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug: "abc" }), { "mcp-name": "read_artifact", accept: "application/json" }), TOKEN);
    expect(calls.some((call) => call.path.startsWith("/api/frame/"))).toBe(false);
    const listings = calls.filter((call) => call.path === "/api/artifacts/mcp");
    expect(listings.map((call) => call.headers.authorization)).toEqual(expect.arrayContaining([HOME_AUTH, OWN_AUTH]));
    expect(listings).toHaveLength(2);
    for (const listing of listings) {
      expect(listing.headers).toMatchObject({ "mcp-method": "tools/call", "mcp-name": "list_artifacts", accept: "application/json, text/event-stream" });
      expect(JSON.parse(listing.body ?? "")).toMatchObject({ method: "tools/call", params: { name: "list_artifacts", arguments: { limit: 500 } } });
    }
  });

  it("keeps an artifact the session lists on its own login even when a lender lists it as shared", async () => {
    const { rewrite } = build({ answers: lendersLists([{ slug: "abc", rel: "shared" }], [{ slug: "abc", rel: "mine" }]) });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug: "abc" })), TOKEN)).toMatchObject({ authorization: OWN_AUTH });
  });

  it("prefers the lender that owns an artifact over a lender it was only shared with", async () => {
    const { rewrite } = build({ lenders: [AWAY, HOME], answers: lendersLists([{ slug: "abc", rel: "mine" }], [], [{ slug: "abc", rel: "shared" }]) });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug: "abc" })), TOKEN)).toMatchObject({ authorization: HOME_AUTH });
  });

  it("falls back to a lender that lists an artifact only as shared when the session does not list it", async () => {
    const { rewrite } = build({ answers: lendersLists([{ slug: "abc", rel: "shared" }]) });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug: "abc" })), TOKEN)).toMatchObject({ authorization: HOME_AUTH });
  });

  it("leaves a type's slug, which no list names, on the session's own login", async () => {
    const { rewrite } = build({ answers: lendersLists([{ slug: "abc", rel: "mine" }]) });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("create_from_type", { slug: "some-type", title: "t" })), TOKEN)).toMatchObject({ authorization: OWN_AUTH });
  });

  it("lists the logins once for several requests about unknown slugs at the same time", async () => {
    const { rewrite, calls } = build({ answers: lendersLists([{ slug: "a", rel: "mine" }, { slug: "b", rel: "mine" }]) });
    const answers = await Promise.all(["a", "b", "c"].map(async (slug) => await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug })), TOKEN)));
    expect(answers.map((answer) => (answer !== undefined && "authorization" in answer ? answer.authorization : undefined))).toEqual([HOME_AUTH, HOME_AUTH, OWN_AUTH]);
    expect(calls.filter((call) => call.path === "/api/artifacts/mcp")).toHaveLength(2);
  });

  it("says so when a lender's list answers something the door cannot read, in a merged list and in owner discovery", async () => {
    const lines: string[] = [];
    const fake = fakeHttp({ [`${MCP_LIST} ${OWN_AUTH}`]: served([{ slug: "mine", rel: "mine" }]), [`${MCP_LIST} ${HOME_AUTH}`]: { status: 404, text: "not found: the artifact tools on this server aren't available to this session" } });
    const rewrite = artifactAuthorizationRewriter({ identityOfToken: () => "work", lenders: () => [HOME], bearerOf: async () => await Promise.resolve("home-tok"), http: fake.http, nameOf: (id) => id, log: (line) => {
        lines.push(line);
      } });
    await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("list_artifacts", {})), TOKEN);
    await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug: "abc" })), TOKEN);
    expect(lines.filter((line) => line.includes("home's artifact list"))).toHaveLength(2);
    expect(lines.join("\n")).toContain("answered 404");
  });

  it("takes an artifact to be the session's own, and says so, when the session's own list cannot be read", async () => {
    const lines: string[] = [];
    const fake = fakeHttp({ [`${MCP_LIST} ${HOME_AUTH}`]: served([{ slug: "abc", rel: "mine" }]) });
    const rewrite = artifactAuthorizationRewriter({ identityOfToken: () => "work", lenders: () => [HOME], bearerOf: async () => await Promise.resolve("home-tok"), http: fake.http, nameOf: (id) => id, log: (line) => {
        lines.push(line);
      } });
    expect(await rewrite(HOST, request("POST", "/api/artifacts/mcp", mcpCall("read_artifact", { slug: "abc" })), TOKEN)).toMatchObject({ authorization: OWN_AUTH });
    expect(lines.join("\n")).toContain("could not be read");
  });
});

describe("mergedArtifactList", () => {
  it("keeps the session's own entry for a duplicated slug", () => {
    const body = { result: liveListResult([{ slug: "a", title: "own" }]) };
    const merged = mergedArtifactList(body, [{ slug: "a", title: "lender" }, { slug: "b" }]);
    expect(listedSlugs(merged)).toEqual(["a", "b"]);
    expect(merged).toMatchObject({ result: { content: [{ text: expect.stringContaining("authored-by-others") as unknown }, { text: expect.stringContaining('"title":"own"') as unknown }] } });
  });

  it("answers undefined for a body that is not a list", () => {
    expect(mergedArtifactList({ result: {} }, [])).toBeUndefined();
    expect(mergedArtifactList({ result: { content: [{ type: "text", text: "not json" }] } }, [])).toBeUndefined();
  });
});
