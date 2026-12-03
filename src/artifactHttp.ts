import type { ArtifactHttp } from "./artifactLending";

/**
 * The real `ArtifactHttp`: Node's own `fetch` to the artifact service at `apiBase`, which does not read proxy environment variables, so a call the door makes for a lender never routes back through itself. Response headers come back lower-cased, as `fetch` lists them.
 */
export function realArtifactHttp(apiBase: string): ArtifactHttp {
  return async (request, signal) => {
    const response = await fetch(`${apiBase}${request.path}`, { method: request.method, headers: { ...request.headers }, ...(request.body === undefined ? {} : { body: request.body }), signal });
    return { status: response.status, headers: Object.fromEntries(response.headers.entries()), text: await response.text() };
  };
}
