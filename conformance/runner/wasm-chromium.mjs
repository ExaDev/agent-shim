// The wasm conformance run in headless Chromium: the package bundled for the browser, loaded in a page, and the wasm module fetched as the browser entry's `#init` asks.
import { chromium } from "playwright";

import { bundle, corpusFiles, install, report, WASM_FILE, wasm } from "./wasm-host.mjs";

const directory = install(process.argv[2]);
const files = {
  "/": ["text/html", '<script type="module" src="/page.js"></script>'],
  "/page.js": ["text/javascript", await bundle(directory, "browser", ["browser"], 'globalThis.done = fetch("/corpus.json").then((response) => response.json()).then((files) => prepare(files)(pkg));')],
  "/corpus.json": ["application/json", JSON.stringify(corpusFiles())],
  [`/${WASM_FILE}`]: ["application/wasm", wasm(directory)],
};
const browser = await chromium.launch();
try {
  const page = await browser.newPage();
  await page.route("http://runner.test/**", (route) => {
    const [contentType, body] = files[new URL(route.request().url()).pathname] ?? ["text/plain", ""];
    return route.fulfill({ contentType, body });
  });
  await page.goto("http://runner.test/");
  await page.waitForFunction(() => globalThis.done);
  report("chromium", await page.evaluate(() => globalThis.done));
} finally {
  await browser.close();
}
