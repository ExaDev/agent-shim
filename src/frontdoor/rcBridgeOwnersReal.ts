import * as fs from "node:fs";

import { spawnSyncBlocking } from "../blockingSpawn";
import { BLOCKING_STEP_TIMEOUTS_MS } from "../doorBounds";
import type { LayoutPaths } from "../paths";
import { createRcBridgeOwnerReader, parsePsProcessList, type RcBridgeOwner, type RcBridgeOwnerProcess } from "./rcBridgeOwners";
import { rcRegistryIdentitiesOf } from "./rcSessionRegistry";

/**
 * The most bytes of an identity's `.claude.json` read whole. The file holds every project the identity has touched and grows with use, so the bound is a guard against reading a runaway file or a device named like it, not a size the file is expected to reach.
 */
const BYTES_PER_MEBIBYTE = 1_048_576;
const CONFIG_MAX_MEBIBYTES = 16;
export const RC_BRIDGE_CONFIG_MAX_BYTES = CONFIG_MAX_MEBIBYTES * BYTES_PER_MEBIBYTE;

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
 * What the process table says about each of `pids` that is running, from one bounded `ps`. `ps` exits non-zero when some of the pids are gone and still prints the rest, so the output is read whatever the status; the locale is fixed so the start time's month names are the ones the parser reads. Blocks the calling thread, so it belongs to a command process, never the front door.
 */
function readProcesses(pids: readonly number[]): ReadonlyMap<number, RcBridgeOwnerProcess> {
  if (pids.length === 0) {
    return new Map();
  }
  const result = spawnSyncBlocking("a process-table read", "ps", ["-ww", "-o", "pid=,lstart=,command=", "-p", pids.join(",")], {
    encoding: "utf8",
    timeout: BLOCKING_STEP_TIMEOUTS_MS.processTable,
    env: { LC_ALL: "C", ...(process.env.PATH === undefined ? {} : { PATH: process.env.PATH }) },
  });
  if (result.error !== undefined) {
    throw new Error(`reading the process table for the bridge owners failed: ${result.error.message}`);
  }
  return parsePsProcessList(result.stdout);
}

/** The owner reader over every identity's real configuration and the real process table. */
export function realRcBridgeOwners(paths: LayoutPaths): () => ReadonlyMap<string, RcBridgeOwner> {
  return createRcBridgeOwnerReader({ identities: () => rcRegistryIdentitiesOf(paths), readConfig, readProcesses });
}
