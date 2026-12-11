import type { ConfigProfile } from "../../wasm/schemas.js";
import { lineariseProfile as lineariseProfileInRust } from "../wasm";
import { diagnosticsOf, isRecord, member } from "./wire";
import type { Diagnostic } from "./types";

/** One configuration profile as loaded from disk, with its entries key order captured at load time. */
export interface ProfileSource {
  readonly name: string;
  readonly profile: ConfigProfile;
  readonly entryOrder?: readonly string[];
  /** Where it was loaded from, for diagnostics. Defaults to the profile name. */
  readonly filepath?: string;
}

/** Loads a profile by name. Injected, so nothing in the resolver reads a file. Returns undefined when no profile of that name exists. */
export type ProfileLoader = (name: string) => ProfileSource | undefined;

/** The linearised `extends` chain plus anything that went wrong resolving it. */
export interface LinearisedProfiles {
  /** Profile names, base-first: every profile appears exactly once, after everything it extends. */
  readonly order: readonly string[];
  readonly diagnostics: readonly Diagnostic[];
}

/**
 * Linearises a profile's `extends` graph into a base-first order.
 *
 * The walker keeps **two separate structures**, and the distinction is load-bearing rather than stylistic:
 *
 * - `stack` is the current depth-first path. A name already on it means the graph genuinely loops back on itself, which is the only real cycle.
 * - `visited` is every name already emitted anywhere in the walk. A name already in it is a diamond — two branches sharing a base — and must simply be skipped, not re-emitted.
 *
 * Collapsing the two into one shared set produces a silent wrong answer in either direction. Using `stack` alone re-emits a shared base a second time in a diamond, so the base's values get re-applied on top of an intermediate profile that deliberately overrode them — the override silently disappears. Using `visited` alone false-flags every legitimate diamond as a cycle. Neither failure crashes; both just resolve to the wrong configuration.
 *
 * Emission is **post-order**: a profile is appended only after everything it extends, so `c extends [a, b]` where both extend `base` linearises to `[base, a, b, c]` — never `[base, a, base, b, c]`.
 */
export function lineariseProfile(rootName: string, load: ProfileLoader): LinearisedProfiles {
  const wire = lineariseProfileInRust(rootName, (name) => {
    const source = load(name);
    return source === undefined ? undefined : { profile: source.profile, entryOrder: source.entryOrder, filepath: source.filepath };
  });
  const order = isRecord(wire) ? member(wire, "order") : undefined;
  if (!isRecord(wire) || !Array.isArray(order) || !order.every((name): name is string => typeof name === "string")) {
    throw new Error("the wasm binding returned a linearised profile chain of an unexpected shape");
  }
  return { order, diagnostics: diagnosticsOf(member(wire, "diagnostics"), "a linearised profile chain") };
}
