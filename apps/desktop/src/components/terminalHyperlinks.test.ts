import { describe, expect, it } from "vitest";

import { HYPERLINK_CONFIRM_WINDOW_MS, createHyperlinkGate, hyperlinkDestination } from "./terminalHyperlinks";

describe("terminal hyperlinks", () => {
  it("open a web link whose text names no other site, in its parsed form", () => {
    const gate = createHyperlinkGate();
    expect(gate.decide("https://Example.com/docs", "the docs")).toEqual({ action: "open", href: "https://example.com/docs" });
    expect(gate.decide("http://example.com/a", "example.com/a")).toEqual({ action: "open", href: "http://example.com/a" });
    expect(gate.decide("https://github.com/org/repo/pull/7", "https://github.com/org/repo/pull/7")).toMatchObject({ action: "open" });
  });

  it("refuse everything that is not http or https", () => {
    const gate = createHyperlinkGate();
    for (const uri of [
      "file:///etc/passwd",
      "javascript:alert(1)",
      "java\nscript:alert(1)",
      "data:text/html,<script>alert(1)</script>",
      "mailto:someone@example.com",
      "tel:+15551234567",
      "vscode://file/etc/passwd",
      "repomon://203.0.113.5:7878#token",
      "https://github.com@evil.example/",
      "not a url",
      "",
    ]) {
      expect(gate.decide(uri, "click here"), JSON.stringify(uri)).toEqual({
        action: "refuse",
        message: "Link not opened. Only web links open from the terminal.",
      });
    }
  });

  it("show the real destination first when the text names a different site, then open on the second click", () => {
    const gate = createHyperlinkGate();
    const first = gate.decide("https://evil.example/login", "https://github.com/org/repo");
    expect(first).toEqual({
      action: "confirm",
      href: "https://evil.example/login",
      message: "This link goes to https://evil.example/login, not the address it shows. Click it again to open it.",
    });
    expect(gate.decide("https://evil.example/login", "https://github.com/org/repo")).toEqual({
      action: "open",
      href: "https://evil.example/login",
    });
    // The confirmation is spent: the next click asks again.
    expect(gate.decide("https://evil.example/login", "https://github.com/org/repo").action).toBe("confirm");
  });

  it("do not carry a confirmation over to a different link or past its window", () => {
    let time = 1_000;
    const gate = createHyperlinkGate(() => time);
    expect(gate.decide("https://evil.example/a", "github.com").action).toBe("confirm");
    expect(gate.decide("https://other.example/b", "github.com").action).toBe("confirm");
    // The first link was displaced by the second, so it has to be confirmed afresh.
    expect(gate.decide("https://evil.example/a", "github.com").action).toBe("confirm");
    time += HYPERLINK_CONFIRM_WINDOW_MS + 1;
    expect(gate.decide("https://evil.example/a", "github.com").action).toBe("confirm");
    time += 10;
    expect(gate.decide("https://evil.example/a", "github.com").action).toBe("open");
  });

  it("keep a very long destination readable in the notice", () => {
    const gate = createHyperlinkGate();
    const decision = gate.decide(`https://evil.example/${"a".repeat(500)}`, "github.com");
    expect(decision.action).toBe("confirm");
    expect(decision.action === "confirm" && decision.message.length).toBeLessThan(220);
    expect(decision.action === "confirm" && decision.href.length).toBeGreaterThan(500);
  });

  it("name the destination for a tooltip, and nothing for a link that will not open", () => {
    expect(hyperlinkDestination("HTTPS://Example.com/a b")).toBe("https://example.com/a%20b");
    expect(hyperlinkDestination("file:///etc/passwd")).toBe("");
    expect(hyperlinkDestination("mailto:someone@example.com")).toBe("");
  });
});
