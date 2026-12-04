import type { TextEdit } from "./serverToolSplice";
import { arrayElements, walkTopLevelMembers, type Member } from "./topLevelMembers";

/**
 * Rewriting of `tool_reference` content items in a Messages request body as text edits, never a re-serialisation (see `serverToolSplice`): the text is the body's bytes viewed one character each, the view the offsets of the one structural walk are in.
 *
 * Claude Code writes a `tool_reference` item (`{"type":"tool_reference","tool_name":"..."}`) as the content of a ToolSearch `tool_result`, and a session carries it in its history for good. A backend that does not implement the tool-search beta (vLLM, for one) answers 400 "Unexpected item type in content" to the whole request that replays it. The fetched tool's definition travels in the request's own `tools` array, so the reference adds nothing a backend needs: each one becomes a text item naming the tool, which keeps the record that the tool was loaded and every item a backend of the plain Messages API accepts.
 */

/** What stands in for a reference to the tool `name`: the text item's own text is this followed by the name. */
export const TOOL_REFERENCE_TEXT_PREFIX = "Loaded deferred tool: ";

/** What stands in for a reference that names no tool as a string, so no reference survives the rewrite whatever the item held. */
const UNNAMED_TOOL_REFERENCE_TEXT = "Loaded a deferred tool";

/** What rewriting a body's tool references needs: nothing, a refusal naming where the body is ambiguous, or the edits and the tools they name. */
export type ReferenceRewrite =
  | { readonly kind: "unchanged" }
  | { readonly kind: "ambiguous"; readonly where: string }
  | { readonly kind: "planned"; readonly edits: readonly TextEdit[]; readonly named: readonly string[] };

/** The members of the object that occupies `[start, end)` of `text`, with offsets in `text`. The outer walk accepted the whole body, so an object-valued span it named is well formed. */
function membersAt(text: string, start: number, end: number): readonly Member[] {
  const members = walkTopLevelMembers(text.slice(start, end));
  if (members === undefined) {
    throw new Error("the strict walk accepted an object whose members cannot be read");
  }
  return members.map((member) => ({ key: member.key, keyStart: member.keyStart + start, valueStart: member.valueStart + start, valueEnd: member.valueEnd + start }));
}

/** The first key of `keys` that `members` names more than once, since which of two fields a server reads differs between parsers. */
function repeatedKey(members: readonly Member[], keys: readonly string[]): string | undefined {
  return keys.find((key) => members.filter((member) => member.key === key).length > 1);
}

/** The text item that replaces the reference held in `span`, and the tool it names. A name that is no string is "unnamed". */
function replacementFor(text: string, span: readonly [number, number]): { readonly edit: TextEdit; readonly name: string } {
  // The walk accepts only what `JSON.parse` accepts, so a span it names always parses.
  const parsed: unknown = JSON.parse(Buffer.from(text.slice(span[0], span[1]), "latin1").toString("utf8"));
  const name = typeof parsed === "object" && parsed !== null && "tool_name" in parsed && typeof parsed.tool_name === "string" ? parsed.tool_name : undefined;
  const item = { type: "text", text: name === undefined ? UNNAMED_TOOL_REFERENCE_TEXT : `${TOOL_REFERENCE_TEXT_PREFIX}${name}` };
  return { edit: { start: span[0], end: span[1], replacement: Buffer.from(JSON.stringify(item), "utf8") }, name: name ?? "unnamed" };
}

/** The type a content item span declares, and the refusal when the item names `type` more than once. Undefined when the span is no object or declares no string type. */
function typeOf(text: string, span: readonly [number, number]): { readonly type: string | undefined; readonly members: readonly Member[] } | undefined {
  if (text[span[0]] !== "{") {
    return undefined;
  }
  const members = membersAt(text, span[0], span[1]);
  const declared = members.find((member) => member.key === "type");
  if (declared === undefined || text[declared.valueStart] !== '"') {
    return { type: undefined, members };
  }
  const value: unknown = JSON.parse(Buffer.from(text.slice(declared.valueStart, declared.valueEnd), "latin1").toString("utf8"));
  return { type: typeof value === "string" ? value : undefined, members };
}

/** The element spans of the array that `members` holds under `key`, or undefined when it holds none or the value is no array. */
function elementsUnder(text: string, members: readonly Member[], key: string): readonly (readonly [number, number])[] | undefined {
  const member = members.find((candidate) => candidate.key === key);
  if (member === undefined || text[member.valueStart] !== "[") {
    return undefined;
  }
  const elements = arrayElements(text, member.valueStart, member.valueEnd);
  if (elements === undefined) {
    throw new Error("the strict walk accepted an array whose elements cannot be read");
  }
  return elements;
}

/**
 * The edits that turn every `tool_reference` item of the body whose top-level members are `members` into a text item naming the tool: those held directly in a message's `content` array and those inside a `tool_result` block's own `content` array, the two places Claude Code writes one. A body with none is `unchanged`; one that names `messages`, or a message's or block's `content` or `type`, more than once is `ambiguous`, the `where` naming the place.
 */
export function planningReferenceRewrite(text: string, members: readonly Member[]): ReferenceRewrite {
  if (repeatedKey(members, ["messages"]) !== undefined) {
    return { kind: "ambiguous", where: 'the top level: "messages"' };
  }
  const messages = elementsUnder(text, members, "messages");
  if (messages === undefined) {
    return { kind: "unchanged" };
  }
  const edits: TextEdit[] = [];
  const named: string[] = [];
  const replace = (span: readonly [number, number]): void => {
    const replacement = replacementFor(text, span);
    edits.push(replacement.edit);
    named.push(replacement.name);
  };
  for (const [messageIndex, message] of messages.entries()) {
    if (text[message[0]] !== "{") {
      continue;
    }
    const messageMembers = membersAt(text, message[0], message[1]);
    const messageAt = `messages[${String(messageIndex)}]`;
    if (repeatedKey(messageMembers, ["content"]) !== undefined) {
      return { kind: "ambiguous", where: `${messageAt}: "content"` };
    }
    const blocks = elementsUnder(text, messageMembers, "content");
    for (const [blockIndex, block] of (blocks ?? []).entries()) {
      const declared = typeOf(text, block);
      if (declared === undefined) {
        continue;
      }
      const blockAt = `${messageAt} content[${String(blockIndex)}]`;
      const repeated = repeatedKey(declared.members, ["type"]);
      if (repeated !== undefined) {
        return { kind: "ambiguous", where: `${blockAt}: "${repeated}"` };
      }
      if (declared.type === "tool_reference") {
        replace(block);
        continue;
      }
      if (declared.type !== "tool_result") {
        continue;
      }
      if (repeatedKey(declared.members, ["content"]) !== undefined) {
        return { kind: "ambiguous", where: `${blockAt}: "content"` };
      }
      for (const [itemIndex, item] of (elementsUnder(text, declared.members, "content") ?? []).entries()) {
        const inner = typeOf(text, item);
        if (inner === undefined) {
          continue;
        }
        const repeatedInner = repeatedKey(inner.members, ["type"]);
        if (repeatedInner !== undefined) {
          return { kind: "ambiguous", where: `${blockAt} content[${String(itemIndex)}]: "${repeatedInner}"` };
        }
        if (inner.type === "tool_reference") {
          replace(item);
        }
      }
    }
  }
  return edits.length === 0 ? { kind: "unchanged" } : { kind: "planned", edits, named };
}
