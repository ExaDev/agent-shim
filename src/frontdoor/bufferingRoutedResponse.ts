import type { RoutedResponse } from "./route";

/** A `RoutedResponse` that holds the whole body in memory and offers `transform` the chance to replace it once the route has finished writing, before anything reaches the client: nothing is sent until `end()`, so a transform that changes the body can still change its length. Only for a response bounded enough to buffer safely (the caller decides which paths get wrapped; a streamed Messages reply, say, never should). `start`'s headers are kept exactly as the route set them except `content-length`, which is recomputed for whatever `transform` returns. `flush` is a no-op, since nothing can go out before the transform runs. `destroy` passes straight through: an upstream failure still ends the connection the same way whether or not a transform was waiting on it. */
export function bufferingRoutedResponse(inner: RoutedResponse, transform: (status: number, headers: Readonly<Record<string, string>>, body: string) => Promise<string>): RoutedResponse {
  let status = 0;
  let headers: Readonly<Record<string, string>> = {};
  let started = false;
  const chunks: Uint8Array[] = [];
  return {
    get headersSent() {
      return inner.headersSent;
    },
    start: (givenStatus, givenHeaders) => {
      status = givenStatus;
      headers = givenHeaders;
      started = true;
    },
    flush: () => {
      // Nothing is known to send yet: the real head and body wait for end(), where the transform has run.
    },
    write: async (chunk) => {
      chunks.push(typeof chunk === "string" ? Buffer.from(chunk, "utf8") : chunk);
      return Promise.resolve();
    },
    end: () => {
      // `end()` itself is void by contract (no caller awaits it), so a transform or write failure here can only surface by destroying the connection, never as an unhandled rejection.
      (async () => {
        if (!started) {
          inner.end();
          return;
        }
        const body = Buffer.concat(chunks).toString("utf8");
        const transformed = await transform(status, headers, body);
        inner.start(status, { ...headers, "content-length": String(Buffer.byteLength(transformed, "utf8")) });
        await inner.write(transformed);
        inner.end();
      })().catch(() => {
        inner.destroy();
      });
    },
    destroy: () => {
      inner.destroy();
    },
  };
}
