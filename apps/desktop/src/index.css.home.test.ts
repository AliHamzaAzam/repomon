import { readFileSync } from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

/// The Home board's layout rules are container queries, which jsdom does not apply. These read
/// the sheet as written: the widths the board changes at, and the rules each change relies on.
describe("index.css Home board", () => {
  const raw = readFileSync(path.resolve(process.cwd(), "src/index.css"), "utf-8");
  const block = (query: string) => raw.match(new RegExp(`@container \\(${query}\\) \\{[\\s\\S]*?\\n\\}`))?.[0] ?? "";
  const rule = (selector: string) => raw.match(new RegExp(`(^|\\n)${selector.replace(/[.:()>+]/g, "\\$&")} \\{[^}]*\\}`))?.[0] ?? "";

  it("lays recent lanes out in two columns from a 960px pane, before the rail arrives", () => {
    const columns = block("min-width: 960px");
    expect(columns).toContain(".home-lane-grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); }");
    expect(columns).not.toContain(".home-context");
    const rail = block("min-width: 1200px");
    expect(rail).toContain(".home-layout { grid-template-columns: minmax(0, 1fr) 320px; }");
    expect(rail).toContain(".home-context { display: block; }");
    expect(rail).toContain(".home-inline-prs { display: none; }");
    // A state with nothing beside it does not keep an empty rail column.
    expect(rail).toContain(".home-layout.is-bare { grid-template-columns: minmax(0, 1fr); }");
  });

  it("keeps the two-column strips on the same left edge as the section headers and attention rows", () => {
    expect(block("min-width: 960px")).toContain(".home-lane-grid .home-strip { grid-template-columns: 18px minmax(0, 1fr) 80px 28px; padding: 12px 24px; gap: 12px; }");
    expect(rule(".home-attention")).toContain("grid-template-columns: 18px minmax(0, 1fr) minmax(0, auto);");
    expect(rule(".home-attention")).toContain("padding: 12px 24px;");
    expect(rule(".home-section-head")).toContain("padding: 12px 24px 8px;");
  });

  it("draws the task field's focus on its container, not on the input inside it", () => {
    expect(rule(".home-compose-field:focus-within")).toContain("border-color: var(--signal);");
    expect(rule(".home-compose .home-compose-field .home-compose-input:focus-visible")).toContain("outline: none;");
  });

  it("gives every inline answer a 24px target and never truncates a short one", () => {
    expect(rule(".home-answer")).toContain("min-height: 24px;");
    expect(rule(".home-answer.is-short")).toContain("flex-shrink: 0;");
    expect(rule(".home-answer.is-primary")).toContain("background: var(--signal); color: var(--background);");
  });

  it("makes the whole attention row the lane's button and rings the row when it has focus", () => {
    expect(rule(".home-attention-open::after")).toContain("position: absolute; inset: 0;");
    expect(rule(".home-attention .home-attention-open:focus-visible::after")).toContain("outline: 2px solid var(--signal);");
    // The choices sit above the stretched button so they take their own clicks.
    expect(rule(".home-answers")).toContain("z-index: 1;");
  });

  it("lets an answered row leave on the snap spring", () => {
    expect(rule(".home-attention-slot")).toContain("transition: grid-template-rows var(--motion-snap) var(--ease-snap), opacity var(--motion-snap) var(--ease-snap);");
    expect(rule(".home-attention-slot.is-leaving")).toContain("grid-template-rows: 0fr;");
  });

  it("holds the shared empty block's hover tint where its label keeps 4.5:1", () => {
    const hover = rule(".block-action.is-primary:hover:not(:disabled)");
    expect(hover).toContain("var(--signal) 10%");
    expect(hover).not.toMatch(/var\(--signal\) (1[1-9]|[2-9]\d)%/);
  });
});
