import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { BlockModel, type BlockPage } from "#lib/stores/blocks.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import AnswerCard from "#lib/timeline/AnswerCard.svelte";
import { FeedFolds } from "#lib/timeline/folds.js";
import { blockLinks } from "#lib/timeline/rows.js";

const NOW = Date.parse("2026-11-29T07:43:00.000Z");
const CARD = '<box border padding={3} gap={2}><title>Схема работы</title><row justify="between"><text>До</text><badge color="warning">28 мин</badge></row><row justify="between"><text>После</text><badge color="success">10 мин</badge></row></box>';

const load = async (): Promise<BlockPage> => ({ content: "", offset: 0, next_offset: null, rev: 0, state: "final", total_bytes: 0 });

interface Opts {
  main?: boolean;
  kind?: BlockModel["kind"];
  agent?: string;
  parent?: string | null;
  state?: BlockModel["state"];
  text?: string;
  truncated?: boolean;
  provisional?: boolean;
  sawGap?: boolean;
  rewoundBy?: string | null;
  revisionGap?: boolean;
}

function makeBlock(opts: Opts = {}): BlockModel {
  const block = new BlockModel("b-dil", opts.kind ?? "text");
  block.mainAssistantText = opts.main ?? true;
  block.agent = opts.agent ?? "main";
  block.parentId = opts.parent ?? null;
  block.text = opts.text ?? CARD;
  block.state = opts.state ?? "final";
  block.rev = 1;
  block.inputCommandId = "run-dil";
  block.createdAt = NOW - 60_000;
  block.startedAt = block.createdAt;
  block.finishedAt = block.createdAt;
  block.truncated = opts.truncated ?? false;
  block.provisional = opts.provisional ?? false;
  block.sawGap = opts.sawGap ?? false;
  block.rewoundBy = opts.rewoundBy ?? null;
  block.revisionGap = opts.revisionGap ?? false;
  return block;
}

let instance: ReturnType<typeof mount> | undefined;

function render(block: BlockModel, opts: { laneRoot?: string; dilEnabled?: boolean } = {}): HTMLElement {
  const entry: TimelineEntry = { kind: "block", key: `block:${block.id}`, seq: "1", block };
  const target = document.createElement("div");
  document.body.appendChild(target);
  instance = mount(AnswerCard, {
    target,
    props: {
      cardKey: "answer:run-dil",
      laneRoot: opts.laneRoot,
      entries: [entry],
      folds: new FeedFolds(),
      links: blockLinks([entry]),
      harness: { title: "Тестовый агент" },
      conversationId: "c",
      now: NOW,
      load,
      markable: false,
      dilEnabled: opts.dilEnabled ?? true
    } as never
  });
  flushSync();
  return target;
}

const dilCard = (target: HTMLElement) => target.querySelector('[data-dil="card"]');
const literal = (target: HTMLElement) => target.querySelector<HTMLElement>('[data-dil="literal"]');
const literalReason = (target: HTMLElement) =>
  target.querySelector<HTMLElement>('[data-dil="literal-reason"]');
const literalSource = (target: HTMLElement) =>
  target.querySelector<HTMLElement>('[data-dil="literal-source"]');
const literalPreview = (target: HTMLElement) =>
  target.querySelector<HTMLElement>('[data-dil="literal-preview"]');
const literalToggle = (target: HTMLElement) =>
  target.querySelector<HTMLButtonElement>('[data-dil="literal-toggle"]');
const sourceCode = (target: HTMLElement) =>
  literalSource(target)?.querySelector("code")?.textContent ??
  literalPreview(target)?.querySelector("code")?.textContent;

function requireLiteralReason(target: HTMLElement): HTMLElement {
  const reason = literalReason(target);
  expect(reason).not.toBeNull();
  return reason!;
}

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  vi.useRealTimers();
  vi.unstubAllGlobals();
  document.body.textContent = "";
});

describe("rejected DIL literal presentation", () => {
  it("shows_a_concise_russian_reason_and_the_exact_escaped_source_without_raw_markup", () => {
    const source = "Текст до.\n\n<box><unknown>опасность</unknown></box>";
    const target = render(makeBlock({ text: source }));
    expect(dilCard(target)).toBeNull();
    const region = literal(target);
    expect(region).not.toBeNull();
    const reason = literalReason(target);
    expect(reason).not.toBeNull();
    expect(reason!.textContent).toContain("Неизвестный элемент карточки");
    expect(reason!.textContent).not.toMatch(/попробуйте|повторите/i);
    expect(sourceCode(target)).toBe("<box><unknown>опасность</unknown></box>");
    expect(target.querySelector("unknown")).toBeNull();
    expect(target.querySelector("script")).toBeNull();
    expect(literalPreview(target)).toBeNull();
    expect(literalToggle(target)).toBeNull();
    expect(target.textContent).toContain("Текст до.");
  });

  it("does_not_linkify_or_execute_markup_inside_a_rejected_region", () => {
    const source = '<box><text onclick="alert(1)">https://example.com/x</text><a href="https://example.com/y">ссылка</a></box>';
    const target = render(makeBlock({ text: source }));
    expect(literal(target)).not.toBeNull();
    expect(sourceCode(target)).toBe(source);
    expect(target.querySelector("a[href]")).toBeNull();
    expect(target.querySelector("[onclick]")).toBeNull();
    expect(target.querySelector("text")).toBeNull();
    expect(target.textContent).toContain("https://example.com/x");
  });

  it("gives_a_long_clear_card_failure_a_bounded_focusable_preview_and_full_text_toggle", () => {
    const source = `<box><text>${"длинная строка ".repeat(120)}</text><unknown/></box>`;
    expect(source.length).toBeGreaterThan(600);
    const target = render(makeBlock({ text: source }));
    const preview = literalPreview(target);
    expect(preview).not.toBeNull();
    expect(preview!.getAttribute("tabindex")).toBe("0");
    expect(preview!.querySelector("code")?.textContent).toBe(source);
    const toggle = literalToggle(target);
    expect(toggle).not.toBeNull();
    expect(toggle!.type).toBe("button");
    expect(toggle!.textContent?.trim()).toBe("Показать весь исходник");
    expect(toggle!.getAttribute("aria-expanded")).toBe("false");
    expect(preview!.classList.contains("expanded")).toBe(false);
    expect(literalSource(target)).toBeNull();

    toggle!.click();
    flushSync();
    expect(literalToggle(target)!.getAttribute("aria-expanded")).toBe("true");
    expect(literalToggle(target)!.textContent?.trim()).toBe("Свернуть исходник");
    expect(literalPreview(target)!.classList.contains("expanded")).toBe(true);
    expect(literalPreview(target)!.querySelector("code")?.textContent).toBe(source);

    literalToggle(target)!.click();
    flushSync();
    expect(literalToggle(target)!.getAttribute("aria-expanded")).toBe("false");
    expect(literalPreview(target)!.classList.contains("expanded")).toBe(false);
  });

  it("keeps_short_trailing_prose_and_ambiguous_unclosed_source_open_and_readable", () => {
    const trailing = '<box><text size="wide">Report</text></box>\nDo not deploy: 3 checks failed. See https://example.com/x';
    const trailingTarget = render(makeBlock({ text: trailing }));
    const trailingReason = requireLiteralReason(trailingTarget);
    expect(trailingReason.textContent?.trim().length).toBeGreaterThan(0);
    expect(sourceCode(trailingTarget)).toBe(trailing);
    expect(trailingTarget.textContent).toContain("Do not deploy: 3 checks failed.");
    expect(trailingTarget.querySelector("a[href]")).toBeNull();
    expect(literalPreview(trailingTarget)).toBeNull();
    expect(literalToggle(trailingTarget)).toBeNull();

    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";

    const unclosed = `<box><text>${"важный вывод без закрытия ".repeat(80)}`;
    const unclosedTarget = render(makeBlock({ text: unclosed }));
    expect(requireLiteralReason(unclosedTarget).textContent).toContain("Карточка не закрыта");
    expect(sourceCode(unclosedTarget)).toBe(unclosed);
    expect(unclosedTarget.textContent).toContain("важный вывод без закрытия");
    expect(literalPreview(unclosedTarget)).toBeNull();
    expect(literalToggle(unclosedTarget)).toBeNull();
  });

  it("keeps_long_early_failure_with_trailing_prose_ending_in_angle_bracket_open", () => {
    const prose = "Важный ответ: не выкладывайте сборку без проверки. ".repeat(20);
    const source = `<box><text size="wide">Report</text></box>\n${prose}см. отчёт >`;
    expect(source.length).toBeGreaterThan(600);
    const target = render(makeBlock({ text: source }));
    const reason = requireLiteralReason(target);
    expect(reason.textContent?.trim().length).toBeGreaterThan(0);
    expect(literalPreview(target)).toBeNull();
    expect(literalToggle(target)).toBeNull();
    expect(literalSource(target)).not.toBeNull();
    expect(sourceCode(target)).toBe(source);
    expect(target.textContent).toContain("не выкладывайте сборку без проверки");
  });

  it("keeps_long_early_failure_with_unrelated_closing_tag_open", () => {
    const prose = "Важный ответ: не выкладывайте сборку без проверки. ".repeat(20);
    const source = `<box><text size="wide">Report</text></box>\n${prose}\n</div>`;
    expect(source.length).toBeGreaterThan(600);
    const target = render(makeBlock({ text: source }));
    const reason = requireLiteralReason(target);
    expect(reason.textContent?.trim().length).toBeGreaterThan(0);
    expect(literalPreview(target)).toBeNull();
    expect(literalToggle(target)).toBeNull();
    expect(literalSource(target)).not.toBeNull();
    expect(sourceCode(target)).toBe(source);
    expect(target.textContent).toContain("не выкладывайте сборку без проверки");
  });

  it("keeps_the_overflow_tail_open_with_reason_and_later_markdown", () => {
    const cards = Array.from({ length: 17 }, (_, index) => `<box><text>${index}</text></box>`);
    const tail = "Важный вывод в хвосте.";
    const source = `${cards.join("\n\n")}\n\n${tail}`;
    const target = render(makeBlock({ text: source }));
    expect(target.querySelectorAll('[data-dil="card"]')).toHaveLength(16);
    const region = literal(target);
    expect(region).not.toBeNull();
    expect(requireLiteralReason(target).textContent).toContain("Слишком много карточек в ответе");
    expect(literalSource(target)).not.toBeNull();
    expect(sourceCode(target)).toBe(`${cards[16]}\n\n${tail}`);
    expect(target.textContent).toContain(tail);
    expect(literalPreview(target)).toBeNull();
    expect(literalToggle(target)).toBeNull();
  });

  it("keeps_ineligible_oversized_and_code_contexts_on_the_normal_markdown_path", () => {
    const blocked = [
      makeBlock({ main: false, text: "<box><unknown/></box>" }),
      makeBlock({ provisional: true, text: "<box><unknown/></box>" }),
      makeBlock({ truncated: true, text: "<box><unknown/></box>" }),
      makeBlock({ sawGap: true, text: "<box><unknown/></box>" }),
      makeBlock({ rewoundBy: "rw1", text: "<box><unknown/></box>" }),
      makeBlock({ revisionGap: true, text: "<box><unknown/></box>" }),
      makeBlock({ state: "stale", text: "<box><unknown/></box>" }),
      makeBlock({ state: "incomplete", text: "<box><unknown/></box>" })
    ];
    for (const block of blocked) {
      const target = render(block);
      expect(literal(target), block.text).toBeNull();
      expect(literalReason(target), block.text).toBeNull();
      expect(literalToggle(target), block.text).toBeNull();
      if (instance) void unmount(instance);
      instance = undefined;
      document.body.textContent = "";
    }

    for (const opts of [{ laneRoot: "root1" }, { dilEnabled: false }]) {
      const target = render(makeBlock({ text: "<box><unknown/></box>" }), opts);
      expect(literal(target)).toBeNull();
      expect(literalReason(target)).toBeNull();
      if (instance) void unmount(instance);
      instance = undefined;
      document.body.textContent = "";
    }

    const fenced = "Пример:\n\n```html\n<box><unknown/></box>\n```";
    const fencedTarget = render(makeBlock({ text: fenced }));
    expect(literal(fencedTarget)).toBeNull();
    expect(literalReason(fencedTarget)).toBeNull();
    expect(fencedTarget.querySelector("pre code")?.textContent).toContain("<box><unknown/></box>");
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";

    const oversized = `<box><unknown/></box>\n\n${"а".repeat(70_000)}`;
    const oversizedTarget = render(makeBlock({ text: oversized }));
    expect(oversizedTarget.querySelector("[data-dil-document]")).toBeNull();
    expect(literal(oversizedTarget)).toBeNull();
    expect(literalReason(oversizedTarget)).toBeNull();
    expect(literalToggle(oversizedTarget)).toBeNull();
  });

  it("keeps_partial_streaming_inputs_calm_and_reveals_the_final_reason", () => {
    vi.useFakeTimers();
    const text = '<box><svg viewBox="0 0 10 10"><rect stro';
    const block = makeBlock({ state: "streaming", text });
    const target = render(block);
    expect(target.querySelector('[data-dil="pending"]')).not.toBeNull();
    expect(literal(target)).toBeNull();
    expect(literalReason(target)).toBeNull();
    expect(literalToggle(target)).toBeNull();
    expect(target.textContent).not.toContain("<rect");

    block.state = "final";
    flushSync();
    expect(literal(target)).not.toBeNull();
    const finalReason = requireLiteralReason(target);
    expect(finalReason.textContent?.trim().length).toBeGreaterThan(0);
    expect(sourceCode(target)).toBe(text);
    expect(target.textContent).toContain("<rect stro");
    vi.useRealTimers();
  });

  it("resets_the_suffix_scanner_when_eligibility_returns_for_the_same_long_streaming_text", () => {
    vi.useFakeTimers();
    const text = `${CARD}\n\n${"Обычный длинный хвост без разметки. ".repeat(20)}`;
    const block = makeBlock({ state: "streaming", main: false, text });
    const target = render(block);
    expect(dilCard(target)).toBeNull();
    expect(target.querySelector("[data-dil-document]")).toBeNull();

    block.mainAssistantText = true;
    flushSync();
    vi.advanceTimersByTime(300);
    flushSync();
    expect(dilCard(target)).not.toBeNull();
    expect(target.textContent).toContain("Схема работы");
    vi.useRealTimers();
  });

  it("resets_literal_expansion_on_source_replacement_and_eligibility_loss", () => {
    const longA = `<box><text>${"А".repeat(700)}</text><unknown/></box>`;
    const longB = `<box><text>${"Б".repeat(700)}</text><unknown/></box>`;
    expect(longA).toHaveLength(longB.length);
    const block = makeBlock({ text: longA });
    const target = render(block);
    const toggle = literalToggle(target);
    expect(toggle).not.toBeNull();
    toggle!.click();
    flushSync();
    expect(literalToggle(target)!.getAttribute("aria-expanded")).toBe("true");

    block.text = longB;
    flushSync();
    expect(sourceCode(target)).toBe(longB);
    expect(target.textContent).not.toContain("А".repeat(20));
    expect(literalToggle(target)!.getAttribute("aria-expanded")).toBe("false");
    expect(literalPreview(target)!.classList.contains("expanded")).toBe(false);

    literalToggle(target)!.click();
    flushSync();
    expect(literalToggle(target)!.getAttribute("aria-expanded")).toBe("true");
    block.mainAssistantText = false;
    flushSync();
    expect(literal(target)).toBeNull();
    block.mainAssistantText = true;
    flushSync();
    expect(literal(target)).not.toBeNull();
    expect(literalToggle(target)!.getAttribute("aria-expanded")).toBe("false");
    expect(sourceCode(target)).toBe(longB);
  });

  it("cancels_a_pending_stream_timer_when_the_replacement_removes_the_card", () => {
    vi.useFakeTimers();
    const block = makeBlock({ state: "streaming", text: "Вступление без карточки." });
    const target = render(block);
    block.text = `${CARD}\n\nХвост.`;
    flushSync();
    expect(dilCard(target)).not.toBeNull();
    block.text += "\nЕщё немного текста.";
    flushSync();
    block.text = "Совсем другой ответ без карточки.";
    flushSync();
    vi.advanceTimersByTime(500);
    flushSync();
    expect(dilCard(target)).toBeNull();
    expect(target.querySelector("[data-dil-document]")).toBeNull();
    expect(target.textContent).toContain("Совсем другой ответ без карточки.");
    expect(target.textContent).not.toContain("Схема работы");
    vi.useRealTimers();
  });

  it("keeps_adjacent_canonical_cards_and_their_controls_working", () => {
    const declaration = '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}';
    const rejected = [
      declaration,
      '<box><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="#abc"/></svg>',
      '<radio-group value={choice} onChange={setChoice}><radio value="a">A</radio><radio value="b">B</radio></radio-group></box>'
    ].join("\n");
    const canonical = [
      declaration,
      '<box>',
      '<radio-group value={choice} onChange={setChoice}><radio value="a">A</radio><radio value="b">B</radio></radio-group>',
      '{#if choice === "a"}<text>Да</text>{:else}<text>Нет</text>{/if}',
      '<button onClick={() => GenUI.issueNewTurn("X")}>Ответ</button>',
      '</box>'
    ].join("\n");
    for (const source of [`${rejected}\n\n${canonical}`, `${canonical}\n\n${rejected}`]) {
      const target = render(makeBlock({ text: source }));
      expect(target.querySelectorAll('[data-dil="card"]')).toHaveLength(1);
      expect(literal(target)).not.toBeNull();
      const reason = requireLiteralReason(target);
      expect(reason.textContent?.trim().length).toBeGreaterThan(0);
      const radios = [...target.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
      expect(radios).toHaveLength(2);
      expect(radios.every((radio) => radio.disabled)).toBe(true);
      if (instance) void unmount(instance);
      instance = undefined;
      document.body.textContent = "";
    }
  });

  it("replaces_literal_and_svg_paint_atomically_without_stale_color", () => {
    const first = '<box><svg viewBox="0 0 20 20"><rect x={1} y={1} width={8} height={8} fill="#5080aa"/></svg></box>';
    const second = first.replace("5080aa", "5081aa");
    expect(second).toHaveLength(first.length);
    const block = makeBlock({ text: first });
    const target = render(block);
    expect(dilCard(target)).not.toBeNull();
    expect(target.querySelector<HTMLElement>('[data-dil="rect"]')!.style.getPropertyValue("--dil-fill")).toBe("#5080aa");

    block.text = second;
    flushSync();
    expect(dilCard(target)).not.toBeNull();
    expect(literal(target)).toBeNull();
    expect(target.querySelector<HTMLElement>('[data-dil="rect"]')!.style.getPropertyValue("--dil-fill")).toBe("#5081aa");
    expect(target.querySelector('[style*="5080aa"]')).toBeNull();
  });
});
