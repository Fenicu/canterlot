import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { SvelteMap } from "svelte/reactivity";
import Timeline from "#lib/timeline/Timeline.svelte";
import { BlockModel } from "#lib/stores/blocks.js";
import { TimelineModel, type TimelineEntry } from "#lib/stores/timeline.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import { RoutineReportsModel } from "#lib/routines/reports.js";

vi.mock("#lib/timeline/EventEntry.svelte", () => ({ default: () => undefined }));
vi.mock("#lib/timeline/UserBubble.svelte", () => ({ default: () => undefined }));

class Quiet {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

const NOW = Date.parse("2026-11-25T10:00:00.000Z");
const CARD = "<box><text>Схема из ленты</text></box>";

function entry(): TimelineEntry {
  const block = new BlockModel("b-dil", "text");
  block.mainAssistantText = true;
  block.agent = "main";
  block.parentId = null;
  block.text = CARD;
  block.state = "final";
  block.rev = 1;
  block.inputCommandId = "run";
  block.createdSeq = "1";
  block.createdAt = NOW - 60_000;
  block.startedAt = block.createdAt;
  block.finishedAt = block.createdAt;
  return { kind: "block", key: `block:${block.id}`, seq: "1", block };
}

function chatOf(detail: Record<string, unknown> | null): ChatStore {
  const timeline = new TimelineModel();
  timeline.applyHistoryPage([entry()], "tail");
  return {
    id: "c",
    detail,
    timeline,
    routineReports: new RoutineReportsModel(),
    blocks: new SvelteMap(),
    requests: { items: new SvelteMap() },
    deltaMarks: [],
    deltaSerial: 0,
    jumpRequest: null,
    takeJumpRequest: () => null,
    markRead: () => undefined,
    activity: null,
    queue: null,
    compacting: false,
    settings: { effective: null },
  } as unknown as ChatStore;
}

describe("контекст ленты для карточек DIL", () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    vi.stubGlobal("ResizeObserver", Quiet);
    vi.stubGlobal("IntersectionObserver", Quiet);
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(4000);
  });

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.textContent = "";
  });

  function render(detail: Record<string, unknown> | null): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, { target, props: { chat: chatOf(detail), now: NOW } });
    flushSync();
    return target;
  }

  const withHarness = (id?: string) => ({
    harness: id === undefined ? { title: "Без id" } : { id, title: id, provider: id },
    parent_id: null,
    side_of: null,
  });

  for (const id of ["claude_code", "codex", "opencode", "pi"]) {
    it(`supported_harness_${id}_shows_the_card`, () => {
      const target = render(withHarness(id));
      expect(target.querySelector('[data-dil="card"]')).not.toBeNull();
    });
  }

  it("root_with_zero_spawn_depth_shows_the_card", () => {
    const target = render({ ...withHarness("pi"), spawn_depth: 0 });
    expect(target.querySelector('[data-dil="card"]')).not.toBeNull();
  });

  const rejected: Array<[string, Record<string, unknown> | null]> = [
    ["cloud_system", withHarness("cloud")],
    ["unknown_harness", withHarness("gemini-cli")],
    ["harness_without_id", withHarness()],
    ["no_detail", null],
    ["child_session", { ...withHarness("pi"), parent_id: "parent-1" }],
    ["side_chat", { ...withHarness("pi"), side_of: "parent-1" }],
    ["orphan_delegate", { ...withHarness("pi"), parent_id: null, spawn_depth: 1, side_of: null }],
  ];
  for (const [name, detail] of rejected) {
    it(`rejects_${name}`, () => {
      const target = render(detail);
      expect(target.querySelector('[data-dil="card"]'), name).toBeNull();
      expect(target.querySelector("[data-dil-document]"), name).toBeNull();
      expect(target.textContent).toContain("Схема из ленты");
    });
  }
});
