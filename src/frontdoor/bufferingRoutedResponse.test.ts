import { describe, expect, it } from "vitest";

import { bufferingRoutedResponse } from "./bufferingRoutedResponse";
import type { RoutedResponse } from "./route";

const HTTP_OK = 200;

function fakeInner(): RoutedResponse & { calls: string[] } {
  const calls: string[] = [];
  const self = {
    calls,
    headersSent: false,
    start: (status: number, headers: Readonly<Record<string, string>>) => {
      calls.push(`start ${String(status)} ${JSON.stringify(headers)}`);
      self.headersSent = true;
    },
    flush: () => {
      calls.push("flush");
    },
    write: async (chunk: string | Uint8Array) => {
      calls.push(`write ${typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8")}`);
      return Promise.resolve();
    },
    end: () => {
      calls.push("end");
    },
    destroy: () => {
      calls.push("destroy");
    },
  };
  return self;
}

async function settle(): Promise<void> {
  await new Promise((resolve) => {
    setTimeout(resolve, 0);
  });
  await new Promise((resolve) => {
    setTimeout(resolve, 0);
  });
}

describe("bufferingRoutedResponse", () => {
  it("buffers every write and gives the transform the whole body, then starts and writes the transformed result with a recomputed content-length", async () => {
    const inner = fakeInner();
    const response = bufferingRoutedResponse(inner, async (status, headers, body) => {
      expect(status).toBe(HTTP_OK);
      expect(headers).toEqual({ "content-type": "application/json", "content-length": "9" });
      expect(body).toBe('{"a":"b"}');
      return Promise.resolve('{"a":"bb"}');
    });
    response.start(HTTP_OK, { "content-type": "application/json", "content-length": "9" });
    await response.write('{"a":"b"}');
    response.end();
    await settle();
    expect(inner.calls).toEqual([
      `start ${String(HTTP_OK)} ${JSON.stringify({ "content-type": "application/json", "content-length": "10" })}`,
      'write {"a":"bb"}',
      "end",
    ]);
  });

  it("never calls start or write before end, and ends untouched when the route never started a response", async () => {
    const inner = fakeInner();
    const response = bufferingRoutedResponse(inner, async () => Promise.resolve("unused"));
    response.flush();
    response.end();
    await settle();
    expect(inner.calls).toEqual(["end"]);
  });

  it("destroys the inner response if the transform throws, never leaving an unhandled rejection", async () => {
    const inner = fakeInner();
    const response = bufferingRoutedResponse(inner, () => {
      throw new Error("boom");
    });
    response.start(HTTP_OK, {});
    response.end();
    await settle();
    expect(inner.calls).toEqual(["destroy"]);
  });

  it("passes destroy straight through and reflects the inner response's headersSent", () => {
    const inner = fakeInner();
    const response = bufferingRoutedResponse(inner, async () => Promise.resolve("x"));
    expect(response.headersSent).toBe(false);
    response.destroy();
    expect(inner.calls).toEqual(["destroy"]);
  });
});
