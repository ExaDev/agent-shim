import { describe, expect, it } from "vitest";

import { prepareLaunch, type PrepareLaunchParams } from "./launcher";
import { captureExitCode, createFakeFarmFs, discovered, fakeCredentials, fakeFarm, fakeFrontDoorPort, fakeFs, fakeLog, fakeProc, paths } from "./test-helpers";

const identityFile = (name: string): string => `${paths.identitiesDir}/${name}/identity.json`;

/** Every way a launch refuses once it holds something, as the launch that reaches it. */
const REFUSALS: readonly { readonly name: string; readonly argv: readonly string[]; readonly env?: Readonly<Record<string, string>>; readonly files?: Readonly<Record<string, unknown>>; readonly frontdoor?: false }[] = [
  { name: "an identity that does not exist", argv: ["@ghost"] },
  { name: "a Codex identity", argv: ["@work"], files: { [identityFile("work")]: { name: "work", agent: "codex", allowAmbientCredential: false } } },
  { name: "a configuration profile that does not exist", argv: ["@work", "--config-profile", "missing"] },
  { name: "a provider that does not exist", argv: ["@work", "--provider", "missing"] },
  { name: "an identity credential with no token", argv: ["@work"], files: { [identityFile("work")]: { name: "work", allowAmbientCredential: false, credential: { sources: [{ op: "op://vault/item/token" }], target: "oauthToken" } } } },
  { name: "an ambient credential", argv: ["@work"], env: { ANTHROPIC_API_KEY: "placeholder" } },
  { name: "a routed launch with no front door wired", argv: ["@work", "--headroom"], frontdoor: false },
];

/** What is still on disk at the moment `proc.exit` is called. That moment, not the state after the call, is what counts: the real `process.exit` never unwinds a `finally` block, where a fake that throws does. */
function heldAtExit(refusal: (typeof REFUSALS)[number]): { readonly namesLock: boolean; readonly launchRecords: number } {
  const farmFs = createFakeFarmFs();
  let held: { readonly namesLock: boolean; readonly launchRecords: number } | undefined;
  const proc = fakeProc(refusal.env ?? {}, refusal.argv);
  const params: PrepareLaunchParams = {
    paths,
    fs: fakeFs({ ...refusal.files }),
    proc: {
      ...proc,
      exit: (code) => {
        held = { namesLock: farmFs.lstat(`${paths.root}/.identity-names.lock`) !== undefined, launchRecords: farmFs.lstat(paths.launchesDir) === undefined ? 0 : farmFs.readdir(paths.launchesDir).length };
        return proc.exit(code);
      },
    },
    log: fakeLog(),
    resolveClaudeBinary: () => discovered,
    farm: fakeFarm(farmFs),
    credentials: fakeCredentials({ command: { status: 1, stdout: "" } }),
    ...(refusal.frontdoor === false ? {} : { frontdoor: fakeFrontDoorPort() }),
  };
  captureExitCode(() => {
    prepareLaunch(params);
  });
  if (held === undefined) {
    throw new Error("the launch never called proc.exit");
  }
  return held;
}

describe("a refused launch", () => {
  it.each(REFUSALS)("leaves no names lock or launch record behind when refused for $name", (refusal) => {
    expect(heldAtExit(refusal)).toEqual({ namesLock: false, launchRecords: 0 });
  });
});
