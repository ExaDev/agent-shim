import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, it } from "vitest";

import { HTTP_STATUS } from "../codex/http";
import type { ModelsConfig } from "../../wasm/schemas.js";
import { createIdentityNameReader } from "../identityStore";
import { doorRoutingState } from "../models/selectorPorts";
import { buildLayoutPaths } from "../paths";
import { NO_ROUTE_OVERRIDES } from "../routeOverridesStore";
import { errorWithCode } from "../test-helpers";
import { PROVIDERS_DIR, send, startWorld, type ModelPorts } from "./mainLoopRouteTestWorld";

const TIMEOUT_MS = 30_000;

/** A local file the door reads on the request path that it cannot read: what the system raises for one with no permissions, naming its path as the system does. */
const unreadable = (): Error => errorWithCode(`EACCES: permission denied, open '${PROVIDERS_DIR}/../state/file.json'`, "EACCES");

/** An overrides table whose identity scope holds an entry for the opus class, so a main-loop `claude-opus-5-5` reads the session's identity name to know whether it applies. */
const WITH_IDENTITY_SCOPE = { ...NO_ROUTE_OVERRIDES, identities: { me: { opus: "z/glm-me" } } };

/** A virtual model with one provider member, so a request for it ranks members on the identity's usage snapshot. */
const MODELS: ModelsConfig = { virtual: { ranked: { mode: "ordered", members: ["z/glm-9"] } } };

/** Each port the door calls on the request path that reads the person's local state (`accountMoves` reads the supervisors' registries and the identity records and writes a move request, so its failure is the door's own: see below), a request that reaches it, and the ports that make it reach it with that port throwing. */
const PORTS: readonly (readonly [string, string, string | undefined, (thrown: () => never) => ModelPorts])[] = [
  ["identityNameOf", "claude-opus-5-5", undefined, (thrown) => ({ routeOverrides: () => ({ table: WITH_IDENTITY_SCOPE }), identityNameOf: () => thrown() })],
  ["routeOverrides", "claude-opus-5-5", undefined, (thrown) => ({ routeOverrides: () => thrown() })],
  ["models", "ranked", undefined, (thrown) => ({ models: () => thrown() })],
  ["targets", "family:opus", undefined, (thrown) => ({ targets: () => thrown() })],
  ["usageSnapshotOf", "ranked", undefined, (thrown) => ({ models: () => MODELS, usageSnapshotOf: () => thrown() })],
  ["selectorState", "auto/work/opus", undefined, (thrown) => ({ selectorState: { profile: () => thrown(), identity: () => thrown(), pool: () => thrown(), poolPick: () => thrown(), sameLogin: () => thrown() } })],
];

describe("a local file the door cannot read on the request path", () => {
  it.each(PORTS)("ends the request in a named refusal with no path when %s throws, never a rejection out of the resolver", async (_port, model, provider, ports) => {
    let calls = 0;
    const thrown = (): never => {
      calls += 1;
      throw unreadable();
    };
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, undefined, ports(thrown));
    try {
      const answered = await send(world, { model, requestClass: "main", identity: "id-me", ...(provider === undefined ? {} : { provider }) });
      expect(calls).toBeGreaterThan(0);
      expect(answered.status, answered.text).toBe(HTTP_STATUS.badRequest);
      expect(answered.text).toContain("agent-shim doctor");
      expect(answered.text).toContain("EACCES");
      expect(answered.text).not.toContain(PROVIDERS_DIR);
      expect(answered.text).not.toContain("permission denied");
      expect(world.upstream.seen).toEqual([]);
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);

  it("refuses a main-loop Claude name by name, with no path, when a file stands where the identities directory belongs, read by the real identity name reader", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "request-path-faults-"));
    const paths = buildLayoutPaths(root);
    fs.writeFileSync(paths.identitiesDir, "not a directory");
    const world = await startWorld(undefined, HTTP_STATUS.ok, undefined, undefined, undefined, { routeOverrides: () => ({ table: WITH_IDENTITY_SCOPE }), identityNameOf: createIdentityNameReader(paths).nameOf });
    try {
      const answered = await send(world, { model: "claude-opus-5-5", requestClass: "main", identity: "id-me" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.badRequest);
      expect(answered.text).toContain("ENOTDIR");
      expect(answered.text).not.toContain(root);
    } finally {
      await world.close();
      fs.rmSync(root, { recursive: true, force: true });
    }
  }, TIMEOUT_MS);

  it("still fails loudly on a defect a port raises, which is no file it could not read", async () => {
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, undefined, { routeOverrides: () => { throw new TypeError("a defect"); } });
    try {
      const answered = await send(world, { model: "claude-opus-5-5", requestClass: "main", identity: "id-me" });
      expect(answered.status).not.toBe(HTTP_STATUS.badRequest);
      expect(answered.text).not.toContain("agent-shim doctor");
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);
});

describe("what the boundary says, by where the fault is", () => {
  it("answers an admission whose launch registry read failed for the moment as retryable, never as the launch not being live", async () => {
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, () => { throw errorWithCode("EMFILE: too many open files", "EMFILE"); });
    try {
      const answered = await send(world, { model: "claude-opus-5-5", requestClass: "main" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.serviceUnavailable);
      expect(answered.text).toContain("could not read its launch registry just now (EMFILE)");
      expect(world.upstream.seen).toEqual([]);
      expect(world.pipelineLog).toEqual(["front door: a request could not be admitted because its launch registry read failed for the moment (EMFILE); it was answered as retryable"]);
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);

  it.each(["EMFILE", "ENOSPC"])("answers an admission whose launch registry read failed for the moment as retryable when the log it is given throws %s", async (code) => {
    const throwingLog = (): never => { throw errorWithCode(`${code}: failed, open '/state/logs/frontdoor.log'`, code); };
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, () => { throw errorWithCode("EMFILE: too many open files", "EMFILE"); }, { log: throwingLog });
    try {
      const answered = await send(world, { model: "claude-opus-5-5", requestClass: "main" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.serviceUnavailable);
      expect(answered.text).toContain("could not read its launch registry just now (EMFILE)");
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);

  it.each(["EMFILE", "ENOSPC"])("answers a request refused at the boundary when the log it is given throws %s", async (code) => {
    const throwingLog = (): never => { throw errorWithCode(`${code}: failed, open '/state/logs/frontdoor.log'`, code); };
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, undefined, { models: () => MODELS, log: throwingLog });
    try {
      const answered = await send(world, { model: "ranked", requestClass: "main", identity: ".x" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.badRequest);
      expect(answered.text).toContain("x-agent-shim-identity");
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);

  it("refuses an identity header that names no identity id with a 400 naming the header, never a local file or doctor", async () => {
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, undefined, { models: () => MODELS });
    try {
      const answered = await send(world, { model: "ranked", requestClass: "main", identity: ".x" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.badRequest);
      expect(answered.text).toContain("x-agent-shim-identity");
      expect(answered.text).not.toContain("local configuration");
      expect(answered.text).not.toContain("agent-shim doctor");
      expect(world.upstream.seen).toEqual([]);
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);

  it.each(["auto/../x", "auto/profile:../x/opus", "auto/a\u0000b/opus"])("answers a selector naming %j, which could name no file, as naming nothing, never as a file that cannot be read", async (model) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "request-path-names-"));
    const world = await startWorld(undefined, HTTP_STATUS.ok, undefined, undefined, undefined, { ...doorRoutingState(buildLayoutPaths(root), () => undefined, root) });
    try {
      const answered = await send(world, { model, requestClass: "main", identity: "me" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.badRequest);
      expect(answered.text).toContain("names no");
      expect(answered.text).not.toContain("cannot be read");
      expect(answered.text).not.toContain("agent-shim doctor");
    } finally {
      await world.close();
      fs.rmSync(root, { recursive: true, force: true });
    }
  }, TIMEOUT_MS);

  it.each(["EMFILE", "ENOSPC"])("answers a session's move request that failed with %s, a failure of the moment, as retryable, naming the move and the relaunch", async (code) => {
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, undefined, { accountMoves: async () => await Promise.reject(errorWithCode(`${code}: failed`, code)) });
    try {
      const answered = await send(world, { model: "acct:work/opus", requestClass: "main", identity: "id-me" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.serviceUnavailable);
      expect(answered.text).toContain(code);
      expect(answered.text).toContain("could not leave the request to move this session");
      expect(answered.text).toContain("claude @work --resume");
      expect(answered.text).not.toContain("local configuration");
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);

  it.each([["EROFS", "read-only file system"], ["EACCES", "permission denied"]])("answers a %s writing a session's move request as the door's own 500, naming the relaunch, never as a read of the configuration", async (code, text) => {
    const world = await startWorld(undefined, HTTP_STATUS.ok, MODELS, undefined, undefined, { accountMoves: async () => await Promise.reject(errorWithCode(`${code}: ${text}, open '${PROVIDERS_DIR}/../moves/s-1.json'`, code)) });
    try {
      const answered = await send(world, { model: "acct:work/opus", requestClass: "main", identity: "id-me" });
      expect(answered.status, answered.text).toBe(HTTP_STATUS.internalServerError);
      expect(answered.text).toContain(code);
      expect(answered.text).toContain("move this session");
      expect(answered.text).toContain("start it there with: claude @work --resume");
      expect(answered.text).not.toContain("try the request again");
      expect(answered.text).not.toContain("local configuration");
      expect(answered.text).not.toContain(PROVIDERS_DIR);
    } finally {
      await world.close();
    }
  }, TIMEOUT_MS);
});
