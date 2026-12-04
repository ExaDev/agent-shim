import https from "node:https";

import { CONNECT_INTERCEPT_HOST, HTTPS_PORT, HTTP_BAD_GATEWAY } from "./connect";
import { ExemptTlsAgent, type RcDialTarget } from "./connectEffects";
import type { RcUpstreamPorts, RcUpstreamRequest } from "./rcUpstreamWorker";

/**
 * The real network effects of the upstream worker client: one keep-alive TLS agent of the door's own exempt kind, so a mirror's calls cannot be looped back into the door's own transparent surface, and one request-and-answer call plus one open read stream over it. `target` redirects the dial for a stand-in in tests.
 */
export function realRcUpstreamPorts(target: RcDialTarget = { host: CONNECT_INTERCEPT_HOST, port: HTTPS_PORT }): RcUpstreamPorts {
  const agent = new ExemptTlsAgent();
  const options = (method: string, path: string, headers: Readonly<Record<string, string>>, body: string | undefined, signal?: AbortSignal): https.RequestOptions => ({
    host: target.host,
    port: target.port,
    method,
    path,
    headers: { ...headers, host: target.servername ?? target.host, ...(body === undefined ? {} : { "content-length": String(Buffer.byteLength(body, "utf8")) }) },
    agent,
    servername: target.servername ?? target.host,
    ...(target.ca === undefined ? {} : { ca: [...target.ca] }),
    ...(target.rejectUnauthorized === undefined ? {} : { rejectUnauthorized: target.rejectUnauthorized }),
    ...(signal === undefined ? {} : { signal }),
  });
  return {
    request: async (request: RcUpstreamRequest) =>
      await new Promise((resolve, reject) => {
        const sent = https.request(options(request.method, request.path, request.headers, request.body), (response) => {
          const chunks: Buffer[] = [];
          response.on("data", (chunk: Buffer) => {
            chunks.push(chunk);
          });
          response.on("end", () => {
            const retryAfter = Number(response.headers["retry-after"]);
            resolve({
              status: response.statusCode ?? HTTP_BAD_GATEWAY,
              body: Buffer.concat(chunks).toString("utf8"),
              ...(Number.isFinite(retryAfter) && retryAfter >= 0 ? { retryAfterSeconds: retryAfter } : {}),
            });
          });
        });
        sent.once("error", reject);
        sent.end(request.body);
      }),
    openStream: async (path, headers, signal) =>
      await new Promise((resolve, reject) => {
        const sent = https.request(options("GET", path, headers, undefined, signal), (response) => {
          resolve({ status: response.statusCode ?? HTTP_BAD_GATEWAY, chunks: response });
        });
        sent.once("error", reject);
        sent.end();
      }),
  };
}
