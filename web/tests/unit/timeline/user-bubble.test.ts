import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import UserBubble from "#lib/timeline/UserBubble.svelte";
import { freshInput } from "#lib/stores/inputs.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";

vi.mock("#lib/ui/Sheet.svelte", () => ({ default: () => undefined }));
const ops = new Map<string, { state: string }>();
const retryNow = vi.fn();
vi.mock("#lib/app/runtime.js", () => ({
  getRuntime: () => ({ journal: { ops, retryNow }, drafts: {} }),
}));

describe("timeline/UserBubble optimistic", () => {
  let instance: ReturnType<typeof mount> | undefined;
  beforeEach(() => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query.includes("reduce"),
      media: query,
      addEventListener() {},
      removeEventListener() {},
    }));
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
    ops.clear();
    retryNow.mockClear();
  });

  function render(state: "saving" | "queued" | "on_machine" | "transmitting") {
    const input = freshInput("k1", "привет", 1);
    input.state = state;
    input.optimistic = true;
    input.placement = "feed";
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(UserBubble, { target, props: { input, chat: { id: "c" } as unknown as ChatStore } });
    flushSync();
    return target;
  }

  it("a_bubble_not_yet_confirmed_shows_the_first_stage_and_never_the_acceptance", () => {
    const target = render("saving");
    expect(target.textContent).toContain("Сохраняется");
    expect(target.textContent).not.toContain("Принято");
    expect(target.querySelector("[data-optimistic]")).not.toBeNull();
  });

  it("a_queued_bubble_says_so_in_words", () => {
    expect(render("queued").textContent).toContain("В очереди");
  });

  it("a_steered_message_being_sent_is_neutral_and_offers_no_retry", () => {
    // Вливание с медленным доказательством: обычная передача, не тревога.
    const target = render("transmitting");
    expect(target.querySelector('[data-state="transmitting"]')).not.toBeNull();
    expect(target.textContent).toContain("Передаётся");
    expect(target.textContent).not.toContain("Приём не подтверждён");
    expect(target.textContent).not.toContain("Отправить повторно как новое");
  });

  it("a_send_the_hub_has_not_confirmed_offers_a_retry_inside_the_bubble", () => {
    ops.set("k1", { state: "unknown" });
    const target = render("saving");
    expect(target.textContent).toContain("Отправка не подтверждена");
    const button = [...target.querySelectorAll("button")].find((item) => item.textContent === "Повторить сейчас");
    button?.click();
    expect(retryNow).toHaveBeenCalledWith("k1");
  });

  const INPUT_ID = "00000000-0000-4000-8000-0000000000b1";
  const MORE_LABEL = "Действия с сообщением";

  function renderAccepted(options: {
    agentWorking?: boolean;
    createdAt?: number | null;
    bookmarked?: boolean;
    toggle?: ReturnType<typeof vi.fn>;
    onBranch?: (id: string) => void;
    onRewind?: (id: string) => void;
    rewoundBy?: string | null;
  } = {}) {
    const input = freshInput("k1", "тест подсказок", options.createdAt === null ? 0 : (options.createdAt ?? Date.UTC(2026, 11, 14, 14, 29)));
    if (options.createdAt === null) input.createdAt = null;
    input.id = INPUT_ID;
    input.state = "accepted";
    input.feedSeq = "12";
    input.placement = "feed";
    if (options.rewoundBy) input.rewoundBy = options.rewoundBy;
    const bookmarks = options.bookmarked === undefined && !options.toggle
      ? null
      : ({ has: () => options.bookmarked === true, toggle: options.toggle ?? vi.fn() } as never);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(UserBubble, {
      target,
      props: {
        input,
        chat: { id: "c", activity: null, queue: { run_slot: "free" } } as unknown as ChatStore,
        agentWorking: options.agentWorking ?? false,
        bookmarks,
        onBranch: options.onBranch,
        onRewind: options.onRewind
      }
    });
    flushSync();
    return target;
  }

  const moreButton = (target: HTMLElement) => target.querySelector<HTMLButtonElement>(`button[aria-label="${MORE_LABEL}"]`);
  const menuItems = (target: HTMLElement) =>
    [...target.querySelectorAll<HTMLElement>('[role="menuitem"]')].map((item) => item.textContent?.trim());
  const pointer = (type: string, x = 0, y = 0, pointerType = "touch") => {
    const event = new Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { pointerType, clientX: x, clientY: y });
    return event;
  };

  it("an_accepted_bubble_hides_the_success_label_and_track_but_keeps_time_and_sr_status", () => {
    const target = renderAccepted({ agentWorking: true });
    expect(target.querySelector(".st")).toBeNull();
    expect(target.querySelector(".status")?.textContent).not.toContain("Принято");
    expect(target.querySelector(".status")?.textContent).not.toContain("Агент работает");
    const time = target.querySelector<HTMLElement>(".status time");
    expect(time).not.toBeNull();
    expect(time?.getAttribute("datetime")).toContain("T14:29");
    expect([...target.querySelectorAll(".sr-only")].map((node) => node.textContent)).toContain("Принято агентом");
  });

  it("an_accepted_bubble_without_a_timestamp_shows_no_fake_time", () => {
    const target = renderAccepted({ createdAt: null });
    expect(target.querySelector("time")).toBeNull();
    expect([...target.querySelectorAll(".sr-only")].map((node) => node.textContent)).toContain("Принято агентом");
  });

  it("a_cancelled_bubble_keeps_its_visible_label", () => {
    const target = renderAccepted();
    void unmount(instance!);
    instance = undefined;
    const input = freshInput("k1", "тест подсказок", 0);
    input.state = "cancelled";
    input.placement = "feed";
    const host = document.createElement("div");
    document.body.appendChild(host);
    instance = mount(UserBubble, { target: host, props: { input, chat: { id: "c" } as unknown as ChatStore } });
    flushSync();
    expect(host.querySelector(".status")?.textContent).toContain("Отменено");
    expect(target).toBeTruthy();
  });

  it("the_more_button_opens_an_ordered_menu_and_bookmark_state_shows_in_its_label", async () => {
    const onBranch = vi.fn();
    const onRewind = vi.fn();
    const toggle = vi.fn();
    const target = renderAccepted({ onBranch, onRewind, toggle, bookmarked: true });
    const trigger = moreButton(target)!;
    expect(trigger).not.toBeNull();
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(menuItems(target)).toEqual([]);
    trigger.click();
    flushSync();
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    expect(menuItems(target)).toEqual(["Откатить сюда", "Ветка отсюда", "Убрать из избранного"]);
    const branchItem = [...target.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((item) => item.textContent?.trim() === "Ветка отсюда")!;
    branchItem.click();
    flushSync();
    expect(onBranch).toHaveBeenCalledWith(INPUT_ID);
    expect(menuItems(target)).toEqual([]);
    expect(onRewind).not.toHaveBeenCalled();
    expect(toggle).not.toHaveBeenCalled();
  });

  it("the_menu_bookmark_item_toggles_the_bookmark", async () => {
    const toggle = vi.fn();
    const target = renderAccepted({ toggle, bookmarked: false });
    moreButton(target)!.click();
    flushSync();
    await tick();
    [...target.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((item) => item.textContent?.trim() === "В избранное")!.click();
    flushSync();
    expect(toggle).toHaveBeenCalledWith("input", INPUT_ID);
    expect(document.activeElement).toBe(moreButton(target));
    expect(menuItems(target)).toEqual([]);
  });

  it("keeps the bookmark disabled while the store is unavailable", () => {
    const target = renderAccepted();
    moreButton(target)!.click();
    flushSync();
    expect(menuItems(target)).toEqual(["В избранное"]);
    expect(target.querySelector('[role="menuitem"]')?.getAttribute("aria-disabled")).toBe("true");
  });

  it("escape_closes_the_menu_and_returns_focus_to_the_trigger", async () => {
    const target = renderAccepted({ onBranch: vi.fn() });
    const trigger = moreButton(target)!;
    trigger.click();
    flushSync();
    await Promise.resolve();
    flushSync();
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    flushSync();
    expect(menuItems(target)).toEqual([]);
    expect(document.activeElement).toBe(trigger);
  });

  it("a_pointer_down_outside_closes_the_menu", () => {
    const target = renderAccepted({ onBranch: vi.fn() });
    moreButton(target)!.click();
    flushSync();
    expect(menuItems(target).length).toBeGreaterThan(0);
    document.body.dispatchEvent(pointer("pointerdown", 3, 3, "mouse"));
    flushSync();
    expect(menuItems(target)).toEqual([]);
  });

  it("no_more_button_when_no_action_is_eligible", () => {
    const target = renderAccepted({ rewoundBy: "00000000-0000-4000-8000-0000000000d1" });
    expect(moreButton(target)).toBeNull();
  });

  it("a_touch_long_press_on_the_text_opens_the_menu", () => {
    vi.useFakeTimers();
    try {
      const target = renderAccepted({ onBranch: vi.fn() });
      const text = target.querySelector(".text")!;
      text.dispatchEvent(pointer("pointerdown", 10, 10));
      vi.advanceTimersByTime(500);
      flushSync();
      expect(menuItems(target)).toContain("Ветка отсюда");
    } finally {
      vi.useRealTimers();
    }
  });

  it("movement_cancels_a_long_press_so_scrolling_or_selection_keeps_the_gesture", () => {
    vi.useFakeTimers();
    try {
      const target = renderAccepted({ onBranch: vi.fn() });
      const text = target.querySelector(".text")!;
      text.dispatchEvent(pointer("pointerdown", 10, 10));
      text.dispatchEvent(pointer("pointermove", 10, 42));
      vi.advanceTimersByTime(700);
      flushSync();
      expect(menuItems(target)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a_long_press_starting_on_a_button_does_not_open_the_menu", () => {
    vi.useFakeTimers();
    try {
      const target = renderAccepted({ onBranch: vi.fn() });
      moreButton(target)!.dispatchEvent(pointer("pointerdown", 10, 10));
      vi.advanceTimersByTime(700);
      flushSync();
      expect(menuItems(target)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a_context_menu_after_movement_does_not_open_the_menu_or_steal_selection", () => {
    vi.useFakeTimers();
    try {
      const target = renderAccepted({ onBranch: vi.fn() });
      const text = target.querySelector(".text")!;
      text.dispatchEvent(pointer("pointerdown", 10, 10));
      text.dispatchEvent(pointer("pointermove", 10, 42));
      const prevented = !text.dispatchEvent(pointer("contextmenu", 10, 42));
      vi.advanceTimersByTime(700);
      flushSync();
      expect(menuItems(target)).toEqual([]);
      expect(prevented).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a_long_press_in_a_wide_feed_container_preserves_native_selection", () => {
    vi.useFakeTimers();
    try {
      const wide = document.createElement("div");
      wide.className = "feed-wrap";
      document.body.appendChild(wide);
      Object.defineProperty(wide, "getBoundingClientRect", { value: () => ({ width: 1200, height: 800, x: 0, y: 0 }) });
      const input = freshInput("k1", "тест подсказок", 0);
      input.id = INPUT_ID;
      input.state = "accepted";
      input.feedSeq = "12";
      input.placement = "feed";
      instance = mount(UserBubble, { target: wide, props: { input, chat: { id: "c" } as unknown as ChatStore, onBranch: vi.fn() } });
      flushSync();
      wide.querySelector(".text")!.dispatchEvent(pointer("pointerdown", 10, 10));
      vi.advanceTimersByTime(700);
      flushSync();
      expect(menuItems(wide)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a_repeat_tap_on_the_trigger_closes_even_when_focus_leaves_the_menu_to_it_first", async () => {
    const target = renderAccepted({ onBranch: vi.fn() });
    const trigger = moreButton(target)!;
    trigger.click();
    flushSync();
    expect(menuItems(target).length).toBeGreaterThan(0);
    const firstItem = target.querySelector<HTMLElement>('[role="menuitem"]')!;
    firstItem.dispatchEvent(new FocusEvent("focusout", { bubbles: true, relatedTarget: trigger }));
    flushSync();
    trigger.click();
    flushSync();
    expect(menuItems(target)).toEqual([]);
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
  });

  it("a_pointer_down_on_another_bubbles_trigger_closes_this_menu", () => {
    const first = renderAccepted({ onBranch: vi.fn() });
    const firstTrigger = moreButton(first)!;
    firstTrigger.click();
    flushSync();
    expect(menuItems(first).length).toBeGreaterThan(0);
    const second = renderAccepted({ onBranch: vi.fn() });
    const secondTrigger = moreButton(second)!;
    secondTrigger.dispatchEvent(pointer("pointerdown", 5, 5, "mouse"));
    flushSync();
    expect(menuItems(first)).toEqual([]);
    expect(secondTrigger).toBeTruthy();
  });

  it("a_long_press_while_editing_does_not_open_the_menu", () => {
    vi.useFakeTimers();
    try {
      const queued = freshInput("k1", "привет", 0);
      queued.id = INPUT_ID;
      queued.state = "queued";
      queued.placement = "feed";
      const host = document.createElement("div");
      document.body.appendChild(host);
      instance = mount(UserBubble, { target: host, props: { input: queued, chat: { id: "c", activity: null, queue: { run_slot: "free" } } as unknown as ChatStore } });
      flushSync();
      const target = host;
      [...target.querySelectorAll("button")].find((item) => item.textContent === "Изменить")!.click();
      flushSync();
      target.querySelector('[data-unsaved-edit]')!.dispatchEvent(pointer("pointerdown", 10, 10));
      vi.advanceTimersByTime(700);
      flushSync();
      expect(menuItems(target)).toEqual([]);
      expect(moreButton(target)).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });
});
