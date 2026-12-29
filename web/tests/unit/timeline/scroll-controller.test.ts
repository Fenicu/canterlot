import { afterEach, describe, expect, it, vi } from "vitest";
import { ScrollController } from "#lib/timeline/scrollController.js";
import { viewAnchor } from "#lib/timeline/virtual.js";

/** Прокручиваемый узел с настраиваемой геометрией: браузер сам прижимает scrollTop к пределу. */
function scroller(content: number, view: number, top = 0) {
  const listeners = new Map<string, (() => void)[]>();
  let position = top;
  const el = {
    scrollHeight: content,
    clientHeight: view,
    get scrollTop() {
      return position;
    },
    set scrollTop(value: number) {
      position = Math.max(0, Math.min(value, el.scrollHeight - el.clientHeight));
    },
    addEventListener: (type: string, fn: () => void) => listeners.set(type, [...(listeners.get(type) ?? []), fn]),
    removeEventListener: () => undefined,
  };
  const emit = (type: string) => (listeners.get(type) ?? []).forEach((fn) => fn());
  const fire = () => emit("scroll");
  return {
    el: el as unknown as HTMLElement,
    scroll(to: number) {
      el.scrollTop = to;
      fire();
    },
    /** Колесо владельца: событие wheel приходит раньше сдвига. */
    wheel(to: number) {
      emit("wheel");
      el.scrollTop = to;
      fire();
    },
    emit,
    /** Окно стало выше: предел прокрутки снизился, браузер прижал scrollTop и прислал scroll. */
    grow(view: number, content = el.scrollHeight) {
      el.clientHeight = view;
      const clampedTo = el.scrollHeight - el.clientHeight;
      el.scrollHeight = content;
      const max = clampedTo;
      if (el.scrollTop > max) {
        el.scrollTop = max;
        fire();
      }
    },
    shrink(view: number) {
      el.clientHeight = view;
    },
    /** Промежуточная раскладка без события: высота проседает (браузер прижимает scrollTop), потом снова растёт. */
    dip(content: number, after: number) {
      el.scrollHeight = content;
      el.scrollTop = position;
      return () => {
        el.scrollHeight = after;
      };
    },
    fire,
  };
}

describe("timeline/ScrollController", () => {
  afterEach(() => vi.useRealTimers());

  it("a_scroll_clamped_by_a_taller_window_is_not_the_owner_leaving_the_bottom", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    controller.onContentChange("resize");
    view.shrink(400);
    controller.onContentChange("resize");
    view.scroll(600);
    expect(controller.pinned).toBe(true);
    view.grow(500);
    expect(controller.pinned).toBe(true);
    controller.onContentChange("tail-growth");
    expect(controller.showJump).toBe(false);
  });

  it("a_clamp_in_the_frame_where_a_new_tail_arrives_is_not_the_owner_either", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.shrink(400);
    controller.onContentChange("resize");
    view.scroll(600);
    view.grow(500, 1135);
    expect(controller.pinned).toBe(true);
    controller.onContentChange("tail-growth");
    expect(controller.showJump).toBe(false);
  });

  it("the_owner_scrolling_up_still_unpins", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.wheel(200);
    expect(controller.pinned).toBe(false);
  });

  it("a_scroll_without_a_gesture_on_an_unchanged_feed_is_still_the_owner", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.scroll(200);
    expect(controller.pinned).toBe(false);
  });

  it("a_climb_without_a_gesture_on_a_changed_feed_returns_to_the_bottom", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    controller.jumpToBottom();
    // Хвост на миг стал короче, браузер прижал scrollTop, к событию прокрутки хвост вырос снова.
    const el = view.el as unknown as { scrollHeight: number };
    el.scrollHeight = 900;
    view.el.scrollTop = 400;
    el.scrollHeight = 1100;
    view.fire();
    expect(controller.pinned).toBe(true);
    expect(view.el.scrollTop).toBe(600);
  });

  it("a_climb_after_a_content_change_without_a_new_height_returns_to_the_bottom", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    controller.jumpToBottom();
    // Строка домерилась той же высоты, но scrollTop успел прижаться к промежуточной раскладке.
    controller.onContentChange("height-above");
    view.el.scrollTop = 300;
    view.fire();
    expect(controller.pinned).toBe(true);
    expect(view.el.scrollTop).toBe(500);
  });

  it("touch_momentum_after_the_finger_lifts_still_belongs_to_the_owner", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.emit("touchstart");
    view.emit("touchend");
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 1200;
    view.scroll(300);
    expect(controller.pinned).toBe(false);
  });

  it("tail_growth_reaches_the_bottom_before_the_next_frame", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 1200;
    controller.onContentChange("tail-growth");
    // Следующий кадр ещё не наступил: подвал не должен успеть уехать вверх.
    expect(view.el.scrollTop).toBe(700);
  });

  it("a_move_the_owner_made_before_the_scroll_event_keeps_the_tail_growth_from_yanking_the_feed", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    // Владелец уже сдвинул ленту, но событие scroll ещё не дошло.
    view.emit("wheel");
    view.el.scrollTop = 200;
    controller.onContentChange("tail-growth");
    expect(view.el.scrollTop).toBe(200);
    expect(controller.pinned).toBe(false);
    expect(controller.showJump).toBe(true);
  });

  it("a_move_before_the_resize_does_not_look_like_the_owner_is_still_at_the_bottom", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.emit("wheel");
    view.el.scrollTop = 200;
    controller.onContentChange("resize");
    expect(view.el.scrollTop).toBe(200);
    expect(controller.pinned).toBe(false);
  });

  it("jump_to_bottom_after_an_unreported_move_still_reaches_the_bottom", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.el.scrollTop = 200;
    controller.jumpToBottom();
    expect(view.el.scrollTop).toBe(500);
    expect(controller.pinned).toBe(true);
  });

  it("a_clamp_on_a_passing_layout_that_regrew_before_the_scroll_event_keeps_the_bottom", () => {
    const view = scroller(18_000, 600, 17_400);
    const controller = new ScrollController(view.el);
    controller.jumpToBottom();
    // Окно перестраивается: на одной из раскладок лента на миг ниже, scrollTop прижат к ней.
    const regrow = view.dip(15_000, 18_000);
    regrow();
    // Перестройку окна видно по правкам ленты, даже если высота вернулась к прежней.
    controller.onContentChange("height-above");
    // Событие прокрутки от прижатия приходит, когда высота уже вернулась.
    view.fire();
    expect(controller.pinned).toBe(true);
    expect(view.el.scrollTop).toBe(17_400);
  });

  it("a_wheel_up_while_the_feed_changes_still_unpins", () => {
    const view = scroller(18_000, 600, 17_400);
    const controller = new ScrollController(view.el);
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 18_200;
    view.wheel(9_000);
    expect(controller.pinned).toBe(false);
  });

  it("a_slow_frame_does_not_turn_the_owners_move_into_a_stale_pin", () => {
    // Часы идут, кадры нет: с жеста не прошло ни одного кадра.
    vi.useFakeTimers({ toFake: ["performance"] });
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    // Владелец ушёл вверх колесом, но кадр с ростом хвоста приходит позже срока жеста:
    // под замедлением процессора и нагрузкой кадр длится дольше 400 мс.
    view.emit("wheel");
    view.el.scrollTop = 200;
    vi.advanceTimersByTime(900);
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 1200;
    controller.onContentChange("tail-growth");
    expect(view.el.scrollTop).toBe(200);
    expect(controller.pinned).toBe(false);
  });

  it("owner_is_idle_without_a_gesture", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    expect(controller.ownerActive).toBe(false);
    // Программная прокрутка без жеста — не жест владельца.
    view.scroll(200);
    expect(controller.ownerActive).toBe(false);
  });

  it("a_wheel_marks_the_owner_active", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.emit("wheel");
    expect(controller.ownerActive).toBe(true);
  });

  it("a_touch_marks_the_owner_active_until_time_and_frames_pass", () => {
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame"] });
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    view.emit("touchstart");
    expect(controller.ownerActive).toBe(true);
    view.emit("touchend");
    // Жест живёт дольше срока в миллисекундах и дольше нескольких кадров:
    // плавная прокрутка едет сотни миллисекунд одним жестом.
    vi.advanceTimersByTime(200);
    expect(controller.ownerActive).toBe(true);
    vi.advanceTimersByTime(500);
    expect(controller.ownerActive).toBe(false);
  });

  it("a_cost_line_growing_under_the_finger_at_the_bottom_does_not_move_the_feed", () => {
    const view = scroller(1000, 500, 500);
    const controller = new ScrollController(view.el);
    // Палец на прижатой ленте: строка расхода под ответом становится выше.
    view.emit("touchstart");
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 1030;
    controller.onContentChange("resize");
    expect(view.el.scrollTop).toBe(500);
  });

  it("a_drag_back_to_the_bottom_while_touching_pins_only_after_the_finger_lifts", () => {
    const view = scroller(1200, 500, 700);
    const controller = new ScrollController(view.el);
    view.emit("touchstart");
    view.scroll(500);
    // Владелец вернулся к низу, но палец ещё на ленте.
    view.scroll(665);
    expect(controller.pinned).toBe(false);
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 1210;
    controller.onContentChange("resize");
    expect(view.el.scrollTop).toBe(665);
    view.emit("touchend");
    expect(controller.pinned).toBe(true);
  });

  it.each(["touchstart", "wheel"])("resumes following after %s absorbs a shift without moving up", (event) => {
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "setTimeout", "clearTimeout"] });
    const view = scroller(1200, 500, 700);
    let offset = 180;
    const controller = new ScrollController(view.el, {
      onInterrupt: () => {
        controller.absorbShift(offset);
        offset = 0;
      },
    });
    view.emit(event);
    view.fire();
    expect(view.el.scrollTop).toBe(520);
    if (event === "touchstart") view.emit("touchend");
    else view.scroll(560);
    expect(controller.pinned).toBe(true);
    (view.el as unknown as { scrollHeight: number }).scrollHeight = 1300;
    controller.onContentChange("tail-growth");
    vi.advanceTimersByTime(600);
    expect(view.el.scrollTop).toBe(800);
    expect(controller.showJump).toBe(false);
    controller.destroy();
  });

  it("preserves upward travel already applied before the interrupt and scroll events", () => {
    const view = scroller(1200, 500, 700);
    const controller = new ScrollController(view.el, {
      onInterrupt: () => controller.absorbShift(180),
    });
    view.el.scrollTop = 610;
    view.emit("wheel");
    view.fire();
    expect(view.el.scrollTop).toBe(430);
    expect(controller.pinned).toBe(false);
    controller.destroy();
  });

  it("keeps a real upward movement after absorption and follows again on return", () => {
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "setTimeout", "clearTimeout"] });
    const view = scroller(1200, 500, 700);
    const controller = new ScrollController(view.el);
    view.emit("touchstart");
    controller.absorbShift(180);
    view.scroll(450);
    view.emit("touchend");
    controller.onContentChange("content");
    vi.advanceTimersByTime(600);
    expect(controller.pinned).toBe(false);
    expect(view.el.scrollTop).toBe(450);
    view.scroll(700);
    expect(controller.pinned).toBe(true);
    controller.release();
    controller.absorbShift(10);
    view.fire();
    expect(controller.pinned).toBe(false);
    controller.destroy();
  });
});

it("tracks the visible paragraph inside an answer in content coordinates", () => {
  const feed = document.createElement("div");
  feed.getBoundingClientRect = () => new DOMRect(0, 0, 320, 350);
  function child(parent: HTMLElement, y: number, height: number, tag = "div") {
    const node = document.createElement(tag);
    parent.append(node);
    node.getBoundingClientRect = () => new DOMRect(0, y - feed.scrollTop, 320, height);
    return node;
  }
  const row = child(feed, 0, 1000);
  row.dataset.key = "answer";
  const entry = child(row, 200, 800);
  entry.dataset.key = "text";
  const text = child(entry, 200, 800);
  text.className = "text prose";
  child(text, 200, 250, "p");
  child(text, 450, 550, "p");
  feed.scrollTop = 500;
  expect(viewAnchor(feed)).toMatchObject({ key: "text", row: "answer", offset: 450 });
  feed.scrollTop = 620;
  expect(viewAnchor(feed)?.offset).toBe(450);
});
