import { describe, expect, it } from "vitest";

import { buildLayoutPaths } from "../paths";
import { createFakeFarmFs } from "../test-helpers";
import { enterProcessRole, BlockingInEventLoopError } from "../processRole";
import { realSleepSync } from "../realPorts";
import { FRONTDOOR_START_TIMEOUT_MS, ensureFrontDoor, FrontDoorStartError, restartFrontDoor, startFrontDoor } from "./ensure";
import type { ListenerVerdict } from "./probe";
import { FRONT_DOOR_HANDOVER_PROTOCOL, FRONT_DOOR_PROTOCOL, writeFrontDoorSession, writeFrontDoorState } from "./state";

const paths = buildLayoutPaths("/home/testuser/.agent-shim");

const SUPERVISOR_PID = 500;
/** A stand-in capability: front-door registry records carry one per launch. */
const SESSION_TOKEN = "test-capability";
const OTHER_LAUNCHER_PID = 777;
const LAUNCHER_PID = 42;
const PORT = 4100;
const CONNECT_PORT = 4200;
/** A supervisor pid that is dead in every test that names it, distinct from the live fake's SUPERVISOR_PID. */
const DEAD_SUPERVISOR_PID = 999;
/** A second door that is alive in the test that names it, serving launches of its own. */
const OTHER_DOOR_PID = 888;
/** The successor a door that hands its listeners over starts for itself, on the same port. */
const HANDOVER_SUCCESSOR_PID = 502;
/** Polls before a lazily-written ready state appears, so the waiting path is exercised rather than the first-poll hit. */
const SLEEPS_BEFORE_READY = 2;
/** A launcher pid holding a start lock in the dead-holder test, distinct from every live fake. */
const DEAD_LOCK_HOLDER = 12345;
/** A port held by something that cannot present agent-shim's certificate. */
const HOSTILE_PORT = 4666;
/** The pid and port a replacement supervisor comes up on after the recorded one was distrusted. */
const REPLACEMENT_PID = 501;
const REPLACEMENT_PORT = 4101;
/** Probes a busy door misses before it answers: past two full rounds of the launcher's three probes, so the wait outlasts a round rather than being settled by the first. */
const MISSED_PROBES_BEFORE_ANSWER = 7;
/** The bring-up timeout the implementation documents, asserted so the waiting path really ran its course. */
const START_TIMEOUT_MS = 30_000;

/**
 * The fake world `ensureFrontDoor` runs against: a fake filesystem, a clock that only advances when the code sleeps, a live-pid set, and a `spawnSupervisor` that records itself and can simulate the freshly spawned supervisor writing a ready state (immediately, or lazily on a later poll via `onSleep`).
 */
function makeWorld(options: { readonly spawnWritesReadyState?: boolean; readonly spawnedPid?: number; readonly spawnedPort?: number; readonly transientProbeFailures?: number } = {}) {
  const fs = createFakeFarmFs({});
  let clock = 0;
  let onSleep: (() => void) | undefined;
  const alive = new Set<number>([SUPERVISOR_PID, process.pid, OTHER_LAUNCHER_PID]);
  const spawns: number[] = [];
  const stops: number[] = [];
  const kills: number[] = [];
  /** Every line a launcher appended to the door's log, and every signal it then sent, in the order they happened: the order is the contract, since the log line must exist before the signal does. */
  const events: string[] = [];
  /** Pids that ignore a stop request, the way a door whose event loop is blocked never runs its signal handler. */
  const ignoresStop = new Set<number>();
  /** Pids that answer a stop request by draining: they release their addresses and stop naming themselves as the owner at once, and stay running. */
  const drainsOnStop = new Set<number>();
  /** Pids that answer a handover request by starting a successor that records itself as the owner on the same port, and stay running to drain. */
  const handsOver = new Set<number>();
  /** Pids whose handover fails, so they drain the ordinary way: they stop naming themselves as the owner and stay running. Any other pid ignores the request, the way a door whose event loop is blocked does. */
  const failsHandover = new Set<number>();
  /** Ports whose listener authenticates; every other port fails the probe, the way a listener without a leaf from agent-shim's CA does. */
  const authentic = new Set<number>([PORT]);
  const probed: number[] = [];
  /** Pids whose command line is this tool's front-door supervisor, as opposed to an unrelated process that reuses the recorded pid. */
  const ownSupervisors = new Set<number>();
  /** Probes of an authentic port that still fail before it answers, the way a busy door misses the probe's deadline. */
  let transientProbeFailures = options.transientProbeFailures ?? 0;
  const spawnedPid = options.spawnedPid ?? SUPERVISOR_PID;
  const spawnedPort = options.spawnedPort ?? PORT;

  const world = {
    fs,
    alive,
    spawns,
    stops,
    kills,
    events,
    ignoresStop,
    drainsOnStop,
    handsOver,
    failsHandover,
    authentic,
    probed,
    ownSupervisors,
    clock: () => clock,
    set onSleep(hook: (() => void) | undefined) {
      onSleep = hook;
    },
    /** The state a serving supervisor records; `protocol` is the current one unless a test names another, with `null` meaning the field is absent, as in state written before it existed. */
    writeReadyState(port = PORT, pid = SUPERVISOR_PID, protocol: number | null = FRONT_DOOR_PROTOCOL): void {
      writeFrontDoorState(fs, paths.frontdoorStateFile, {
        ...(protocol === null ? {} : { protocol }),
        supervisorPid: pid,
        port,
        lastPort: port,
        connectPort: CONNECT_PORT,
        lastConnectPort: CONNECT_PORT,
      });
    },
    /** What the recorded session file for a launcher holds, so a test can read the launch's token back. */
    sessionToken(pid: number): string | undefined {
      const raw = fs.readFileUtf8(`${paths.frontdoorSessionsDir}/${String(pid)}.json`);
      if (raw === undefined) {
        return undefined;
      }
      const parsed: unknown = JSON.parse(raw);
      return typeof parsed === "object" && parsed !== null && "token" in parsed ? String((parsed as { readonly token: unknown }).token) : undefined;
    },
    ports: {
      fs,
      isRunning: (pid: number) => alive.has(pid),
      now: () => clock,
      sleep: (ms: number) => {
        clock += ms;
        if (onSleep !== undefined) {
          onSleep();
        }
      },
      spawnSupervisor: () => {
        spawns.push(spawnedPid);
        alive.add(spawnedPid);
        if (options.spawnWritesReadyState !== false) {
          world.writeReadyState(spawnedPort, spawnedPid);
        }
        return spawnedPid;
      },
      recordReplacement: (line: string) => {
        events.push(`log ${line}`);
      },
      stopSupervisor: (pid: number) => {
        events.push(`SIGTERM ${String(pid)}`);
        stops.push(pid);
        if (drainsOnStop.has(pid)) {
          writeFrontDoorState(fs, paths.frontdoorStateFile, { lastPort: PORT, lastConnectPort: CONNECT_PORT });
        } else if (!ignoresStop.has(pid)) {
          alive.delete(pid);
        }
      },
      killSupervisor: (pid: number) => {
        events.push(`SIGKILL ${String(pid)}`);
        kills.push(pid);
        alive.delete(pid);
      },
      requestHandover: (pid: number) => {
        events.push(`SIGUSR2 ${String(pid)}`);
        if (handsOver.has(pid)) {
          alive.add(HANDOVER_SUCCESSOR_PID);
          world.writeReadyState(PORT, HANDOVER_SUCCESSOR_PID);
        } else if (failsHandover.has(pid)) {
          writeFrontDoorState(fs, paths.frontdoorStateFile, { lastPort: PORT, lastConnectPort: CONNECT_PORT });
        }
      },
      isFrontDoorSupervisor: (pid: number) => ownSupervisors.has(pid),
      verifyListener: (port: number): ListenerVerdict => {
        probed.push(port);
        if (authentic.has(port) && transientProbeFailures > 0) {
          transientProbeFailures -= 1;
          return { ok: false, reason: "the probe did not finish within the deadline" };
        }
        return authentic.has(port) ? { ok: true } : { ok: false, reason: "SELF_SIGNED_CERT_IN_CHAIN: self-signed certificate in certificate chain" };
      },
    },
  };
  return world;
}

describe("ensureFrontDoor", () => {
  it("returns the supervisor that serves the registered launch", () => {
    const world = makeWorld();
    world.writeReadyState();
    expect(ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toMatchObject({ supervisorPid: SUPERVISOR_PID });
  });

  it("spawns the supervisor when nothing is serving and waits for its ready state, then registers the session", () => {
    const world = makeWorld();
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(ensured.port).toBe(PORT);
    expect(ensured.connectPort).toBe(CONNECT_PORT);
    expect(ensured.token).toMatch(/^[0-9a-f-]{36}$/);
    expect(world.spawns).toHaveLength(1);
    expect(world.fs.readFileUtf8(`${paths.frontdoorSessionsDir}/${String(LAUNCHER_PID)}.json`)).toBeDefined();
  });

  it("waits for a supervisor it spawned whose ready state appears on a later poll", () => {
    const world = makeWorld({ spawnWritesReadyState: false });
    let sleeps = 0;
    world.onSleep = () => {
      sleeps += 1;
      if (sleeps === SLEEPS_BEFORE_READY) {
        world.writeReadyState();
      }
    };
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(ensured.port).toBe(PORT);
    expect(ensured.connectPort).toBe(CONNECT_PORT);
    expect(ensured.token).toMatch(/^[0-9a-f-]{36}$/);
    expect(world.sessionToken(LAUNCHER_PID)).toBe(ensured.token);
    expect(sleeps).toBeGreaterThanOrEqual(SLEEPS_BEFORE_READY);
  });

  it("joins an already-serving front door without spawning anything", () => {
    const world = makeWorld();
    world.writeReadyState();
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(ensured.port).toBe(PORT);
    expect(ensured.connectPort).toBe(CONNECT_PORT);
    expect(ensured.token).toMatch(/^[0-9a-f-]{36}$/);
    expect(world.sessionToken(LAUNCHER_PID)).toBe(ensured.token);
    expect(world.spawns).toHaveLength(0);
  });

  it("replaces a door from before the protocol field, stopping it only after its listener authenticated, and the replacement comes up on the same port", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, null);
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.stops).toEqual([SUPERVISOR_PID]);
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
    expect(world.probed[0]).toBe(PORT);
    expect(ensured.port).toBe(PORT);
    expect(world.sessionToken(LAUNCHER_PID)).toBe(ensured.token);
  });

  it("replaces a door whose recorded protocol is lower than the launcher's", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL - 1);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.stops).toEqual([SUPERVISOR_PID]);
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
  });

  it("replaces a protocol 6 door that cannot publish catalogue generations", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID });
    const protocolBeforeCatalogueGenerations = 6;
    world.writeReadyState(PORT, SUPERVISOR_PID, protocolBeforeCatalogueGenerations);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
  });

  it("replaces a door of the protocol before catalogues recorded the settings they were fetched under, which stores lists this launcher would take as another server's", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID });
    const protocolBeforeSettingsDigest = 8;
    expect(protocolBeforeSettingsDigest).toBeLessThan(FRONT_DOOR_PROTOCOL);
    world.writeReadyState(PORT, SUPERVISOR_PID, protocolBeforeSettingsDigest);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.stops).toEqual([SUPERVISOR_PID]);
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
  });

  it("replaces a door of the current protocol when asked to, once, and the replacement comes up on the same port", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports, replace: "restart-command" });
    expect(world.stops).toEqual([SUPERVISOR_PID]);
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
    expect(ensured.port).toBe(PORT);
  });

  it("does not stop a door whose listener did not authenticate even when asked to replace it", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: REPLACEMENT_PORT });
    world.authentic.add(REPLACEMENT_PORT);
    world.writeReadyState(HOSTILE_PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports, replace: "restart-command" });
    expect(world.stops).toEqual([]);
  });

  it("joins a door of the same or a newer protocol without stopping it, so an older launcher never downgrades a newer door", () => {
    for (const protocol of [FRONT_DOOR_PROTOCOL, FRONT_DOOR_PROTOCOL + 1]) {
      const world = makeWorld();
      world.writeReadyState(PORT, SUPERVISOR_PID, protocol);
      ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
      expect(world.stops).toEqual([]);
      expect(world.spawns).toEqual([]);
    }
  });

  it("never stops a process whose listener did not authenticate, however old its recorded protocol", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: REPLACEMENT_PORT });
    world.authentic.add(REPLACEMENT_PORT);
    world.writeReadyState(HOSTILE_PORT, SUPERVISOR_PID, null);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.stops).toEqual([]);
  });

  it("fails loudly when an older door survives being asked and being killed", () => {
    const world = makeWorld();
    world.writeReadyState(PORT, SUPERVISOR_PID, null);
    world.ports.stopSupervisor = (pid: number) => {
      world.stops.push(pid);
    };
    world.ports.killSupervisor = (pid: number) => {
      world.kills.push(pid);
    };
    expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(/asked to be replaced and did not exit/);
  });

  it("keeps the live door when its listener misses a probe or two and then answers, spawning nothing and stopping nothing", () => {
    const world = makeWorld({ transientProbeFailures: 2 });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.spawns).toEqual([]);
    expect(world.stops).toEqual([]);
    expect(ensured.port).toBe(PORT);
  });

  it("stops this tool's own supervisor whose listener stays unreachable and brings the replacement up on the same port, rather than leaving two doors", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT, transientProbeFailures: Number.MAX_SAFE_INTEGER });
    world.ownSupervisors.add(SUPERVISOR_PID);
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    world.ports.spawnSupervisor = () => {
      world.spawns.push(REPLACEMENT_PID);
      world.alive.add(REPLACEMENT_PID);
      world.writeReadyState(PORT, REPLACEMENT_PID);
      return REPLACEMENT_PID;
    };
    // The replacement's listener answers; only the wedged predecessor's does not.
    const realVerify = world.ports.verifyListener;
    world.ports.verifyListener = (port) => (world.spawns.length > 0 ? { ok: true } : realVerify(port));
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.stops).toEqual([SUPERVISOR_PID]);
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
    expect(ensured.port).toBe(PORT);
  });

  describe("a door that fails its probe while sessions are registered against it", () => {
    /** The door misses every probe for the whole launch, with one live session of another launcher registered against it. */
    function busyDoorWorld(session: { readonly supervisorPid?: number }) {
      const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT, transientProbeFailures: Number.MAX_SAFE_INTEGER });
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: OTHER_LAUNCHER_PID, startedAt: 0, token: SESSION_TOKEN, ...session });
      return world;
    }

    it("is never stopped or replaced, and the launch reports that it was left alone", () => {
      const world = busyDoorWorld({ supervisorPid: SUPERVISOR_PID });
      const attempt = (): unknown => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
      expect(attempt).toThrow(FrontDoorStartError);
      expect(attempt).toThrow(/1 live session\(s\) are using it.*agent-shim frontdoor restart/);
      expect(world.stops).toEqual([]);
      expect(world.spawns).toEqual([]);
      expect(world.sessionToken(LAUNCHER_PID)).toBeUndefined();
    });

    it("is left alone when the session record predates the recorded door, since it cannot say which door it uses", () => {
      const world = busyDoorWorld({});
      expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(FrontDoorStartError);
      expect(world.stops).toEqual([]);
      expect(world.spawns).toEqual([]);
    });

    it("still serves the launch once it answers within the wait", () => {
      const world = makeWorld({ transientProbeFailures: MISSED_PROBES_BEFORE_ANSWER });
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: OTHER_LAUNCHER_PID, startedAt: 0, token: SESSION_TOKEN, supervisorPid: SUPERVISOR_PID });
      const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
      expect(ensured.port).toBe(PORT);
      expect(world.stops).toEqual([]);
      expect(world.spawns).toEqual([]);
    });

    it("is left alone when the only live launch was recorded against an earlier door that has since exited, since the replacement serves it on the same addresses", () => {
      const world = busyDoorWorld({ supervisorPid: DEAD_SUPERVISOR_PID });
      expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(/1 live session\(s\) are using it/);
      expect(world.stops).toEqual([]);
      expect(world.spawns).toEqual([]);
    });

    it("is retired when the only sessions registered belong to another door that is still running or to launches that have ended", () => {
      const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT, transientProbeFailures: Number.MAX_SAFE_INTEGER });
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.alive.add(OTHER_DOOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: OTHER_LAUNCHER_PID, startedAt: 0, token: SESSION_TOKEN, supervisorPid: OTHER_DOOR_PID });
      writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: DEAD_LOCK_HOLDER, startedAt: 0, token: SESSION_TOKEN, supervisorPid: SUPERVISOR_PID });
      world.ports.spawnSupervisor = () => {
        world.spawns.push(REPLACEMENT_PID);
        world.alive.add(REPLACEMENT_PID);
        world.writeReadyState(PORT, REPLACEMENT_PID);
        return REPLACEMENT_PID;
      };
      const realVerify = world.ports.verifyListener;
      world.ports.verifyListener = (port) => (world.spawns.length > 0 ? { ok: true } : realVerify(port));
      ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
      expect(world.stops).toEqual([SUPERVISOR_PID]);
      expect(world.spawns).toEqual([REPLACEMENT_PID]);
    });
  });

  describe("inside the front door's process role", () => {
    it("fails at the first wait instead of blocking when a launch has to wait on some other door", () => {
      const world = makeWorld({ spawnWritesReadyState: false });
      world.ports.sleep = realSleepSync;
      const leave = enterProcessRole("frontdoor-supervisor");
      try {
        expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(BlockingInEventLoopError);
      } finally {
        leave();
      }
    });

    it("still serves a launch planned inside its own door through the shortcut, which waits on nothing", () => {
      const world = makeWorld();
      world.ports.sleep = realSleepSync;
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      const leave = enterProcessRole("frontdoor-supervisor");
      try {
        expect(ensureFrontDoor({ paths, launcherPid: SUPERVISOR_PID, ports: world.ports })).toMatchObject({ port: PORT });
      } finally {
        leave();
      }
    });
  });

  describe("a launch planned inside the serving door itself", () => {
    it("returns the door's own addresses and registers the launch without probing, spawning or stopping anything", () => {
      const world = makeWorld({ transientProbeFailures: Number.MAX_SAFE_INTEGER });
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      const ensured = ensureFrontDoor({ paths, launcherPid: SUPERVISOR_PID, ports: world.ports });
      expect(ensured).toMatchObject({ port: PORT, connectPort: CONNECT_PORT });
      expect(world.probed).toEqual([]);
      expect(world.spawns).toEqual([]);
      expect(world.stops).toEqual([]);
      expect(world.sessionToken(SUPERVISOR_PID)).toBe(ensured.token);
    });

    it("does not take the shortcut when the equal pid is not a front door supervisor, such as a pid reused by an ordinary launcher", () => {
      const world = makeWorld({ transientProbeFailures: Number.MAX_SAFE_INTEGER });
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      expect(() => ensureFrontDoor({ paths, launcherPid: SUPERVISOR_PID, ports: world.ports })).toThrow(FrontDoorStartError);
      expect(world.probed.length).toBeGreaterThan(0);
      expect(world.sessionToken(SUPERVISOR_PID)).toBeUndefined();
    });

    it("still replaces itself when asked to, since a restart is the one launch that must act on its own door", () => {
      const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      world.authentic.add(PORT);
      world.ports.spawnSupervisor = () => {
        world.spawns.push(REPLACEMENT_PID);
        world.alive.add(REPLACEMENT_PID);
        world.writeReadyState(PORT, REPLACEMENT_PID);
        return REPLACEMENT_PID;
      };
      const result = restartFrontDoor({ paths, pid: SUPERVISOR_PID, reason: "restart-command", ports: world.ports });
      expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
      expect(world.stops).toEqual([SUPERVISOR_PID]);
    });
  });

  describe("an explicit replace of a door that is not answering", () => {
    function wedgedDoorWorld() {
      const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT, transientProbeFailures: Number.MAX_SAFE_INTEGER });
      world.ownSupervisors.add(SUPERVISOR_PID);
      world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
      writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: OTHER_LAUNCHER_PID, startedAt: 0, token: SESSION_TOKEN, supervisorPid: SUPERVISOR_PID });
      world.ports.spawnSupervisor = () => {
        world.spawns.push(REPLACEMENT_PID);
        world.alive.add(REPLACEMENT_PID);
        world.writeReadyState(PORT, REPLACEMENT_PID);
        return REPLACEMENT_PID;
      };
      const realVerify = world.ports.verifyListener;
      world.ports.verifyListener = (port) => (world.spawns.length > 0 ? { ok: true } : realVerify(port));
      return world;
    }

    it("retires it although live sessions are registered, because the deliberate restart is what a busy-door refusal points at", () => {
      const world = wedgedDoorWorld();
      const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
      expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
      expect(world.stops).toEqual([SUPERVISOR_PID]);
      expect(world.kills).toEqual([]);
    });

    it("kills a door that ignores the stop request once its grace has passed, since a blocked event loop never runs the handler", () => {
      const world = wedgedDoorWorld();
      world.ignoresStop.add(SUPERVISOR_PID);
      const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
      expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
      expect(world.stops).toEqual([SUPERVISOR_PID]);
      expect(world.kills).toEqual([SUPERVISOR_PID]);
    });

    it("leaves the door alone for an ordinary launch, which only waits on it", () => {
      const world = wedgedDoorWorld();
      expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(FrontDoorStartError);
      expect(world.stops).toEqual([]);
      expect(world.kills).toEqual([]);
    });
  });

  it("spawns a replacement supervisor when the recorded one is dead, the crash-recovery path every frozen base URL depends on", () => {
    const world = makeWorld();
    writeFrontDoorState(world.fs, paths.frontdoorStateFile, { supervisorPid: DEAD_SUPERVISOR_PID, port: PORT, lastPort: PORT, connectPort: CONNECT_PORT, lastConnectPort: CONNECT_PORT });
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(ensured.port).toBe(PORT);
    expect(ensured.connectPort).toBe(CONNECT_PORT);
    expect(ensured.token).toMatch(/^[0-9a-f-]{36}$/);
    expect(world.sessionToken(LAUNCHER_PID)).toBe(ensured.token);
    expect(world.spawns).toHaveLength(1);
  });

  it("waits on another launcher's start lock while its holder lives, and takes over a dead holder's lock", () => {
    const world = makeWorld({ spawnWritesReadyState: false });
    world.fs.mkdirp(paths.frontdoorDir);
    world.fs.writeFileExclusive(paths.frontdoorLockFile, `${JSON.stringify({ pid: OTHER_LAUNCHER_PID, at: 0 })}\n`);
    let sleeps = 0;
    world.onSleep = () => {
      sleeps += 1;
      if (sleeps === SLEEPS_BEFORE_READY) {
        // The holder's supervisor has served by now: the lock is gone and the ready state is in place.
        world.fs.removeRecursive(paths.frontdoorLockFile);
        world.writeReadyState();
      }
    };
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(ensured.port).toBe(PORT);
    expect(ensured.connectPort).toBe(CONNECT_PORT);
    expect(ensured.token).toMatch(/^[0-9a-f-]{36}$/);
    expect(world.sessionToken(LAUNCHER_PID)).toBe(ensured.token);
    expect(world.spawns).toHaveLength(0);

    // A dead holder's lock is litter, not a wait: the next ensure clears it and spawns.
    const litterWorld = makeWorld({ spawnWritesReadyState: false });
    litterWorld.fs.mkdirp(paths.frontdoorDir);
    litterWorld.fs.writeFileExclusive(paths.frontdoorLockFile, `${JSON.stringify({ pid: DEAD_LOCK_HOLDER, at: 0 })}\n`);
    litterWorld.alive.delete(DEAD_LOCK_HOLDER);
    litterWorld.onSleep = () => {
      litterWorld.writeReadyState();
    };
    expect(ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: litterWorld.ports }).port).toBe(PORT);
    expect(litterWorld.spawns).toHaveLength(1);
  });

  it("refuses immediately when a live supervisor has recorded a fatal error", () => {
    const world = makeWorld();
    // The fatal state replaces a ready one: a live supervisor that is not serving and has recorded why.
    world.writeReadyState();
    writeFrontDoorState(world.fs, paths.frontdoorStateFile, { supervisorPid: SUPERVISOR_PID, lastPort: PORT, lastConnectPort: CONNECT_PORT, lastError: "gave up" });
    expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(FrontDoorStartError);
    expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow("gave up");
    // The command line's error reporter adds the `agent-shim:` prefix, so the message must not carry its own.
    expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(/^the front door reported a fatal error/);
  });

  it("times out naming the daemon log when the front door never becomes ready", () => {
    const world = makeWorld({ spawnWritesReadyState: false });
    expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(FrontDoorStartError);
    expect(() => ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports })).toThrow(paths.frontdoorLogPath);
    expect(world.clock()).toBeGreaterThanOrEqual(START_TIMEOUT_MS);
  });

  it("registers a session for a launcher joining a door another launcher already holds", () => {
    const world = makeWorld();
    world.writeReadyState();
    writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: OTHER_LAUNCHER_PID, startedAt: 0, token: SESSION_TOKEN });
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.fs.readFileUtf8(`${paths.frontdoorSessionsDir}/${String(LAUNCHER_PID)}.json`)).toBeDefined();
    expect(world.fs.readFileUtf8(`${paths.frontdoorSessionsDir}/${String(OTHER_LAUNCHER_PID)}.json`)).toBeDefined();
  });

  it("authenticates the listener before registering anything, and never probes with the launch's capability", () => {
    const world = makeWorld();
    world.writeReadyState();
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.probed).toEqual([PORT]);
    expect(ensured.port).toBe(PORT);
  });

  it("refuses a listener whose certificate does not validate when the supervisor it spawned serves it: no session, no port, the reason and the log named", () => {
    const world = makeWorld({ spawnedPort: HOSTILE_PORT });
    let thrown: unknown;
    try {
      ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    } catch (error) {
      thrown = error;
    }
    expect(thrown).toBeInstanceOf(FrontDoorStartError);
    expect(String(thrown)).toContain(`127.0.0.1:${String(HOSTILE_PORT)}`);
    expect(String(thrown)).toContain("SELF_SIGNED_CERT_IN_CHAIN");
    expect(String(thrown)).toContain(paths.frontdoorLogPath);
    expect(world.fs.readFileUtf8(`${paths.frontdoorSessionsDir}/${String(LAUNCHER_PID)}.json`)).toBeUndefined();
  });

  it("distrusts a recorded live pid whose listener fails authentication and brings up a verified replacement instead", () => {
    // A reused pid (or a hostile process) holds the state's port: the pid is alive, but nothing on that port presents agent-shim's certificate.
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: REPLACEMENT_PORT });
    world.authentic.delete(PORT);
    world.authentic.add(REPLACEMENT_PORT);
    world.writeReadyState(PORT, SUPERVISOR_PID);
    const ensured = ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
    expect(ensured.port).toBe(REPLACEMENT_PORT);
    // The recorded port is probed repeatedly before it is believed, and the replacement's port once.
    expect(world.probed.slice(0, -1).length).toBeGreaterThan(1);
    expect(world.probed.slice(0, -1).every((probedPort) => probedPort === PORT)).toBe(true);
    expect(world.probed.at(-1)).toBe(REPLACEMENT_PORT);
    expect(world.sessionToken(LAUNCHER_PID)).toBe(ensured.token);
  });

  it("restarts a serving door in place: the old one is stopped, the replacement serves the same port, and the restart leaves no registry entry of its own", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
    expect(world.stops).toEqual([SUPERVISOR_PID]);
    expect(world.sessionToken(LAUNCHER_PID)).toBeUndefined();
  });

  it("starts nothing when no door is serving", () => {
    const world = makeWorld();
    expect(restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports })).toEqual({ action: "not-running" });
    expect(world.spawns).toEqual([]);
    expect(world.stops).toEqual([]);
  });
});

describe("startFrontDoor", () => {
  it("starts a fresh door when none is serving, the gap restartFrontDoor leaves on purpose", () => {
    const world = makeWorld({ spawnedPid: SUPERVISOR_PID, spawnedPort: PORT });
    const result = startFrontDoor({ paths, pid: LAUNCHER_PID, ports: world.ports });
    expect(result).toEqual({ action: "started", pid: SUPERVISOR_PID });
    expect(world.spawns.length).toBeGreaterThan(0);
    expect(world.sessionToken(LAUNCHER_PID)).toBeUndefined();
  });

  it("attaches to an existing, healthy door rather than starting a second one", () => {
    const world = makeWorld();
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    const result = startFrontDoor({ paths, pid: LAUNCHER_PID, ports: world.ports });
    expect(result).toEqual({ action: "already-running", pid: SUPERVISOR_PID });
    expect(world.spawns).toEqual([]);
  });
});

describe("naming the cause of a door's exit in the door's own log", () => {
  const launcherLine = (reason: string, signal: string, extra: string): string =>
    `log launcher ${String(LAUNCHER_PID)}: replacing front door; reason=${reason} signal=${signal} door=${String(SUPERVISOR_PID)} ${extra}`;

  it("records a restart command before the door is signalled", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(world.events).toEqual([launcherLine("restart-command", "SIGTERM", `doorProtocol=${String(FRONT_DOOR_PROTOCOL)} launcherProtocol=${String(FRONT_DOOR_PROTOCOL)} liveSessions=0`), `SIGTERM ${String(SUPERVISOR_PID)}`]);
  });

  it("tells the restart a binary update makes from one a person asked for", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "update-restart", ports: world.ports });
    expect(world.events[0]).toContain("reason=update-restart");
  });

  it("records an older protocol with both protocols and the sessions the replacement cuts off", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID });
    world.writeReadyState(PORT, SUPERVISOR_PID, null);
    writeFrontDoorSession(world.fs, paths.frontdoorSessionsDir, { pid: OTHER_LAUNCHER_PID, startedAt: 0, token: SESSION_TOKEN, supervisorPid: SUPERVISOR_PID });
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.events).toEqual([launcherLine("protocol-older", "SIGTERM", `doorProtocol=0 launcherProtocol=${String(FRONT_DOOR_PROTOCOL)} liveSessions=1`), `SIGTERM ${String(SUPERVISOR_PID)}`]);
  });

  it("records a door retired because it stopped answering while nothing was registered against it", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT, transientProbeFailures: Number.MAX_SAFE_INTEGER });
    world.ownSupervisors.add(SUPERVISOR_PID);
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    world.ports.spawnSupervisor = () => {
      world.alive.add(REPLACEMENT_PID);
      world.writeReadyState(PORT, REPLACEMENT_PID);
      return REPLACEMENT_PID;
    };
    const realVerify = world.ports.verifyListener;
    world.ports.verifyListener = (port) => (world.alive.has(REPLACEMENT_PID) ? { ok: true } : realVerify(port));
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.events[0]).toContain("reason=probe-failed-idle");
    expect(world.events[1]).toBe(`SIGTERM ${String(SUPERVISOR_PID)}`);
  });

  it("records the escalation to SIGKILL as its own line before the kill", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.ownSupervisors.add(SUPERVISOR_PID);
    // From before the handover protocol, so the restart takes the stop-and-start path whose escalation this covers.
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_HANDOVER_PROTOCOL - 1);
    world.ignoresStop.add(SUPERVISOR_PID);
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(world.events.map((event) => (event.startsWith("log") ? "log" : event))).toEqual(["log", `SIGTERM ${String(SUPERVISOR_PID)}`, "log", `SIGKILL ${String(SUPERVISOR_PID)}`]);
    expect(world.events[0]).toContain("signal=SIGTERM");
    expect(world.events[2]).toContain("signal=SIGKILL");
  });

  it("records nothing when it joins a door instead of replacing it", () => {
    const world = makeWorld();
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(world.events).toEqual([]);
  });
});

describe("replacing a door that drains", () => {
  it("proceeds as soon as the door has released its addresses, and neither waits for it to exit nor kills it", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    world.drainsOnStop.add(SUPERVISOR_PID);
    const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
    expect(world.kills).toEqual([]);
    expect(world.alive.has(SUPERVISOR_PID)).toBe(true);
  });

  it("still kills a door that neither exits nor releases its addresses within the grace period", () => {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    world.ignoresStop.add(SUPERVISOR_PID);
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(world.kills).toEqual([SUPERVISOR_PID]);
  });
});

describe("replacing a door that hands its listeners over", () => {
  /** A serving door of the current protocol whose process is this tool's own supervisor: the one a requested replacement asks to hand over. */
  function handoverWorld() {
    const world = makeWorld({ spawnedPid: REPLACEMENT_PID, spawnedPort: PORT });
    world.ownSupervisors.add(SUPERVISOR_PID);
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL);
    return world;
  }
  const signalsSent = (world: ReturnType<typeof makeWorld>): readonly string[] => world.events.filter((event) => !event.startsWith("log"));

  it("asks the door to hand over instead of stopping it, records why first, and joins the successor the door started without starting one itself", () => {
    const world = handoverWorld();
    world.handsOver.add(SUPERVISOR_PID);
    const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: HANDOVER_SUCCESSOR_PID });
    expect(world.events).toEqual([
      `log launcher ${String(LAUNCHER_PID)}: replacing front door; reason=restart-command signal=SIGUSR2 door=${String(SUPERVISOR_PID)} doorProtocol=${String(FRONT_DOOR_PROTOCOL)} launcherProtocol=${String(FRONT_DOOR_PROTOCOL)} liveSessions=0`,
      `SIGUSR2 ${String(SUPERVISOR_PID)}`,
    ]);
    expect(world.spawns).toEqual([]);
    expect(world.stops).toEqual([]);
    expect(world.sessionToken(LAUNCHER_PID)).toBeUndefined();
  });

  it("hands over for the restart a binary update makes too", () => {
    const world = handoverWorld();
    world.handsOver.add(SUPERVISOR_PID);
    expect(restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "update-restart", ports: world.ports })).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: HANDOVER_SUCCESSOR_PID });
  });

  it("starts the successor the ordinary way when the door's handover fails and it drains instead", () => {
    const world = handoverWorld();
    world.failsHandover.add(SUPERVISOR_PID);
    const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
    expect(world.spawns).toEqual([REPLACEMENT_PID]);
    expect(signalsSent(world)).toEqual([`SIGUSR2 ${String(SUPERVISOR_PID)}`]);
  });

  it("stops a door that never acts on the request once the door's own handover budget and the exit grace have passed, and the launch still completes", () => {
    const world = handoverWorld();
    const result = restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(result).toEqual({ action: "restarted", previousPid: SUPERVISOR_PID, pid: REPLACEMENT_PID });
    expect(signalsSent(world)).toEqual([`SIGUSR2 ${String(SUPERVISOR_PID)}`, `SIGTERM ${String(SUPERVISOR_PID)}`]);
    // The stop came only after the door had had its whole budget to hand over or fall back by itself.
    expect(world.clock()).toBeGreaterThanOrEqual(FRONTDOOR_START_TIMEOUT_MS);
  });

  it("stops a door from before the handover protocol the ordinary way, since the request would end it outright", () => {
    const world = handoverWorld();
    world.handsOver.add(SUPERVISOR_PID);
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_HANDOVER_PROTOCOL - 1);
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(signalsSent(world)).toEqual([`SIGTERM ${String(SUPERVISOR_PID)}`]);
  });

  it("stops a door whose process is not confirmed as this tool's supervisor the ordinary way, since only that process handles the request", () => {
    const world = handoverWorld();
    world.handsOver.add(SUPERVISOR_PID);
    world.ownSupervisors.delete(SUPERVISOR_PID);
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: world.ports });
    expect(signalsSent(world)).toEqual([`SIGTERM ${String(SUPERVISOR_PID)}`]);
  });

  it("stops the door the ordinary way where the platform cannot deliver the request", () => {
    const world = handoverWorld();
    world.handsOver.add(SUPERVISOR_PID);
    const { requestHandover, ...withoutHandover } = world.ports;
    expect(requestHandover).toBeDefined();
    restartFrontDoor({ paths, pid: LAUNCHER_PID, reason: "restart-command", ports: withoutHandover });
    expect(signalsSent(world)).toEqual([`SIGTERM ${String(SUPERVISOR_PID)}`]);
  });

  it("never asks a door to hand over for a launch that finds an older protocol, which keeps the stop-and-start path", () => {
    const world = handoverWorld();
    world.handsOver.add(SUPERVISOR_PID);
    world.writeReadyState(PORT, SUPERVISOR_PID, FRONT_DOOR_PROTOCOL - 1);
    ensureFrontDoor({ paths, launcherPid: LAUNCHER_PID, ports: world.ports });
    expect(signalsSent(world)).toEqual([`SIGTERM ${String(SUPERVISOR_PID)}`]);
  });
});
