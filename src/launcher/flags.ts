import path from "node:path";

import { parseEnvBool } from "../cli/envBool";
import { UsageError } from "../cliError";
import { parseDuration } from "../resolve/conditions";
import { CLAUDE_TIERS, type ClaudeTier } from "../config/schema";
import type { Launch as LaunchFlags, Provider } from "../../wasm/schemas.js";
import { credentialVariables, type ResolvedCredential } from "../credential";
import { mergeAnthropicCustomHeaders, parseAnthropicCustomHeaders } from "../headroom/headers";
import { CUSTOM_HEADERS_ENV, recordInjections } from "./injected";
import { connectProxyUrl } from "../frontdoor/capability";
import { AUTH_HEADER, HEADROOM_FLAG_HEADER, IDENTITY_HEADER, PROJECT_ID_HEADER, PROVIDER_HEADER, SESSION_HEADER } from "../frontdoor/route";
import type { FrontDoorUp, HeadroomUp } from "./ports";
import { STATUSLINE_ENV, type StatuslineSettings } from "../config/statusline";
import { checkedStatusline, statuslineSettingsFromEnv } from "../statusline/settings";
import { appendedBypassHosts, checkedProxyBypass, withBypassHosts } from "./proxyBypass";

/** The fully resolved launch flags for one launch. */
export interface ResolvedLaunchFlags {
  readonly skipPermissions: boolean;
  readonly remoteControl: boolean;
  readonly headroom: boolean;
  /** Whether the launch routes through the front door so its requests are recorded, even with no provider and no headroom. */
  readonly trackUsage: boolean;
  /** Whether the launcher waits for a key press after its own output before it starts claude. */
  readonly pause: boolean;
  /** Whether the launch's report lists every pool member the pick ranked and why, and not only the one picked. */
  readonly explain: boolean;
  /** How long the launcher waits after its own output before it starts claude, in milliseconds; zero for no wait. */
  readonly delayMs: number;
  /** Hosts kept off the front door by adding them to the child's `NO_PROXY`, checked and without duplicates. */
  readonly proxyBypass: readonly string[];
  /** How the session's built-in statusline looks, checked; absent when neither the environment nor the cascade sets any of it, in which case the statusline keeps its defaults. */
  readonly statusline?: StatuslineSettings;
}

/** The one-off command-line forms of the four boolean launch flags, each undefined when neither its positive nor its `--no-` form was given. */
interface LaunchFlagOverrides {
  readonly skipPermissions?: boolean;
  readonly remoteControl?: boolean;
  readonly headroom?: boolean;
  readonly trackUsage?: boolean;
  readonly pause?: boolean;
  readonly explain?: boolean;
  /** `--delay`, as typed. */
  readonly delay?: string;
}

/** Inputs to `resolveLaunchFlags`. */
export interface ResolveLaunchFlagsParams {
  /** The cascade's resolved `launch` block, when a cascade was loaded for this launch. */
  readonly cascade?: LaunchFlags;
  /** The launch's own `--[no-]skip-permissions`, `--[no-]remote-control`, `--[no-]headroom` and `--[no-]track-usage` flags. */
  readonly flags?: LaunchFlagOverrides;
  readonly env: Readonly<Record<string, string | undefined>>;
}

/**
 * Resolves `skipPermissions`/`remoteControl`/`headroom`/`trackUsage` for one launch. Each setting has the same three forms, decided in the same order: an explicit command-line flag outright, then its environment variable (`AGENT_SHIM_SKIP_PERMISSIONS`, `AGENT_SHIM_REMOTE_CONTROL`, `AGENT_SHIM_HEADROOM`, `AGENT_SHIM_TRACK_USAGE`), then the cascade, and OFF when none of them says otherwise, except `trackUsage`, which is ON: every launch reaches the front door, the one place a session's routing can be decided after the launch. The flag outranks the environment variable because it is the more deliberate of the two one-off forms (typed on this very command line, not inherited from a shell profile), and both outrank the cascade because they are one-off overrides of it.
 *
 * Environment variables read with the shared boolean vocabulary (`true`/`1`, `false`/`0`), so `AGENT_SHIM_SKIP_PERMISSIONS=0` switches off a cascade's `skipPermissions: true` for one launch; any other value throws `InvalidEnvBoolError`.
 *
 * This default-off posture is a deliberate change from the legacy bash tool, which passed `--dangerously-skip-permissions` unconditionally on every launch.
 */
export function resolveLaunchFlags(params: ResolveLaunchFlagsParams): ResolvedLaunchFlags {
  const statusline = resolveStatuslineSettings(params);
  return {
    skipPermissions:
      params.flags?.skipPermissions ??
      parseEnvBool("AGENT_SHIM_SKIP_PERMISSIONS", params.env.AGENT_SHIM_SKIP_PERMISSIONS) ??
      params.cascade?.skipPermissions ??
      false,
    remoteControl:
      params.flags?.remoteControl ??
      parseEnvBool("AGENT_SHIM_REMOTE_CONTROL", params.env.AGENT_SHIM_REMOTE_CONTROL) ??
      params.cascade?.remoteControl ??
      false,
    headroom:
      params.flags?.headroom ?? parseEnvBool("AGENT_SHIM_HEADROOM", params.env.AGENT_SHIM_HEADROOM) ?? params.cascade?.headroom ?? false,
    trackUsage:
      params.flags?.trackUsage ??
      parseEnvBool("AGENT_SHIM_TRACK_USAGE", params.env.AGENT_SHIM_TRACK_USAGE) ??
      params.cascade?.trackUsage ??
      true,
    pause: params.flags?.pause ?? parseEnvBool("AGENT_SHIM_PAUSE", params.env.AGENT_SHIM_PAUSE) ?? params.cascade?.pause ?? false,
    explain: params.flags?.explain ?? parseEnvBool("AGENT_SHIM_EXPLAIN", params.env.AGENT_SHIM_EXPLAIN) ?? params.cascade?.explain ?? false,
    delayMs: resolveDelayMs(params),
    proxyBypass: resolveProxyBypass(params),
    ...(statusline === undefined ? {} : { statusline }),
  };
}

/** The statusline's settings: `AGENT_SHIM_STATUSLINE` (a JSON object; an empty one counts as unset) when set, else the cascade's `launch.statusline`, and undefined when neither is. */
function resolveStatuslineSettings(params: Readonly<ResolveLaunchFlagsParams>): StatuslineSettings | undefined {
  const fromEnv = params.env[STATUSLINE_ENV] === "" ? undefined : params.env[STATUSLINE_ENV];
  if (fromEnv !== undefined) {
    return statuslineSettingsFromEnv(fromEnv, STATUSLINE_ENV);
  }
  return params.cascade?.statusline === undefined ? undefined : checkedStatusline(params.cascade.statusline, "launch.statusline");
}

/** The hosts to keep off the door: `AGENT_SHIM_PROXY_BYPASS` (a comma-separated list; an empty one counts as unset) when set, else the cascade's `launch.proxyBypass`. The command line has no form of its own: the environment variable is the one-off. */
function resolveProxyBypass(params: Readonly<ResolveLaunchFlagsParams>): readonly string[] {
  const fromEnv = params.env.AGENT_SHIM_PROXY_BYPASS === "" ? undefined : params.env.AGENT_SHIM_PROXY_BYPASS;
  return fromEnv !== undefined
    ? checkedProxyBypass(fromEnv.split(",").map((entry) => entry.trim()), "AGENT_SHIM_PROXY_BYPASS")
    : checkedProxyBypass(params.cascade?.proxyBypass ?? [], "launch.proxyBypass");
}

/**
 * The launch's delay in milliseconds, from the first of `--delay`, `AGENT_SHIM_DELAY` (an empty one counts as unset) and the cascade's `launch.delay` that is set, and zero when none is. A value from the command line or the environment that is not a duration is refused naming where it came from; the cascade's was already checked by its schema.
 */
function resolveDelayMs(params: Readonly<ResolveLaunchFlagsParams>): number {
  const fromEnv = params.env.AGENT_SHIM_DELAY === "" ? undefined : params.env.AGENT_SHIM_DELAY;
  const [literal, source] =
    params.flags?.delay !== undefined
      ? ([params.flags.delay, "--delay"] as const)
      : fromEnv !== undefined
        ? ([fromEnv, "AGENT_SHIM_DELAY"] as const)
        : ([params.cascade?.delay, "launch.delay"] as const);
  if (literal === undefined) {
    return 0;
  }
  try {
    return parseDuration(literal);
  } catch (error) {
    throw new UsageError(`${source}: ${error instanceof Error ? error.message : String(error)}`);
  }
}

/**
 * The session name the caller gave Claude Code (`--name <name>`, `--name=<name>` or `-n <name>`), the last occurrence winning as it does for Claude Code, or undefined when none was given or it is empty. Arguments after a bare `--` are the prompt, never options.
 */
export function sessionNameFromArgs(args: readonly string[]): string | undefined {
  let name: string | undefined;
  for (let index = 0; index < args.length; index++) {
    const arg = args[index];
    if (arg === undefined || arg === "--") {
      break;
    }
    if (arg.startsWith("--name=")) {
      name = arg.slice("--name=".length);
    } else if (arg === "--name" || arg === "-n") {
      name = args[index + 1];
      index++;
    }
  }
  return name === undefined || name === "" ? undefined : name;
}

/**
 * Builds the tool's own flag arguments from resolved launch flags.
 *
 * `--remote-control=` always carries a literal trailing `=` — never bare `--remote-control` — confirmed as a deliberate fix in the legacy script's own git history to stop the flag from consuming the next positional argument as its value. The value is the session's name when it has one: Claude Code titles the claude.ai Remote Control session from `--remote-control`'s own value and never from `--name`, so an empty value leaves the session under its automatic `<hostname>-<two words>` title however it was named.
 */
export function buildFlagArgs(flags: Readonly<Pick<ResolvedLaunchFlags, "skipPermissions" | "remoteControl">>, sessionName?: string): string[] {
  const args: string[] = [];
  if (flags.skipPermissions) {
    args.push("--dangerously-skip-permissions");
  }
  if (flags.remoteControl) {
    args.push(`--remote-control=${sessionName ?? ""}`);
  }
  return args;
}

/** Inputs to `buildArgv`. */
export interface BuildArgvParams {
  readonly toolFlags: readonly string[];
  readonly extraFlags: readonly string[];
  readonly passthrough: readonly string[];
}

/**
 * Assembles the final argv passed to the real `claude` binary: tool flags, then `$CLAUDE_EXTRA_FLAGS`, then the user's own forwarded arguments, in that exact order.
 *
 * Extra flags must land BEFORE the passthrough args — confirmed load-bearing against real wrapper scripts (`cpl`, `mp`, `zpl`) that set `CLAUDE_EXTRA_FLAGS="--print"` and then pass a positional prompt afterwards; reversing this order would feed the prompt to `--print` as if it were a flag value instead of a trailing positional.
 */
export function buildArgv(params: BuildArgvParams): string[] {
  return [...params.toolFlags, ...params.extraFlags, ...params.passthrough];
}

/** The provider resolved for this launch, with its credential already resolved from the provider's credential block. */
export interface ResolvedProvider {
  readonly name: string;
  readonly definition: Provider;
  readonly credential: ResolvedCredential;
}

/** The loopback names a request can address this machine by, which the door's CONNECT surface must never be asked to reach. */
const LOOPBACK_HOSTS = ["127.0.0.1", "localhost", "::1"] as const;

/** Inputs to `buildEnv`. */
/** What a provider child presents as its credential when the launch does not need Claude Code's OAuth mode: a value that authenticates nothing anywhere, since the front door attaches the provider's own credential at its route and ignores whatever the child sent. */
const PROVIDER_SESSION_PLACEHOLDER = "agent-shim-provider-session";

export interface BuildEnvParams {
  readonly baseEnv: Readonly<Record<string, string | undefined>>;
  /** True when `CLAUDE_CONFIG_DIR` was already set and the escape hatch applied — `buildEnv` must leave it untouched in that case. */
  readonly configDirEscapeHatch: boolean;
  /** The id of the identity resolved for this launch (the directory it is stored under, which a rename leaves alone), when one was resolved. It is what `CLAUDE_CONFIG_DIR` names and what the identity header carries, so a session started before a rename keeps reaching its directory and keeps its usage filed under the same key after it. */
  readonly identityId?: string;
  readonly identitiesDir: string;
  /** The provider resolved for this launch, when one was resolved. Its credential is resolved by the caller because refusing an unusable one needs the caller's log/exit ports; the credential itself is never handed to the child, only used for that refusal, because the door attaches it at the provider's route. */
  readonly provider?: Pick<ResolvedProvider, "name" | "definition">;
  /** The launching identity's own resolved credential, when it has a credential block and no provider was selected. A provider's credential authenticates against the provider's endpoint, so the identity's is never applied alongside one. */
  readonly identityCredential?: ResolvedCredential;
  /** The front door this launch routes through, when one is engaged (a provider is selected, or headroom resolved on). It is what the child talks to: its CONNECT surface for every session, provider and OAuth alike, since the door decides where the traffic goes from there. */
  readonly frontdoor?: Pick<FrontDoorUp, "port" | "connectPort" | "trustBundlePath" | "sessionToken">;
  /** The headroom daemon this launch's requests must pass through (as the door's headroom hop), when headroom resolved on. The child never talks to it directly. */
  readonly headroom?: HeadroomUp;
  /** The per-launch session id, stamped into the session header the door identifies this launch's requests by. */
  readonly sessionId: string;
  /** Whether Remote Control is on for this launch. It needs Claude Code in OAuth mode, so a provider launch with it on carries no credential variable; one with it off carries a placeholder, which lets the session run on an identity with no usable login. */
  readonly remoteControl: boolean;
  /** The models block's tier pointers: each names the model ref the Claude tier stands for. They are applied to every session that rides the front door, because only the door's name resolution can serve a ref (`fast`, `z/glm-5.3`, `family:glm-5-1`) that a tier's model setting would otherwise send to a provider that does not know it. */
  readonly tierModels?: Readonly<Partial<Record<ClaudeTier, string>>>;
  /** Hosts to keep off the front door, merged into the child's `NO_PROXY` and `no_proxy` beside loopback. Only a launch that rides the door has a proxy to bypass. */
  readonly proxyBypass?: readonly string[];
  /** The statusline settings to export to the session as `AGENT_SHIM_STATUSLINE`, when the launch configures any. */
  readonly statusline?: StatuslineSettings;
}

/**
 * Builds the environment the real `claude` binary is spawned with.
 *
 * When the `CLAUDE_CONFIG_DIR`-already-set escape hatch applied, or no identity was resolved at all (a bare launch with no active identity, matching the legacy script's own "no profile means plain `~/.claude`" behaviour), `CLAUDE_CONFIG_DIR` is left untouched. Otherwise `CLAUDE_CONFIG_DIR` is set to the resolved identity's own directory under `identitiesDir` — farm population into that directory is Phase 5's job, not this function's.
 *
 * A resolved provider is applied regardless of the identity outcome, because it selects which API endpoint the child talks to, not which login's data it sees: `AGENT_SHIM_PROVIDER` names the provider for the statusline, the provider's own `env` entries land verbatim, and the session's headers name the provider for the door to route by (the child itself keeps talking to Claude Code's own API, whose TLS the door terminates). The provider's credential is resolved before the launch proceeds (a provider none of whose sources yields a token fails it) but never handed to the child: the front door attaches it at the provider's route, and every credential variable is removed from the environment instead, so the child presents nothing and an ambient credential inherited from the parent can neither fill that slot nor move Claude Code out of the auth mode its Remote Control activation gate demands. Without a provider, an identity's own resolved credential is exported as its target's variable (`credentialVariables`), since that session may reach its endpoint directly with no door to attach anything. The token only ever reaches this environment, never the child's argv or a log line.
 *
 * A resolved front door is the whole of the child's routing, on top of the provider: `ANTHROPIC_CUSTOM_HEADERS` gains the launcher-injected session headers (identity, session id, the launch's capability token, the selected provider's name, and, when headroom resolved on, the headroom flag and the project identity headroom scopes memory to), merged with any headers the provider's own `env` or the parent environment already set. The door strips every one of them before anything leaves the machine; the token is what authorises the session's requests at the door in the first place, and the provider name is what tells it where the session's inference goes. `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1` asks Claude Code to send the request class header on every request whose query source it knows, which is how the door tells a session's helper requests from its main loop. `NODE_EXTRA_CA_CERTS` points at the door's trust bundle, because the child reaches the door over TLS signed by agent-shim's CA. The base URL is left exactly as the parent environment had it for an OAuth launch, and removed for a provider one, because Claude Code enables Remote Control and connectors only against the real `api.anthropic.com`; routing happens one layer down instead, with `HTTPS_PROXY` pointing the child at the door's CONNECT surface and carrying the launch's capability as its proxy credential (the surface refuses any CONNECT without a live one), so the child still believes it is talking to the real `api.anthropic.com` while the surface's terminated TLS feeds the routed paths to the same pipeline, whatever the door then does with them. `NO_PROXY` and its lowercase spelling gain every loopback name, appended to whatever the parent environment already carried there, because loopback can never be an upstream host the door fronts and a plain-http request sent there in absolute form is answered with an empty 400 without the target server (an HTTP-transport MCP server on loopback) ever being reached. Nothing names the headroom daemon in the child's environment: it serves only on a unix socket the door's hop dials, and the child never talks to it directly.
 *
 * What this function writes is also recorded, by value digest, in `AGENT_SHIM_INJECTED` (`recordInjections`), so a launch started from inside the child can drop exactly what this launcher injected and nothing the person set (`withoutInjected`): each variable it sets, each custom header it adds and each bypass host it appends to `NO_PROXY` and `no_proxy`. `CLAUDE_CONFIG_DIR` is the one variable set and not recorded (every launch that resolves an identity replaces it), and a variable the launch unsets is not recorded either. `baseEnv` is expected to be that already-cleaned environment, except under the escape hatch, where the child keeps its parent's environment as it is.
 *
 * `$CLAUDE_EXTRA_FLAGS` is never stripped from the child's environment: some wrappers set it two process-levels up and rely on inheritance through a `claude` invoked from inside a running session.
 */
export function buildEnv(params: BuildEnvParams): Record<string, string | undefined> {
  // Everything this function writes below goes through `inject`, which records it for the launch the child may start (see `INJECTED_ENV`).
  const injections = recordInjections(params.baseEnv);
  const { env } = injections;
  const inject = injections.set;
  // The custom headers this launch itself puts in the child's environment, so they can be recorded once that variable is final.
  const injectedHeaderNames: string[] = [];
  // Captured before the provider application below, which would otherwise overwrite it: the parent's own custom headers and the provider's must MERGE when headroom adds its entries, not replace each other.
  const parentCustomHeaders = params.baseEnv.ANTHROPIC_CUSTOM_HEADERS;
  let providerCustomHeaders: string | undefined;

  if (!params.configDirEscapeHatch && params.identityId !== undefined) {
    env.CLAUDE_CONFIG_DIR = path.join(params.identitiesDir, params.identityId);
  }

  if (params.provider !== undefined) {
    const providerEnv = params.provider.definition.kind !== undefined && params.provider.definition.kind !== "http" ? {} : (params.provider.definition.env ?? {});
    providerCustomHeaders = providerEnv.ANTHROPIC_CUSTOM_HEADERS;
    // The child keeps believing it talks to Claude Code's own API (the base URL stays unset, exactly as an OAuth launch leaves it), because that belief is load-bearing: Claude Code's Remote Control activation gate admits only api.anthropic.com and honours no override, so a provider-scoped base URL is what kept provider inference and Remote Control from coexisting in one session. The door, which terminates that host's TLS, routes the session's traffic to the provider named in the provider header injected below. An ambient base URL inherited from the parent is removed too, or the child would dial somewhere the door never sees.
    injections.unset("ANTHROPIC_BASE_URL");
    inject("AGENT_SHIM_PROVIDER", params.provider.definition.displayName);
    for (const [key, value] of Object.entries(providerEnv)) {
      if (key === CUSTOM_HEADERS_ENV) {
        env[key] = value;
        injectedHeaderNames.push(...parseAnthropicCustomHeaders(value).map(({ name }) => name));
      } else if (key === "NO_PROXY" || key === "no_proxy") {
        // The provider's list replaces the parent's, and the door's own hosts are appended to it below: every host in it is the launcher's, recorded as one.
        env[key] = value;
        injections.recordBypassHosts(key, value.split(","));
      } else {
        inject(key, value);
      }
    }
  }

  // Each tier's model setting is the pointer's ref, so choosing that tier (or letting Claude Code pick it) sends the name the door resolves; the provider's own tier table, applied above, is what a tier without a pointer keeps.
  for (const tier of CLAUDE_TIERS) {
    const ref = params.tierModels?.[tier];
    if (ref !== undefined) {
      inject(`ANTHROPIC_DEFAULT_${tier.toUpperCase()}_MODEL`, ref);
    }
  }

  if (params.provider !== undefined) {
    // A provider session always rides the front door, and the door attaches the provider's own credential at its route, so what the child presents is never used. Claude Code still needs some credential to start a turn: left to its own OAuth login, a session on an identity that has none, or whose login has expired, stops with "Not logged in" before it sends a request. A placeholder in the auth token variable puts it in env-token mode, which needs no login, and is all a provider session needs. Remote Control is the exception: its activation gate refuses env-token mode, so a launch with Remote Control on carries no credential variable and relies on the identity's OAuth login, as it always has. Every other credential variable is removed, so an ambient one inherited from the parent can neither take the presented slot the door would ignore nor change the auth mode; the launcher still resolves the provider's credential before this point, so a provider none of whose sources yields a token still fails the launch outright.
    if (params.remoteControl) {
      injections.unset("ANTHROPIC_AUTH_TOKEN");
    } else {
      inject("ANTHROPIC_AUTH_TOKEN", PROVIDER_SESSION_PLACEHOLDER);
    }
    injections.unset("ANTHROPIC_API_KEY");
    injections.unset("CLAUDE_CODE_OAUTH_TOKEN");
  } else if (params.identityCredential !== undefined) {
    // Without a provider the child may talk to its endpoint directly (no door is engaged), so the identity's own resolved credential still has to travel in the environment.
    for (const [variable, value] of Object.entries(credentialVariables(params.identityCredential.target, params.identityCredential.token))) {
      if (value === undefined) {
        injections.unset(variable);
      } else {
        inject(variable, value);
      }
    }
  }

  if (params.frontdoor !== undefined) {
    const launcherHeaders = [
      ...(params.identityId === undefined ? [] : [{ name: IDENTITY_HEADER, value: params.identityId }]),
      { name: SESSION_HEADER, value: params.sessionId },
      { name: AUTH_HEADER, value: params.frontdoor.sessionToken },
      ...(params.provider === undefined ? [] : [{ name: PROVIDER_HEADER, value: params.provider.name }]),
      ...(params.headroom === undefined
        ? []
        : [
            { name: HEADROOM_FLAG_HEADER, value: "1" },
            { name: PROJECT_ID_HEADER, value: params.headroom.projectId },
          ]),
    ];
    injectedHeaderNames.push(...launcherHeaders.map(({ name }) => name));
    env.ANTHROPIC_CUSTOM_HEADERS = mergeAnthropicCustomHeaders(
      [
        ...(parentCustomHeaders === undefined ? [] : [parentCustomHeaders]),
        ...(providerCustomHeaders === undefined ? [] : [providerCustomHeaders]),
      ],
      launcherHeaders,
    );
    // Every session reaches the door over the CONNECT surface's TLS, whose intercept leaf agent-shim's CA signed: the child dials api.anthropic.com (or a tap host) and the surface terminates it and feeds the routed paths to the door's pipeline. The trust bundle keeps whatever the parent environment already trusted this way.
    inject("NODE_EXTRA_CA_CERTS", params.frontdoor.trustBundlePath);
    // Claude Code names each request's class (`x-claude-code-request-class`: the main loop apart from its subagents, compactions and auxiliary calls) only when this is on, or when it talks to the first-party API directly, which a door-routed child never does: the door reads the class to send a session's helper requests where its main loop is, so every routed child asks for it, whatever the parent set.
    inject("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "1");
    // The capability rides in the proxy URL too, because the CONNECT request that opens each tunnel is sent before any of the child's own headers: clients turn the URL's credential into Proxy-Authorization on every CONNECT, which is what the surface authenticates before it tunnels anything. A provider session rides the same surface: the door decides where its traffic goes from there (by the provider header above), so the child's belief that it is talking to api.anthropic.com survives intact, which is what its Remote Control gate demands.
    inject("HTTPS_PROXY", connectProxyUrl(params.frontdoor.connectPort, params.frontdoor.sessionToken));
    // Loopback cannot be an upstream host the door fronts, so routing plain-http loopback traffic through the CONNECT surface is never correct: a proxy-aware plain-http client (an HTTP-transport MCP server on 127.0.0.1) sends such a request to the surface in absolute form, which the surface, speaking only CONNECT, answers with an empty 400 so the target server is never reached. Every process in the child's tree is exempted in both variable spellings clients read, each keeping whatever the parent environment or the provider's own env already listed there (an inherited exclusion must survive; a repeat entry folds away) rather than replacing it.
    // The configured bypass hosts ride beside loopback, under both spellings because clients read one or the other: what the parent already set stays, and nothing is listed twice.
    const bypassed = [...LOOPBACK_HOSTS, ...(params.proxyBypass ?? [])];
    for (const list of ["NO_PROXY", "no_proxy"] as const) {
      injections.recordBypassHosts(list, appendedBypassHosts(env[list], bypassed));
      env[list] = withBypassHosts(env[list], bypassed);
    }
  }

  if (params.statusline !== undefined) {
    inject(STATUSLINE_ENV, JSON.stringify(params.statusline));
  }

  injections.recordHeaders(injectedHeaderNames);
  injections.finish();
  return env;
}
