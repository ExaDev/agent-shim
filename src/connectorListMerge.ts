import { HTTP_STATUS } from "./codex/http";
import { mergeConnectorLists, type ConnectorEntry } from "./connectorGrants";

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
export async function mergedConnectorListBody(borrowerBodyText: string, lenders: readonly { readonly identityId: string; readonly name: string; readonly bearer: string }[], deps: { readonly httpGet: ConnectorListHttpGet; readonly apiBase: string }): Promise<string> {
  let parsed: unknown;
  try {
    parsed = JSON.parse(borrowerBodyText);
  } catch {
    return borrowerBodyText;
  }
  if (typeof parsed !== "object" || parsed === null || !("data" in parsed)) {
    return borrowerBodyText;
  }
  const borrowerData = connectorEntriesOf(Reflect.get(parsed, "data"));
  if (borrowerData === undefined) {
    return borrowerBodyText;
  }
  if (lenders.length === 0) {
    return borrowerBodyText;
  }
  const fetched = await Promise.all(
    lenders.map(async (lender) => ({ identity: lender.identityId, name: lender.name, data: (await fetchLenderConnectors(deps.httpGet, deps.apiBase, lender.bearer)) ?? [] })),
  );
  return JSON.stringify({ ...parsed, data: mergeConnectorLists(borrowerData, fetched) });
}

/** The ports `mergeConnectorList`'s wiring needs beyond the identity grants already in scope: the HTTP getter and the API host, and a way to read a lender's current login. */
export interface ConnectorListMergeDeps {
  readonly httpGet: ConnectorListHttpGet;
  readonly apiBase: string;
  /** Every identity currently lending `borrowerId` its `connectors` feature, by id and name, in order. */
  readonly connectorLenders: (borrowerId: string) => readonly { readonly identityId: string; readonly name: string }[];
  /** The lender's current bearer, or undefined when its stored login cannot be read right now (expired with no refresh path, say): that lender is simply left out of the merge. */
  readonly lenderBearer: (identityId: string) => Promise<string | undefined>;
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
        return bearer === undefined ? [] : [{ identityId: lender.identityId, name: lender.name, bearer }];
      }),
    );
    const lenders = candidates.flat();
    if (lenders.length === 0) {
      return bodyText;
    }
    return await mergedConnectorListBody(bodyText, lenders, { httpGet: deps.httpGet, apiBase: deps.apiBase });
  };
}
