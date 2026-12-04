import { HTTP_STATUS } from "./codex/http";
import { mergeConnectorLists, type ConnectorEntry } from "./connectorGrants";
import type { ConnectorOwner, ConnectorOwners } from "./connectorOwners";

/** Whether `entry` carries the one field `ConnectorEntry` requires, every other field of it being optional. */
function isConnectorEntry(entry: unknown): entry is ConnectorEntry {
  return typeof entry === "object" && entry !== null && typeof Reflect.get(entry, "id") === "string";
}

/** Narrows `value` to an array of `ConnectorEntry`, which any value JSON can parse into satisfies structurally. */
function connectorEntriesOf(value: unknown): readonly ConnectorEntry[] | undefined {
  return Array.isArray(value) && value.every(isConnectorEntry) ? value : undefined;
}

/** The one outbound call this module makes: an HTTP GET, Node's own `fetch` (reused from `quotaHttp.ts`'s `QuotaHttpGet` shape so the door has one such port, not two). */
export type ConnectorListHttpGet = (url: string, headers: Readonly<Record<string, string>>, signal: AbortSignal) => Promise<{ readonly status: number; readonly text: string }>;

/** How long the door waits for one lender's own connector list before giving up on it alone; a slow or unreachable lender never holds up the borrower's own list. */
const LENDER_CONNECTORS_TIMEOUT_MS = 5000;

/** Where the merge reports what it did and did not do: the borrower's name for the lines, and the door's log. Every drop the merge makes (a lender it could not read, a list it could not merge) is reported here, since a silent drop is indistinguishable from the merge never having run. */
export interface ConnectorMergeReport {
  readonly borrower: string;
  readonly log: (line: string) => void;
}

/** The exact query Claude Code sends for its own connector list, replayed by the door for each lender with that lender's own bearer. */
const MCP_SERVERS_PATH = "/v1/mcp_servers?limit=1000&include_additional_installs=true";
const MCP_SERVERS_BETA = "mcp-servers-2025-12-04";
const ANTHROPIC_VERSION = "2023-06-01";

/** `data` from one lender's own `GET /v1/mcp_servers` answer, or undefined when the call failed, timed out, or did not answer the documented shape: a lender the door cannot currently read contributes nothing, never an error the borrower's own list has to carry. */
export async function fetchLenderConnectors(httpGet: ConnectorListHttpGet, apiBase: string, bearer: string): Promise<readonly ConnectorEntry[] | undefined> {
  const controller = new AbortController();
  const timeout = setTimeout(() => {
    controller.abort();
  }, LENDER_CONNECTORS_TIMEOUT_MS);
  try {
    const response = await httpGet(`${apiBase}${MCP_SERVERS_PATH}`, { authorization: `Bearer ${bearer}`, "anthropic-beta": MCP_SERVERS_BETA, "mcp-protocol-version": "2025-11-25", "anthropic-version": ANTHROPIC_VERSION }, controller.signal);
    if (response.status !== HTTP_STATUS.ok) {
      return undefined;
    }
    const parsed: unknown = JSON.parse(response.text);
    const data = typeof parsed === "object" && parsed !== null && "data" in parsed ? Reflect.get(parsed, "data") : undefined;
    return connectorEntriesOf(data);
  } catch {
    return undefined;
  } finally {
    clearTimeout(timeout);
  }
}

/**
 * The borrower's own `GET /v1/mcp_servers` response body, with every current lender's list folded in: fetches each lender's own list in parallel with its own bearer, merges what answered (`mergeConnectorLists`), and leaves the borrower's `data` alone, and the whole body untouched, when there are no lenders or the body does not parse as the documented shape. Errors from a lender's own fetch are already absorbed by `fetchLenderConnectors`; this function itself never throws, since a borrower's own list is always safe to serve even when no lender's merged in.
 */
export async function mergedConnectorListBody(borrowerBodyText: string, lenders: readonly { readonly identityId: string; readonly name: string; readonly bearer: string }[], deps: { readonly httpGet: ConnectorListHttpGet; readonly apiBase: string; readonly report?: ConnectorMergeReport; readonly onOwners?: (owners: ReadonlyMap<string, ConnectorOwner>) => void }): Promise<string> {
  let parsed: unknown;
  try {
    parsed = JSON.parse(borrowerBodyText);
  } catch {
    deps.report?.log(`connectors: ${deps.report.borrower}'s own connector list is not JSON, so no lender's connectors were added to it`);
    return borrowerBodyText;
  }
  const borrowerData = typeof parsed === "object" && parsed !== null && "data" in parsed ? connectorEntriesOf(Reflect.get(parsed, "data")) : undefined;
  if (typeof parsed !== "object" || parsed === null || borrowerData === undefined) {
    deps.report?.log(`connectors: ${deps.report.borrower}'s own connector list has no data array of connectors, so no lender's connectors were added to it`);
    return borrowerBodyText;
  }
  if (lenders.length === 0) {
    return borrowerBodyText;
  }
  const fetched = await Promise.all(
    lenders.map(async (lender) => ({ identity: lender.identityId, name: lender.name, data: (await fetchLenderConnectors(deps.httpGet, deps.apiBase, lender.bearer)) ?? [] })),
  );
  for (const lender of fetched) {
    if (lender.data.length === 0) {
      deps.report?.log(`connectors: ${lender.name}'s connector list could not be read or is empty, so nothing of it was added to ${deps.report.borrower}'s list`);
    } else {
      deps.report?.log(`lent connectors for ${deps.report.borrower} on ${lender.name}'s login`);
    }
  }
  const merged = mergeConnectorLists(borrowerData, fetched);
  deps.onOwners?.(merged.owners);
  return JSON.stringify({ ...parsed, data: merged.data });
}

/** The ports `mergeConnectorList`'s wiring needs beyond the identity grants already in scope: the HTTP getter and the API host, and a way to read a lender's current login. */
export interface ConnectorListMergeDeps {
  readonly httpGet: ConnectorListHttpGet;
  readonly apiBase: string;
  /** Every identity currently lending `borrowerId` its `connectors` feature, by id and name, in order. */
  readonly connectorLenders: (borrowerId: string) => readonly { readonly identityId: string; readonly name: string }[];
  /** The lender's current bearer, or undefined when its stored login cannot be read right now (expired with no refresh path, say): that lender is simply left out of the merge. */
  readonly lenderBearer: (identityId: string) => Promise<string | undefined>;
  /** An identity's name, for the lines the merge logs. */
  readonly nameOf: (identityId: string) => string;
  /** What the door remembers about who owns each connector of a borrower's list, filled from every list the merge serves and read by the proxy path. */
  readonly owners: ConnectorOwners;
  /** The door's log: every lender left out, every list not merged and every lender that served a list is reported here. */
  readonly log?: (line: string) => void;
}

/**
 * `PipelineDeps.mergeConnectorList` wired to this machine: undefined `identityId` (no identity resolved for the session) or no lenders both pass the body through unchanged, with no lender fetch attempted.
 */
export function wiredMergeConnectorList(deps: ConnectorListMergeDeps): (identityId: string | undefined, bodyText: string) => Promise<string> {
  return async (identityId, bodyText) => {
    if (identityId === undefined) {
      return bodyText;
    }
    const candidates = await Promise.all(
      deps.connectorLenders(identityId).map(async (lender) => {
        const bearer = await deps.lenderBearer(lender.identityId);
        if (bearer === undefined) {
          deps.log?.(`connectors: ${lender.name}'s login cannot be read right now, so its connectors are left out of ${deps.nameOf(identityId)}'s list`);
        }
        return bearer === undefined ? [] : [{ identityId: lender.identityId, name: lender.name, bearer }];
      }),
    );
    const lenders = candidates.flat();
    if (lenders.length === 0) {
      return bodyText;
    }
    const report = deps.log === undefined ? {} : { report: { borrower: deps.nameOf(identityId), log: deps.log } };
    return await mergedConnectorListBody(bodyText, lenders, { httpGet: deps.httpGet, apiBase: deps.apiBase, ...report, onOwners: (owners) => {
      deps.owners.remember(identityId, owners);
    } });
  };
}

/** How long one lender's connector ids stay known to the proxy path, so a borrower's own connector never costs a fetch of every lender's list on each call. */
const LENDER_CONNECTOR_IDS_TTL_MS = 60000;

/**
 * The ids of a lender's own connectors, fetched with the lender's own bearer and kept for `LENDER_CONNECTOR_IDS_TTL_MS`; undefined when the lender's login cannot be read or its list cannot be fetched (not remembered, so the next call tries again). This is how a proxy call for an id the door never saw listed (the door restarted while the session kept its list) finds the lender that owns it.
 */
export function createLenderConnectorIdLookup(deps: { readonly httpGet: ConnectorListHttpGet; readonly apiBase: string; readonly lenderBearer: (identityId: string) => Promise<string | undefined>; readonly now: () => number }): (lenderId: string) => Promise<ReadonlySet<string> | undefined> {
  const remembered = new Map<string, { readonly ids: ReadonlySet<string>; readonly until: number }>();
  return async (lenderId) => {
    const held = remembered.get(lenderId);
    if (held !== undefined && held.until > deps.now()) {
      return held.ids;
    }
    const bearer = await deps.lenderBearer(lenderId);
    const entries = bearer === undefined ? undefined : await fetchLenderConnectors(deps.httpGet, deps.apiBase, bearer);
    if (entries === undefined) {
      return undefined;
    }
    const ids = new Set(entries.map((entry) => entry.id));
    remembered.set(lenderId, { ids, until: deps.now() + LENDER_CONNECTOR_IDS_TTL_MS });
    return ids;
  };
}
