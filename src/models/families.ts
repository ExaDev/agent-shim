import type { SelectionModeName } from "../config/schema";
import type { FamilySettings, ModelsConfig } from "../../wasm/schemas.js";
import { valueFrom } from "./call";

/** The prefix a member or a picker row's model name carries to name a whole family. */
export const FAMILY_PREFIX = "family:";

/** The canonical family key of one raw model name: its family and version, then `+<variant>` when it carries one. Two names with equal keys are the same model. Rust's rule, pinned by the conformance corpus. */
export function familyKeyOf(rawModel: string): string {
  const key = valueFrom("familyKeyOf", [rawModel]);
  if (typeof key !== "string") {
    throw new Error("the wasm binding returned a family key that is not text");
  }
  return key;
}

/** A model family: every target the catalogue holds that is one model, whichever provider or account offers it. */
export interface Family {
  /** The canonical key (`glm-5-1`, `claude-opus-5-5+high`). */
  readonly key: string;
  /** The targets that are this model, in the order the catalogue listed them. */
  readonly refs: readonly string[];
  /** The family's own settings from the config, when it has any. */
  readonly settings: FamilySettings;
}

/** Whether a value is a list of text. */
function isTextList(value: unknown): value is readonly string[] {
  return Array.isArray(value) && value.every((item) => typeof item === "string");
}

/** Whether a value the binding returned is a family: its key, its targets and its settings. */
function isFamily(value: unknown): value is Family {
  return typeof value === "object" && value !== null && typeof Reflect.get(value, "key") === "string" && isTextList(Reflect.get(value, "refs")) && typeof Reflect.get(value, "settings") === "object";
}

/**
 * Groups `refs` into families. A target joins the family of the first target it is the same model as (the names say so, or the user asserted it, and never when the user asserted they are distinct); a family a `names` setting pins a target to takes it. Rust's rule, pinned by the conformance corpus.
 */
export function buildFamilies(refs: readonly string[], models: ModelsConfig | undefined): readonly Family[] {
  const families = valueFrom("buildFamilies", [refs, models ?? null]);
  if (!Array.isArray(families) || !families.every(isFamily)) {
    throw new Error("the wasm binding returned families of an unexpected shape");
  }
  return families;
}

/** The family a `family:<key>` member or row names, or undefined when the catalogue holds none by that key. */
export function familyNamed(families: readonly Family[], member: string): Family | undefined {
  if (!member.startsWith(FAMILY_PREFIX)) {
    return undefined;
  }
  const key = member.slice(FAMILY_PREFIX.length);
  return families.find((family) => family.key === key);
}

/** What every target of a family can do, taken as supported unless the family's settings say otherwise: a family carries these once, so the request-needs filter reads the family. */
export function familyCapabilities(settings: FamilySettings): { readonly vision: boolean; readonly tools: boolean; readonly thinking: boolean } {
  return { vision: settings.vision ?? true, tools: settings.tools ?? true, thinking: settings.thinking ?? true };
}

/** How a row that selects the whole family chooses among its targets. */
export function familyMode(settings: FamilySettings): SelectionModeName {
  return settings.mode ?? "ordered";
}

/** The families offered by more than one target: a family of one is just a target, and its qualified row already is that. These are the ones a person routes across. */
export function sharedFamilies(families: readonly Family[]): readonly Family[] {
  return families.filter((family) => family.refs.length > 1);
}

/**
 * A member list with every `family:` member replaced by the targets of the family it names, in place and without repeating a ref the list already holds. A family no target belongs to expands to nothing.
 */
export function expandFamilyMembers(members: readonly string[], families: readonly Family[]): readonly string[] {
  const expanded: string[] = [];
  for (const member of members) {
    for (const ref of member.startsWith(FAMILY_PREFIX) ? (familyNamed(families, member)?.refs ?? []) : [member]) {
      if (!expanded.includes(ref)) {
        expanded.push(ref);
      }
    }
  }
  return expanded;
}

/** The family a target belongs to, for reading the capabilities its family carries. */
export function familyOfRef(families: readonly Family[], ref: string): Family | undefined {
  return families.find((family) => family.refs.includes(ref));
}

/** The account refs the user's assertions and family settings name, since nothing else says which models an account offers: the only account targets a family can hold. Rust's rule. */
export function accountRefsOf(models: ModelsConfig | undefined): readonly string[] {
  const refs = valueFrom("accountRefsOf", [models ?? null]);
  if (!isTextList(refs)) {
    throw new Error("the wasm binding returned account refs that are not a list of text");
  }
  return refs;
}
