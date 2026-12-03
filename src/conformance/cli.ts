import { CommanderError, type Command } from "commander";

import { buildLayoutPaths } from "../paths";
import packageJson from "../../package.json";
import { buildProgram } from "../program";
import { fakeCommandDeps } from "../test-helpers";
import { text } from "./args";
import type { CaseTable } from "../../conformance/runner/run.mjs";

/** The column width commander wraps help to when output is not a terminal, fixed so a recording does not depend on the terminal that ran it. */
const HELP_COLUMNS = 80;

/** What the commands wrote while a recording ran, in order. */
interface Written {
  readonly out: string[];
  readonly err: string[];
}

/** Gives `command` and every command beneath it an output that is captured in `written`, at a fixed width and without colour. */
function capture(command: Command, written: Readonly<Written>): void {
  command.configureOutput({
    writeOut: (chunk) => {
      written.out.push(chunk);
    },
    writeErr: (chunk) => {
      written.err.push(chunk);
    },
    getOutHelpWidth: () => HELP_COLUMNS,
    getErrHelpWidth: () => HELP_COLUMNS,
    getOutHasColors: () => false,
    getErrHasColors: () => false,
  });
  for (const child of command.commands) {
    capture(child, written);
  }
}

/** What stands for the program's version in a recording, since the version changes with every release and a case must not. */
const VERSION_PLACEHOLDER = "<version>";

/** Parses `args` (the arguments after the program name) over the real command tree. Help, version and usage failures all stop commander before any command runs, so nothing is executed; the result is what commander printed and the exit status it chose. `run` is the one command that gets as far as its action, which hands its arguments to the launcher: those are `forwarded`, and `null` when commander stopped first. */
function parseOnly(args: readonly string[]): { stdout: string; stderr: string; code: number; forwarded: readonly string[] | null } {
  const written: Written = { out: [], err: [] };
  const launches: (readonly string[])[] = [];
  const program = buildProgram({
    ...fakeCommandDeps(buildLayoutPaths("/agent-shim-corpus-root")),
    runClaude: async (forwardedArgs) => {
      launches.push(forwardedArgs);
      await Promise.resolve();
    },
  });
  capture(program, written);
  let code = 0;
  try {
    program.parse([...args], { from: "user" });
  } catch (error) {
    if (!(error instanceof CommanderError)) {
      throw error;
    }
    code = error.exitCode;
  }
  const forwarded = launches[0] ?? null;
  if (forwarded === null && code === 0 && written.out.length === 0) {
    throw new Error(`parsing ${JSON.stringify(args)} ended without commander stopping or \`run\` forwarding`);
  }
  return { stdout: written.out.join("").replaceAll(packageJson.version, VERSION_PLACEHOLDER), stderr: written.err.join(""), code, forwarded };
}

/** The functions that read what the command line prints before any command runs (help, version and usage errors), by the name a `function` case gives. */
export const cliTable: CaseTable = {
  commandHelp: (...args) => parseOnly([...args.map(text), "--help"]),
  commandUsage: (...args) => parseOnly(args.map(text)),
};
