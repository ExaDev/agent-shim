import path from "node:path";

import type * as esbuild from "esbuild";

/** The lowest Node version this bundle is ever asked to run under — set by `commander@15`'s own `engines.node`, the strictest floor among this project's runtime dependencies, and mirrored in package.json's own `engines` field. Fixed rather than tied to whichever Node version happens to run this build script: the SEA binary embeds its own runtime regardless, and the npm-published bundle runs under whatever Node the installer has, which is only guaranteed to be at least this floor. */
export const ESBUILD_TARGET = "node22";

/** The name the single-executable build gives the command line bundle it embeds as an asset, so a front door worker thread can evaluate the code the binary runs (`src/frontdoor/doorWorker.ts` reads it by this name). */
export const DOOR_WORKER_CODE_ASSET = "cli.mjs";

/** The bundle's stand-in for `import.meta.url`, declared by its banner and substituted for every bundled ES module's use of it: the path of the running script, or of the executable itself in a single-executable build, whatever file the bundle was loaded from. */
const IMPORT_META_URL_VARIABLE = "__agentShimImportMetaUrl";

/**
 * The options the release bundles the command line with (everything but the output file), shared by `scripts/build.mts` and the tests that must build exactly what the release builds.
 */
export function cliBundleOptions(rootDir: string): esbuild.BuildOptions {
  return {
    entryPoints: [path.join(rootDir, "src", "cli.ts")],
    bundle: true,
    platform: "node",
    format: "esm",
    target: ESBUILD_TARGET,
    // A shebang is inert for the SEA build and required for the npm-published bin script to be directly executable. The rest gives the ES module the two things the bundled CommonJS dependencies still reach for: `require`, made from the executable's own path (the running script's path is the text `[worker eval]` in a worker started from source text, which is no path to resolve from, and the bundle requires only built-in modules), and the stand-in for `import.meta.url` above.
    banner: {
      js: [
        "#!/usr/bin/env node",
        'import { createRequire as __agentShimCreateRequire } from "node:module";',
        'import { pathToFileURL as __agentShimPathToFileURL } from "node:url";',
        "const require = __agentShimCreateRequire(process.execPath);",
        `const ${IMPORT_META_URL_VARIABLE} = __agentShimPathToFileURL(process.argv[1] ?? process.execPath).href;`,
      ].join("\n"),
    },
    define: { "import.meta.url": IMPORT_META_URL_VARIABLE },
    // No `keepNames` and no minifying: `src/frontdoor/probe.ts` embeds the source text of functions from this bundle in its worker threads, which can run only code that refers to nothing but its own parameters. `keepNames` would inject calls to a `__name` helper that exists only in the bundle and the worker would throw a ReferenceError; `src/frontdoor/probe.test.ts` builds with these options and fails if that happens.
    minify: false,
  };
}
