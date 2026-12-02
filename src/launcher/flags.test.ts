import { describe, expect, it } from "vitest";

import { InvalidEnvBoolError } from "../cli/envBool";
import { buildArgv, buildEnv, buildFlagArgs, resolveLaunchFlags, sessionNameFromArgs, type ResolvedProvider } from "./flags";

describe("resolveLaunchFlags", () => {
  it("defaults skipPermissions, remoteControl and headroom to off and trackUsage to on when nothing sets them", () => {
    expect(resolveLaunchFlags({ env: {} })).toEqual({ skipPermissions: false, remoteControl: false, headroom: false, trackUsage: true, pause: false, explain: false, delayMs: 0, proxyBypass: [] });
  });

  it("turns skipPermissions on via the AGENT_SHIM_SKIP_PERMISSIONS=1 escape hatch", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_SKIP_PERMISSIONS: "1" } })).toEqual({
      skipPermissions: true,
      remoteControl: false,
      headroom: false,
      trackUsage: true,
      pause: false,
      explain: false,
      delayMs: 0,
      proxyBypass: [],
    });
  });

  it("turns remoteControl on via the AGENT_SHIM_REMOTE_CONTROL=1 escape hatch", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_REMOTE_CONTROL: "1" } })).toEqual({
      skipPermissions: false,
      remoteControl: true,
      headroom: false,
      trackUsage: true,
      pause: false,
      explain: false,
      delayMs: 0,
      proxyBypass: [],
    });
  });

  it("treats an empty env value as unset", () => {
    expect(
      resolveLaunchFlags({ env: { AGENT_SHIM_SKIP_PERMISSIONS: "", AGENT_SHIM_REMOTE_CONTROL: "0" } }),
    ).toEqual({ skipPermissions: false, remoteControl: false, headroom: false, trackUsage: true, pause: false, explain: false, delayMs: 0, proxyBypass: [] });
  });

  it("honours a cascade value once one is supplied, independent of the env escape hatch", () => {
    expect(resolveLaunchFlags({ env: {}, cascade: { skipPermissions: true, remoteControl: true } })).toEqual({
      skipPermissions: true,
      remoteControl: true,
      headroom: false,
      trackUsage: true,
      pause: false,
      explain: false,
      delayMs: 0,
      proxyBypass: [],
    });
  });

  it("combines settings from different sources independently, each setting decided on its own", () => {
    expect(
      resolveLaunchFlags({ env: { AGENT_SHIM_REMOTE_CONTROL: "1" }, cascade: { skipPermissions: true } }),
    ).toEqual({ skipPermissions: true, remoteControl: true, headroom: false, trackUsage: true, pause: false, explain: false, delayMs: 0, proxyBypass: [] });
  });

  it.each(["skipPermissions", "remoteControl", "headroom", "trackUsage"] as const)(
    "lets the %s flag outrank both its env variable and the cascade",
    (key) => {
      const variable = { skipPermissions: "AGENT_SHIM_SKIP_PERMISSIONS", remoteControl: "AGENT_SHIM_REMOTE_CONTROL", headroom: "AGENT_SHIM_HEADROOM", trackUsage: "AGENT_SHIM_TRACK_USAGE" }[key];
      expect(resolveLaunchFlags({ env: { [variable]: "1" }, flags: { [key]: false } })[key]).toBe(false);
      expect(resolveLaunchFlags({ env: {}, cascade: { [key]: true }, flags: { [key]: false } })[key]).toBe(false);
      expect(resolveLaunchFlags({ env: {}, cascade: { [key]: false }, flags: { [key]: true } })[key]).toBe(true);
      expect(resolveLaunchFlags({ env: { [variable]: "0" }, flags: { [key]: true } })[key]).toBe(true);
    },
  );

  it.each(["skipPermissions", "remoteControl", "headroom", "trackUsage"] as const)(
    "lets the %s env variable outrank the cascade in both directions",
    (key) => {
      const variable = { skipPermissions: "AGENT_SHIM_SKIP_PERMISSIONS", remoteControl: "AGENT_SHIM_REMOTE_CONTROL", headroom: "AGENT_SHIM_HEADROOM", trackUsage: "AGENT_SHIM_TRACK_USAGE" }[key];
      expect(resolveLaunchFlags({ env: { [variable]: "0" }, cascade: { [key]: true } })[key]).toBe(false);
      expect(resolveLaunchFlags({ env: { [variable]: "false" }, cascade: { [key]: true } })[key]).toBe(false);
      expect(resolveLaunchFlags({ env: { [variable]: "true" }, cascade: { [key]: false } })[key]).toBe(true);
    },
  );

  it("parses env booleans like CLI booleans and refuses anything else", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_SKIP_PERMISSIONS: "true" } }).skipPermissions).toBe(true);
    expect(() => resolveLaunchFlags({ env: { AGENT_SHIM_SKIP_PERMISSIONS: "yes" } })).toThrow(InvalidEnvBoolError);
  });

  it("keeps the env escape hatch over the cascade for headroom when no flag was given", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_HEADROOM: "1" }, cascade: { headroom: false } }).headroom).toBe(true);
    expect(resolveLaunchFlags({ env: {}, cascade: { headroom: true } }).headroom).toBe(true);
    expect(resolveLaunchFlags({ env: {}, cascade: { headroom: false } }).headroom).toBe(false);
  });

  it("turns headroom on via the AGENT_SHIM_HEADROOM=1 escape hatch", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_HEADROOM: "1" } })).toEqual({
      skipPermissions: false,
      remoteControl: false,
      headroom: true,
      trackUsage: true,
      pause: false,
      explain: false,
      delayMs: 0,
      proxyBypass: [],
    });
  });

  it("defaults trackUsage to on, so every launch engages the front door, independent of headroom", () => {
    expect(resolveLaunchFlags({ env: {} })).toMatchObject({ trackUsage: true, headroom: false });
    expect(resolveLaunchFlags({ env: {}, cascade: { headroom: true } })).toMatchObject({ trackUsage: true, headroom: true });
    expect(resolveLaunchFlags({ env: {}, cascade: { headroom: false } })).toMatchObject({ trackUsage: true, headroom: false });
  });

  it("turns trackUsage off through a flag, its env variable or the cascade, each independent of headroom", () => {
    expect(resolveLaunchFlags({ env: {}, flags: { trackUsage: false } })).toMatchObject({ trackUsage: false, headroom: false });
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_TRACK_USAGE: "0" } })).toMatchObject({ trackUsage: false, headroom: false });
    expect(resolveLaunchFlags({ env: {}, cascade: { trackUsage: false } })).toMatchObject({ trackUsage: false, headroom: false });
    expect(resolveLaunchFlags({ env: {}, cascade: { trackUsage: false, headroom: true } })).toMatchObject({ trackUsage: false, headroom: true });
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_HEADROOM: "1", AGENT_SHIM_TRACK_USAGE: "0" } })).toMatchObject({ trackUsage: false, headroom: true });
  });

  it("resolves headroom from a cascade value and ORs it with the escape hatch", () => {
    expect(resolveLaunchFlags({ env: {}, cascade: { headroom: true } }).headroom).toBe(true);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_HEADROOM: "0" }, cascade: { headroom: false } }).headroom).toBe(false);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_HEADROOM: "1" }, cascade: { headroom: false } }).headroom).toBe(true);
  });
});

const FIVE_SECONDS_MS = 5000;
const TWO_SECONDS_MS = 2000;
const HALF_SECOND_MS = 500;

describe("resolveLaunchFlags explain", () => {
  it("defaults to off and resolves from the flag, then the environment, then the cascade", () => {
    expect(resolveLaunchFlags({ env: {} }).explain).toBe(false);
    expect(resolveLaunchFlags({ env: {}, cascade: { explain: true } }).explain).toBe(true);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_EXPLAIN: "0" }, cascade: { explain: true } }).explain).toBe(false);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_EXPLAIN: "0" }, cascade: { explain: true }, flags: { explain: true } }).explain).toBe(true);
  });
});

describe("resolveLaunchFlags pause and delay", () => {
  it("defaults to no pause and no delay", () => {
    expect(resolveLaunchFlags({ env: {} })).toMatchObject({ pause: false, explain: false, delayMs: 0, proxyBypass: [] });
  });

  it("resolves pause from the flag, then the environment, then the cascade", () => {
    expect(resolveLaunchFlags({ env: {}, cascade: { pause: true } }).pause).toBe(true);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_PAUSE: "0" }, cascade: { pause: true } }).pause).toBe(false);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_PAUSE: "0" }, cascade: { pause: true }, flags: { pause: true } }).pause).toBe(true);
  });

  it("resolves the delay in milliseconds from the flag, then the environment, then the cascade", () => {
    expect(resolveLaunchFlags({ env: {}, cascade: { delay: "5s" } }).delayMs).toBe(FIVE_SECONDS_MS);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_DELAY: "2s" }, cascade: { delay: "5s" } }).delayMs).toBe(TWO_SECONDS_MS);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_DELAY: "2s" }, cascade: { delay: "5s" }, flags: { delay: "500ms" } }).delayMs).toBe(HALF_SECOND_MS);
  });

  it("treats an empty AGENT_SHIM_DELAY as unset", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_DELAY: "" }, cascade: { delay: "5s" } }).delayMs).toBe(FIVE_SECONDS_MS);
  });

  it("refuses a delay from the command line or the environment that is not a duration, naming where it came from", () => {
    expect(() => resolveLaunchFlags({ env: {}, flags: { delay: "soon" } })).toThrow("--delay");
    expect(() => resolveLaunchFlags({ env: { AGENT_SHIM_DELAY: "5" } })).toThrow("AGENT_SHIM_DELAY");
  });
});

describe("buildFlagArgs", () => {
  it("emits nothing when both flags are off", () => {
    expect(buildFlagArgs({ skipPermissions: false, remoteControl: false })).toEqual([]);
  });

  it("emits --dangerously-skip-permissions when skipPermissions is on", () => {
    expect(buildFlagArgs({ skipPermissions: true, remoteControl: false })).toEqual([
      "--dangerously-skip-permissions",
    ]);
  });

  it("emits --remote-control= with a literal trailing equals and empty value, never bare --remote-control", () => {
    const args = buildFlagArgs({ skipPermissions: false, remoteControl: true });
    expect(args).toEqual(["--remote-control="]);
    expect(args).not.toContain("--remote-control");
  });

  it("emits both flags, skip-permissions before remote-control, matching the legacy script's own order", () => {
    expect(buildFlagArgs({ skipPermissions: true, remoteControl: true })).toEqual([
      "--dangerously-skip-permissions",
      "--remote-control=",
    ]);
  });
});

describe("remote control session title", () => {
  it("carries the session name as the --remote-control value so claude.ai titles the session with it", () => {
    expect(buildFlagArgs({ skipPermissions: false, remoteControl: true }, "demo")).toEqual(["--remote-control=demo"]);
  });

  it("keeps the name out of the flags when remote control is off", () => {
    expect(buildFlagArgs({ skipPermissions: false, remoteControl: false }, "demo")).toEqual([]);
  });

  it.each([
    [["--name", "demo"], "demo"],
    [["--name=demo"], "demo"],
    [["-n", "demo"], "demo"],
    [["--resume", "abc", "--name", "first", "-n", "second"], "second"],
    [["--name", ""], undefined],
    [["--verbose"], undefined],
    [["--", "--name", "demo"], undefined],
  ])("reads the session name from %j", (args, expected) => {
    expect(sessionNameFromArgs(args)).toBe(expected);
  });
});

describe("buildArgv", () => {
  it("orders tool flags, then extra flags, then passthrough args", () => {
    expect(
      buildArgv({
        toolFlags: ["--dangerously-skip-permissions", "--remote-control="],
        extraFlags: ["--continue", "continue"],
        passthrough: ["--verbose"],
      }),
    ).toEqual(["--dangerously-skip-permissions", "--remote-control=", "--continue", "continue", "--verbose"]);
  });

  it("puts extra flags before a positional passthrough prompt — the cpl/mp/zpl shape (--print then a trailing prompt)", () => {
    expect(
      buildArgv({ toolFlags: [], extraFlags: ["--print"], passthrough: ["/loop continue"] }),
    ).toEqual(["--print", "/loop continue"]);
  });

  it("returns an empty argv when nothing is present anywhere", () => {
    expect(buildArgv({ toolFlags: [], extraFlags: [], passthrough: [] })).toEqual([]);
  });
});

describe("buildEnv", () => {
  const baseEnv = { PATH: "/usr/bin", HOME: "/home/testuser" };

  it("points the tier model settings at the models block's tier pointers for a session that routes by name, and leaves a tier without a pointer on the provider's own table", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false, tierModels: { opus: "fast", haiku: "family:glm-5-1" },
      baseEnv: { ...baseEnv, ANTHROPIC_DEFAULT_SONNET_MODEL: "kept", ANTHROPIC_DEFAULT_OPUS_MODEL: "replaced" },
      configDirEscapeHatch: true,
      identitiesDir: "/home/testuser/.agent-shim/identities",
    });
    expect(env.ANTHROPIC_DEFAULT_OPUS_MODEL).toBe("fast");
    expect(env.ANTHROPIC_DEFAULT_HAIKU_MODEL).toBe("family:glm-5-1");
    expect(env.ANTHROPIC_DEFAULT_SONNET_MODEL).toBe("kept");
  });

  it("applies the tier pointers whatever the session, since the door resolves names on every session", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false, tierModels: { opus: "fast" },
      baseEnv: { ...baseEnv, ANTHROPIC_DEFAULT_OPUS_MODEL: "kept" },
      configDirEscapeHatch: true,
      identitiesDir: "/home/testuser/.agent-shim/identities",
    });
    expect(env.ANTHROPIC_DEFAULT_OPUS_MODEL).toBe("fast");
  });

  it("leaves the environment unchanged when the CLAUDE_CONFIG_DIR escape hatch applied", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv: { ...baseEnv, CLAUDE_CONFIG_DIR: "/somewhere/else" },
      configDirEscapeHatch: true,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
    });
    expect(env.CLAUDE_CONFIG_DIR).toBe("/somewhere/else");
  });

  it("leaves the environment unchanged when no identity was resolved at all", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv,
      configDirEscapeHatch: false,
      identitiesDir: "/home/testuser/.agent-shim/identities",
    });
    expect(env).toEqual(baseEnv);
    expect(env.CLAUDE_CONFIG_DIR).toBeUndefined();
  });

  it("sets CLAUDE_CONFIG_DIR to the resolved identity's own directory otherwise", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv,
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
    });
    expect(env.CLAUDE_CONFIG_DIR).toBe("/home/testuser/.agent-shim/identities/work");
    expect(env.PATH).toBe("/usr/bin");
  });

  it("never strips CLAUDE_EXTRA_FLAGS from the child environment", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv: { ...baseEnv, CLAUDE_EXTRA_FLAGS: "--continue continue" },
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
    });
    expect(env.CLAUDE_EXTRA_FLAGS).toBe("--continue continue");
  });

  const identitiesDir = "/home/testuser/.agent-shim/identities";

  /** A resolved provider as the launcher hands it to buildEnv: its definition and a credential resolved to `token` under `target`. */
  function resolvedProvider(
    overrides: Readonly<{ name?: string; displayName?: string; baseUrl?: string; env?: Record<string, string>; target?: "bearer" | "apiKey"; token?: string }> = {},
  ): ResolvedProvider {
    const target = overrides.target ?? "bearer";
    const baseUrl = overrides.baseUrl ?? "https://api.z.ai/api/anthropic";
    return {
      name: overrides.name ?? "z",
      definition: {
        displayName: overrides.displayName ?? "GLM",
        baseUrl,
        credential: { sources: [{ env: "Z_API_TOKEN" }], target },
        ...(overrides.env === undefined ? {} : { env: overrides.env }),
      },
      credential: { target, token: overrides.token ?? "tok-from-z", source: { env: "Z_API_TOKEN" }, warnings: [] },
    };
  }

  it("applies a resolved provider on top of the identity's CLAUDE_CONFIG_DIR", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false, baseEnv, configDirEscapeHatch: false, identityId: "work", identitiesDir, provider: resolvedProvider() });
    expect(env.CLAUDE_CONFIG_DIR).toBe("/home/testuser/.agent-shim/identities/work");
    // The child keeps the OAuth shape: no base URL (it believes it talks to api.anthropic.com through the door's CONNECT surface), and what it presents is a placeholder, never the provider's own token (the door attaches that at its route).
    expect(env.ANTHROPIC_BASE_URL).toBeUndefined();
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("agent-shim-provider-session");
    expect(env.AGENT_SHIM_PROVIDER).toBe("GLM");
  });

  it("carries no credential variable for a provider session with Remote Control on, which needs Claude Code's OAuth mode", () => {
    const env = buildEnv({ sessionId: "session-test", baseEnv: { ...baseEnv, ANTHROPIC_AUTH_TOKEN: "tok-ambient" }, configDirEscapeHatch: false, identityId: "work", identitiesDir, provider: resolvedProvider(), remoteControl: true });
    expect(env.ANTHROPIC_AUTH_TOKEN).toBeUndefined();
    expect(env.ANTHROPIC_API_KEY).toBeUndefined();
    expect(env.CLAUDE_CODE_OAUTH_TOKEN).toBeUndefined();
  });

  it("never hands a provider session the provider's own token as what it presents", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false, baseEnv, configDirEscapeHatch: false, identityId: "work", identitiesDir, provider: resolvedProvider({ token: "tok-the-provider-secret" }) });
    expect(JSON.stringify(env)).not.toContain("tok-the-provider-secret");
  });

  it("applies a resolved provider even when no identity was resolved, since it selects an endpoint, not a login", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false, baseEnv, configDirEscapeHatch: false, identitiesDir, provider: resolvedProvider() });
    expect(env.CLAUDE_CONFIG_DIR).toBeUndefined();
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("agent-shim-provider-session");
  });

  it("replaces every ambient credential variable for a provider session, so the child presents the placeholder and no other credential", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv: { ...baseEnv, ANTHROPIC_AUTH_TOKEN: "tok-ambient", ANTHROPIC_API_KEY: "sk-ambient", CLAUDE_CODE_OAUTH_TOKEN: "oauth-ambient" },
      configDirEscapeHatch: false,
      identitiesDir,
      provider: resolvedProvider(),
    });
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("agent-shim-provider-session");
    expect(env.ANTHROPIC_API_KEY).toBeUndefined();
    expect(env.CLAUDE_CODE_OAUTH_TOKEN).toBeUndefined();
  });

  it("gives an apiKey-target provider's session the same placeholder, in the bearer variable: the door attaches the key whatever the target", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv: { ...baseEnv, ANTHROPIC_AUTH_TOKEN: "sk-ambient-bearer", ANTHROPIC_API_KEY: "sk-ambient-key" },
      configDirEscapeHatch: false,
      identitiesDir,
      provider: resolvedProvider({ baseUrl: "https://api.anthropic.com", target: "apiKey", token: "sk-ant-REDACTED" }),
    });
    expect(env.ANTHROPIC_API_KEY).toBeUndefined();
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("agent-shim-provider-session");
    expect(env.ANTHROPIC_BASE_URL).toBeUndefined();
  });

  it("exports an identity's own credential as its target when no provider was selected", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv: { ...baseEnv, ANTHROPIC_API_KEY: "sk-ambient" },
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir,
      identityCredential: { target: "oauthToken", token: "oauth-work", source: { op: "op://v/work/token" }, warnings: [] },
    });
    expect(env.CLAUDE_CODE_OAUTH_TOKEN).toBe("oauth-work");
    expect(env.ANTHROPIC_API_KEY).toBeUndefined();
    expect(env.ANTHROPIC_BASE_URL).toBeUndefined();
  });

  it("never applies an identity's credential alongside a provider's, whose credential authenticates against its endpoint", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv,
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir,
      provider: resolvedProvider(),
      identityCredential: { target: "oauthToken", token: "oauth-work", source: { op: "op://v/work/token" }, warnings: [] },
    });
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("agent-shim-provider-session");
    expect(env.CLAUDE_CODE_OAUTH_TOKEN).toBeUndefined();
  });

  it("lands every entry of the provider's own env verbatim in the child environment", () => {
    const env = buildEnv({ sessionId: "session-test", remoteControl: false,
      baseEnv,
      configDirEscapeHatch: false,
      identitiesDir,
      provider: resolvedProvider({ env: { ANTHROPIC_MODEL: "glm-4.6", API_TIMEOUT_MS: "600000" } }),
    });
    expect(env.ANTHROPIC_MODEL).toBe("glm-4.6");
    expect(env.API_TIMEOUT_MS).toBe("600000");
  });

  it("routes a provider session through the door's CONNECT surface exactly like an OAuth one: no base URL, the proxy carrying the capability, the CA bundle trusted, and the provider named in the session headers", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv,
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
      provider: resolvedProvider(),
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/home/testuser/.agent-shim/frontdoor/ca/bundles/0123abcd.pem", sessionToken: "launch-token-for-tests" },
      headroom: { socketPath: "/home/testuser/.agent-shim/headroom/run/8123.sock", projectId: "/home/testuser/work/repo" },
    });
    expect(env.ANTHROPIC_BASE_URL).toBeUndefined();
    expect(env.HTTPS_PROXY).toBe("http://agent-shim:launch-token-for-tests@127.0.0.1:4200");
    expect(env.NO_PROXY).toBe("127.0.0.1,localhost,::1");
    expect(env.no_proxy).toBe("127.0.0.1,localhost,::1");
    expect(env.NODE_EXTRA_CA_CERTS).toBe("/home/testuser/.agent-shim/frontdoor/ca/bundles/0123abcd.pem");
    expect(env.ANTHROPIC_AUTH_TOKEN).toBe("agent-shim-provider-session");
    expect(env.ANTHROPIC_CUSTOM_HEADERS).toBe("x-agent-shim-identity: work\nx-agent-shim-session: session-test\nx-agent-shim-auth: launch-token-for-tests\nx-agent-shim-provider: z\nx-agent-shim-headroom: 1\nx-headroom-project-id: /home/testuser/work/repo");
  });

  it("asks every door-routed child for Claude Code's request-class header, whatever the parent set, and a child the door does not route for nothing", () => {
    const routed = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
      baseEnv: { ...baseEnv, CLAUDE_CODE_GATEWAY_HINT_HEADERS: "0" },
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/home/testuser/.agent-shim/frontdoor/ca/ca.pem", sessionToken: "launch-token-for-tests" },
    });
    expect(routed.CLAUDE_CODE_GATEWAY_HINT_HEADERS).toBe("1");
    const direct = buildEnv({ sessionId: "session-test", remoteControl: false, baseEnv, configDirEscapeHatch: false, identityId: "work", identitiesDir: "/home/testuser/.agent-shim/identities" });
    expect(direct.CLAUDE_CODE_GATEWAY_HINT_HEADERS).toBeUndefined();
  });

  it("replaces a proxy inherited from the parent with the door's own for a provider session, since the child no longer dials any address directly, while the door's loopback entries are appended to the parent's own exclusions in both spellings rather than replacing them", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv: { ...baseEnv, HTTPS_PROXY: "http://agent-shim:parent-token@127.0.0.1:4200", NO_PROXY: "corp.example", no_proxy: "corp.example" },
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
      provider: resolvedProvider(),
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/bundle.pem", sessionToken: "launch-token-for-tests" },
    });
    expect(env.HTTPS_PROXY).toBe("http://agent-shim:launch-token-for-tests@127.0.0.1:4200");
    expect(env.NO_PROXY).toBe("corp.example,127.0.0.1,localhost,::1");
    expect(env.no_proxy).toBe("corp.example,127.0.0.1,localhost,::1");
  });

  it("folds a loopback name the parent's exclusions already carry rather than repeating it", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv: { ...baseEnv, NO_PROXY: "localhost" },
      configDirEscapeHatch: false,
      identitiesDir,
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/ca.pem", sessionToken: "launch-token-for-tests" },
    });
    expect(env.NO_PROXY).toBe("localhost,127.0.0.1,::1");
  });

  it("injects the identity, session and provider headers when the door is engaged without headroom, and nothing else of the door's own", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv,
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir,
      provider: resolvedProvider(),
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/ca.pem", sessionToken: "launch-token-for-tests" },
    });
    expect(env.ANTHROPIC_CUSTOM_HEADERS).toBe("x-agent-shim-identity: work\nx-agent-shim-session: session-test\nx-agent-shim-auth: launch-token-for-tests\nx-agent-shim-provider: z");
  });

  it("routes an OAuth launch (no provider) through the door's CONNECT surface: HTTPS_PROXY (carrying the launch's capability as its proxy credential) and the CA are set, ANTHROPIC_BASE_URL stays unset so Remote Control keeps working", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv,
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir: "/home/testuser/.agent-shim/identities",
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/home/testuser/.agent-shim/frontdoor/ca/ca.pem", sessionToken: "launch-token-for-tests" },
      headroom: { socketPath: "/home/testuser/.agent-shim/headroom/run/8123.sock", projectId: "/home/testuser/work/repo" },
    });
    expect(env.ANTHROPIC_BASE_URL).toBeUndefined();
    expect(env.HTTPS_PROXY).toBe("http://agent-shim:launch-token-for-tests@127.0.0.1:4200");
    expect(env.NO_PROXY).toBe("127.0.0.1,localhost,::1");
    expect(env.NODE_EXTRA_CA_CERTS).toBe("/home/testuser/.agent-shim/frontdoor/ca/ca.pem");
    expect(env.ANTHROPIC_CUSTOM_HEADERS).toBe("x-agent-shim-identity: work\nx-agent-shim-session: session-test\nx-agent-shim-auth: launch-token-for-tests\nx-agent-shim-headroom: 1\nx-headroom-project-id: /home/testuser/work/repo");
  });

  it("leaves a parent-set ANTHROPIC_BASE_URL untouched in the OAuth shape rather than clearing it", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv: { ...baseEnv, ANTHROPIC_BASE_URL: "https://custom-gateway.example" },
      configDirEscapeHatch: false,
      identitiesDir: "/home/testuser/.agent-shim/identities",
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/ca.pem", sessionToken: "launch-token-for-tests" },
      headroom: { socketPath: "/home/testuser/.agent-shim/headroom/run/8123.sock", projectId: "/repo" },
    });
    expect(env.ANTHROPIC_BASE_URL).toBe("https://custom-gateway.example");
  });

  it("merges a parent's and a provider's own ANTHROPIC_CUSTOM_HEADERS with the session headers", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv: { ...baseEnv, ANTHROPIC_CUSTOM_HEADERS: "x-from-parent: yes" },
      configDirEscapeHatch: false,
      identitiesDir: "/home/testuser/.agent-shim/identities",
      provider: resolvedProvider({ name: "o", displayName: "OpenRouter", env: { ANTHROPIC_CUSTOM_HEADERS: "x-from-provider: indeed" } }),
      frontdoor: { port: 4100, connectPort: 4200, trustBundlePath: "/ca.pem", sessionToken: "launch-token-for-tests" },
    });
    expect(env.ANTHROPIC_CUSTOM_HEADERS).toBe("x-from-parent: yes\nx-from-provider: indeed\nx-agent-shim-session: session-test\nx-agent-shim-auth: launch-token-for-tests\nx-agent-shim-provider: o");
  });

  it("sets no session headers and no proxy when no front door is engaged", () => {
    const env = buildEnv({
      sessionId: "session-test",
      remoteControl: false,
     
      baseEnv,
      configDirEscapeHatch: false,
      identityId: "work",
      identitiesDir,
    });
    expect(env.ANTHROPIC_CUSTOM_HEADERS).toBeUndefined();
    expect(env.HTTPS_PROXY).toBeUndefined();
    expect(env.NO_PROXY).toBeUndefined();
    expect(env.no_proxy).toBeUndefined();
    expect(env.NODE_EXTRA_CA_CERTS).toBeUndefined();
  });
});

describe("resolveLaunchFlags proxyBypass", () => {
  it("defaults to none and resolves from the environment, then the cascade", () => {
    expect(resolveLaunchFlags({ env: {} }).proxyBypass).toEqual([]);
    expect(resolveLaunchFlags({ env: {}, cascade: { proxyBypass: ["mcp.example.com"] } }).proxyBypass).toEqual(["mcp.example.com"]);
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_PROXY_BYPASS: "a.example.com, .b.example.com" }, cascade: { proxyBypass: ["mcp.example.com"] } }).proxyBypass).toEqual(["a.example.com", ".b.example.com"]);
  });

  it("treats an empty environment variable as unset", () => {
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_PROXY_BYPASS: "" }, cascade: { proxyBypass: ["mcp.example.com"] } }).proxyBypass).toEqual(["mcp.example.com"]);
  });

  it("fails loudly on a malformed entry, naming where it came from", () => {
    expect(() => resolveLaunchFlags({ env: { AGENT_SHIM_PROXY_BYPASS: "ok.example.com,https://bad.example.com" } })).toThrow(/AGENT_SHIM_PROXY_BYPASS: "https:\/\/bad.example.com"/);
    expect(() => resolveLaunchFlags({ env: {}, cascade: { proxyBypass: ["*"] } })).toThrow(/launch.proxyBypass: "\*"/);
  });

  it("refuses a host the door must keep, however it is spelled", () => {
    for (const entry of ["api.anthropic.com", "anthropic.com", ".anthropic.com", "platform.claude.com", "claude.com"]) {
      expect(() => resolveLaunchFlags({ env: {}, cascade: { proxyBypass: [entry] } })).toThrow(/off the door/);
    }
  });
});

describe("buildEnv proxy bypass", () => {
  const door = { port: 4100, connectPort: 4200, trustBundlePath: "/ca.pem", sessionToken: "launch-token-for-tests" };
  const params = { sessionId: "session-test", remoteControl: false, configDirEscapeHatch: false, identitiesDir: "/home/testuser/.agent-shim/identities", frontdoor: door } as const;

  it("adds the hosts to both spellings beside loopback", () => {
    const env = buildEnv({ ...params, baseEnv: {}, proxyBypass: ["mcp.example.com", "10.0.0.7"] });
    expect(env.NO_PROXY).toBe("127.0.0.1,localhost,::1,mcp.example.com,10.0.0.7");
    expect(env.no_proxy).toBe(env.NO_PROXY);
  });

  it("keeps what the parent already excluded, in its order, and lists nothing twice without regard to case", () => {
    const env = buildEnv({ ...params, baseEnv: { NO_PROXY: "corp.example,MCP.example.com", no_proxy: "other.example" }, proxyBypass: ["mcp.example.com", "mcp.example.com"] });
    expect(env.NO_PROXY).toBe("corp.example,MCP.example.com,127.0.0.1,localhost,::1");
    expect(env.no_proxy).toBe("other.example,127.0.0.1,localhost,::1,mcp.example.com");
  });

  it("sets nothing when the launch does not ride the door, since there is no proxy to bypass", () => {
    const env = buildEnv({ ...params, frontdoor: undefined, baseEnv: {}, proxyBypass: ["mcp.example.com"] });
    expect(env.NO_PROXY).toBeUndefined();
  });
});

describe("resolveLaunchFlags statusline", () => {
  it("is absent when neither the environment nor the cascade sets any of it", () => {
    expect(resolveLaunchFlags({ env: {} })).not.toHaveProperty("statusline");
  });

  it("takes the cascade's settings, and the environment's whole object ahead of them", () => {
    expect(resolveLaunchFlags({ env: {}, cascade: { statusline: { bar: { width: 6 } } } }).statusline).toEqual({ bar: { width: 6 } });
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_STATUSLINE: '{"bands":{"warnAt":50}}' }, cascade: { statusline: { bar: { width: 6 } } } }).statusline).toEqual({ bands: { warnAt: 50 } });
    expect(resolveLaunchFlags({ env: { AGENT_SHIM_STATUSLINE: "" }, cascade: { statusline: { bar: { width: 6 } } } }).statusline).toEqual({ bar: { width: 6 } });
  });

  it("fails loudly on thresholds the cascade's layers combine into an undrawable pair, and on a malformed environment value", () => {
    expect(() => resolveLaunchFlags({ env: {}, cascade: { statusline: { bands: { warnAt: 95 } } } })).toThrow(/launch\.statusline: statusline bands\.warnAt \(95\)/);
    expect(() => resolveLaunchFlags({ env: { AGENT_SHIM_STATUSLINE: "[1]" } })).toThrow(/AGENT_SHIM_STATUSLINE:/);
  });
});

describe("buildEnv statusline", () => {
  const params = { sessionId: "session-test", remoteControl: false, configDirEscapeHatch: false, identitiesDir: "/home/testuser/.agent-shim/identities" } as const;

  it("exports the settings as one JSON object, with or without the front door", () => {
    const env = buildEnv({ ...params, baseEnv: {}, statusline: { bar: { width: 6 }, layout: { header: ["model"] } } });
    expect(JSON.parse(env.AGENT_SHIM_STATUSLINE ?? "")).toEqual({ bar: { width: 6 }, layout: { header: ["model"] } });
  });

  it("leaves the variable alone when the launch configures nothing", () => {
    expect(buildEnv({ ...params, baseEnv: {} }).AGENT_SHIM_STATUSLINE).toBeUndefined();
    expect(buildEnv({ ...params, baseEnv: { AGENT_SHIM_STATUSLINE: '{"bands":{"warnAt":50}}' } }).AGENT_SHIM_STATUSLINE).toBe('{"bands":{"warnAt":50}}');
  });
});
