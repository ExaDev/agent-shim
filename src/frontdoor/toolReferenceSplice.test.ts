import { describe, expect, it } from "vitest";

import { walkTopLevelMembers } from "./topLevelMembers";
import { TOOL_REFERENCE_TEXT_PREFIX, planningReferenceRewrite } from "./toolReferenceSplice";

/** The plan for a body, over the one top-level walk the wrapper already makes. */
function planFor(body: string) {
  const members = walkTopLevelMembers(body);
  if (members === undefined) {
    throw new Error("the fixture body is not a well-formed JSON object");
  }
  return planningReferenceRewrite(body, members);
}

/** The body `edits` applied to, as the text the server would be sent. */
function applied(body: string, edits: readonly { readonly start: number; readonly end: number; readonly replacement?: Buffer }[]): string {
  const text = Buffer.from(body).toString("latin1");
  const parts: string[] = [];
  let at = 0;
  for (const edit of [...edits].sort((a, b) => a.start - b.start)) {
    parts.push(text.slice(at, edit.start));
    if (edit.replacement !== undefined) {
      parts.push(edit.replacement.toString("latin1"));
    }
    at = edit.end;
  }
  parts.push(text.slice(at));
  return Buffer.from(parts.join(""), "latin1").toString("utf8");
}

describe("the plan to rewrite tool_reference items", () => {
  it("is unchanged for a body with no messages member", () => {
    expect(planFor('{"model":"m","tools":[]}')).toEqual({ kind: "unchanged" });
  });

  it("is unchanged for a body whose messages is no array", () => {
    expect(planFor('{"messages":"not an array"}')).toEqual({ kind: "unchanged" });
  });

  it("is unchanged for a body that holds no tool_reference item", () => {
    expect(planFor('{"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}')).toEqual({ kind: "unchanged" });
  });

  it("is unchanged for a body that is no well-formed JSON object", () => {
    expect(walkTopLevelMembers('{"messages":[')).toBeUndefined();
    expect(planningReferenceRewrite('{"messages":[', [])).toEqual({ kind: "unchanged" });
  });

  it("replaces a tool_reference inside a tool_result content array with one text item naming the tool", () => {
    const body = '{"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":[{"type":"tool_reference","tool_name":"mcp__x__y"}]}]}]}';
    const plan = planFor(body);
    expect(plan.kind).toBe("planned");
    if (plan.kind !== "planned") {
      return;
    }
    expect(plan.named).toEqual(["mcp__x__y"]);
    expect(JSON.parse(applied(body, plan.edits))).toEqual({
      messages: [{ role: "user", content: [{ type: "tool_result", tool_use_id: "tu_1", content: [{ type: "text", text: `${TOOL_REFERENCE_TEXT_PREFIX}mcp__x__y` }] }] }],
    });
  });

  it("replaces a tool_reference held directly in a message's content array", () => {
    const body = '{"messages":[{"role":"user","content":[{"type":"tool_reference","tool_name":"Bash"},{"type":"text","text":"Tool loaded."}]}]}';
    const plan = planFor(body);
    if (plan.kind !== "planned") {
      expect(plan).toMatchObject({ kind: "planned" });
      return;
    }
    expect(plan.named).toEqual(["Bash"]);
    expect(JSON.parse(applied(body, plan.edits))).toEqual({
      messages: [{ role: "user", content: [{ type: "text", text: `${TOOL_REFERENCE_TEXT_PREFIX}Bash` }, { type: "text", text: "Tool loaded." }] }],
    });
  });

  it("replaces every reference of a content array that holds only references, so the result is never an empty content array", () => {
    const body = '{"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":[{"type":"tool_reference","tool_name":"a"},{"type":"tool_reference","tool_name":"b"}]}]}]}';
    const plan = planFor(body);
    if (plan.kind !== "planned") {
      expect(plan).toMatchObject({ kind: "planned" });
      return;
    }
    expect(plan.named).toEqual(["a", "b"]);
    const served = JSON.parse(applied(body, plan.edits)) as { messages: { content: { content: unknown[] }[] }[] };
    expect(served.messages[0]?.content[0]?.content).toHaveLength(2);
  });

  it("leaves every byte the edits do not replace exactly as it came, including spacing and an escaped name", () => {
    const body = '{"model":"m", "messages" : [ {  "role":"user",  "content":[{"type":"tool_reference","tool_name":"a\\"b\\\\c","extra":1}] } ] }';
    const plan = planFor(body);
    if (plan.kind !== "planned") {
      expect(plan).toMatchObject({ kind: "planned" });
      return;
    }
    const served = applied(body, plan.edits);
    expect(served.startsWith('{"model":"m", "messages" : [ {  "role":"user",  "content":[')).toBe(true);
    expect(served.endsWith('] } ] }')).toBe(true);
    expect(JSON.parse(served)).toEqual({ model: "m", messages: [{ role: "user", content: [{ type: "text", text: `${TOOL_REFERENCE_TEXT_PREFIX}a"b\\c` }] }] });
  });

  it("names an item with no string tool_name as an unnamed deferred tool, so no reference survives", () => {
    for (const item of ['{"type":"tool_reference"}', '{"type":"tool_reference","tool_name":null}', '{"type":"tool_reference","tool_name":7}', '{"type":"tool_reference","tool_name":["a"]}']) {
      const body = `{"messages":[{"role":"user","content":[${item}]}]}`;
      const plan = planFor(body);
      if (plan.kind !== "planned") {
        expect(`${item}: ${plan.kind}`).toBe(`${item}: planned`);
        continue;
      }
      expect(plan.named).toEqual(["unnamed"]);
      expect(applied(body, plan.edits)).not.toContain("tool_reference");
      expect(JSON.parse(applied(body, plan.edits))).toEqual({ messages: [{ role: "user", content: [{ type: "text", text: "Loaded a deferred tool" }] }] });
    }
  });

  it("skips a message or block that is no object, and a content value that is no array", () => {
    expect(planFor('{"messages":["a string",42,null]}')).toEqual({ kind: "unchanged" });
    expect(planFor('{"messages":[{"role":"user","content":"plain text"}]}')).toEqual({ kind: "unchanged" });
    expect(planFor('{"messages":[{"role":"user","content":[{"type":"tool_result","content":"plain"}]}]}')).toEqual({ kind: "unchanged" });
    expect(planFor('{"messages":[{"role":"user","content":[{"type":"tool_result"}]}]}')).toEqual({ kind: "unchanged" });
  });

  it("rewrites only inside messages, leaving the tools array and every other member alone", () => {
    const body = '{"tools":[{"type":"web_search","tool_reference":"not a block"}],"messages":[{"role":"user","content":[{"type":"tool_reference","tool_name":"a"}]}]}';
    const plan = planFor(body);
    if (plan.kind !== "planned") {
      expect(plan).toMatchObject({ kind: "planned" });
      return;
    }
    const served = JSON.parse(applied(body, plan.edits)) as { tools: unknown[]; messages: unknown[] };
    expect(served.tools).toEqual([{ type: "web_search", tool_reference: "not a block" }]);
    expect(served.messages).toEqual([{ role: "user", content: [{ type: "text", text: `${TOOL_REFERENCE_TEXT_PREFIX}a` }] }]);
  });

  it("does not descend into a tool_result of another type, or into a system block's own list", () => {
    const body = '{"messages":[{"role":"user","content":[{"type":"document","source":{"tool_reference":"x"}},{"type":"image","data":"a"},{"type":"thinking","thinking":"tool_reference"}]}]}';
    expect(planFor(body)).toEqual({ kind: "unchanged" });
  });

  it("is ambiguous for a body that names messages more than once at the top level", () => {
    const plan = planFor('{"messages":[],"messages":[{"role":"user","content":[{"type":"tool_reference","tool_name":"a"}]}]}');
    expect(plan).toEqual({ kind: "ambiguous", where: 'the top level: "messages"' });
  });

  it("is ambiguous for a message or block that names content or type more than once, since which one the server reads differs", () => {
    expect(planFor('{"messages":[{"role":"user","content":[],"content":[{"type":"tool_reference","tool_name":"a"}]}]}')).toEqual({ kind: "ambiguous", where: 'messages[0]: "content"' });
    expect(planFor('{"messages":[{"role":"user","content":[{"type":"tool_result","type":"tool_reference","content":[{"tool_name":"a"}]}]}]}')).toEqual({ kind: "ambiguous", where: 'messages[0] content[0]: "type"' });
  });

  it("reports the message the ambiguity is in, by index", () => {
    expect(planFor('{"messages":[{"role":"user","content":[{"type":"text","text":"ok"}]},{"role":"user","content":[],"content":[{"type":"tool_reference","tool_name":"a"}]}]}')).toEqual({ kind: "ambiguous", where: 'messages[1]: "content"' });
  });
});
