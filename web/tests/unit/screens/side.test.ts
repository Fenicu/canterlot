import { describe, expect, it } from "vitest";
import { SIDE_WAIT_HINT, sideHint } from "#lib/screens/chat/side.js";

describe("side chat hint", () => {
  it("waits for idle on harnesses whose fork needs a stopped parent", () => {
    expect(sideHint("opencode", "working")).toBe(SIDE_WAIT_HINT);
    expect(sideHint("pi", "working")).toBe(SIDE_WAIT_HINT);
    expect(sideHint("pi", "stalled")).toBe(SIDE_WAIT_HINT);
  });

  it("says nothing when the session is already idle or the harness forks live", () => {
    expect(sideHint("pi", "idle")).toBeNull();
    expect(sideHint("opencode", "idle")).toBeNull();
    expect(sideHint("claude_code", "working")).toBeNull();
    expect(sideHint("", "working")).toBeNull();
  });
});
