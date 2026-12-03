import { execFile } from "node:child_process";
import * as fs from "node:fs";

import type { LayoutPaths } from "../paths";
import { createRcBridgeOwnerReader, parsePsProcessList, type RcBridgeOwner, type RcBridgeOwnerProcess } from "./rcBridgeOwners";
import { rcRegistryIdentitiesOf } from "./rcSessionRegistry";

/**
 * The most bytes of an identity's `.claude.json` read whole. The file holds every project the identity has touched and grows with use, so the bound is a guard against reading a runaway file or a device named like it, not a size the file is expected to reach.
 */
const BYTES_PER_MEBIBYTE = 1_048_576;
const CONFIG_MAX_MEBIBYTES = 16;
const RC_BRIDGE_CONFIG_MAX_BYTES = CONFIG_MAX_MEBIBYTES * BYTES_PER_MEBIBYTE;

/** The text of a configuration file, or undefined when it is absent, not a regular file, over the bound or unreadable. */
function readConfig(file: string): string | undefined {
  try {
    const stat = fs.lstatSync(file);
    return stat.isFile() && stat.size <= RC_BRIDGE_CONFIG_MAX_BYTES ? fs.readFileSync(file, "utf8") : undefined;
  } catch {
    // A missing or unreadable configuration belongs to an identity that never ran Claude Code, or one being rewritten: it names no bridges.
    return undefined;
  }
}

/**
 * How long the process-table read may take. `ps` over a handful of pids answers at once on an idle machine, but on a machine so loaded that a run queue holds hundreds of processes it has been measured taking over two seconds, and a bound set for the front door's event loop would fail the whole command. This read runs in the command process, never the door, and does not block it, so the bound only has to tell a stuck `ps` from a slow one.
 */
const PROCESS_TABLE_READ_TIMEOUT_MS = 30_000;

/**
 * What the process table says about each of `pids` that is running, from one bounded `ps`. `ps` exits non-zero when some of the pids are gone and still prints the rest, so the output is read whatever its exit code; a `ps` that cannot start or does not answer in time rejects, since a liveness shown from nothing would be wrong. The locale is fixed so the start time's month names are the ones the parser reads.
 */
async function readProcesses(pids: readonly number[]): Promise<ReadonlyMap<number, RcBridgeOwnerProcess>> {
  if (pids.length === 0) {
    return new Map();
  }
  const env = { LC_ALL: "C", ...(process.env.PATH === undefined ? {} : { PATH: process.env.PATH }) };
  return await new Promise((resolve, reject) => {
    execFile("ps", ["-ww", "-o", "pid=,lstart=,command=", "-p", pids.join(",")], { encoding: "utf8", timeout: PROCESS_TABLE_READ_TIMEOUT_MS, env }, (error, stdout) => {
      // A numeric `code` is `ps` exiting non-zero having printed the pids that exist; any other error (not found, killed on the bound) printed nothing to trust.
      if (error !== null && typeof error.code !== "number") {
        reject(new Error(`reading the process table for the bridge owners failed: ${error.message}`, { cause: error }));
        return;
      }
      resolve(parsePsProcessList(stdout));
    });
  });
}

/** The owner reader over every identity's real configuration and the real process table. */
export function realRcBridgeOwners(paths: LayoutPaths): () => Promise<ReadonlyMap<string, RcBridgeOwner>> {
  return createRcBridgeOwnerReader({ identities: () => rcRegistryIdentitiesOf(paths), readConfig, readProcesses });
}
