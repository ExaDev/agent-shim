import type { ClaudeTier } from "../config/schema";
import { flagFrom, optionalTextFrom } from "./call";

/** Whether a name the binding returned is a Claude tier. */
function tierOrUndefined(name: string | undefined): ClaudeTier | undefined {
  return name === "fable" || name === "opus" || name === "sonnet" || name === "haiku" ? name : undefined;
}

/**
 * The Claude tier a model name selects: the first tier in tier order whose name appears in it, case-insensitively, so `claude-haiku-5-5` selects `haiku`. Rust's rule, pinned by the conformance corpus.
 */
export function claudeTierOf(model: string): ClaudeTier | undefined {
  return tierOrUndefined(optionalTextFrom("claudeTierOf", [model]));
}

/**
 * The tier of a Claude model name as Claude Code sends one, which is narrower than `claudeTierOf`'s substring match: `claude-` followed by hyphen-separated parts one of which names the tier, or the bare tier name. Rust's rule.
 */
export function claudeNameTier(model: string): ClaudeTier | undefined {
  return tierOrUndefined(optionalTextFrom("claudeNameTier", [model]));
}

/** The environment variable an `http` provider's own `env` block uses to name the model a tier reaches: the variable Claude Code itself reads for that tier's model. */
export const TIER_ENV_VARIABLES: Readonly<Record<ClaudeTier, string>> = Object.freeze({
  fable: "ANTHROPIC_DEFAULT_FABLE_MODEL",
  opus: "ANTHROPIC_DEFAULT_OPUS_MODEL",
  sonnet: "ANTHROPIC_DEFAULT_SONNET_MODEL",
  haiku: "ANTHROPIC_DEFAULT_HAIKU_MODEL",
});

/** Whether a model name is a bare Claude name (`claude-sonnet-5-5`, `opus`): one that selects a tier and names no provider. Rust's rule. */
export function isBareClaudeName(model: string): boolean {
  return flagFrom("isBareClaudeName", [model]);
}
