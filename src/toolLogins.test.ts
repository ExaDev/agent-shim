import { describe, expect, it } from "vitest";

import { withoutToolLogin, withToolLogin } from "./toolLogins";

describe("withToolLogin", () => {
  it("sets a surface to a lender's id, replacing one it already named and leaving the rest", () => {
    expect(withToolLogin({ design: "old" }, "design", "home")).toEqual({ design: "home" });
    expect(withToolLogin({ design: "home" }, "pages", "spare")).toEqual({ design: "home", pages: "spare" });
    expect(withToolLogin(undefined, "web-search", "home")).toEqual({ "web-search": "home" });
  });
});

describe("withoutToolLogin", () => {
  const current = { design: "home", pages: "spare" };

  it("takes out one surface, keeping the rest", () => {
    expect(withoutToolLogin(current, "design")).toEqual({ pages: "spare" });
  });

  it("takes out everything with no surface named", () => {
    expect(withoutToolLogin(current, undefined)).toEqual({});
  });
});
