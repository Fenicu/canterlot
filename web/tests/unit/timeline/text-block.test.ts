import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { sharedMarkdown } from "#lib/render/markdown.js";
import TextBlock from "#lib/timeline/TextBlock.svelte";
import { BlockModel } from "#lib/stores/blocks.js";

/** Кадры под рукой: контроллер проявляет текст только по requestAnimationFrame. */
function ticker() {
  const queue: FrameRequestCallback[] = [];
  let now = 0;
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    queue.push(callback);
    return queue.length;
  });
  vi.stubGlobal("cancelAnimationFrame", () => {
    queue.length = 0;
  });
  const clock = vi
    .spyOn(performance, "now")
    .mockImplementation(() => now);
  return {
    advance(ms = 16): void {
      now += ms;
      const pending = queue.splice(0);
      for (const callback of pending) callback(now);
      flushSync();
    },
    pending(): number {
      return queue.length;
    },
    dispose(): void {
      clock.mockRestore();
    },
  };
}

function expectFullMarkdown(target: HTMLElement, text: string): void {
  const host = target.querySelector(".text")!.firstElementChild!;
  for (const pre of host.querySelectorAll("pre")) {
    pre.removeAttribute("role");
    pre.removeAttribute("aria-label");
    pre.removeAttribute("tabindex");
    pre.closest(".code-block")!.replaceWith(pre);
  }
  expect(target.querySelector(".text")!.childElementCount).toBe(1);
  const expected = new DOMParser().parseFromString(sharedMarkdown.render(text), "text/html").body;
  const body = document.createElement("body");
  body.append(...host.childNodes);
  expect(body.isEqualNode(expected)).toBe(true);
}

describe("TextBlock", () => {
  let frames: ReturnType<typeof ticker>;

  beforeEach(() => {
    // jsdom не применяет таблицы стилей: множитель скорости задаётся вручную.
    document.documentElement.style.setProperty("--motion-scale", "1");
    frames = ticker();
  });

  afterEach(() => {
    frames.dispose();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.documentElement.style.removeProperty("--motion-scale");
    document.body.textContent = "";
  });

  it("streaming_text_already_received_is_visible_at_mount_and_grows_in_frames", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-1", "text");
    block.text = "первое слово";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    expect(target.textContent).toContain("первое слово");

    block.text = "первое слово и второе слово";
    flushSync();
    expect(target.textContent).toContain("первое слово");
    for (let step = 0; step < 50; step++) frames.advance(16);
    expect(target.textContent).toContain("первое слово и второе слово");
    unmount(view);
  });

  it("long_plain_tail_grows_without_rebuilding_the_shown_node", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-3", "text");
    block.text = "<b>не разметка</b>" + "x".repeat(9000);
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    const tail = target.querySelector(".tail")!;
    const node = tail.firstElementChild!.firstChild as Text;
    expect(node.nodeType).toBe(Node.TEXT_NODE);
    expect(tail.querySelector("b")).toBeNull();

    block.text += " (хвост)";
    flushSync();
    for (let step = 0; step < 50; step++) frames.advance(16);
    expect(tail.firstElementChild!.firstChild).toBe(node);
    expect(target.textContent).toContain("(хвост)");
    expect(tail.querySelector(".reveal-word")?.textContent).toBe("(хвост)");
    unmount(view);
  });

  it("does_not_reveal_a_burst_on_one_frame_after_idle", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-idle", "text");
    block.text = "первое слово";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    expect(target.textContent).toContain("первое слово");

    frames.advance(1100);
    const batch = Array.from({ length: 16 }, (_, index) => `новое${index}`).join(" ");
    block.text = `первое слово ${batch}`;
    flushSync();
    frames.advance(16);
    const shown = target.textContent ?? "";
    const count = shown.match(/новое\d+/g)?.length ?? 0;
    expect(count).toBeLessThan(16);

    for (let step = 0; step < 80; step++) frames.advance(16);
    const finalCount = (target.textContent ?? "").match(/новое\d+/g)?.length ?? 0;
    expect(finalCount).toBe(16);
    unmount(view);
  });

  it("streaming_never_shows_a_shorter_prefix_than_received", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-2", "text");
    const view = mount(TextBlock, { target, props: { block } });
    const seen: string[] = [];
    let received = "";
    const sample = () => {
      const value = (target.textContent ?? "").trim();
      seen.push(value);
      expect(received.startsWith(value), `${value} / ${received}`).toBe(true);
    };
    for (const text of ["раз", "раз два", "раз два три", "раз два три четыре"]) {
      block.text = text;
      received = text;
      flushSync();
      sample();
      frames.advance(20);
      sample();
    }
    for (let step = 0; step < 50; step++) {
      frames.advance(20);
      sample();
    }
    expect(target.textContent?.trim()).toBe("раз два три четыре");
    for (let index = 1; index < seen.length; index++)
      expect(seen[index]!.length).toBeGreaterThanOrEqual(
        seen[index - 1]!.length,
      );
    unmount(view);
  });

  it("markdown_tail_keeps_the_caret_inside_the_last_block", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-md", "text");
    block.text = "- первый\n- второй";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    for (let step = 0; step < 20; step++) frames.advance(16);
    expect(target.querySelector(".tail > ul > li:last-child > .caret")).not.toBeNull();
    expect(target.querySelector(".tail > .caret")).toBeNull();
    unmount(view);
  });

  it("finished_reveal_word_unwraps_on_the_reveal_frame_not_on_animationend", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-u", "text");
    block.text = "первое";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();

    block.text = "первое второе";
    flushSync();
    for (let step = 0; step < 10; step++) frames.advance(16);
    const word = target.querySelector(".reveal-word");
    expect(word).not.toBeNull();

    word!.dispatchEvent(new Event("animationend"));
    flushSync();
    // Событие только отмечает слово: разметка не меняется до кадра проявления.
    expect(word!.isConnected).toBe(true);
    expect(target.querySelector(".reveal-word")).toBe(word);

    frames.advance(16);
    expect(word!.isConnected).toBe(false);
    expect(target.textContent).toContain("первое второе");
    unmount(view);
  });

  it("keeps_the_plain_paragraph_and_selection_through_reveal_cleanup_and_final", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("plain-stream", "text");
    block.text = "первое";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    block.text += " второе";
    flushSync();
    frames.advance(40);
    const word = target.querySelector(".reveal-word")!;
    const paragraph = word.parentElement!;
    const first = paragraph.firstChild!;
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(word.firstChild!, 4, first, 3);
    expect.soft(selection.toString()).toBe("вое втор");
    word.dispatchEvent(new Event("animationend"));
    frames.advance();
    expect.soft(selection.toString()).toBe("вое втор");

    block.state = "final";
    flushSync();
    frames.advance();
    expect.soft(target.querySelector("p")).toBe(paragraph);
    expect.soft(paragraph.firstChild).toBe(first);
    expect.soft(selection.toString()).toBe("вое втор");
    unmount(view);
  });

  it.each([
    ["forward", "Alpha beta ", 0, 5],
    ["backwards", "Alpha beta ", 5, 0],
    ["indented", "  Alpha beta  ", 5, 0],
  ] as const)("keeps the selected word when finishing plain prose (%s)", (key, text, anchor, focus) => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel(key, "text");
    block.text = text;
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    const paragraph = target.querySelector("p")!;
    const node = paragraph.firstChild!;
    expect(node.textContent).toBe(text);
    const start = text.indexOf("Alpha");
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(node, start + anchor, node, start + focus);
    expect(selection.toString()).toBe("Alpha");

    block.state = "final";
    flushSync();
    frames.advance(200);
    expect.soft(selection.toString()).toBe("Alpha");
    expect.soft([selection.anchorOffset, selection.focusOffset]).toEqual([anchor, focus]);
    expect.soft(target.querySelector("p")).toBe(paragraph);
    expect.soft(paragraph.firstChild).toBe(node);
    expectFullMarkdown(target, block.text);
    unmount(view);
  });

  it.each(["same", "correction", "syntax", "syntax and more", "neighbour", "removed"])("matches only the unchanged repeated paragraph (%s)", scenario => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel(scenario, "text");
    const prefix = "Alpha beta\n\n";
    block.text = prefix + "Alpha beta ";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    const [first, last] = target.querySelectorAll("p");
    const node = last!.firstChild!;
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(node, 5, node, 0);
    if (scenario === "removed") block.text = "Alpha beta";
    if (scenario === "neighbour") block.text = "Gamma beta\n\nAlpha beta ";
    if (scenario === "correction") block.text = prefix + "Gamma beta";
    if (scenario === "syntax") block.text = prefix + "**Alpha** beta";
    if (scenario === "syntax and more") block.text = prefix + "**Alpha** beta\n\nGamma";
    block.state = "final";
    flushSync();
    frames.advance(200);
    if (scenario !== "neighbour") expect(target.querySelector("p")).toBe(first);
    const kept = scenario !== "correction" && scenario !== "removed";
    expect.soft(selection.toString()).toBe(kept ? "Alpha" : "");
    if (kept) {
      expect.soft(last!.contains(selection.anchorNode)).toBe(true);
      expect.soft(selection.anchorOffset).toBe(5);
    }
    expectFullMarkdown(target, block.text);
    unmount(view);
  });

  for (const phase of ["delta", "final"]) {
    it.each([
      ["repeat forward", "Alpha beta", "Alpha beta ", "Alpha beta ", 0, 5],
      ["repeat backwards", "Alpha beta", "Alpha beta ", "Alpha beta ", 5, 0],
      ["unique", "Other", "Alpha beta ", "Alpha beta ", 0, 5],
      ["inline", "Alpha beta", "**Alpha** beta ", "**Alpha** beta ", 5, 0],
      ["corrected", "Alpha beta", "Alpha beta ", "Delta beta", 5, 0],
    ] as const)(`keeps only unchanged paragraphs when more content arrives via ${phase} (%s)`, (key, first, before, after, anchor, focus) => {
      document.documentElement.style.setProperty("--motion-scale", "0");
      const target = document.createElement("div");
      document.body.appendChild(target);
      const block = new BlockModel(key, "text");
      block.text = first + "\n\n" + before;
      const view = mount(TextBlock, { target, props: { block } });
      flushSync();
      const p = target.querySelectorAll("p")[1]!;
      const node = (p.querySelector("strong") ?? p).firstChild!;
      const selection = document.getSelection()!;
      selection.setBaseAndExtent(node, anchor, node, focus);
      expect(selection.toString()).toBe("Alpha");

      block.text = first + "\n\n" + after + "\n\nGamma";
      if (key === "corrected") block.text += "\n\nAlpha beta";
      if (phase === "final") block.state = "final";
      flushSync();
      frames.advance(200);
      expect(target.querySelectorAll("p")[2]?.textContent).toBe("Gamma");
      if (key === "corrected") {
        expect.soft(node.isConnected).toBe(false);
        expect.soft(selection.toString()).toBe("");
      } else {
        expect.soft(target.querySelectorAll("p")[1]).toBe(p);
        expect.soft((p.querySelector("strong") ?? p).firstChild).toBe(node);
        expect.soft(selection.anchorNode).toBe(node);
        expect.soft(selection.focusNode).toBe(node);
        expect.soft([selection.anchorOffset, selection.focusOffset]).toEqual([anchor, focus]);
        expect.soft(selection.toString()).toBe("Alpha");
      }
      if (phase === "delta") {
        block.state = "final";
        flushSync();
        frames.advance(200);
        expect.soft(selection.toString()).toBe(key === "corrected" ? "" : "Alpha");
      }
      expectFullMarkdown(target, block.text);
      unmount(view);
    });
  }

  it("keeps_a_scrolled_fence_when_it_moves_from_tail_to_closed_chunk_to_final", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("code-stream", "text");
    block.text = "До\n\n```text\nстрока\n```";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    const pre = target.querySelector("pre")!;
    pre.scrollLeft = 120;
    pre.dataset.fade = "both";
    const selection = document.getSelection()!;
    selection.selectAllChildren(pre.querySelector("code")!);
    const before = selection.toString();
    expect(before).toBe("строка\n");
    block.text += "\n\nПосле";
    flushSync();
    frames.advance(100);
    expect.soft(target.querySelector("pre")).toBe(pre);
    expect.soft(selection.toString()).toBe(before);
    block.text = block.text.replace("До", "Пролог");
    block.state = "final";
    flushSync();
    frames.advance();
    expect.soft(target.querySelector("pre")).toBe(pre);
    expect(pre.scrollLeft).toBe(120);
    expect.soft(selection.toString()).toBe(before);
    expect.soft(target.querySelector("p")?.textContent).toBe("Пролог");
    unmount(view);
  });

  it("keeps_unchanged_blocks_when_the_final_corrects_their_neighbours", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("shift", "text");
    block.text = "Абзац\n\n```text\nстрока\n```\n\nЧерновик";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    const p = target.querySelector("p")!;
    const pre = target.querySelector("pre")!;
    block.text = "# Заголовок\n\n" + block.text.replace("Черновик", "Итог");
    block.state = "final";
    flushSync();
    frames.advance(200);
    expect.soft(target.querySelector("p")).toBe(p);
    expect.soft(target.querySelector("pre")).toBe(pre);
    expect(target.querySelector("h1")?.textContent).toBe("Заголовок");
    expect(target.textContent).toContain("Итог");
    expect(target.textContent).not.toContain("Черновик");
    unmount(view);
  });

  it.each(["equal-count shift", "copy status"])("keeps the original paragraph and wide fence on %s", (scenario) => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel(scenario, "text");
    const common = ["Абзац", "", "```text", "строка " + "x".repeat(300), "```"].join("\n");
    const shift = scenario === "equal-count shift";
    block.text = common + (shift ? "\n\n**Черновик**" : "\n\nИтог");
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    const host = target.querySelector(".text")!.firstElementChild!;
    const p = host.querySelector("p")!;
    const pre = host.querySelector("pre")!;
    const code = pre.querySelector("code")!;
    expect(host.childElementCount).toBe(shift ? 3 : 4);
    if (!shift) {
      const button = host.querySelector<HTMLButtonElement>(".code-block button")!;
      button.dataset.copied = "done";
      button.querySelector(".copy-status")!.textContent = "Скопировано";
    }
    pre.scrollLeft = 180;
    const selection = document.getSelection()!;
    selection.setBaseAndExtent(code.firstChild!, 10, code.firstChild!, 2);
    expect(selection.toString()).toBe("рока xxx");

    if (shift) block.text = "# Заголовок\n\n" + common;
    block.state = "final";
    flushSync();
    frames.advance(200);
    expect(host.childElementCount).toBe(3);
    expect.soft(host.querySelector("p")).toBe(p);
    expect.soft(host.querySelector("pre")).toBe(pre);
    expect.soft(host.querySelector("code")).toBe(code);
    expect.soft(host.querySelector("pre")!.scrollLeft).toBe(180);
    expect.soft(selection.toString()).toBe("рока xxx");
    if (!shift) expect.soft(host.querySelector(".copy-status")?.textContent).toBe("Скопировано");
    expectFullMarkdown(target, block.text);
    unmount(view);
  });

  it.each([
    ["links", "[ссылка][id]\n\nТекст\n\n[id]: https://example.com/", ""],
    ["list", "- одно\n\n  продолжение\n\n- другое", ""],
    ["fence", "текст\n\n```text\n<a> & **слово**", ""],
    ["escaped", "до\n\n<img src=x> & \\*текст\\*", ""],
    ["consumed plain tail", "Alpha beta ", "Alpha beta&#32;\n\nAlpha beta"],
    ["correction", "абзац\n\n**старый**", "абзац\n\n*новый*"],
  ])("final_dom_matches_full_markdown_%s", (key, draft, corrected) => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel(key, "text");
    block.text = draft;
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    block.text = corrected || draft;
    block.state = "final";
    flushSync();
    frames.advance(200);
    expectFullMarkdown(target, block.text);
    unmount(view);
  });

  it("quote_copy_button_appears_only_for_a_final_block", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-q", "text");
    block.text = "> цитата";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    expect(target.querySelector('button[aria-label="Скопировать цитату"]')).toBeNull();

    block.state = "final";
    flushSync();
    const button = target.querySelector('button[aria-label="Скопировать цитату"]');
    expect(button).not.toBeNull();
    unmount(view);
  });

  it("hidden_updates_appear_without_queued_animation_and_resume_cleanly", () => {
    const target = document.createElement("div");
    document.body.appendChild(target);
    const block = new BlockModel("b-hidden", "text");
    block.text = "первое слово";
    const view = mount(TextBlock, { target, props: { block } });
    flushSync();
    expect(target.textContent).toContain("первое слово");

    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    flushSync();
    const batch = Array.from({ length: 16 }, (_, index) => `скрытое${index}`).join(" ");
    block.text = `первое слово ${batch}`;
    flushSync();
    const count = (pattern: RegExp): number =>
      (target.textContent ?? "").match(pattern)?.length ?? 0;
    expect(count(/скрытое\d+/g)).toBe(16);
    expect(target.querySelectorAll(".reveal-word")).toHaveLength(0);
    expect(frames.pending()).toBe(0);

    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    flushSync();
    expect(frames.pending()).toBe(0);
    expect(count(/скрытое\d+/g)).toBe(16);

    frames.advance(1100);
    const next = Array.from({ length: 16 }, (_, index) => `новое${index}`).join(" ");
    block.text += ` ${next}`;
    flushSync();
    frames.advance(16);
    expect(count(/новое\d+/g)).toBeLessThan(16);
    for (let step = 0; step < 80; step++) frames.advance(16);
    expect(count(/новое\d+/g)).toBe(16);
    unmount(view);
  });
});
