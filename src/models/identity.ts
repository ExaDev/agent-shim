import { flagFrom, textFrom, valueFrom } from "./call";
/**
 * Model identity: what makes two model names the same model.
 *
 * Providers name the same model differently (`glm-5.1`, `hf:zai-org/GLM-5.1`, `MiniMax-M2.7-highspeed`, `claude-opus-5-5-high`, `claude-opus-5-5[1m]`), and the routing layer needs to know when two targets are the same model so a virtual model can spread or fail over between them. This module is pure: a name goes in, a canonical identity comes out, and two identities compare.
 */


/** The context-window marker Claude Code parses out of a model name (`glm-5.3[1m]` sizes its window at one million tokens instead of assuming a smaller one for a name it does not know). It tells the client the window size and never reaches a provider: Claude Code strips it from the names it sends, and the routing layer strips it from the target names it writes. */
export const CONTEXT_MARKER_1M = "[1m]";

/** The name a provider expects on the wire: `model` without its trailing context marker. Rust's rule. */
export function withoutContextMarker(model: string): string {
  return textFrom("withoutContextMarker", [model]);
}

/** Whether `value` names a model once its context marker is taken off: not empty or whitespace. A provider's `env` model variable that does not is refused. Rust's rule. */
export function namesAModel(value: string): boolean {
  return flagFrom("namesAModel", [value]);
}

/** One model name's identity: which model it is, and the variant of it the name asks for. */
export interface ModelIdentity {
  /** The vendor the name's own words name, or "" when none does. */
  readonly vendor: string;
  /** The model's family with every non-identity decoration removed, hyphen-separated (`claude-opus`, `gemini-3.8-flash`, `glm`). */
  readonly family: string;
  /** The version the family name carries (`5.5`, `3.8`), or "" when the name has none. */
  readonly version: string;
  /** The behaviour-changing variant the name asks for (`high`, `sol`), or "" for the family's default. */
  readonly variant: string;
  /** True when the name's own words name one vendor and the namespace it arrived in names another: the identity is real but the filing is suspicious, so a match on the rest is proposed rather than automatic. */
  readonly vendorConflict: boolean;
  /** The family with its version, the part two names must share to be the same model whatever vendor spelling they use. */
  readonly familyAndVersion: string;
}

/** Whether a value the binding returned is a model identity. */
function isModelIdentity(value: unknown): value is ModelIdentity {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof Reflect.get(value, "vendor") === "string" &&
    typeof Reflect.get(value, "family") === "string" &&
    typeof Reflect.get(value, "version") === "string" &&
    typeof Reflect.get(value, "variant") === "string" &&
    typeof Reflect.get(value, "vendorConflict") === "boolean" &&
    typeof Reflect.get(value, "familyAndVersion") === "string"
  );
}

/** Reads one model name into its identity. Rust's rule, pinned by the conformance corpus. */
export function modelIdentity(rawName: string): ModelIdentity {
  const identity = valueFrom("modelIdentity", [rawName]);
  if (!isModelIdentity(identity)) {
    throw new Error("the wasm binding returned a model identity of an unexpected shape");
  }
  return identity;
}

/** How two model names stand relative to each other. */
export type ModelRelation = "same" | "similar" | "distinct";

/** Whether a value the binding returned is a relation. */
function isRelation(value: unknown): value is ModelRelation {
  return value === "same" || value === "similar" || value === "distinct";
}

/** Compares two names: `same`, `similar` (the same family at another version or variant) or `distinct`. Rust's rule. */
export function relateModels(left: string, right: string): ModelRelation {
  const relation = valueFrom("relateModels", [left, right]);
  if (!isRelation(relation)) {
    throw new Error("the wasm binding returned a relation that is not one of the three");
  }
  return relation;
}

/** A user's assertion about model identity, overriding what the names alone say: each `same` group is one model under several names, and each `distinct` pair is two models however alike the names look. */
export interface IdentityAssertions {
  readonly same: readonly (readonly string[])[];
  readonly distinct: readonly (readonly string[])[];
}

/** Compares two names with the user's assertions applied on top. Rust's rule. */
export function relateWithAssertions(left: string, right: string, assertions: Readonly<IdentityAssertions>): ModelRelation {
  const relation = valueFrom("relateWithAssertions", [left, right, assertions]);
  if (!isRelation(relation)) {
    throw new Error("the wasm binding returned a relation that is not one of the three");
  }
  return relation;
}
