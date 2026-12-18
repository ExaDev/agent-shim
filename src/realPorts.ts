import { spawnSyncBlocking, spawnSyncUnbounded } from "./blockingSpawn";
import { BLOCKING_STEP_TIMEOUTS_MS, RUN_PORT_DEFAULT_TIMEOUT_MS } from "./doorBounds";
import { refuseToBlockInRole } from "./processRole";
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { isSea } from "node:sea";

import { jsonFileReader } from "./config/load";
import type { AsyncCredentialPort, CredentialCommandResult, CredentialPort } from "./credential";
import { defaultVersionsDir, discoverClaudeBinary, installedVersions, type ClaudeBinaryResolver, type VersionsDirEntry } from "./versionDiscovery";
import { frontDoorLivenessOf, parseFrontDoorSupervisorPids } from "./frontdoor/supervisorProcesses";
import type { FrontDoorLiveness } from "./frontdoor/state";
import { ensureHeadroom } from "./headroom/ensure";
import { launchRequiredUpstreams } from "./headroom/supervisor";
import type { HeadroomSocketTrustPorts } from "./headroom/socket";
import { removeSession } from "./headroom/state";
import type { LayoutPaths } from "./paths";
import { sameDirectory } from "./sameDirectory";
import type { FarmFs, FsPort, HeadroomPort, LogPort, ProcPort, RunPort, SpawnPort } from "./launcher/ports";
import type { AsyncRun } from "./replayRun";
import type { HoldPort } from "./launcher/hold";
import { markLaunchedChild } from "./launcher/launchLoop";
import { createLogPort, styleTextFor } from "./logStyle";

function isEnoent(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    error.code === "ENOENT"
  );
}

/** The real, `node:fs`-backed `FsPort` used by the actual `claude` launcher — never used in tests. */
export const realFsPort: FsPort = {
  sameDirectory,
  fileRevision(filePath) {
    try {
      const stat = fs.statSync(filePath, { bigint: true });
      return [stat.dev, stat.ino, stat.size, stat.mtimeNs, stat.ctimeNs].map(String).join(":");
    } catch (error) {
      if (isEnoent(error)) return undefined;
      throw error;
    }
  },
  readFileUtf8(filePath) {
    try {
      return fs.readFileSync(filePath, "utf8");
    } catch (error) {
      if (isEnoent(error)) {
        return undefined;
      }
      throw error;
    }
  },
  readConfigFile: jsonFileReader(),
  readdir(dirPath) {
    try {
      return fs.readdirSync(dirPath);
    } catch (error) {
      if (isEnoent(error)) {
        return [];
      }
      throw error;
    }
  },
};

function isErrorWithCode(error: unknown, code: string): boolean {
  return typeof error === "object" && error !== null && "code" in error && error.code === code;
}

/**
 * The real, `node:fs`-backed `FarmFs` used by an actual resync — never used in tests, which run the whole of `src/launcher/farm.ts` against an in-memory fake.
 *
 * `lstat` never follows symlinks, `copyRecursive` copies a symlink as a symlink rather than as its target's contents, and `writeFileExclusive` uses the `wx` flag so the identity lock's mutual exclusion rests on one atomic syscall rather than a read-then-write pair.
 */
/** Mode of a directory only its owner may enter: the sessions registry holds per-launch capability tokens, so another local account must not even list it. */
const OWNER_ONLY_DIR_MODE = 0o700;
/** Mode of a file only its owner may read or write, for the capability record inside that directory. */
const OWNER_ONLY_FILE_MODE = 0o600;
/** The permission bits of a file mode, without its type bits. */
const PERMISSION_BITS = 0o777;

/** Writes `contents` to `file` owner-only and flushes it to disk before returning, so a rename of the file into place cannot reach the disk ahead of its contents. */
function writeFileFlushed(file: string, contents: string): void {
  const descriptor = fs.openSync(file, "w", OWNER_ONLY_FILE_MODE);
  try {
    fs.writeFileSync(descriptor, contents, "utf8");
    fs.fchmodSync(descriptor, OWNER_ONLY_FILE_MODE);
    fs.fsyncSync(descriptor);
  } finally {
    fs.closeSync(descriptor);
  }
}

/** The errors `fsync` gives a directory on a filesystem that cannot flush one (some FUSE and network filesystems): the call is not supported there, which says nothing of whether the data reached the disk. Anything else, EIO included, is a fault in the write. */
const DIRECTORY_FLUSH_UNSUPPORTED_CODES: ReadonlySet<string> = new Set(["EINVAL", "ENOTSUP", "EOPNOTSUPP"]);

/**
 * Flushes a directory's entries to disk, which is what makes a rename into it survive a power cut. A filesystem that cannot flush a directory answers one of `DIRECTORY_FLUSH_UNSUPPORTED_CODES`; that is taken as "nothing more can be done here" and the write succeeds, so a durable write still works on such a mount, with the file itself flushed before the rename. A failed flush of the file is never excused this way. POSIX filesystems only: Windows cannot open a directory to flush it, and the one caller of a durable write does not run there.
 */
function flushDirectory(directory: string): void {
  const descriptor = fs.openSync(directory, "r");
  try {
    fs.fsyncSync(descriptor);
  } catch (error) {
    const code = typeof error === "object" && error !== null && "code" in error && typeof error.code === "string" ? error.code : undefined;
    if (code === undefined || !DIRECTORY_FLUSH_UNSUPPORTED_CODES.has(code)) {
      throw error;
    }
  } finally {
    fs.closeSync(descriptor);
  }
}

export const realFarmFs: FarmFs = {
  lstat(filePath) {
    let stat: fs.Stats;
    try {
      stat = fs.lstatSync(filePath);
    } catch (error) {
      if (isEnoent(error)) {
        return undefined;
      }
      throw error;
    }
    const kind = stat.isSymbolicLink() ? "symlink" : stat.isDirectory() ? "dir" : "file";
    return { kind, mtimeMs: stat.mtimeMs, sizeBytes: stat.size };
  },
  resolves(filePath) {
    // `throwIfNoEntry: false` answers a missing path, a dangling symlink included, with undefined; a loop or a refusal is thrown, since the farm cannot tell what such an entry is.
    return fs.statSync(filePath, { throwIfNoEntry: false }) !== undefined;
  },
  readdir(dirPath) {
    try {
      return fs.readdirSync(dirPath);
    } catch (error) {
      if (isEnoent(error) || isErrorWithCode(error, "ENOTDIR")) {
        return [];
      }
      throw error;
    }
  },
  mkdirp(dirPath) {
    fs.mkdirSync(dirPath, { recursive: true });
  },
  symlink(target, linkPath) {
    fs.symlinkSync(target, linkPath);
  },
  rename(from, to) {
    fs.renameSync(from, to);
  },
  removeRecursive(targetPath) {
    fs.rmSync(targetPath, { recursive: true, force: true });
  },
  copyRecursive(from, to) {
    fs.cpSync(from, to, { recursive: true, force: true, verbatimSymlinks: true });
  },
  readFileUtf8(filePath) {
    try {
      return fs.readFileSync(filePath, "utf8");
    } catch (error) {
      if (isEnoent(error)) {
        return undefined;
      }
      throw error;
    }
  },
  writeFileUtf8(filePath, contents) {
    fs.writeFileSync(filePath, contents, "utf8");
  },
  mkdirPrivate(dirPath) {
    fs.mkdirSync(dirPath, { recursive: true, mode: OWNER_ONLY_DIR_MODE });
    fs.chmodSync(dirPath, OWNER_ONLY_DIR_MODE);
  },
  writeFilePrivate(filePath, contents, options) {
    const temp = `${filePath}.${String(process.pid)}.tmp`;
    try {
      if (options?.durable === true) {
        writeFileFlushed(temp, contents);
        fs.renameSync(temp, filePath);
        flushDirectory(path.dirname(filePath));
      } else {
        fs.writeFileSync(temp, contents, { encoding: "utf8", mode: OWNER_ONLY_FILE_MODE });
        fs.chmodSync(temp, OWNER_ONLY_FILE_MODE);
        fs.renameSync(temp, filePath);
      }
    } catch (error) {
      // A failed write, chmod or rename leaves the temporary sibling behind, and nothing else would ever remove it; the failure itself still reaches the caller.
      fs.rmSync(temp, { force: true });
      throw error;
    }
  },
  appendFilePrivate(filePath, contents) {
    const descriptor = fs.openSync(filePath, "a", OWNER_ONLY_FILE_MODE);
    try {
      // A file created here already has the mode (the umask can only narrow it); one that existed wider is narrowed before anything is appended to it.
      if ((fs.fstatSync(descriptor).mode & PERMISSION_BITS) !== OWNER_ONLY_FILE_MODE) {
        fs.fchmodSync(descriptor, OWNER_ONLY_FILE_MODE);
      }
      const bytes = Buffer.from(contents, "utf8");
      let written = 0;
      // A write to a regular file may take fewer bytes than offered; the rest follows until all of it has landed.
      while (written < bytes.length) {
        written += fs.writeSync(descriptor, bytes, written, bytes.length - written);
      }
    } finally {
      fs.closeSync(descriptor);
    }
  },
  writeFileExclusive(filePath, contents) {
    try {
      fs.writeFileSync(filePath, contents, { encoding: "utf8", flag: "wx" });
      return true;
    } catch (error) {
      if (isErrorWithCode(error, "EEXIST")) {
        return false;
      }
      throw error;
    }
  },
  hashFile(filePath) {
    try {
      return createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
    } catch (error) {
      if (isEnoent(error) || isErrorWithCode(error, "EISDIR")) {
        return undefined;
      }
      throw error;
    }
  },
};

// A single Int32Array element, the minimum SharedArrayBuffer Atomics.wait can block on.
const INT32_BYTE_LENGTH = 4;

/**
 * Blocks the current thread for `ms` milliseconds.
 *
 * The launcher is synchronous end to end, right through to `spawnSync`, so waiting on another process's identity lock cannot be done with a promise. `Atomics.wait` on a private buffer is the one way to sleep synchronously without burning the CPU in a spin loop.
 */
export function realSleepSync(ms: number): void {
  refuseToBlockInRole("a synchronous sleep");
  Atomics.wait(new Int32Array(new SharedArrayBuffer(INT32_BYTE_LENGTH)), 0, 0, ms);
}

/** How long to wait before asking a terminal that had nothing to read again. */
const KEY_POLL_MS = 25;

/** The byte a terminal in raw mode delivers for Ctrl-C, which it then does not turn into a signal. */
const CTRL_C_BYTE = 0x03;

/**
 * The real `HoldPort`: a person is watching when standard input and output are both terminals; a delay blocks in place, as the launcher is synchronous right up to its spawn; and a pause reads one byte from the terminal in raw mode, so no Enter is needed. A terminal that has nothing to read yet reports `EAGAIN`, which is waited out rather than treated as a failure, and an end of input counts as a key so a closed terminal never hangs the launch.
 */
export const realHoldPort: HoldPort = {
  attended: () => process.stdin.isTTY && process.stdout.isTTY,
  sleep: realSleepSync,
  waitForKey: () => {
    process.stdin.setRawMode(true);
    try {
      const buffer = Buffer.alloc(1);
      for (;;) {
        try {
          const read = fs.readSync(process.stdin.fd, buffer, 0, buffer.length, null);
          return read > 0 && buffer[0] === CTRL_C_BYTE ? "interrupt" : "key";
        } catch (error) {
          if (!(error instanceof Error && "code" in error && error.code === "EAGAIN")) {
            throw error;
          }
          realSleepSync(KEY_POLL_MS);
        }
      }
    } finally {
      process.stdin.setRawMode(false);
    }
  },
};

/** Whether a process is still running. Signal 0 performs the permission and existence checks without delivering anything; `EPERM` means the process exists but belongs to another user. */
export function realIsProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return isErrorWithCode(error, "EPERM");
  }
}

/**
 * Whether `pid` is a zombie: a process that has exited but whose parent has not reaped it. Read from `ps`'s process-state column, the one source that distinguishes "exited, awaiting reap" from "running": a defunct process still answers `kill(pid, 0)` (so `realIsProcessAlive` alone cannot see the difference), while `ps -o stat=` reports `Z` for exactly that state.
 *
 * When `ps` is unavailable (no POSIX userland, i.e. Windows) the answer is "not a zombie", falling back to plain signal-0 semantics rather than guessing every process dead.
 */
function realIsProcessZombie(pid: number): boolean {
  const result = spawnSyncBlocking("a process-table read", "ps", ["-o", "stat=", "-p", String(pid)], { encoding: "utf8", timeout: BLOCKING_STEP_TIMEOUTS_MS.processTable });
  return result.status === 0 && result.stdout.trim().startsWith("Z");
}

/**
 * Whether `pid` is a live, schedulable process: signal-0 alive AND not a zombie. This is the liveness notion every headroom coordination decision must use, because a defunct daemon holds no port and a defunct supervisor will never write state, yet both still "exist" as far as signal 0 is concerned.
 */
export function realIsProcessRunning(pid: number): boolean {
  return realIsProcessAlive(pid) && !realIsProcessZombie(pid);
}

/**
 * Whether `pid` is a live process running this tool's front-door supervisor, read from its command line. Without `ps` (no POSIX userland) the answer is false: an unprovable identity must never be signalled.
 */
export function realIsFrontDoorSupervisor(pid: number): boolean {
  const result = spawnSyncBlocking("a process-table read", "ps", ["-o", "pid=,command=", "-p", String(pid)], { encoding: "utf8", timeout: BLOCKING_STEP_TIMEOUTS_MS.processTable });
  return result.status === 0 && parseFrontDoorSupervisorPids(result.stdout).includes(pid);
}

/** The byte value of a line feed. */
const LINE_FEED = 0x0a;
/** The mask and value that mark a UTF-8 continuation byte (`10xxxxxx`): one that cannot start a character. */
const UTF8_CONTINUATION_MASK = 0xc0;
const UTF8_CONTINUATION_BITS = 0x80;

/** How many bytes at the start of `bytes` are UTF-8 continuation bytes, the tail of a character whose first byte lies before the read. */
function leadingContinuationBytes(bytes: Buffer): number {
  let count = 0;
  while (count < bytes.length && (bytes.readUInt8(count) & UTF8_CONTINUATION_MASK) === UTF8_CONTINUATION_BITS) {
    count += 1;
  }
  return count;
}

/** The size of `filePath` in bytes, or 0 when it does not exist yet. */
export function realFileSize(filePath: string): number {
  try {
    return fs.statSync(filePath).size;
  } catch (error) {
    if (isEnoent(error)) {
      return 0;
    }
    throw error;
  }
}

/**
 * The text of `filePath` from byte `fromByte` to its end, but at most its last `maxBytes`: one bounded read, never the whole file, for a log that can still be large (the supervisor caps and rotates the daemon log). When the bound cuts into the range, the cut line is dropped up to the first line break, or, when the read holds no line break, only the bytes of a multi-byte character the cut split, so the text never starts inside a UTF-8 sequence. Any other invalid UTF-8 decodes to the replacement character. An absent file reads as empty.
 */
export function realReadFileTail(filePath: string, fromByte: number, maxBytes: number): string {
  const size = realFileSize(filePath);
  const start = Math.max(fromByte, size - maxBytes);
  if (start >= size) {
    return "";
  }
  const buffer = Buffer.alloc(size - start);
  const descriptor = fs.openSync(filePath, "r");
  try {
    let read = 0;
    // A read may return fewer bytes than asked; the rest follows until the range is filled or the file ends.
    while (read < buffer.length) {
      const got = fs.readSync(descriptor, buffer, read, buffer.length - read, start + read);
      if (got === 0) {
        break;
      }
      read += got;
    }
    const bytes = buffer.subarray(0, read);
    if (start === fromByte) {
      return bytes.toString("utf8");
    }
    const lineBreak = bytes.indexOf(LINE_FEED);
    return bytes.subarray(lineBreak === -1 ? leadingContinuationBytes(bytes) : lineBreak + 1).toString("utf8");
  } finally {
    fs.closeSync(descriptor);
  }
}

/** How long one process-table read may take before it counts as unreadable: a `ps` over a handful of pids answers far inside this, and one that does not is stuck, and must not hold the supervisor's event loop or a launch. */
const PS_TIMEOUT_MS = BLOCKING_STEP_TIMEOUTS_MS.processTable;

/** The command line `ps` reports for `pid`, or undefined when that is unknown: the pid has gone, there is no `ps` (no POSIX userland), or `ps` did not answer within `PS_TIMEOUT_MS`. Read-only: used to tell which release started a headroom daemon. */
export function realProcessCommandLine(pid: number): string | undefined {
  const result = spawnSyncBlocking("a process-table read", "ps", ["-o", "command=", "-p", String(pid)], { encoding: "utf8", timeout: PS_TIMEOUT_MS });
  return result.status === 0 ? result.stdout.trim() : undefined;
}

/** Which of `pids` are running front-door supervisors, from bounded `ps` runs (see `frontDoorLivenessOf`). */
export function realFrontDoorLiveness(pids: readonly number[]): FrontDoorLiveness {
  return frontDoorLivenessOf(pids, (asked) => {
    const result = spawnSyncBlocking("a process-table read", "ps", ["-o", "pid=,stat=,command=", "-p", asked.map(String).join(",")], { encoding: "utf8", timeout: PS_TIMEOUT_MS });
    return { status: result.status, stdout: result.stdout, stderr: result.stderr, ...(result.error === undefined ? {} : { error: result.error }) };
  });
}

/** A caller of `readProcessStates` waiting for a read that starts after it asked. */
interface ProcessStateWaiter {
  readonly pids: readonly number[];
  readonly timeoutMs: number;
  readonly resolve: (states: ReadonlyMap<number, string>) => void;
}

/** Callers waiting for the next read; whether a read is running now. At most one `ps` runs at a time, however many callers ask. */
let processStateWaiters: ProcessStateWaiter[] = [];
let processStateReadRunning = false;

/**
 * The shortest time between the starts of two process-table reads. Each `ps` run scans the device directory (several thousand `lstat` calls on a host with many terminals), so a read that begins the moment the last one ends, which a steady stream of callers makes every second, costs a host more system time than the checks it serves: the zombie check this read answers is advisory, and a reaped-but-unwaited process is still counted as running only until the next read.
 */
export const PROCESS_STATE_READ_MIN_INTERVAL_MS = 5_000;
let processStateReadStartedAt = Number.NEGATIVE_INFINITY;
let processStateReadTimer: NodeJS.Timeout | undefined;

/** Starts one `ps` over every waiting caller's pids, if none is running and any caller waits, and hands every caller in that batch the states it read. The next batch starts when this read ends, so a caller always gets a read that began after it asked, and at most one `ps` runs at a time however many callers ask. The read is bounded by the longest limit in its batch, and only the `ps` run is bounded: a caller that asks while another read runs also waits for that read. A `ps` that cannot be started reports nothing, like one that fails. Only positive whole pids are passed on, since `ps` fails the whole read for any other. */
function startProcessStateRead(): void {
  if (processStateReadRunning || processStateReadTimer !== undefined || processStateWaiters.length === 0) {
    return;
  }
  const wait = processStateReadStartedAt + PROCESS_STATE_READ_MIN_INTERVAL_MS - Date.now();
  if (wait > 0) {
    // Referenced on purpose: a caller awaits this read, so an unreferenced timer would let a short-lived process exit with that promise unresolved.
    processStateReadTimer = setTimeout(() => {
      processStateReadTimer = undefined;
      startProcessStateRead();
    }, wait);
    return;
  }
  processStateReadStartedAt = Date.now();
  const batch = processStateWaiters;
  processStateWaiters = [];
  processStateReadRunning = true;
  const pids = [...new Set(batch.flatMap((waiter) => waiter.pids))].filter((pid) => Number.isInteger(pid) && pid > 0);
  const timeoutMs = Math.max(...batch.map((waiter) => waiter.timeoutMs));
  const finish = (stdout: string): void => {
    const states = new Map<number, string>();
    for (const line of stdout.split("\n")) {
      const [pidText, stat] = line.trim().split(/\s+/);
      if (stat !== undefined) {
        states.set(Number(pidText), stat);
      }
    }
    processStateReadRunning = false;
    for (const waiter of batch) {
      waiter.resolve(states);
    }
    startProcessStateRead();
  };
  if (pids.length === 0) {
    finish("");
    return;
  }
  try {
    execFile("ps", ["-o", "pid=,stat=", "-p", pids.map(String).join(",")], { encoding: "utf8", timeout: timeoutMs }, (_error, stdout) => {
      finish(stdout);
    });
  } catch {
    finish("");
  }
}

/** The state column `ps` reports for each of `pids` it knows, read without blocking the calling thread and shared with every other caller that asks while a read runs (see `startProcessStateRead`): the `ps` run is bounded by `timeoutMs` (the longest of the callers sharing it), and a run that fails or times out reports nothing, so no pid is then in the map. The map may hold pids other callers asked about. */
async function readProcessStates(pids: readonly number[], timeoutMs: number): Promise<ReadonlyMap<number, string>> {
  return await new Promise((resolve) => {
    processStateWaiters.push({ pids, timeoutMs, resolve });
    startProcessStateRead();
  });
}

/**
 * Which of `pids` are running, zombie-aware like `realIsProcessRunning` but without blocking the calling thread: signal 0 settles which processes exist, and one non-blocking `ps` over the survivors finds those that have exited but not been reaped. The front door's supervisor asks about every registered session once a tick, and a synchronous `ps` per session held its event loop for as long as a loaded machine took to start each one. A process `ps` did not report on (it failed or timed out, or the pid went between the two reads) counts by whether it exists, as `realIsProcessZombie` does when `ps` is unavailable. `psTimeoutMs` bounds the `ps` run, which is shared with every caller asking at the same time (the longest limit among them applies, and a caller also waits for a read already running), and defaults to the limit a supervisor tick can afford; a caller that has to see the states however long `ps` takes passes a larger one.
 */
export async function realRunningAmong(pids: readonly number[], psTimeoutMs: number = PS_TIMEOUT_MS): Promise<ReadonlySet<number>> {
  const existing = pids.filter(realIsProcessAlive);
  if (existing.length === 0) {
    return new Set();
  }
  const states = await readProcessStates(existing, psTimeoutMs);
  return new Set(existing.filter((pid) => states.get(pid)?.startsWith("Z") !== true));
}

/**
 * The most output a command run through `realRunPort` may print before `spawnSync` kills it. Node's default is one mebibyte, which `ps -E` exceeds on a host running many sessions, since it prints every process's whole environment (a few kilobytes each); a killed command reads as a failure with no status. The limit only bounds memory.
 */
const RUN_OUTPUT_LIMIT_MIB = 256;
const BYTES_PER_MIB = 1_048_576;
const RUN_OUTPUT_LIMIT_BYTES = RUN_OUTPUT_LIMIT_MIB * BYTES_PER_MIB;

/** The environment `spawnSync` takes: the entries with a value, since a variable mapped to undefined is one the caller asked to leave out. */
function definedEntries(env: Readonly<Record<string, string | undefined>>): Record<string, string> {
  return Object.fromEntries(Object.entries(env).filter((entry): entry is [string, string] => entry[1] !== undefined));
}

/** The real `RunPort`, used for auxiliary commands whose output this process needs to read — git branch detection for `when: { branch }` conditions, and `check.ts`'s macOS Keychain lookup. */
export const realRunPort: RunPort = {
  run(command, args, input, options) {
    const result = spawnSyncBlocking("an external command", command, args, {
      encoding: "utf8",
      maxBuffer: RUN_OUTPUT_LIMIT_BYTES,
      ...(input === undefined ? {} : { input }),
      ...(options?.env === undefined ? {} : { env: definedEntries(options.env) }),
      timeout: options?.timeoutMs ?? RUN_PORT_DEFAULT_TIMEOUT_MS,
    });
    return { status: result.status, stdout: result.stdout, stderr: result.stderr };
  },
};

/** How long a command run through `realRunAsync` may take before it is killed: the commands it runs are read-only helpers (a `git` query, a process-table read) that answer from local state far inside this, and one that does not is stuck and must not hold a launch. */
const ASYNC_RUN_TIMEOUT_MS = 2000;

/**
 * `realRunPort`'s `run` without blocking the calling thread, for a command that must be stopped if it takes longer than `timeoutMs`: the exit status is the process's own, and null when it could not be started or was killed, which includes being stopped at the limit, as `spawnSync` reports it. A stop at the limit and a command that could not be started look the same.
 */
export function realRunAsyncWithin(timeoutMs: number): AsyncRun {
  return async (command, args) =>
    await new Promise((resolve) => {
      execFile(command, [...args], { encoding: "utf8", timeout: timeoutMs }, (error, stdout, stderr) => {
        resolve({ status: error === null ? 0 : typeof error.code === "number" ? error.code : null, stdout, stderr });
      });
    });
}

/** `realRunPort`'s `run` without blocking the calling thread, with the general limit `ASYNC_RUN_TIMEOUT_MS` on how long the command may run: one still running then is killed and reported with no exit status. A caller with a command that needs another limit uses `realRunAsyncWithin`. */
export const realRunAsync: AsyncRun = realRunAsyncWithin(ASYNC_RUN_TIMEOUT_MS);

/** Expands a leading `~` in a credential file path to the home directory; any other path is returned as written (the schema only admits absolute and `~`-rooted ones). */
function expandHome(filePath: string): string {
  return filePath.startsWith("~/") ? path.join(os.homedir(), filePath.slice(1)) : filePath;
}

/** `launchctl managername` prints this for a process inside a logged-in macOS GUI session, where a secret store can show an approval dialog; a process reached over SSH or from a daemon reports a different manager. */
const MACOS_GUI_SESSION_MANAGER = "Aqua";

/**
 * Whether this process runs inside a desktop session a secret store's approval dialog can appear in. macOS asks `launchctl` which session manager owns the process; other POSIX systems count an X11 or Wayland display. Windows is not detected, so there only a terminal counts as a person being present.
 */
function hasDesktopSession(): boolean {
  if (process.platform === "darwin") {
    const result = spawnSyncBlocking("a desktop-session check", "launchctl", ["managername"], { encoding: "utf8", timeout: BLOCKING_STEP_TIMEOUTS_MS.desktopSession });
    return result.status === 0 && result.stdout.trim() === MACOS_GUI_SESSION_MANAGER;
  }
  return hasDisplayServer();
}

/** Whether a desktop session exists on a platform that is not macOS: Windows is not asked, other POSIX systems count an X11 or Wayland display. */
function hasDisplayServer(): boolean {
  if (process.platform === "win32") {
    return false;
  }
  return (process.env.DISPLAY ?? "") !== "" || (process.env.WAYLAND_DISPLAY ?? "") !== "";
}

/** `hasDesktopSession` without blocking the calling thread. */
async function hasDesktopSessionAsync(): Promise<boolean> {
  if (process.platform !== "darwin") {
    return hasDisplayServer();
  }
  return await new Promise((resolve) => {
    execFile("launchctl", ["managername"], { encoding: "utf8" }, (error, stdout) => {
      resolve(error === null && stdout.trim() === MACOS_GUI_SESSION_MANAGER);
    });
  });
}

/**
 * The real `CredentialPort`. A secret file's mode is reported only where POSIX permission bits exist (not on Windows, whose ACLs Node's `stat` does not expose). A command runs with no shell under its timeout; a non-interactive one gets no stdin and has its stderr captured for the error message, while an interactive one inherits the terminal's stdin and stderr so its prompt reaches a person. stdout is always captured, since it is the token.
 */
export const realCredentialPort: CredentialPort = {
  readSecretFile(filePath) {
    const resolved = expandHome(filePath);
    let content: string;
    let stat: fs.Stats;
    try {
      stat = fs.statSync(resolved);
      content = fs.readFileSync(resolved, "utf8");
    } catch (error) {
      if (isEnoent(error)) {
        return { found: false };
      }
      throw error;
    }
    return { found: true, content, mode: process.platform === "win32" ? undefined : stat.mode };
  },
  runCommand(argv, options) {
    const [command, ...args] = argv;
    const result = spawnSyncBlocking("a credential command", command, args, {
      encoding: "utf8",
      timeout: options.timeoutMs,
      stdio: options.interactive ? ["inherit", "pipe", "inherit"] : ["ignore", "pipe", "pipe"],
    });
    // A timeout and a spawn failure (the program is not installed) both surface as `error`, with no output worth reading: the node typings do not model that stdout and stderr are null for a spawn failure. A spawn failure has no stderr of its own, so its error message is the explanation.
    if (result.error !== undefined) {
      const timedOut = isErrorWithCode(result.error, "ETIMEDOUT");
      return { status: result.status, stdout: "", stderr: timedOut ? "" : result.error.message, timedOut };
    }
    // An interactive run's stderr went to the terminal, so there is nothing captured (the typings again say string; it is null).
    return { status: result.status, stdout: result.stdout, stderr: options.interactive ? "" : result.stderr, timedOut: false };
  },
  personPresent: () => process.stdin.isTTY || hasDesktopSession(),
};

/**
 * Runs a credential command without blocking the calling thread, with the semantics of `realCredentialPort.runCommand`: no shell, the timeout ends the process, a non-interactive run gets no stdin and has its stderr captured, an interactive run inherits stdin and stderr, and a program that cannot be started reports its error as stderr.
 */
async function runCredentialCommand(argv: readonly [string, ...string[]], options: { readonly timeoutMs: number; readonly interactive: boolean }): Promise<CredentialCommandResult> {
  const [command, ...args] = argv;
  return await new Promise((resolve) => {
    const child = spawn(command, args, { stdio: options.interactive ? ["inherit", "pipe", "inherit"] : ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      child.kill();
    }, options.timeoutMs);
    let settled = false;
    const settle = (result: CredentialCommandResult): void => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve(result);
      }
    };
    child.stdout?.setEncoding("utf8");
    child.stdout?.on("data", (chunk: string) => {
      stdout += chunk;
    });
    child.stderr?.setEncoding("utf8");
    child.stderr?.on("data", (chunk: string) => {
      stderr += chunk;
    });
    child.once("error", (error) => {
      settle({ status: null, stdout: "", stderr: error.message, timedOut: false });
    });
    child.once("close", (status) => {
      settle(timedOut ? { status: null, stdout: "", stderr: "", timedOut: true } : { status, stdout, stderr: options.interactive ? "" : stderr, timedOut: false });
    });
  });
}

/** The real `AsyncCredentialPort`: `realCredentialPort`'s secret file reads, with commands and the desktop-session check run without blocking the calling thread. The cache is supplied by the caller, as for the synchronous port. */
export const realAsyncCredentialPort: AsyncCredentialPort = {
  readSecretFile: (filePath) => realCredentialPort.readSecretFile(filePath),
  runCommand: runCredentialCommand,
  personPresent: async () => process.stdin.isTTY || (await hasDesktopSessionAsync()),
};

/** Reads the git branch checked out at `cwd`, and whether the repository is in detached-HEAD state. Both undefined when `cwd` is not in a repository at all. */
export function resolveGitBranch(run: RunPort, cwd: string): { branch?: string; branchDetached?: boolean } {
  const result = run.run("git", ["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"]);
  if (result.status !== 0) {
    return {};
  }
  const name = result.stdout.trim();
  if (name === "" ) {
    return {};
  }
  if (name === "HEAD") {
    return { branchDetached: true };
  }
  return { branch: name, branchDetached: false };
}

/** The repository root containing `cwd`, or undefined outside a repository: headroom's per-project identity (`x-headroom-project-id`). */
function resolveGitRoot(run: RunPort, cwd: string): string | undefined {
  const result = run.run("git", ["-C", cwd, "rev-parse", "--show-toplevel"]);
  if (result.status !== 0) {
    return undefined;
  }
  const root = result.stdout.trim();
  return root === "" ? undefined : root;
}

/** The argv that re-runs this very executable with `args`: through the native binary that handed this process its call when it names itself in `AGENT_SHIM_ENTRY`, so a daemon started from here runs what is native; else a SEA binary re-execs itself directly, while the npm-published bundle needs its script path for Node to run. */
export function selfInvocation(args: readonly string[]): { readonly command: string; readonly args: readonly string[] } {
  const entry = process.env.AGENT_SHIM_ENTRY;
  if (entry !== undefined && entry !== "") {
    return { command: entry, args: [...args] };
  }
  return { command: process.execPath, args: isSea() ? [...args] : [realContentSourcePath(), ...args] };
}

/** Runs this very executable with `args` as a detached background process whose output is discarded, unref'd so the caller never waits on it, with `AGENT_SHIM_HOME` pinned to `paths.root` so it acts on the same state root as the caller. */
export function spawnSelfDetached(paths: LayoutPaths, args: readonly string[]): void {
  const invocation = selfInvocation(args);
  const child = spawn(invocation.command, [...invocation.args], { detached: true, stdio: "ignore", env: { ...process.env, AGENT_SHIM_HOME: paths.root } });
  child.unref();
}

/**
 * The spawn options every background daemon agent-shim starts shares. `detached: true` puts the child in a new session with no controlling terminal, so closing the terminal a launch started from (SIGHUP to that terminal's session) never reaches it: a second session still using the daemon keeps working after the first one's terminal is gone. Standard input is closed and both output streams go to the daemon's log file.
 */
export function detachedDaemonSpawnOptions(logFd: number, env: NodeJS.ProcessEnv): { readonly detached: true; readonly stdio: ["ignore", number, number]; readonly env: NodeJS.ProcessEnv } {
  return { detached: true, stdio: ["ignore", logFd, logFd], env };
}

/**
 * Spawns a detached supervisor: a background copy of this very executable running a hidden internal subcommand, its output appended to `logPath`, unref'd so the launcher never waits on it. `AGENT_SHIM_HOME` is passed explicitly so the supervisor lands on the same root as its spawner even when the launcher was started with the variable set only for itself.
 */
export function spawnDetachedSupervisor(paths: LayoutPaths, subcommand: string, logPath: string): number {
  return spawnDetachedDaemon(selfInvocation([subcommand]), paths, subcommand, logPath);
}

/** Starts a background daemon: `paths`, `subcommand` and `logPath` as for `spawnDetachedSupervisor`, which a caller that is not the agent-shim command line process supplies in place of it. */
export type DaemonSpawner = (paths: LayoutPaths, subcommand: string, logPath: string) => number;

/** A `DaemonSpawner` that starts daemons through the agent-shim executable at `executable`, for a caller (a library host) whose own process is not it. */
export function spawnDaemonThrough(executable: string): DaemonSpawner {
  return (paths, subcommand, logPath) => spawnDetachedDaemon({ command: executable, args: [subcommand] }, paths, subcommand, logPath);
}

/** A `DaemonSpawner` that starts daemons by running the JavaScript bundle at `script` (the package's `dist/cli.mjs`) with the Node that is running this process, for a library host that did not name an executable. */
export function spawnDaemonThroughScript(script: string): DaemonSpawner {
  return (paths, subcommand, logPath) => spawnDetachedDaemon({ command: process.execPath, args: [script, subcommand] }, paths, subcommand, logPath);
}

function spawnDetachedDaemon(invocation: { readonly command: string; readonly args: readonly string[] }, paths: LayoutPaths, subcommand: string, logPath: string): number {
  fs.mkdirSync(path.dirname(logPath), { recursive: true });
  const logFd = fs.openSync(logPath, "a");
  try {
    const child = spawn(invocation.command, invocation.args, detachedDaemonSpawnOptions(logFd, { ...process.env, AGENT_SHIM_HOME: paths.root }));
    child.unref();
    if (child.pid === undefined) {
      throw new Error(`spawning ${subcommand} returned no pid`);
    }
    return child.pid;
  } finally {
    fs.closeSync(logFd);
  }
}

/** The headroom supervisor's hidden subcommand and where it logs, shared by every `DaemonSpawner` a headroom launch uses. */
function spawnHeadroomSupervisor(paths: LayoutPaths, spawnDaemon: DaemonSpawner): number {
  return spawnDaemon(paths, "__headroom-supervisor", paths.headroomLogPath);
}

/** The permission bits of a stat's mode, without its file type bits, as the headroom socket checks compare them. */
const SOCKET_PERMISSION_BITS = 0o7777;

/**
 * The real `HeadroomSocketTrustPorts`: this process's platform and user id, and an `lstat` that never follows symlinks, so a symlinked socket or socket directory is seen as the symlink it is and refused.
 */
export const realHeadroomSocketTrust: HeadroomSocketTrustPorts = {
  // Read at each use, not fixed when the module loads, so what the checks do for a platform is testable through the real wiring.
  get platform() {
    return process.platform;
  },
  currentUid: () => {
    if (process.getuid === undefined) {
      throw new Error(`no POSIX user id on ${process.platform}`);
    }
    return process.getuid();
  },
  lstat: (target) => {
    let stat: fs.Stats;
    try {
      stat = fs.lstatSync(target);
    } catch (error) {
      if (isEnoent(error)) {
        return undefined;
      }
      throw error;
    }
    const kind = stat.isSymbolicLink() ? "symlink" : stat.isDirectory() ? "dir" : stat.isFile() ? "file" : stat.isSocket() ? "socket" : "other";
    return { kind, uid: stat.uid, mode: stat.mode & SOCKET_PERMISSION_BITS };
  },
  readlink: (target) => fs.readlinkSync(target, "utf8"),
};

/**
 * The real `HeadroomPort` for one launch: `ensure` runs the lock-and-poll coordination against the real filesystem and process table and derives the per-project identity from the real git repository containing the working directory; `release` removes this launcher's session-registry entry.
 */
export function realHeadroomPort(paths: LayoutPaths, options: { readonly spawnDaemon: DaemonSpawner; readonly cwd: string; /** The pid registered as the session that keeps the daemon alive: this process by default, or a long-lived one (the front door) when a launch is not the one asking. */ readonly registerAs?: number }): HeadroomPort {
  return {
    ensure: ({ routesProvider }) => {
      const up = ensureHeadroom({
        paths,
        launcherPid: options.registerAs ?? process.pid,
        ...(routesProvider ? { requiredUpstreams: () => launchRequiredUpstreams(realFarmFs, paths) } : {}),
        ports: {
          fs: realFarmFs,
          // Zombie-aware on purpose: a supervisor that died while still a child of this launcher sits unreaped until the launcher itself exits, and a defunct supervisor answering signal 0 as alive would stretch every launch to the full start timeout.
          isRunning: realIsProcessRunning,
          now: () => Date.now(),
          sleep: realSleepSync,
          daemonCommandLine: realProcessCommandLine,
          spawnSupervisor: (layout) => spawnHeadroomSupervisor(layout, options.spawnDaemon),
        },
      });
      return {
        socketPath: up.socketPath,
        projectId: resolveGitRoot(realRunPort, options.cwd) ?? options.cwd,
      };
    },
    release: () => {
      removeSession(realFarmFs, paths.headroomSessionsDir, options.registerAs ?? process.pid);
    },
  };
}

/** The real `SpawnPort`, backed by `node:child_process`'s `spawnSync` — the Node equivalent of the legacy bash tool's `exec`. */
export const realSpawnPort: SpawnPort = {
  spawnSync(command, args, options) {
    const result = spawnSyncUnbounded("a spawned program", command, args, { ...options, env: markLaunchedChild(options.env, process.pid) });
    return { status: result.status, signal: result.signal, ...(result.error === undefined ? {} : { error: result.error }) };
  },
};

/** The real `ProcPort`, reading the actual process environment and logical CLI argv (`process.argv.slice(2)`). */
export const realProcPort: ProcPort = {
  env: process.env,
  argv: process.argv.slice(2),
  isProcessAlive: realIsProcessAlive,
  exit: (code: number): never => process.exit(code),
};

/** The real `LogPort`, used by the launch: every line it writes goes to standard error, with the colour `createLogPort` applies where that stream takes it, because standard output belongs to the child (a caller piping `claude --print` receives only the session's own output). */
export const realLogPort: LogPort = createLogPort(
  { out: (line) => { console.error(line); }, warn: (line) => { console.error(line); }, err: (line) => { console.error(line); } },
  { out: styleTextFor(process.stderr), err: styleTextFor(process.stderr) },
);

// The owner/group/other execute bits (0b001 repeated in each of the three permission triads) -- a nonzero result means at least one of the three "may execute" bits is set.
const EXECUTE_BITS_MASK = 0o111;

function listVersionsDir(dir: string): VersionsDirEntry[] {
  let entries: fs.Dirent[];
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true });
  } catch (error) {
    if (isEnoent(error)) {
      return [];
    }
    throw error;
  }
  return entries
    .filter((entry) => entry.isFile())
    .map((entry) => {
      const fullPath = path.join(dir, entry.name);
      const stat = fs.statSync(fullPath);
      return {
        name: entry.name,
        isFile: true,
        isExecutable: (stat.mode & EXECUTE_BITS_MASK) !== 0,
        sizeBytes: stat.size,
      };
    });
}

/** Node's own docs are explicit that `fs.Stats.mode` on Windows only ever exposes the owner read/write bits — there is no execute bit at all there, since Windows has no POSIX-style per-file executable permission; executability is determined by file extension instead (the same PATHEXT mechanism a shell uses to resolve a bare command name). Falls back to a fixed default list matching Windows' own documented default in case `PATHEXT` is unset. */
const WINDOWS_DEFAULT_PATHEXT = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC;.PS1";

function windowsPathExtensions(pathext: string | undefined): readonly string[] {
  return (pathext ?? WINDOWS_DEFAULT_PATHEXT)
    .split(";")
    .map((ext) => ext.trim())
    .filter((ext) => ext.length > 0);
}

/**
 * The pure decision logic behind `findExecutableInDir`, taking `platform`/`pathext`/the mode-stat as explicit parameters so it's unit-testable against fake Windows/POSIX environments without touching real process globals or a real filesystem — this is exactly the kind of platform-dependent logic that's easy to get subtly wrong (confirmed: it was, twice, across two failed release attempts before this was extracted and actually tested).
 *
 * `statFileMode` returns the file's POSIX mode bits if `candidate` exists as a regular file, or `undefined` otherwise (ENOENT collapsed to `undefined`, every other error still propagated by the real implementation).
 *
 * On Windows, this can't rely on `fs.Stats.mode`'s execute bits at all (see the comment above `windowsPathExtensions`), so it instead mirrors what a real shell does resolving a bare command name: try `name` as given if it already carries a recognised extension (e.g. a `.exe` filename passed in explicitly, as `resolveOwnExecutablePath`'s Scoop-shim redirect does), otherwise try appending each `PATHEXT` extension in turn and return the first that exists as a file. Everywhere else, a file counts as executable only when its POSIX mode bits actually say so.
 */
export function resolveExecutableCandidate(
  dir: string,
  name: string,
  env: {
    readonly platform: string;
    readonly pathext: string | undefined;
    readonly statFileMode: (candidate: string) => number | undefined;
  },
): string | undefined {
  const candidate = path.join(dir, name);

  if (env.platform === "win32") {
    const extensions = windowsPathExtensions(env.pathext);
    const alreadyHasRecognisedExtension = extensions.some((ext) => candidate.toLowerCase().endsWith(ext.toLowerCase()));
    if (alreadyHasRecognisedExtension) {
      return env.statFileMode(candidate) !== undefined ? candidate : undefined;
    }
    for (const ext of extensions) {
      const withExt = candidate + ext;
      if (env.statFileMode(withExt) !== undefined) {
        return withExt;
      }
    }
    return undefined;
  }

  const mode = env.statFileMode(candidate);
  return mode !== undefined && (mode & EXECUTE_BITS_MASK) !== 0 ? candidate : undefined;
}

function realStatFileMode(candidate: string): number | undefined {
  try {
    const stat = fs.statSync(candidate);
    return stat.isFile() ? stat.mode : undefined;
  } catch (error) {
    if (isEnoent(error)) {
      return undefined;
    }
    throw error;
  }
}

/** Looks for a file literally named `name` inside `dir` and confirms it's runnable. Exported so `src/claudeShim.ts`'s PATH-shadow and shim-redirect checks can reuse the exact same semantics `discoverClaudeBinary`'s own PATH fallback already uses, rather than shelling out to a shell builtin like `command -v`. Real-wired convenience over `resolveExecutableCandidate` — see that function for the actual decision logic and its own tests. */
export function findExecutableInDir(dir: string, name: string): string | undefined {
  return resolveExecutableCandidate(dir, name, {
    platform: process.platform,
    pathext: process.env.PATHEXT,
    statFileMode: realStatFileMode,
  });
}

function searchPathForExecutable(
  pathDirs: readonly string[],
  name: string,
  findExecutable: (dir: string, name: string) => string | undefined,
): string | undefined {
  for (const dir of pathDirs) {
    const found = findExecutable(dir, name);
    if (found !== undefined) {
      return found;
    }
  }
  return undefined;
}

/**
 * Resolves the absolute path to the currently-running agent-shim/claude executable from the raw process/env facts a call site would otherwise read directly off `process` — passed explicitly so this is unit-testable without touching real process globals.
 *
 * This exists because `process.argv[1]` is not a reliable "path to my own executable" for a Node single-executable-application (SEA) binary the way it is for an ordinary Node script. Per Node's own SEA documentation, a SEA binary's `argv[1]` merely echoes back whatever string appeared on the command line — verbatim, with no path or PATH resolution applied by Node or the OS — whereas a shebang-invoked script (the npm/plain-Node case) genuinely receives its resolved script path there, because the kernel's shebang handling substitutes the shell's already-PATH-resolved pathname before Node ever starts. Concretely: typing the bare word `agent-shim` at a shell prompt produces `argv[1] === "agent-shim"` for a SEA binary (no directory component at all), which previously got fed straight into `fs.realpathSync`/`path.dirname` as if it were a real path — resolving relative to `process.cwd()` instead of wherever PATH actually found the binary, and throwing ENOENT the moment cwd didn't happen to contain a same-named file. Confirmed via a minimal instrumented SEA binary reproducing exactly this, and matching the exact failure every release verification job hit once invoking `agent-shim`/`claude` as a bare PATH-resolved command rather than by absolute path.
 *
 * A second, separate wrinkle: some install channels invoke this binary through a re-exec wrapper rather than running it directly. Scoop's own shim (`~/scoop/shims/agent-shim.exe`) is a compiled proxy (confirmed from its source: https://github.com/ScoopInstaller/Shim/blob/main/cs/shim.cs) that calls `CreateProcessW(null, cmd, ...)` with the real target's absolute path as the first token of `cmd` — per the Win32 `CreateProcess` contract, passing `lpApplicationName = null` means that first token becomes both the module launched *and* what the child receives as its own command line — so this process ends up seeing the real target's absolute path, living in a versioned app directory Scoop deliberately keeps off PATH, not the shim's own PATH-visible location. Placing the new `claude` alongside that path (as the Homebrew/direct-invocation case correctly does) would create a file PATH can never find. Confirmed against a real Scoop install: `agent-shim shim enable` placed `claude.exe` next to the real target in the app directory, and the immediately following `claude --version` failed with "not recognized" because that directory was never on PATH.
 *
 * The redirect-if-not-on-PATH check below applies uniformly to whichever candidate we end up with — whether derived from a path-shaped `argv1`, or from the `execPath` fallback (`argv1` undefined) — since it's unconfirmed whether a Windows SEA binary duplicates `argv[0]` into `argv[1]` the same way the POSIX build does; treating both sources identically is strictly more robust either way and regresses nothing already confirmed working.
 *
 * The algorithm: if the raw candidate is a bare word with no path separator, it can only have been found via PATH lookup in the first place (Node/the OS applies no resolution to it at all), so search PATH ourselves for the first directory containing an executable of that name, reconstructing exactly what the shell already did. Otherwise, resolve it (or the `execPath` fallback) against cwd, then check whether the *resulting directory* is itself on PATH: if so, use it directly (the Homebrew/direct-invocation case — never realpath'd, since a package manager's PATH-visible entry is often a symlink elsewhere, e.g. Homebrew's `/opt/homebrew/bin/agent-shim` pointing at its own Cellar keg, and callers need that PATH-visible location, not the dereferenced target). If that directory is *not* on PATH (the Scoop re-exec case above), search PATH for a separately-installed entry sharing our own invoked basename before falling back to the direct candidate.
 */
export function resolveOwnExecutablePath(env: {
  readonly argv1: string | undefined;
  readonly execPath: string;
  readonly cwd: string;
  readonly pathDirs: readonly string[];
  readonly findExecutableInDir: (dir: string, name: string) => string | undefined;
}): string {
  if (env.argv1 !== undefined && !env.argv1.includes("/") && !env.argv1.includes("\\")) {
    return searchPathForExecutable(env.pathDirs, env.argv1, env.findExecutableInDir) ?? env.execPath;
  }

  const candidate = env.argv1 === undefined ? env.execPath : path.resolve(env.cwd, env.argv1);
  const candidateDir = path.dirname(candidate);
  const candidateDirOnPath = env.pathDirs.some((dir) => path.resolve(dir) === candidateDir);
  if (candidateDirOnPath) {
    return candidate;
  }

  const viaPath = searchPathForExecutable(env.pathDirs, path.basename(candidate), env.findExecutableInDir);
  return viaPath ?? candidate;
}

/**
 * What a front door worker thread is told about the door process it runs inside: in a worker `process.argv[1]` is the worker's own eval marker, so the two paths every reader below derives from it would be false there. Set once by the worker entry from the facts the door read from its own process; every real reader of the paths answers with them, so no reader needs to know it runs in a worker.
 */
interface ProcessPathFacts {
  readonly ownExecutablePath: string;
  readonly contentSourcePath: string;
}

let processPathFacts: ProcessPathFacts | undefined;

/** Makes `realOwnExecutablePath` and `realContentSourcePath` answer with the door's facts (a worker thread's only way to know them). */
export function adoptProcessPathFacts(facts: ProcessPathFacts): void {
  processPathFacts = facts;
}

/** Real-wired convenience over `resolveOwnExecutablePath`, reading the actual process globals — this is what every real call site (`cli.ts`, `doctor.ts`, `claudeShim.ts`'s command wiring) should use instead of reading `process.argv[1]`/`process.execPath` directly. */
export function realOwnExecutablePath(): string {
  if (processPathFacts !== undefined) {
    return processPathFacts.ownExecutablePath;
  }
  const entry = enteredThrough();
  return resolveOwnExecutablePath({
    argv1: entry === undefined ? process.argv[1] : undefined,
    execPath: entry ?? process.execPath,
    cwd: process.cwd(),
    pathDirs: (process.env.PATH ?? "").split(path.delimiter).filter((dir) => dir !== ""),
    findExecutableInDir,
  });
}

/** The native binary that handed this call over, which it names in `AGENT_SHIM_ENTRY`: the executable a person installed and runs, as against the TypeScript executable it extracted under the state root to run this call. Undefined when the call was not handed over. */
function enteredThrough(): string | undefined {
  const entry = process.env.AGENT_SHIM_ENTRY;
  return entry === undefined || entry === "" ? undefined : entry;
}

/**
 * Resolves the path to the actual file whose *content* is this running process — never a PATH-visible location, which can differ from the real content entirely (Scoop's own shim, a compiled proxy binary, sits at the PATH-visible location while the genuine agent-shim binary lives elsewhere; see `resolveOwnExecutablePath`'s own doc comment for the full mechanism). This is what `enableClaudeShim`/`disableClaudeShim` must hardlink/copy from and compare inodes against — using `resolveOwnExecutablePath`'s redirected PATH-visible location for this would hardlink Scoop's generic shim proxy itself, not agent-shim's real content, which is exactly the bug this function exists to avoid (confirmed against a real Scoop install: `shim enable` correctly placed `claude.exe` in `shims/`, but invoking it failed with Scoop's own "Cannot open shim file for read" error, because the hardlink's source was Scoop's proxy, paired via a `.shim` config file keyed to its *original* filename).
 *
 * `node:sea`'s `isSea()` is the correct, documented way to distinguish the two operating modes this tool ships in, rather than inferring it from `argv1`'s shape: for a single-executable-application build, `process.execPath` is always the real, fully-resolved running binary (confirmed: Windows `CreateProcess` with `lpApplicationName = null` still resolves to the genuine target file, the same one `execPath` reports, regardless of Scoop's separate PATH-visible proxy). For a plain Node script (the npm-published bundle), `execPath` would instead point at the Node interpreter itself — useless — so `argv1` (the shebang-resolved script path, reliable in this mode) is used instead.
 */
export function resolveContentSourcePath(env: { readonly isSea: boolean; readonly execPath: string; readonly argv1: string | undefined }): string {
  return env.isSea ? env.execPath : (env.argv1 ?? env.execPath);
}

/** Real-wired convenience over `resolveContentSourcePath`. */
export function realContentSourcePath(): string {
  if (processPathFacts !== undefined) {
    return processPathFacts.contentSourcePath;
  }
  return enteredThrough() ?? resolveContentSourcePath({ isSea: isSea(), execPath: process.execPath, argv1: process.argv[1] });
}

/** Builds the real `resolveClaudeBinary` callback `runLauncher` needs: scans the real versions directory, then falls back to a real PATH search, never returning this tool's own binary (see `resolveOwnBinaryCheck`, which builds that check from the shim marker and the running executable's own content). */
export function realResolveClaudeBinary(isOwnBinary: (candidate: string) => boolean): ClaudeBinaryResolver {
  return (request) =>
    discoverClaudeBinary({
      listVersionsDir,
      pathDirs: (process.env.PATH ?? "").split(path.delimiter).filter((dir) => dir !== ""),
      findExecutableInDir,
      isOwnBinary,
      ...(request?.version === undefined ? {} : { version: request.version }),
    });
}

/** The Claude Code versions installed in the real versions directory, oldest first: what `check` and `doctor` compare a pin against. */
export function realInstalledClaudeVersions(): readonly string[] {
  return installedVersions(listVersionsDir(defaultVersionsDir()));
}
