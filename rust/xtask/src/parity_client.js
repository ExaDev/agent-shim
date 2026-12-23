// The `claude` or `codex` a parity scenario finds. It reports its arguments and environment, records each call under the scenario's root, and ends as `FAKE_CLIENT_EXIT` or `FAKE_CLIENT_SIGNAL` say. It takes its modules from `process`, which works however Node reads a file with no extension, as the one this is written to has none.
const fs = process.getBuiltinModule("node:fs");
const path = process.getBuiltinModule("node:path");
const crypto = process.getBuiltinModule("node:crypto");

const args = process.argv.slice(2);
const env = process.env;
const KEEP_ALIVE_MS = 1000;
fs.appendFileSync(path.join(env.HOME, "..", "client-calls.log"), `${JSON.stringify(args)}\n`);

// What only one side of a comparison has: the switch that turns the native commands on, what the hand-over to the TypeScript adds, and what the shell script standing in for its executable exports.
const HARNESS = new Set(["AGENT_SHIM_NATIVE", "AGENT_SHIM_ENTRY", "AGENT_SHIM_INVOKED_AS", "AGENT_SHIM_TS_EXECUTABLE", "PWD", "OLDPWD", "SHLVL", "_"]);

// The marker vouches for values by digest, which differs between two runs for a value drawn at random, so what is reported is whether each digest matches.
function marker(value) {
  return Object.entries(JSON.parse(value))
    .map(([name, recorded]) => {
      if (name.endsWith(",appended")) return `${name}=${recorded}`;
      const [variable, header] = name.split(":");
      const held = header === undefined ? env[variable] : env[variable]?.split("\n").find((line) => line.toLowerCase().startsWith(`${header}:`))?.slice(header.length + 1).trim();
      return `${name} ${held !== undefined && crypto.createHash("sha256").update(held).digest("hex") === recorded ? "matches" : "does not match"}`;
    })
    .join("; ");
}

function shown(name) {
  if (name === "AGENT_SHIM_LAUNCHER_PID") return env[name] === String(process.ppid) ? "<parent>" : "<another process>";
  if (name === "AGENT_SHIM_INJECTED") return marker(env[name]);
  return env[name];
}

if (args[0] === "--version") {
  console.log("2.0.0 (Claude Code)");
} else {
  console.log(`argv ${JSON.stringify(args)}`);
  for (const name of Object.keys(env).filter((key) => !HARNESS.has(key)).sort()) {
    console.log(`env ${name}=${JSON.stringify(shown(name))}`);
  }
}

if (env.FAKE_CLIENT_SIGNAL) {
  process.kill(process.pid, env.FAKE_CLIENT_SIGNAL);
  // Holds the process open until the signal above ends it.
  setInterval(() => undefined, KEEP_ALIVE_MS);
} else {
  process.exitCode = Number(env.FAKE_CLIENT_EXIT ?? 0);
}
