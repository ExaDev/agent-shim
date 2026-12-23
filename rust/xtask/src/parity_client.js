// The `claude` a parity scenario finds. It reports its arguments and environment, records each call under the scenario's root, and ends as `FAKE_CLIENT_EXIT` or `FAKE_CLIENT_SIGNAL` say. CommonJS, since the file it is written to has no extension.
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");

const args = process.argv.slice(2);
const env = process.env;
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
  for (const name of Object.keys(env).filter((name) => !HARNESS.has(name)).sort()) {
    console.log(`env ${name}=${JSON.stringify(shown(name))}`);
  }
}

if (env.FAKE_CLIENT_SIGNAL) {
  process.kill(process.pid, env.FAKE_CLIENT_SIGNAL);
  setInterval(() => {}, 1000);
} else {
  process.exitCode = Number(env.FAKE_CLIENT_EXIT ?? 0);
}
