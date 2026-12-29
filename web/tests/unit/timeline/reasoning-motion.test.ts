import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { BlockModel } from "#lib/stores/blocks.js";
import { durationMs } from "#lib/motion.js";
import { FeedFolds } from "#lib/timeline/folds.js";
import ReasoningBlock from "#lib/timeline/ReasoningBlock.svelte";

const NOW = Date.parse("2026-12-16T09:00:00.000Z");
const LINE = 24.375;
const WINDOW_LINES = 6;

function rect(width: number, height: number, top = 0): DOMRect {
  return {
    x: 0,
    y: top,
    top,
    left: 0,
    right: width,
    bottom: top + height,
    width,
    height,
    toJSON: () => ({})
  } as DOMRect;
}

function ticker() {
  const queue = new Map<number, FrameRequestCallback>();
  let next = 0;
  let now = 0;
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    const id = ++next;
    queue.set(id, callback);
    return id;
  });
  vi.stubGlobal("cancelAnimationFrame", (id: number) => {
    queue.delete(id);
  });
  const clock = vi.spyOn(performance, "now").mockImplementation(() => now);
  return {
    get now(): number {
      return now;
    },
    pending(): number {
      return queue.size;
    },
    advance(ms = 16): void {
      now += ms;
      const pending = [...queue.values()];
      queue.clear();
      for (const callback of pending) callback(now);
      flushSync();
    },
    dispose(): void {
      clock.mockRestore();
    }
  };
}

function motionTokens(): void {
  const base: Record<string, number> = {
    "--duration-expand": 240,
    "--duration-text-reveal": 180
  };
  vi.stubGlobal("matchMedia", () => ({
    matches: false,
    addEventListener: () => undefined,
    removeEventListener: () => undefined
  }));
  vi.stubGlobal("getComputedStyle", (node: Element) => {
    const token =
      /var\((--[a-z-]+)\)/.exec(
        (node as HTMLElement).style?.transitionDuration ?? ""
      )?.[1] ?? "";
    const scale =
      document.documentElement.style.getPropertyValue("--motion-scale") || "1";
    return {
      lineHeight: `${LINE}px`,
      transitionDuration: `${(base[token] ?? 0) * Number(scale)}ms`,
      getPropertyValue: (name: string) => {
        if (name === "--motion-scale") return scale;
        if (name === "--ease-expand") return "cubic-bezier(.3, .08, .16, 1)";
        if (name.startsWith("--motion-base-")) {
          const duration = base[name.replace("--motion-base-", "--duration-")];
          return duration === undefined ? "" : `${duration}ms`;
        }
        return "";
      }
    } as unknown as CSSStyleDeclaration;
  });
}

function stubLayout(): void {
  const original = HTMLElement.prototype.getBoundingClientRect;
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
    function (this: HTMLElement): DOMRect {
      const isWindow = this.matches('[data-role="reasoning-window"]');
      const windowNode = isWindow
        ? this
        : this.closest('[data-role="reasoning-window"]');
      if (!windowNode) return original.call(this);
      const tail = windowNode.querySelector<HTMLElement>(".tail");
      const lines = Array.from(windowNode.querySelectorAll<HTMLElement>(".live-line"));
      const tailHeight = Math.max(1, lines.length) * LINE;
      const windowHeight = Math.min(tailHeight, WINDOW_LINES * LINE);
      const tailTop = windowHeight - tailHeight;
      const match = /translateY\(([-0-9.]+)px\)/.exec(tail?.style.transform ?? "");
      const offset = match ? Number(match[1]) : 0;
      if (isWindow) return rect(360, windowHeight, 0);
      if (this === tail) return rect(360, tailHeight, tailTop + offset);
      if (this.classList.contains("live-line")) {
        const index = lines.indexOf(this);
        return rect(360, LINE, tailTop + Math.max(0, index) * LINE + offset);
      }
      const line = this.closest<HTMLElement>(".live-line");
      if (line) {
        const index = lines.indexOf(line);
        return rect(360, LINE, tailTop + Math.max(0, index) * LINE + offset);
      }
      return original.call(this);
    }
  );
}

function offsetOf(element: HTMLElement): number {
  const match = /translateY\(([-0-9.]+)px\)/.exec(element.style.transform);
  return match ? Number(match[1]) : 0;
}

describe("live reasoning motion", () => {
  let frames: ReturnType<typeof ticker>;
  let instance: ReturnType<typeof mount> | undefined;
  let target: HTMLDivElement;

  beforeEach(() => {
    document.documentElement.style.setProperty("--motion-scale", "1");
    localStorage.removeItem("canterlot.reasoning");
    localStorage.removeItem("canterlot.motion");
    motionTokens();
    stubLayout();
    frames = ticker();
    target = document.createElement("div");
    document.body.appendChild(target);
  });

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    target.remove();
    target.textContent = "";
    frames.dispose();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.documentElement.removeAttribute("style");
    document.documentElement.removeAttribute("data-motion");
  });

  function mountLive(text: string, id = "reasoning-motion") {
    const block = new BlockModel(id, "reasoning");
    block.text = text;
    block.state = "streaming";
    block.createdAt = NOW;
    block.startedAt = NOW;
    const folds = new FeedFolds();
    instance = mount(ReasoningBlock, { target, props: { block, folds, now: NOW } });
    flushSync();
    return {
      block,
      folds,
      window: target.querySelector<HTMLElement>('[data-role="reasoning-window"]')!,
      tail: target.querySelector<HTMLElement>(".tail")!
    };
  }

  function count(prefix: string): number {
    const window = target.querySelector<HTMLElement>('[data-role="reasoning-window"]');
    return window?.textContent?.match(new RegExp(`${prefix}\\d{2}`, "g"))?.length ?? 0;
  }

  it("leaves_geometry_to_the_browser_layout_pass_during_reveal", () => {
    // До уведомления о раскладке не читаем координаты из только что изменённого DOM.
    vi.stubGlobal("ResizeObserver", class {
      observe() {}
      unobserve() {}
      disconnect() {}
    });
    const { block } = mountLive("Начало");
    const reads = vi.mocked(HTMLElement.prototype.getBoundingClientRect);
    reads.mockClear();
    block.text += "\nВторая строка и ещё несколько слов.";
    flushSync();
    for (let i = 0; i < 20; i++) frames.advance();
    expect(target.textContent).toContain("несколько слов.");
    expect(reads).not.toHaveBeenCalled();
  });

  it("finishes_without_waiting_for_a_timer", () => {
    const text = "Проверяю связи модулей. ".repeat(20);
    const { block } = mountLive(text);
    block.state = "final";
    flushSync();
    expect(target.querySelector(".preview")).not.toBeNull();
    expect(target.querySelector('[data-role="reasoning-window"]')).toBeNull();
  });

  it("respects_manual_reading_when_the_stream_ends", () => {
    document.documentElement.style.setProperty("--motion-scale", "0");
    const { block } = mountLive("Проверяю связи модулей. ".repeat(20));
    target.querySelector("button")!.click();
    flushSync();
    expect(target.querySelector(".body")).not.toBeNull();
    block.state = "final";
    flushSync();
    expect(target.querySelector(".body")).not.toBeNull();
  });

  it("paces_live_reasoning_in_both_bursts_without_replaying_old_text", () => {
    const initial = ["строка0", "строка1", "строка2", "строка3", "строка4", "строка5", "строка6", "Метка"].join("\n");
    const { block, window: windowEl } = mountLive(initial);
    expect(windowEl.textContent).toContain("Метка");
    expect(windowEl.querySelectorAll(".reveal-word")).toHaveLength(0);
    expect(frames.pending()).toBe(0);

    const batch = (prefix: string) =>
      Array.from({ length: 16 }, (_, index) => `\n${prefix}${String(index + 1).padStart(2, "0")}`).join("");
    frames.advance(1100);
    block.text += `\n${batch("A")}`;
    flushSync();
    expect(count("A")).toBeLessThan(16);

    let partial = false;
    for (let step = 0; step < 80 && count("A") < 16; step++) {
      frames.advance(16);
      const seen = count("A");
      if (seen > 0 && seen < 16) partial = true;
    }
    expect(partial).toBe(true);
    expect(count("A")).toBe(16);
    expect(windowEl.textContent).toContain("Метка");

    frames.advance(1100);
    block.text += `\n${batch("B")}`;
    flushSync();
    expect(count("B")).toBeLessThan(16);
    partial = false;
    for (let step = 0; step < 80 && count("B") < 16; step++) {
      frames.advance(16);
      const seen = count("B");
      if (seen > 0 && seen < 16) partial = true;
      const animated = [...windowEl.querySelectorAll(".reveal-word")].map((node) => node.textContent ?? "");
      expect(animated.join(" ")).not.toContain("Метка");
    }
    expect(partial).toBe(true);
    expect(count("B")).toBe(16);
  });

  it("never_replaces_a_long_tail_while_revealing_appends", () => {
    const long = Array.from({ length: 180 }, (_, index) => `строка${index} ${"слово ".repeat(6)}`).join("\n");
    const initial = `${long}\nМетка`;
    const { block, window: windowEl } = mountLive(initial);
    expect(windowEl.textContent).toContain("Метка");
    expect(windowEl.textContent).not.toContain("строка0 ");

    frames.advance(1100);
    const batch = Array.from({ length: 16 }, (_, index) => `\nC${String(index + 1).padStart(2, "0")}`).join("");
    block.text += batch;
    flushSync();
    expect(count("C")).toBeLessThan(16);

    let partial = false;
    for (let step = 0; step < 80 && count("C") < 16; step++) {
      frames.advance(16);
      const seen = count("C");
      if (seen > 0 && seen < 16) partial = true;
      expect(block.text.endsWith(batch)).toBe(true);
    }
    expect(partial).toBe(true);
    expect(count("C")).toBe(16);
    expect(block.text).toBe(initial + batch);
    expect(windowEl.textContent).not.toContain("строка0 ");
  });

  it("snaps_hidden_appends_without_queueing_frames", () => {
    const { block } = mountLive("строка0\nМетка");
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    flushSync();

    const batch = Array.from({ length: 16 }, (_, index) => `D${String(index + 1).padStart(2, "0")}`).join(" ");
    block.text += `\n${batch}`;
    flushSync();
    expect(count("D")).toBe(16);
    expect(target.querySelectorAll(".reveal-word")).toHaveLength(0);
    expect(frames.pending()).toBe(0);

    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    flushSync();
    expect(count("D")).toBe(16);
    expect(frames.pending()).toBe(0);
  });

  it("slides_existing_lines_up_within_the_clipped_window_and_retargets", () => {
    const initial = Array.from({ length: 8 }, (_, index) => `строка${index}`).join("\n");
    const { block, tail } = mountLive(initial);
    expect(tail.style.transform).toBe("");

    frames.advance(1100);
    block.text += "\nC01\nC02";
    flushSync();
    let active = 0;
    for (let step = 0; step < 20 && !active; step++) {
      frames.advance(16);
      active = offsetOf(tail);
    }
    expect(active).toBeGreaterThan(0);
    expect(active).toBeLessThanOrEqual(WINDOW_LINES * LINE + 1e-6);

    // Новая строка приходит до того, как прошлое движение осело.
    const beforeRetarget = active;
    frames.advance(16);
    const current = offsetOf(tail);
    expect(current).toBeLessThanOrEqual(beforeRetarget);
    block.text += "\nC03\nC04";
    flushSync();
    let retargeted = 0;
    for (let step = 0; step < 20; step++) {
      frames.advance(16);
      const offset = offsetOf(tail);
      if (offset > current) retargeted = offset;
    }
    expect(retargeted).toBeGreaterThan(0);
    expect(retargeted).toBeLessThanOrEqual(WINDOW_LINES * LINE + 1e-6);

    for (let step = 0; step < 60; step++) frames.advance(16);
    expect(tail.style.transform).toBe("");
    expect(count("C")).toBe(4);
  });

  it("resets_displacement_without_motion_on_resize_replacement_or_unmount", async () => {
    const initial = Array.from({ length: 8 }, (_, index) => `строка${index}`).join("\n");
    const { block, tail } = mountLive(initial);
    frames.advance(1100);
    block.text += "\nE01\nE02";
    flushSync();
    for (let step = 0; step < 20 && offsetOf(tail) === 0; step++) frames.advance(16);
    expect(offsetOf(tail)).toBeGreaterThan(0);

    window.dispatchEvent(new Event("resize"));
    flushSync();
    expect(tail.style.transform).toBe("");

    block.text += "\nE03\nE04";
    flushSync();
    for (let step = 0; step < 20 && offsetOf(tail) === 0; step++) frames.advance(16);
    expect(offsetOf(tail)).toBeGreaterThan(0);

    // Замена снимка — не дописывание: старые строки не должны переезжать.
    block.text = Array.from({ length: 8 }, (_, index) => `другая${index}`).join("\n");
    flushSync();
    expect(tail.style.transform).toBe("");

    block.text += "\nF01\nF02";
    flushSync();
    for (let step = 0; step < 20 && offsetOf(tail) === 0; step++) frames.advance(16);
    expect(offsetOf(tail)).toBeGreaterThan(0);
    const pending = frames.pending();
    expect(pending).toBeGreaterThan(0);
    await unmount(instance!);
    instance = undefined;
    expect(frames.pending()).toBe(0);
    frames.advance(300);
  });

  it("slides_rolling_equal_length_lines_when_tail_clips_to_same_height", () => {
    const textFor = (index: number) => `мысль ${String(index).padStart(4, "0")} ${"а".repeat(30)}`;
    const initial = Array.from({ length: 100 }, (_, index) => textFor(index)).join("\n");
    const { block, window: windowEl, tail } = mountLive(initial);
    const beforeLines = windowEl.querySelectorAll(".live-line").length;
    expect(beforeLines).toBeGreaterThan(WINDOW_LINES);
    const knownText = textFor(99);
    const known = [...windowEl.querySelectorAll<HTMLElement>(".live-line")].find(
      (node) => node.textContent === knownText
    )!;
    expect(known).toBeTruthy();
    const initialTop = known.getBoundingClientRect().top;
    expect(tail.style.transform).toBe("");

    frames.advance(1100);
    const appended = `\n${textFor(100)}`;
    block.text += appended;
    flushSync();
    const tops = [initialTop];
    let moved = false;
    for (let step = 0; step < 90; step++) {
      frames.advance(16);
      if (!known.isConnected) break;
      const top = known.getBoundingClientRect().top;
      if (Math.abs(top - tops[tops.length - 1]!) > 0.001) tops.push(top);
      if (tail.style.transform !== "") moved = true;
    }
    expect(known.isConnected).toBe(true);
    expect(known.textContent).toBe(knownText);
    expect(moved).toBe(true);
    expect(windowEl.querySelectorAll(".live-line").length).toBe(beforeLines);
    expect(windowEl.textContent).toContain(knownText);
    for (let index = 1; index < tops.length; index++) {
      // Якорная строка не прыгает на высоту строки за кадр даже при скользящем хвосте.
      expect(Math.abs(tops[index]! - tops[index - 1]!)).toBeLessThan(LINE * 0.75);
    }
    expect(tops[tops.length - 1]!).toBeGreaterThan(initialTop - LINE - 0.01);
    expect(tops[tops.length - 1]!).toBeLessThan(initialTop - LINE + 0.01);
    expect(tail.style.transform).toBe("");
    expect(block.text).toBe(initial + appended);
  });

  it("bounds_fast_multi_line_retarget_peak_and_finishes_without_snap", () => {
    document.documentElement.style.setProperty("--motion-scale", "0.5");
    const expand = durationMs("--duration-expand");
    const row = (index: number) => `R${String(index).padStart(3, "0")}abcdef`;
    const initial = Array.from({ length: 210 }, (_, index) => row(index)).join("\n");
    const { block, window: windowEl } = mountLive(initial);
    const knownText = row(209);
    const known = [...windowEl.querySelectorAll<HTMLElement>(".live-line")].find(
      (node) => node.textContent === knownText
    )!;
    const initialTop = known.getBoundingClientRect().top;
    expect(tailOf(windowEl).style.transform).toBe("");

    frames.advance(1100);
    block.text += `\n${row(210)}\n${row(211)}\n${row(212)}`;
    flushSync();
    const tops = [initialTop];
    let largest = 0;
    let moved = false;
    let steps = 0;
    for (let step = 0; step < 120; step++) {
      frames.advance(16);
      steps = step + 1;
      const top = known.getBoundingClientRect().top;
      const last = tops[tops.length - 1]!;
      if (Math.abs(top - last) > 0.001) {
        largest = Math.max(largest, Math.abs(top - last));
        tops.push(top);
      }
      if (tailOf(windowEl).style.transform !== "") moved = true;
      if ((windowEl.textContent ?? "").includes(row(212)) && !tailOf(windowEl).style.transform) break;
    }
    expect(moved).toBe(true);
    expect(largest).toBeLessThan(LINE * 0.85);
    expect(tops[tops.length - 1]!).toBeGreaterThan(initialTop - 3 * LINE - 0.01);
    expect(tops[tops.length - 1]!).toBeLessThan(initialTop - 3 * LINE + 0.01);
    expect(steps * 16).toBeLessThan(2 * expand + 4 * 16);
    expect(tailOf(windowEl).style.transform).toBe("");
    expect(windowEl.textContent).toContain(row(212));
    expect(block.text).toBe(`${initial}\n${row(210)}\n${row(211)}\n${row(212)}`);
  });

  it("keeps_normal_and_slower_rolling_settle_within_token_duration", () => {
    const row = (index: number) => `R${String(index).padStart(3, "0")}abcdef`;
    const initial = Array.from({ length: 210 }, (_, index) => row(index)).join("\n");
    for (const [scale, label] of [["1", "normal"], ["1.5", "slower"]] as const) {
      document.documentElement.style.setProperty("--motion-scale", scale);
      const expand = durationMs("--duration-expand");
      const { block, window: windowEl } = mountLive(initial, `reasoning-settle-${label}`);
      const knownText = row(209);
      const known = [...windowEl.querySelectorAll<HTMLElement>(".live-line")].find(
        (node) => node.textContent === knownText
      )!;
      const initialTop = known.getBoundingClientRect().top;
      frames.advance(1100);
      block.text += `\n${row(210)}\n${row(211)}\n${row(212)}`;
      flushSync();
      let steps = 0;
      let moved = false;
      for (let step = 0; step < 150; step++) {
        frames.advance(16);
        steps = step + 1;
        if (tailOf(windowEl).style.transform !== "") moved = true;
        if ((windowEl.textContent ?? "").includes(row(212)) && !tailOf(windowEl).style.transform)
          break;
      }
      expect(moved, label).toBe(true);
      expect(steps * 16, label).toBeLessThan(2 * expand + 4 * 16);
      expect(tailOf(windowEl).style.transform, label).toBe("");
      const finalTop = known.getBoundingClientRect().top;
      expect(finalTop, label).toBeGreaterThan(initialTop - 3 * LINE - 0.01);
      expect(finalTop, label).toBeLessThan(initialTop - 3 * LINE + 0.01);
      void unmount(instance!);
      instance = undefined;
      target.textContent = "";
    }
  });

  function tailOf(windowEl: HTMLElement): HTMLElement {
    return windowEl.querySelector<HTMLElement>(".tail")!;
  }

  it("keeps_a_long_single_paragraph_window_bounded_and_word_aligned", () => {
    const row = (index: number) => `R${String(index).padStart(3, "0")}abcdefghijklmnop`;
    const initial = Array.from({ length: 110 }, (_, index) => row(index)).join(" ");
    const { block, window: windowEl } = mountLive("");
    block.text = initial;
    flushSync();
    for (
      let step = 0;
      step < 320 && (!(windowEl.textContent ?? "").includes(row(109)) || frames.pending() > 0);
      step++
    ) {
      frames.advance(16);
    }
    const line = windowEl.querySelector<HTMLElement>(".live-line")!;
    expect(line).not.toBeNull();
    expect(windowEl.textContent).toContain(row(109));
    expect(line.textContent!.length).toBeLessThanOrEqual(2000);
    expect(line.textContent).toMatch(/^R\d{3}abcdefghijklmnop\b/);
    const known = [...line.children].find(
      (node) => node.textContent === row(109)
    ) as HTMLElement | undefined;
    expect(known).toBeTruthy();

    const added = Array.from({ length: 8 }, (_, index) => row(110 + index)).join(" ");
    block.text = `${initial} ${added}`;
    flushSync();
    for (
      let step = 0;
      step < 90 && (!(windowEl.textContent ?? "").includes(row(117)) || frames.pending() > 0);
      step++
    ) {
      frames.advance(16);
    }
    expect(windowEl.textContent).toContain(row(117));
    expect(known).toBeTruthy();
    expect(known!.isConnected).toBe(true);
    expect(known!.textContent).toBe(row(109));
    expect(line.textContent!.length).toBeLessThanOrEqual(2000);
    expect(line.textContent).toMatch(/^R\d{3}abcdefghijklmnop\b/);
    expect(windowEl.querySelectorAll(".live-line")).toHaveLength(1);
    expect(block.text).toBe(`${initial} ${added}`);
  });

  it("keeps_long_paragraph_context_when_a_short_suffix_overflows", () => {
    const marker = "ЕщёВидно";
    const para = "пример ".repeat(300).slice(0, 2000 - marker.length - 1) + " " + marker;
    expect(para.length).toBe(2000);
    const { block, window: windowEl } = mountLive("");
    block.text = para;
    flushSync();
    for (
      let step = 0;
      step < 400 && (!(windowEl.textContent ?? "").includes(marker) || frames.pending() > 0);
      step++
    ) {
      frames.advance(16);
    }
    expect(windowEl.textContent).toContain(marker);
    block.text += "\nДалее";
    flushSync();
    for (
      let step = 0;
      step < 90 && (!(windowEl.textContent ?? "").includes("Далее") || frames.pending() > 0);
      step++
    ) {
      frames.advance(16);
    }
    const lines = windowEl.querySelectorAll<HTMLElement>(".live-line");
    expect(windowEl.textContent).toContain(marker);
    expect(windowEl.textContent).toContain("Далее");
    expect(lines).toHaveLength(2);
    expect(lines[0]!.textContent!.length).toBeGreaterThan(1500);
    expect(lines[0]!.textContent!.length).toBeLessThanOrEqual(2000);
    expect(block.text).toBe(`${para}\nДалее`);
  });

  it("does_not_slide_when_motion_is_off", () => {
    document.documentElement.style.setProperty("--motion-scale", "0");
    const initial = Array.from({ length: 8 }, (_, index) => `строка${index}`).join("\n");
    const { block, tail } = mountLive(initial);
    frames.advance(1100);
    block.text += "\nG01\nG02";
    flushSync();
    for (let step = 0; step < 40; step++) {
      frames.advance(16);
      expect(tail.style.transform).toBe("");
    }
    expect(count("G")).toBe(2);
  });
});
