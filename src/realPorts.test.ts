import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { realAsyncCredentialPort, realCredentialPort, realFarmFs, realFileSize, realReadFileTail, realRunAsyncWithin, realRunningAmong, resolveContentSourcePath, resolveExecutableCandidate, realContentSourcePath, realOwnExecutablePath, resolveOwnExecutablePath, selfInvocation } from "./realPorts";

/** Owner read and write only: the mode a secret file is written with here. */
const OWNER_ONLY_PERMISSIONS = 0o600;
/** The permission bits of a file mode, without its type bits. */
const PERMISSION_BITS = 0o777;

/** A limit the commands of the next tests finish well inside, even on a loaded host. */
const GENEROUS_LIMIT_MS = 30_000;
/** A limit a command that never ends is cut off at, so the test does not wait for it. */
const SHORT_LIMIT_MS = 200;

describe("realRunAsyncWithin", () => {
  it("gives a command that finishes inside the limit its own exit status and output", async () => {
    const finished = await realRunAsyncWithin(GENEROUS_LIMIT_MS)(process.execPath, ["-e", "process.stdout.write('out'); process.stderr.write('err'); process.exit(3)"]);
    expect(finished).toEqual({ status: 3, stdout: "out", stderr: "err" });
    expect(await realRunAsyncWithin(GENEROUS_LIMIT_MS)(process.execPath, ["-e", "process.stdout.write('ok')"])).toEqual({ status: 0, stdout: "ok", stderr: "" });
  });

  it("stops a command that is still running at the limit and reports it with no exit status", async () => {
    const stopped = await realRunAsyncWithin(SHORT_LIMIT_MS)(process.execPath, ["-e", "setInterval(() => undefined, 1000)"]);
    expect(stopped.status).toBeNull();
  });

  it("reports a command that cannot be started with no exit status", async () => {
    const missing = await realRunAsyncWithin(GENEROUS_LIMIT_MS)("agent-shim-test-no-such-command", []);
    expect(missing.status).toBeNull();
  });
});

describe("realCredentialPort", () => {
  it("reads a secret file with its permission bits, and reports a missing one as not found", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "credential-port-"));
    try {
      const file = path.join(dir, "token");
      fs.writeFileSync(file, "tok\n", { mode: OWNER_ONLY_PERMISSIONS });
      const read = realCredentialPort.readSecretFile(file);
      expect(read).toMatchObject({ found: true, content: "tok\n" });
      if (process.platform !== "win32") {
        expect(read.found && read.mode !== undefined && (read.mode & PERMISSION_BITS)).toBe(OWNER_ONLY_PERMISSIONS);
      }
      expect(realCredentialPort.readSecretFile(path.join(dir, "missing"))).toEqual({ found: false });
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it("captures a command's stdout, and its stderr and status when it fails", () => {
    const options = { timeoutMs: GENEROUS_LIMIT_MS, interactive: false };
    expect(realCredentialPort.runCommand([process.execPath, "-e", "process.stdout.write('tok')"], options)).toEqual({
      status: 0,
      stdout: "tok",
      stderr: "",
      timedOut: false,
    });
    expect(realCredentialPort.runCommand([process.execPath, "-e", "process.stderr.write('nope'); process.exit(3)"], options)).toMatchObject({
      status: 3,
      stderr: "nope",
      timedOut: false,
    });
  });

  it("captures an interactive command's stdout while its stderr goes to the terminal", () => {
    expect(realCredentialPort.runCommand([process.execPath, "-e", "process.stdout.write('tok')"], { timeoutMs: GENEROUS_LIMIT_MS, interactive: true })).toEqual({
      status: 0,
      stdout: "tok",
      stderr: "",
      timedOut: false,
    });
  });

  it("kills a command that outlives its timeout and reports it as timed out", () => {
    const result = realCredentialPort.runCommand([process.execPath, "-e", "setTimeout(() => {}, 60_000)"], { timeoutMs: 200, interactive: false });
    expect(result.timedOut).toBe(true);
    expect(result.status).toBeNull();
  });

  it("explains a program that cannot be started", () => {
    const result = realCredentialPort.runCommand(["agent-shim-no-such-program"], { timeoutMs: 10_000, interactive: false });
    expect(result).toMatchObject({ status: null, timedOut: false });
    expect(result.stderr).toContain("ENOENT");
  });
});

describe("realFarmFs.appendFilePrivate", () => {
  /** A group- and world-readable mode, wider than the owner-only mode the primitive guarantees. */
  const WIDE_PERMISSIONS = 0o644;

  it("creates a missing file owner-only and appends to the end of an existing one", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "append-private-"));
    try {
      const file = path.join(dir, "log.jsonl");
      realFarmFs.appendFilePrivate(file, "one\n");
      realFarmFs.appendFilePrivate(file, "two\n");
      expect(fs.readFileSync(file, "utf8")).toBe("one\ntwo\n");
      if (process.platform !== "win32") {
        expect(fs.statSync(file).mode & PERMISSION_BITS).toBe(OWNER_ONLY_PERMISSIONS);
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  it.skipIf(process.platform === "win32")("narrows a file that already existed wider before appending", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "append-private-"));
    try {
      const file = path.join(dir, "log.jsonl");
      fs.writeFileSync(file, "old\n");
      fs.chmodSync(file, WIDE_PERMISSIONS);
      realFarmFs.appendFilePrivate(file, "new\n");
      expect(fs.readFileSync(file, "utf8")).toBe("old\nnew\n");
      expect(fs.statSync(file).mode & PERMISSION_BITS).toBe(OWNER_ONLY_PERMISSIONS);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("realFarmFs.resolves", () => {
  it.skipIf(process.platform === "win32")("follows symlinks to their end, telling one that leads somewhere from one that dangles", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "farm-resolves-"));
    try {
      fs.mkdirSync(path.join(dir, "real"));
      fs.symlinkSync(path.join(dir, "real"), path.join(dir, "to-real"));
      fs.symlinkSync(path.join(dir, "to-real"), path.join(dir, "to-to-real"));
      fs.symlinkSync(path.join(dir, "missing"), path.join(dir, "dangling"));
      fs.symlinkSync(path.join(dir, "dangling"), path.join(dir, "to-dangling"));
      expect(realFarmFs.resolves(path.join(dir, "real"))).toBe(true);
      expect(realFarmFs.resolves(path.join(dir, "to-to-real"))).toBe(true);
      expect(realFarmFs.resolves(path.join(dir, "dangling"))).toBe(false);
      expect(realFarmFs.resolves(path.join(dir, "to-dangling"))).toBe(false);
      expect(realFarmFs.resolves(path.join(dir, "missing"))).toBe(false);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("the executable a call entered through", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
  });

  it("is the content source when AGENT_SHIM_ENTRY names the native binary that handed the call over", () => {
    vi.stubEnv("AGENT_SHIM_ENTRY", "/opt/agent-shim/bin/agent-shim");
    expect(realContentSourcePath()).toBe("/opt/agent-shim/bin/agent-shim");
  });

  it("is placed where it is on PATH when AGENT_SHIM_ENTRY names it, the way a binary run directly is", () => {
    vi.stubEnv("AGENT_SHIM_ENTRY", "/opt/agent-shim/bin/agent-shim");
    vi.stubEnv("PATH", "/opt/agent-shim/bin:/usr/bin");
    expect(realOwnExecutablePath()).toBe("/opt/agent-shim/bin/agent-shim");
  });

  it("is not read from an empty AGENT_SHIM_ENTRY", () => {
    vi.stubEnv("AGENT_SHIM_ENTRY", "");
    expect(realContentSourcePath()).not.toBe("");
  });
});

describe("selfInvocation", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
  });

  it("re-enters through the executable AGENT_SHIM_ENTRY names, with the arguments unchanged", () => {
    vi.stubEnv("AGENT_SHIM_ENTRY", "/opt/agent-shim/agent-shim");
    expect(selfInvocation(["__frontdoor-supervisor"])).toEqual({ command: "/opt/agent-shim/agent-shim", args: ["__frontdoor-supervisor"] });
  });

  it("treats an empty AGENT_SHIM_ENTRY as unset", () => {
    vi.stubEnv("AGENT_SHIM_ENTRY", "");
    expect(selfInvocation(["x"]).command).toBe(process.execPath);
  });
});

describe("resolveContentSourcePath", () => {
  it("uses execPath when running as a single executable application", () => {
    const result = resolveContentSourcePath({ isSea: true, execPath: "/opt/homebrew/Cellar/agent-shim/0.2.3/bin/agent-shim", argv1: "agent-shim" });
    expect(result).toBe("/opt/homebrew/Cellar/agent-shim/0.2.3/bin/agent-shim");
  });

  it("uses argv1 (the shebang-resolved script path) when not a single executable application", () => {
    // execPath here would be the Node interpreter itself, not agent-shim's own content -- useless.
    const result = resolveContentSourcePath({ isSea: false, execPath: "/usr/local/bin/node", argv1: "/usr/local/lib/node_modules/agent-shim/dist/cli.cjs" });
    expect(result).toBe("/usr/local/lib/node_modules/agent-shim/dist/cli.cjs");
  });

  it("falls back to execPath when not a single executable application and argv1 is undefined", () => {
    const result = resolveContentSourcePath({ isSea: false, execPath: "/usr/local/bin/node", argv1: undefined });
    expect(result).toBe("/usr/local/bin/node");
  });
});

// A regular file with no execute bit set (owner/group/other all read-write only).
const NON_EXECUTABLE_MODE = 0o644;
// A regular file with the owner's execute bit set, alongside group/other read+execute.
const EXECUTABLE_MODE = 0o755;
// Read-write for owner/group/other, deliberately with no execute bit at all -- used only in the Windows-branch tests below, where mode bits must be irrelevant to the result.
const MODE_WITHOUT_EXECUTE_BITS = 0o666;

describe("resolveExecutableCandidate", () => {
  it("on POSIX, requires the execute mode bits to be set", () => {
    const modes = new Map([["/usr/bin/agent-shim", NON_EXECUTABLE_MODE]]); // regular file, not executable
    const result = resolveExecutableCandidate("/usr/bin", "agent-shim", {
      platform: "linux",
      pathext: undefined,
      statFileMode: (candidate) => modes.get(candidate),
    });
    expect(result).toBeUndefined();
  });

  it("on POSIX, finds a file whose execute bits are set", () => {
    const modes = new Map([["/usr/bin/agent-shim", EXECUTABLE_MODE]]);
    const result = resolveExecutableCandidate("/usr/bin", "agent-shim", {
      platform: "linux",
      pathext: undefined,
      statFileMode: (candidate) => modes.get(candidate),
    });
    expect(result).toBe("/usr/bin/agent-shim");
  });

  // These use POSIX-style dir/name strings even though they exercise the "platform: win32" branch -- `resolveExecutableCandidate` calls the real `node:path` module internally, which joins/formats paths using whichever platform actually runs the test (POSIX on this machine), independent of the injected `platform` flag (that flag only selects which *branch* of matching logic runs: PATHEXT-based vs POSIX mode-bit-based). Hardcoding backslash-separated expected strings here would silently depend on the host OS actually being Windows to produce a matching join, which this dev machine and most CI runners of this test suite are not.

  it("on Windows, mode bits are irrelevant -- a plain .exe with no execute bits at all must still be found", () => {
    // This is the confirmed real bug: Node's own docs state fs.Stats.mode on Windows only ever exposes owner read/write, never execute -- a POSIX-style (mode & 0o111) check silently rejects every file on Windows, which is exactly why the Scoop shim redirect (a real, explicitly-named .exe) was never found in CI.
    const modes = new Map([[path.join("/scoop/shims", "agent-shim.exe"), MODE_WITHOUT_EXECUTE_BITS]]);
    const result = resolveExecutableCandidate("/scoop/shims", "agent-shim.exe", {
      platform: "win32",
      pathext: ".COM;.EXE;.BAT;.CMD",
      statFileMode: (candidate) => modes.get(candidate),
    });
    expect(result).toBe(path.join("/scoop/shims", "agent-shim.exe"));
  });

  // A real Windows filesystem is case-insensitive, so `statFileMode`'s fake here does a lowercased lookup too -- the implementation appends PATHEXT entries verbatim (".EXE", not ".exe"), which only resolves correctly against a real filesystem or a fake that itself accounts for case-insensitivity, matching Windows' own semantics rather than a Map's exact-case default.
  function caseInsensitiveModes(entries: readonly (readonly [string, number])[]): (candidate: string) => number | undefined {
    const modes = new Map(entries.map(([candidate, mode]) => [candidate.toLowerCase(), mode]));
    return (candidate) => modes.get(candidate.toLowerCase());
  }

  it("on Windows, tries each PATHEXT extension in turn for a bare name with no extension", () => {
    const statFileMode = caseInsensitiveModes([[`${path.join("/bin", "claude")}.exe`, MODE_WITHOUT_EXECUTE_BITS]]);
    const result = resolveExecutableCandidate("/bin", "claude", {
      platform: "win32",
      pathext: ".COM;.EXE;.BAT;.CMD",
      statFileMode,
    });
    expect(result).toBe(`${path.join("/bin", "claude")}.EXE`);
  });

  it("on Windows, stops at the first PATHEXT extension that matches", () => {
    const statFileMode = caseInsensitiveModes([
      [`${path.join("/bin", "claude")}.bat`, MODE_WITHOUT_EXECUTE_BITS],
      [`${path.join("/bin", "claude")}.cmd`, MODE_WITHOUT_EXECUTE_BITS],
    ]);
    const result = resolveExecutableCandidate("/bin", "claude", {
      platform: "win32",
      pathext: ".COM;.EXE;.BAT;.CMD",
      statFileMode,
    });
    expect(result).toBe(`${path.join("/bin", "claude")}.BAT`);
  });

  it("on Windows, falls back to the documented default PATHEXT list when unset", () => {
    const statFileMode = caseInsensitiveModes([[`${path.join("/bin", "claude")}.exe`, MODE_WITHOUT_EXECUTE_BITS]]);
    const result = resolveExecutableCandidate("/bin", "claude", {
      platform: "win32",
      pathext: undefined,
      statFileMode,
    });
    expect(result).toBe(`${path.join("/bin", "claude")}.EXE`);
  });

  it("on Windows, returns undefined when nothing matches any extension", () => {
    const result = resolveExecutableCandidate("/bin", "claude", {
      platform: "win32",
      pathext: ".COM;.EXE;.BAT;.CMD",
      statFileMode: () => undefined,
    });
    expect(result).toBeUndefined();
  });
});

describe("resolveOwnExecutablePath", () => {
  const execPath = "/opt/homebrew/Cellar/agent-shim/0.2.0/bin/agent-shim";
  const cwd = "/Users/runner/work/agent-shim/agent-shim";

  it("falls back to execPath when argv1 is undefined and no PATH-visible entry exists", () => {
    const result = resolveOwnExecutablePath({
      argv1: undefined,
      execPath,
      cwd,
      pathDirs: [],
      findExecutableInDir: () => undefined,
    });
    expect(result).toBe(execPath);
  });

  it("redirects an execPath fallback (argv1 undefined) to a PATH-visible sibling too", () => {
    // It's unconfirmed whether a Windows SEA binary duplicates argv[0] into argv[1] the way the POSIX build does (confirmed via a real macOS/Linux SEA binary) -- if it doesn't, argv1 comes back undefined and this falls through to execPath instead. The same Scoop-style redirect must apply here too, not just to a path-shaped argv1, since execPath's own directory can equally be a Scoop-style off-PATH app directory.
    const offPathExecPath = "/Users/runneradmin/scoop/apps/agent-shim/current/agent-shim";
    const result = resolveOwnExecutablePath({
      argv1: undefined,
      execPath: offPathExecPath,
      cwd,
      pathDirs: ["/Users/runneradmin/scoop/shims"],
      findExecutableInDir: (dir, name) =>
        dir === "/Users/runneradmin/scoop/shims" && name === "agent-shim" ? "/Users/runneradmin/scoop/shims/agent-shim" : undefined,
    });
    expect(result).toBe("/Users/runneradmin/scoop/shims/agent-shim");
  });

  it("resolves an absolute argv1 directly when its directory is itself on PATH", () => {
    const result = resolveOwnExecutablePath({
      argv1: "/opt/homebrew/bin/agent-shim",
      execPath,
      cwd,
      pathDirs: ["/opt/homebrew/bin"],
      findExecutableInDir: () => {
        throw new Error("must not search PATH when the direct candidate's directory is already on PATH");
      },
    });
    expect(result).toBe("/opt/homebrew/bin/agent-shim");
  });

  it("resolves a relative argv1 against cwd when cwd is on PATH", () => {
    const result = resolveOwnExecutablePath({
      argv1: "./agent-shim",
      execPath,
      cwd,
      pathDirs: [cwd],
      findExecutableInDir: () => undefined,
    });
    expect(result).toBe(path.join(cwd, "agent-shim"));
  });

  it("redirects to a separately PATH-visible entry when argv1's own directory isn't on PATH -- the Scoop re-exec case", () => {
    // Scoop's own shim (~/scoop/shims/agent-shim.exe) is a compiled proxy that launches the real target -- living in a versioned app directory Scoop deliberately keeps off PATH -- as a child process, so this process's own argv1 is an absolute path outside every PATH entry. Confirmed against a real Scoop install: without this redirect, `shim enable` placed `claude.exe` next to the real target, in a directory PATH could never see. Expressed with POSIX-style separators here (rather than real Windows backslash paths) purely so the test is meaningful under whichever platform's native `path` module happens to run it -- the separate backslash-detection test above already covers the platform-specific separator character.
    const result = resolveOwnExecutablePath({
      argv1: "/Users/runneradmin/scoop/apps/agent-shim/current/agent-shim.exe",
      execPath,
      cwd: "/Users/runneradmin",
      pathDirs: ["/Users/runneradmin/scoop/shims"],
      findExecutableInDir: (dir, name) =>
        dir === "/Users/runneradmin/scoop/shims" && name === "agent-shim.exe" ? "/Users/runneradmin/scoop/shims/agent-shim.exe" : undefined,
    });
    expect(result).toBe("/Users/runneradmin/scoop/shims/agent-shim.exe");
  });

  it("falls back to the direct candidate when its directory isn't on PATH and no PATH-visible entry exists either -- a fresh, not-yet-installed local build", () => {
    const directCandidate = "/Users/alex/dev/agent-shim/dist/agent-shim-sea";
    const result = resolveOwnExecutablePath({
      argv1: directCandidate,
      execPath,
      cwd: "/Users/alex/dev/agent-shim",
      pathDirs: ["/usr/bin", "/opt/homebrew/bin"],
      findExecutableInDir: () => undefined,
    });
    expect(result).toBe(directCandidate);
  });

  it("searches PATH for a bare argv1 -- the SEA-binary-invoked-via-PATH-lookup case", () => {
    // This is the exact scenario that broke every release-verification job: a SEA binary invoked as a bare command found via PATH (e.g. typing `agent-shim` at a shell prompt) gets argv1 === "agent-shim", with no directory component at all -- confirmed empirically against a real built SEA binary, since Node's own docs only document the direct-invocation case, not this one.
    const pathDirs = ["/usr/bin", "/opt/homebrew/bin", "/other/dir"];
    const result = resolveOwnExecutablePath({
      argv1: "agent-shim",
      execPath,
      cwd,
      pathDirs,
      findExecutableInDir: (dir, name) => (dir === "/opt/homebrew/bin" && name === "agent-shim" ? "/opt/homebrew/bin/agent-shim" : undefined),
    });
    expect(result).toBe("/opt/homebrew/bin/agent-shim");
  });

  it("preserves a PATH-visible symlink rather than resolving through it -- the Homebrew Cellar-symlink case", () => {
    // findExecutableInDir returns whatever PATH-visible entry it found (which may itself be a symlink into a Cellar keg) -- resolveOwnExecutablePath must hand that back verbatim, not realpath it, since callers need the PATH-visible location to place a new file where PATH will actually find it.
    const result = resolveOwnExecutablePath({
      argv1: "agent-shim",
      execPath,
      cwd,
      pathDirs: ["/opt/homebrew/bin"],
      findExecutableInDir: () => "/opt/homebrew/bin/agent-shim",
    });
    expect(result).toBe("/opt/homebrew/bin/agent-shim");
  });

  it("stops at the first PATH directory containing a match", () => {
    const seen: string[] = [];
    resolveOwnExecutablePath({
      argv1: "agent-shim",
      execPath,
      cwd,
      pathDirs: ["/first", "/second", "/third"],
      findExecutableInDir: (dir) => {
        seen.push(dir);
        return dir === "/first" ? "/first/agent-shim" : undefined;
      },
    });
    expect(seen).toEqual(["/first"]);
  });

  it("falls back to execPath when a bare argv1 isn't found anywhere on PATH", () => {
    const result = resolveOwnExecutablePath({
      argv1: "agent-shim",
      execPath,
      cwd,
      pathDirs: ["/usr/bin", "/opt/homebrew/bin"],
      findExecutableInDir: () => undefined,
    });
    expect(result).toBe(execPath);
  });

  it("resolves a Windows-style backslash argv1 as a path, not a bare word", () => {
    const argv1 = "bin\\agent-shim.exe";
    const winCwd = "C:\\Users\\runner\\work";
    const directCandidate = path.resolve(winCwd, argv1);
    const directDir = path.dirname(directCandidate);
    const result = resolveOwnExecutablePath({
      argv1,
      execPath,
      cwd: winCwd,
      pathDirs: [directDir],
      findExecutableInDir: () => {
        throw new Error("must not search PATH when the direct candidate's directory is already on PATH");
      },
    });
    expect(result).toBe(directCandidate);
  });
});

/** An error as the operating system reports one: a message and its `code`. */
class SystemError extends Error {
  constructor(
    message: string,
    readonly code: string,
  ) {
    super(message);
    this.name = "SystemError";
  }
}

describe("realFarmFs durable private writes", () => {
  /** Records, in order, what a durable write does to the disk: flushing a file, renaming it into place, and flushing a directory. */
  function recordDiskCalls(): string[] {
    const events: string[] = [];
    const flush = fs.fsyncSync.bind(fs);
    const rename = fs.renameSync.bind(fs);
    vi.spyOn(fs, "fsyncSync").mockImplementation((descriptor) => {
      events.push(fs.fstatSync(descriptor).isDirectory() ? "flush directory" : "flush file");
      flush(descriptor);
    });
    vi.spyOn(fs, "renameSync").mockImplementation((from, to) => {
      events.push("rename");
      rename(from, to);
    });
    return events;
  }

  let root: string;

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), "durable-fs-"));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    fs.rmSync(root, { recursive: true, force: true });
  });

  it.skipIf(process.platform === "win32")("flushes the file before it is renamed into place and its directory after, in that order, and leaves the same owner-only file", () => {
    const file = path.join(root, "journal.json");
    const events = recordDiskCalls();
    realFarmFs.writeFilePrivate(file, "{}\n", { durable: true });
    expect(events).toEqual(["flush file", "rename", "flush directory"]);
    expect(fs.readFileSync(file, "utf8")).toBe("{}\n");
    expect(fs.statSync(file).mode & PERMISSION_BITS).toBe(OWNER_ONLY_PERMISSIONS);
    expect(fs.readdirSync(root)).toEqual(["journal.json"]);
  });

  it.skipIf(process.platform === "win32")("replaces a file that is already there whole", () => {
    const file = path.join(root, "journal.json");
    fs.writeFileSync(file, "old contents that are longer than the new ones\n");
    realFarmFs.writeFilePrivate(file, "new\n", { durable: true });
    expect(fs.readFileSync(file, "utf8")).toBe("new\n");
  });

  it("does not flush anything for an ordinary private write, which every other caller keeps", () => {
    const events = recordDiskCalls();
    realFarmFs.writeFilePrivate(path.join(root, "plain.json"), "{}\n");
    expect(events).toEqual(["rename"]);
  });

  /** Makes flushing a directory fail with `code`, and flushing a file succeed. */
  function failDirectoryFlush(code: string): void {
    const flush = fs.fsyncSync.bind(fs);
    vi.spyOn(fs, "fsyncSync").mockImplementation((descriptor) => {
      if (fs.fstatSync(descriptor).isDirectory()) {
        throw new SystemError(`${code}: flushing a directory is not possible here`, code);
      }
      flush(descriptor);
    });
  }

  it.skipIf(process.platform === "win32").each(["EINVAL", "ENOTSUP", "EOPNOTSUPP"])("treats %s from flushing the directory as a filesystem that cannot, not as a failed write, and leaves the file in place", (code) => {
    const file = path.join(root, "journal.json");
    failDirectoryFlush(code);
    realFarmFs.writeFilePrivate(file, "{}\n", { durable: true });
    expect(fs.readFileSync(file, "utf8")).toBe("{}\n");
    expect(fs.readdirSync(root)).toEqual(["journal.json"]);
  });

  it.skipIf(process.platform === "win32").each(["EIO", "ENOSPC", "EACCES"])("still fails a durable write when flushing the directory fails with %s, which is a fault and not a missing feature", (code) => {
    failDirectoryFlush(code);
    expect(() => {
      realFarmFs.writeFilePrivate(path.join(root, "journal.json"), "{}\n", { durable: true });
    }).toThrow(code);
  });

  it.skipIf(process.platform === "win32")("does not excuse a failed flush of the file itself, whatever its code", () => {
    vi.spyOn(fs, "fsyncSync").mockImplementation(() => {
      throw new SystemError("EINVAL: not supported", "EINVAL");
    });
    expect(() => {
      realFarmFs.writeFilePrivate(path.join(root, "journal.json"), "{}\n", { durable: true });
    }).toThrow("EINVAL");
    expect(fs.readdirSync(root)).toEqual([]);
  });

  it.skipIf(process.platform === "win32")("reports a flush that fails, leaves no temporary file behind and does not put the file in place", () => {
    const file = path.join(root, "journal.json");
    vi.spyOn(fs, "fsyncSync").mockImplementation(() => {
      throw new Error("input/output error");
    });
    expect(() => {
      realFarmFs.writeFilePrivate(file, "{}\n", { durable: true });
    }).toThrow("input/output error");
    expect(fs.readdirSync(root)).toEqual([]);
  });
});

describe("realFarmFs owner-only writes", () => {
  /** A permissive umask, the common default, which would leave a plainly created file world-readable. */
  const PERMISSIVE_UMASK = 0o022;
  const OWNER_ONLY_DIRECTORY = 0o700;

  it.skipIf(process.platform === "win32")("creates a directory and a file readable only by their owner even under a permissive umask", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "private-fs-"));
    const previousUmask = process.umask(PERMISSIVE_UMASK);
    try {
      const dir = path.join(root, "sessions");
      const file = path.join(dir, "1.json");
      realFarmFs.mkdirPrivate(dir);
      realFarmFs.writeFilePrivate(file, "{}\n");
      expect(fs.statSync(dir).mode & PERMISSION_BITS).toBe(OWNER_ONLY_DIRECTORY);
      expect(fs.statSync(file).mode & PERMISSION_BITS).toBe(OWNER_ONLY_PERMISSIONS);
      expect(fs.readFileSync(file, "utf8")).toBe("{}\n");
      expect(fs.readdirSync(dir)).toEqual(["1.json"]);
    } finally {
      process.umask(previousUmask);
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it.skipIf(process.platform === "win32")("narrows a directory and file that already existed with wider modes", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "private-fs-"));
    try {
      const dir = path.join(root, "sessions");
      const file = path.join(dir, "1.json");
      fs.mkdirSync(dir, { mode: 0o755 });
      fs.writeFileSync(file, "old", { mode: 0o644 });
      realFarmFs.mkdirPrivate(dir);
      realFarmFs.writeFilePrivate(file, "new");
      expect(fs.statSync(dir).mode & PERMISSION_BITS).toBe(OWNER_ONLY_DIRECTORY);
      expect(fs.statSync(file).mode & PERMISSION_BITS).toBe(OWNER_ONLY_PERMISSIONS);
      expect(fs.readFileSync(file, "utf8")).toBe("new");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it("reads at most the given number of trailing bytes from an offset, dropping a line the bound cut through", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "tail-"));
    const contents = "before the attempt\nfirst line of the attempt\nsecond\nthird\n";
    /** A bound as large as the whole file, so nothing is cut. */
    const unbounded = Buffer.byteLength(contents);
    try {
      const file = path.join(root, "headroom.log");
      fs.writeFileSync(file, contents);
      const offset = Buffer.byteLength("before the attempt\n");
      expect(realReadFileTail(file, offset, Buffer.byteLength("second\nthird\n") + 2)).toBe("second\nthird\n");
      expect(realReadFileTail(file, offset, unbounded)).toBe("first line of the attempt\nsecond\nthird\n");
      expect(realFileSize(file)).toBe(Buffer.byteLength(fs.readFileSync(file)));
      expect(realFileSize(path.join(root, "absent.log"))).toBe(0);
      expect(realReadFileTail(path.join(root, "absent.log"), 0, unbounded)).toBe("");
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it("starts a cut tail at a character boundary when the bound lands inside a line with no break and inside a multi-byte character", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "tail-"));
    const twoByteCharacter = "\u00e9";
    const contents = twoByteCharacter.repeat(Buffer.byteLength(twoByteCharacter) * 2 + 1);
    try {
      const file = path.join(root, "headroom.log");
      fs.writeFileSync(file, contents);
      // An odd byte count from the end starts the read on the second byte of a character.
      const cut = realReadFileTail(file, 0, Buffer.byteLength(twoByteCharacter) * 2 + 1);
      expect(cut).toBe(twoByteCharacter.repeat(2));
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  it("removes its temporary sibling and rethrows when the rename into place fails", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "private-fs-"));
    try {
      // A non-empty directory at the target makes the rename fail after the temporary file has been written.
      const target = path.join(root, "state.json");
      fs.mkdirSync(path.join(target, "occupied"), { recursive: true });
      expect(() => {
        realFarmFs.writeFilePrivate(target, "{}\n");
      }).toThrow();
      expect(fs.readdirSync(root)).toEqual(["state.json"]);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});

describe.skipIf(process.platform === "win32")("realRunningAmong", () => {
  /** A `ps` time limit no run under test reaches: a `ps` that exceeds the default limit on a loaded machine reports no states, which makes a zombie count as running, so the zombie case must not depend on how long `ps` takes. */
  const GENEROUS_PS_TIMEOUT_MS = 60_000;

  /** A pid that has exited and been reaped, so nothing holds it. */
  function exitedPid(): number {
    return spawnSync(process.execPath, ["-e", "0"]).pid;
  }

  it("reports the running processes among the pids asked and no others", async () => {
    const gone = exitedPid();
    expect(await realRunningAmong([process.pid, gone])).toEqual(new Set([process.pid]));
  });

  it("answers an empty set for no pids without reading the process table", async () => {
    expect(await realRunningAmong([])).toEqual(new Set());
  });

  it("leaves out a process that has exited but not been reaped", async () => {
    // Observe the grandchild as a zombie without reaping it, so the fixture works where Python does not expose waitid, including macOS.
    const parent = spawn("python3", ["-c", "import os, subprocess, time\nchild = os.fork()\nif child == 0:\n    os._exit(0)\nwhile not subprocess.check_output(['ps', '-o', 'stat=', '-p', str(child)]).strip().startswith(b'Z'):\n    time.sleep(0.01)\nprint(child, flush=True)\ntime.sleep(30)"], { stdio: ["ignore", "pipe", "inherit"] });
    try {
      const zombie = await new Promise<number>((resolve) => {
        parent.stdout.once("data", (chunk: Buffer) => {
          resolve(Number(chunk.toString().trim()));
        });
      });
      expect(await realRunningAmong([parent.pid ?? 0, zombie], GENEROUS_PS_TIMEOUT_MS)).toEqual(new Set([parent.pid]));
    } finally {
      parent.kill();
    }
  });
});

describe("realAsyncCredentialPort.runCommand", () => {
  const NODE = process.execPath;
  /** A time limit no run under test reaches; a case that does reach it has failed. */
  const GENEROUS_TIMEOUT_MS = 60_000;
  /** A limit for a command that never exits on its own: it only has to pass once the process has started. */
  const SHORT_TIMEOUT_MS = 200;
  const run = async (script: string, options: { readonly timeoutMs?: number } = {}) =>
    await realAsyncCredentialPort.runCommand([NODE, "-e", script], { timeoutMs: options.timeoutMs ?? GENEROUS_TIMEOUT_MS, interactive: false });

  it("reports the exit status and captured output of a command", async () => {
    expect(await run("process.stdout.write('tok\\n')")).toEqual({ status: 0, stdout: "tok\n", stderr: "", timedOut: false });
    expect(await run("process.stderr.write('denied'); process.exit(3)")).toEqual({ status: 3, stdout: "", stderr: "denied", timedOut: false });
  });

  it("gives the command no standard input, so one that reads it sees the end at once", async () => {
    const result = await run("process.stdin.on('data', () => {}); process.stdin.on('end', () => process.stdout.write('eof'))", { timeoutMs: GENEROUS_TIMEOUT_MS });
    expect(result).toMatchObject({ status: 0, stdout: "eof", timedOut: false });
  });

  it("ends a command that outlives its timeout and says so", async () => {
    const result = await run("setInterval(() => {}, 1000)", { timeoutMs: SHORT_TIMEOUT_MS });
    expect(result).toEqual({ status: null, stdout: "", stderr: "", timedOut: true });
  });

  it("reports a program that cannot be started as its error, with no status", async () => {
    const result = await realAsyncCredentialPort.runCommand(["agent-shim-no-such-program-x"], { timeoutMs: GENEROUS_TIMEOUT_MS, interactive: false });
    expect(result.status).toBeNull();
    expect(result.timedOut).toBe(false);
    expect(result.stderr).toMatch(/ENOENT/);
  });

  it("answers as the synchronous port does for the same command", async () => {
    const argv = [NODE, "-e", "process.stdout.write('same'); process.stderr.write('also'); process.exit(2)"] as const;
    const options = { timeoutMs: GENEROUS_TIMEOUT_MS, interactive: false };
    expect(await realAsyncCredentialPort.runCommand(argv, options)).toEqual(realCredentialPort.runCommand(argv, options));
  });
});
