import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { BlockModel, type BlockPage } from "#lib/stores/blocks.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import AnswerCard from "#lib/timeline/AnswerCard.svelte";
import { FeedFolds } from "#lib/timeline/folds.js";
import { blockLinks } from "#lib/timeline/rows.js";

const NOW = Date.parse("2026-11-29T07:43:00.000Z");
const CARD = '<box border padding={3} gap={2}><title>Схема работы</title><row justify="between"><text>До</text><badge color="warning">28 мин</badge></row><row justify="between"><text>После</text><badge color="success">10 мин</badge></row></box>';
const MIXED = `Обычный абзац до карточки со ссылкой [подробнее][ref].\n\n${CARD}\n\nОбычный абзац после.\n\n[ref]: https://example.com/dil`;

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
  block.text = opts.text ?? MIXED;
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
      dilEnabled: opts.dilEnabled ?? true,
    } as never,
  });
  flushSync();
  return target;
}

const dilCard = (target: HTMLElement) => target.querySelector('[data-dil="card"]');
const sourceButton = (target: HTMLElement) =>
  [...target.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent?.trim() === "Исходник");

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  vi.useRealTimers();
  vi.unstubAllGlobals();
  document.body.textContent = "";
});

describe("DIL answer in the normal timeline", () => {
  it("renders_a_mixed_answer_as_markdown_islands_and_a_read_only_card", () => {
    const target = render(makeBlock());
    expect(dilCard(target)).not.toBeNull();
    expect(target.textContent).toContain("Обычный абзац до карточки");
    expect(target.textContent).toContain("Схема работы");
    expect(target.textContent).toContain("Обычный абзац после.");
    expect(target.textContent).not.toContain("<box");
    // Ссылочное определение после карточки должно разрешиться в первом острове.
    const link = target.querySelector('a[href="https://example.com/dil"]');
    expect(link?.textContent).toContain("подробнее");
    // Подпись агента карточки ответа сохраняется.
    expect(target.querySelector('[data-role="answer-footer"]')?.textContent).toContain("Тестовый агент");
    // Блок доступен экспорту и поиску по прежнему якорю.
    expect(target.querySelector('[data-block="b-dil"]')).not.toBeNull();
  });

  it("source_toggle_shows_the_exact_card_text_with_crlf", () => {
    const source = `До\r\n\r\n${CARD.replaceAll("\n", "\r\n")}\r\n\r\nПосле`;
    const target = render(makeBlock({ text: source }));
    expect(dilCard(target)).not.toBeNull();
    const button = sourceButton(target);
    expect(button).toBeDefined();
    expect(target.querySelector('[data-dil="source"]')).toBeNull();
    button!.click();
    flushSync();
    const shown = target.querySelector('[data-dil="source"]');
    expect(shown?.textContent).toBe(`${CARD}\r\n`);
  });

  it("opened_source_does_not_transfer_to_a_replaced_card_at_the_same_offset", () => {
    const block = makeBlock({ text: CARD });
    const target = render(block);
    const button = sourceButton(target);
    expect(button).toBeDefined();
    button!.click();
    flushSync();
    expect(target.querySelector('[data-dil="source"]')?.textContent).toContain('<box border');

    const replaced = CARD.replace("28 мин", "29 мин");
    expect(replaced).toHaveLength(CARD.length);
    expect(replaced).not.toBe(CARD);
    block.text = replaced;
    flushSync();
    expect(target.querySelector('[data-dil="source"]')).toBeNull();
    expect(dilCard(target)?.textContent).toContain("29 мин");
  });

  it("renders_an_invalid_card_as_inert_literal_source", () => {
    const source = "Текст.\n\n<box><unknown>опасность</unknown></box>";
    const target = render(makeBlock({ text: source }));
    expect(dilCard(target)).toBeNull();
    const literal = target.querySelector('[data-dil="literal"]');
    expect(literal?.textContent).toContain("<box><unknown>опасность</unknown></box>");
    expect(target.querySelector("unknown")).toBeNull();
  });

  it("keeps_ordinary_prose_and_fenced_examples_on_the_markdown_path", () => {
    const prose = render(makeBlock({ text: "Обычная **проза** без карточек." }));
    expect(dilCard(prose)).toBeNull();
    expect(sourceButton(prose)).toBeUndefined();
    expect(prose.textContent).toContain("проза");
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";

    const fenced = "Пример:\n\n```html\n<box><text>не карточка</text></box>\n```";
    const target2 = render(makeBlock({ text: fenced }));
    expect(dilCard(target2)).toBeNull();
    expect(target2.textContent).toContain("<box><text>не карточка</text></box>");
    expect(target2.querySelector("pre code")?.textContent).toContain("<box>");
  });

  it("quote_and_code_copy_in_islands_uses_the_island_source", async () => {
    const source = [
      "> первая цитата",
      "",
      CARD,
      "",
      "> вторая цитата",
      "",
      "```ts",
      "const x = 1;",
      "```"
    ].join("\n");
    const target = render(makeBlock({ text: source }));
    expect(dilCard(target)).not.toBeNull();
    const written: string[] = [];
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText: async (value: string) => { written.push(value); } },
    });
    const quotes = [...target.querySelectorAll<HTMLButtonElement>('button[aria-label="Скопировать цитату"]')];
    expect(quotes).toHaveLength(2);
    quotes[1]!.click();
    await Promise.resolve();
    expect(written.at(-1)).toBe("вторая цитата");
    const code = target.querySelector<HTMLButtonElement>('button[aria-label="Скопировать код"]');
    expect(code).not.toBeNull();
    code!.click();
    await Promise.resolve();
    expect(written.at(-1)).toContain("const x = 1;");
  });

  it("form_card_defaults_are_read_only_and_inert", () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("pi", { key: "choice" })}',
      "<box border padding={3} gap={2}>",
      "  <title>Какой харнесс?</title>",
      '  <radio-group value={choice} onChange={setChoice}>',
      '    <radio value="pi">Pi</radio>',
      '    <radio value="codex">Codex</radio>',
      "  </radio-group>",
      '  <button onClick={() => GenUI.issueNewTurn(`Мой выбор: ${choice}`)}>Ответить</button>',
      "</box>"
    ].join("\n");
    const fetchSpy = vi.fn(async () => { throw new Error("network"); });
    vi.stubGlobal("fetch", fetchSpy);
    const target = render(makeBlock({ text: source }));
    expect(dilCard(target)).not.toBeNull();
    const radios = [...target.querySelectorAll<HTMLInputElement>('input[type="radio"]')];
    expect(radios).toHaveLength(2);
    expect(radios.every((r) => r.disabled)).toBe(true);
    expect(radios[0]!.checked).toBe(true);
    const action = target.querySelector<HTMLElement>('[data-dil="button"]');
    expect(action?.getAttribute("aria-disabled")).toBe("true");
    radios[1]!.click();
    action!.click();
    flushSync();
    expect(radios[0]!.checked).toBe(true);
    expect(radios[1]!.checked).toBe(false);
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(target.querySelector("form")).toBeNull();
  });
});

describe("DIL eligibility gate", () => {
  const cases: Array<[string, Opts, { laneRoot?: string; dilEnabled?: boolean }?]> = [
    ["absent_main_flag", { main: false }],
    ["non_main_agent", { agent: "worker-x" }],
    ["parent_block", { parent: "p1" }],
    ["provisional", { provisional: true }],
    ["truncated", { truncated: true }],
    ["gap", { sawGap: true }],
    ["rewound", { rewoundBy: "rw1" }],
    ["revision_gap", { revisionGap: true }],
    ["stale", { state: "stale" }],
    ["incomplete", { state: "incomplete" }],
    ["lane_root", {}, { laneRoot: "root1" }],
    ["not_normal_chat", {}, { dilEnabled: false }],
  ];
  for (const [name, opts, renderOpts] of cases) {
    it(`falls_back_to_markdown_for_${name}`, () => {
      const target = render(makeBlock(opts), renderOpts);
      expect(dilCard(target), name).toBeNull();
      expect(target.querySelector('[data-dil-document]'), name).toBeNull();
    });
  }

  it("revocation_with_same_text_and_rev_restores_markdown_while_mounted", () => {
    const block = makeBlock();
    const target = render(block);
    expect(dilCard(target)).not.toBeNull();
    block.mainAssistantText = false;
    flushSync();
    expect(dilCard(target)).toBeNull();
    expect(target.textContent).toContain("Обычный абзац до карточки");
    block.mainAssistantText = true;
    flushSync();
    expect(dilCard(target)).not.toBeNull();
  });

  it("unknown_block_state_fails_closed_to_markdown", () => {
    const block = makeBlock();
    (block as { state: string }).state = "paused";
    const target = render(block);
    expect(dilCard(target)).toBeNull();
    expect(target.querySelector("[data-dil-document]")).toBeNull();
    expect(target.textContent).toContain("Обычный абзац до карточки");
  });
});

describe("DIL streaming", () => {
  it("shows_a_pending_placeholder_without_raw_markup_until_a_boundary", () => {
    const block = makeBlock({ state: "streaming", text: "Вступление.\n\n<box><text>ещё собирается" });
    const target = render(block);
    expect(dilCard(target)).toBeNull();
    expect(target.querySelector('[data-dil="pending"]')).not.toBeNull();
    expect(target.textContent).not.toContain("<box");
    expect(target.textContent).toContain("Вступление.");
  });

  it("coalesces_streaming_updates_and_final_replaces_them_immediately", () => {
    vi.useFakeTimers();
    const first = "<box><text>Аааа</text></box>";
    const corrected = "<box><text>Бббб</text></box>";
    expect(corrected).toHaveLength(first.length);
    const block = makeBlock({ state: "streaming", text: first });
    const target = render(block);
    // Без границы и финала — только заполнитель, не сырая карточка.
    expect(target.querySelector('[data-dil="pending"]')).not.toBeNull();

    // Граница пришла в потоке: разбор отложен укрупнённо, а не по каждому изменению.
    block.text = `${corrected}\n\nХвост после карточки.`;
    flushSync();
    expect(dilCard(target)).toBeNull();

    // Финал той же длины применяет канонический снимок сразу, не дожидаясь таймера.
    block.text = corrected;
    block.state = "final";
    flushSync();
    expect(dilCard(target)?.textContent).toContain("Бббб");

    // Устаревший отложенный разбор не перезаписывает финал.
    vi.advanceTimersByTime(1000);
    flushSync();
    expect(dilCard(target)?.textContent).toContain("Бббб");
    expect(target.textContent).not.toContain("Хвост после карточки");
    vi.useRealTimers();
  });

  it("first_candidate_after_plain_mount_replaces_raw_text_without_the_coalescing_wait", () => {
    vi.useFakeTimers();
    const block = makeBlock({ state: "streaming", text: "Обычное вступление без разметки." });
    const target = render(block);
    expect(target.querySelector("[data-dil-document]")).toBeNull();
    expect(target.textContent).toContain("Обычное вступление");

    block.text += "\n\n<box><text>ещё собирается";
    flushSync();
    // Сырая разметка не успевает показаться обычным Markdown: сразу заполнитель.
    expect(target.querySelector('[data-dil="pending"]')).not.toBeNull();
    expect(target.textContent).not.toContain("<box");
    vi.useRealTimers();
  });

  it("a_candidate_split_across_deltas_is_seen_without_scanning_plain_prose", () => {
    vi.useFakeTimers();
    const block = makeBlock({ state: "streaming", text: "Вступление." });
    const target = render(block);
    block.text += "\n\n<bo";
    flushSync();
    expect(target.querySelector('[data-dil="pending"]')).toBeNull();
    block.text += "x><text>собирается";
    flushSync();
    expect(target.querySelector('[data-dil="pending"]')).not.toBeNull();
    expect(target.textContent).not.toContain("<box");
    vi.useRealTimers();
  });

  it("plain_prose_deltas_never_open_a_pending_card", () => {
    vi.useFakeTimers();
    const block = makeBlock({ state: "streaming", text: "Первая строка прозы." });
    const target = render(block);
    block.text += " Вторая строка прозы без разметки.";
    flushSync();
    vi.advanceTimersByTime(1000);
    flushSync();
    expect(target.querySelector("[data-dil-document]")).toBeNull();
    expect(target.querySelector('[data-dil="pending"]')).toBeNull();
    expect(target.textContent).toContain("Вторая строка прозы");
    vi.useRealTimers();
  });

  it("a_closed_card_with_a_boundary_appears_from_the_snapshot_after_coalescing", () => {
    vi.useFakeTimers();
    const block = makeBlock({ state: "streaming", text: CARD });
    const target = render(block);
    expect(target.querySelector('[data-dil="pending"]')).not.toBeNull();
    block.text = `${CARD}\n\nСледующий абзац.`;
    flushSync();
    vi.advanceTimersByTime(300);
    flushSync();
    expect(dilCard(target)).not.toBeNull();
    expect(target.textContent).toContain("Следующий абзац.");
    vi.useRealTimers();
  });
});
