/**
 * Whether the walk that builds entry facts must enter the directory at `dirRel` (relative to `~/.claude`). A directory it does not enter is one entry: nothing recorded below it, because nothing below it can be decided differently from the directory itself.
 */
export type DescendPolicy = (dirRel: string) => boolean;

/**
 * `policy`, widened to also enter `target` and every directory on the way to it, for a caller that needs the direct children of that path recorded (the interactive picker). With no `target` it is `policy` itself.
 */
export function enterRulesAnd(policy: DescendPolicy, target: string | undefined): DescendPolicy {
  if (target === undefined || target === "") {
    return policy;
  }
  return (dirRel) => dirRel === target || target.startsWith(`${dirRel}/`) || policy(dirRel);
}
