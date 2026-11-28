import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { SvelteMap } from "svelte/reactivity";
import Timeline from "#lib/timeline/Timeline.svelte";
import { TimelineModel } from "#lib/stores/timeline.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import { RoutineReportsModel } from "#lib/routines/reports.js";
import { InterruptControl } from "#lib/composer/interrupt.svelte.js";
import { endTurn, interruptEvent, startTurn, warmChat } from "../stores/interrupt-turns.js";

vi.mock("#lib/timeline/EventEntry.svelte", () => ({ default: () => undefined }));
vi.mock("#lib/timeline/UserBubble.svelte", () => ({ default: () => undefined }));

class Quiet {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

const OLD_INTERRUPT = "0198f1a0-0000-7000-8000-00000000d001";
const NOW = Date.parse("2026-11-25T10:00:00.000Z");

// Хода нет: прерванный ход и следующий за ним уже кончились.
function idleChat(interrupt: Record<string, unknown> | null): ChatStore {
  return {
    id: "c",
    timeline: new TimelineModel(),
    routineReports: new RoutineReportsModel(),
    blocks: new SvelteMap(),
    requests: { items: new SvelteMap() },
    deltaMarks: [],
    deltaSerial: 0,
    jumpRequest: null,
    takeJumpRequest: () => null,
    markRead: () => undefined,
    activity: { state: "idle", since: "2026-11-25T09:58:00.000Z" },
    queue: { queued: 0, pause_reasons: [], hold_reasons: [], run_slot: "free" },
    interrupt,
  } as unknown as ChatStore;
}

describe("interrupt outcome row", () => {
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

  function render(chat: ChatStore, interrupt: InterruptControl): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, { target, props: { chat, now: NOW, interrupt } });
    flushSync();
    return target;
  }

  const outcome = (target: HTMLElement) => target.querySelector('[data-role="interrupt-outcome"]')?.textContent?.trim() ?? null;

  it("interrupted_turn_shows_its_outcome_until_the_next_turn", () => {
    const record = { command_id: OLD_INTERRUPT, status: "completed" };
    const control = new InterruptControl({ conversationId: "c" });
    control.applyStatus(record.status, record.command_id);
    expect(outcome(render(idleChat(record), control))).toBe("Прервано");
  });
});

describe("interrupt outcome row after re-opening a warm chat", () => {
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

  // Экран чата создаёт кнопку прерывания заново при каждом открытии и отдаёт ей запись хранилища.
  function reopen(chat: ChatStore): HTMLElement {
    if (instance) void unmount(instance);
    document.body.textContent = "";
    const control = new InterruptControl({ conversationId: chat.id });
    const record = chat.interrupt as { status?: string; command_id?: string } | null;
    if (record?.status) control.applyStatus(record.status, record.command_id ?? null);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, { target, props: { chat, now: NOW, interrupt: control } });
    flushSync();
    return target;
  }

  const outcome = (target: HTMLElement) => target.querySelector('[data-role="interrupt-outcome"]')?.textContent?.trim() ?? null;

  it("outcome_of_an_interrupt_before_a_finished_turn_does_not_return_on_reopen", () => {
    const chat = warmChat();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD_INTERRUPT, "sent_to_agent");
    interruptEvent(chat, OLD_INTERRUPT, "acknowledged");
    interruptEvent(chat, OLD_INTERRUPT, "completed");
    endTurn(chat);
    startTurn(chat, "i2");
    endTurn(chat);
    expect(outcome(reopen(chat))).toBeNull();
  });

  it("late_completion_of_an_earlier_interrupt_does_not_mark_the_next_turn", () => {
    const chat = warmChat();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD_INTERRUPT, "acknowledged");
    endTurn(chat);
    startTurn(chat, "i2");
    interruptEvent(chat, OLD_INTERRUPT, "completed");
    endTurn(chat);
    expect(outcome(reopen(chat))).toBeNull();
  });

  it("interrupt_of_the_last_turn_still_shows_after_reopen", () => {
    const chat = warmChat();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD_INTERRUPT, "acknowledged");
    interruptEvent(chat, OLD_INTERRUPT, "completed");
    endTurn(chat);
    expect(outcome(reopen(chat))).toBe("Прервано");
    expect(outcome(reopen(chat))).toBe("Прервано");
  });
});
