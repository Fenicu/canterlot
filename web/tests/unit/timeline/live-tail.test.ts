import { describe, expect, it } from "vitest";
import { liveTailKey } from "#lib/timeline/virtual.js";

const row = (key: string, live: boolean) => ({ key, live });

describe("timeline/liveTailKey", () => {
  it("без строк мерить нечего", () => {
    expect(liveTailKey([], 0, 0)).toBe(null);
  });

  it("уснувший хвост отдельно не меряется", () => {
    const rows = [row("a", false), row("b", false)];
    expect(liveTailKey(rows, 0, 1)).toBe(null);
  });

  it("идущий хвост вне окна меряется отдельно", () => {
    const rows = [row("a", false), row("b", false), row("c", true)];
    expect(liveTailKey(rows, 0, 2)).toBe("c");
  });

  it("идущий хвост в окне отдельно не меряется", () => {
    const rows = [row("a", false), row("b", true)];
    expect(liveTailKey(rows, 0, 2)).toBe(null);
  });

  it("живёт не хвост, а середина: отдельно мерить нечего", () => {
    const rows = [row("a", true), row("b", false)];
    expect(liveTailKey(rows, 0, 1)).toBe(null);
  });
});
