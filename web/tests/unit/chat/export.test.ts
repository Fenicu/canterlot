import { beforeEach, describe, expect, test, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { answerToMarkdown } from "#lib/export/markdown.js";
import { deliverImage, type Delivery } from "#lib/export/deliver.js";
import { renderAnswerPages } from "#lib/export/image.js";
import { BlockModel } from "#lib/stores/blocks.js";
import DilAnswer from "#lib/timeline/DilAnswer.svelte";
import ExportActions from "#lib/screens/chat/ExportActions.svelte";

// Снимок каждого узла, ушедшего в html-to-image: текст, атрибуты и живые
// свойства полей ввода — ни один канал не должен донести несохранённое.
const imageCapture = vi.hoisted(() => ({
  snapshots: [] as string[],
  onCall: null as (() => void) | null,
}));

vi.mock("html-to-image", () => ({
  toBlob: vi.fn(async (node: HTMLElement) => {
    const parts: string[] = [];
    const walk = (current: Node): void => {
      if (current.nodeType === Node.TEXT_NODE) {
        parts.push(current.textContent ?? "");
        return;
      }
      if (current.nodeType === Node.ELEMENT_NODE) {
        const element = current as HTMLElement;
        parts.push(`<${element.tagName.toLowerCase()}`);
        for (const attr of Array.from(element.attributes)) {
          parts.push(`${attr.name}=${attr.value}`);
        }
        if (
          element instanceof HTMLInputElement ||
          element instanceof HTMLTextAreaElement ||
          element instanceof HTMLSelectElement
        ) {
          parts.push(`value=${element.value} checked=${String((element as HTMLInputElement).checked)}`);
        }
        parts.push(">");
      }
      current.childNodes.forEach(walk);
    };
    walk(node);
    imageCapture.snapshots.push(parts.join(" "));
    imageCapture.onCall?.();
    return new Blob(["png"], { type: "image/png" });
  }),
}));

const SENTINEL = "НЕОТПРАВЛЕННЫЙ-СЕНТИНЕЛ-115";
const SENTINEL_LATE = "ПОЗДНЯЯ-МУТАЦИЯ-СЕНТИНЕЛ-115";

const DIL_SOURCE = [
  "Обычный текст до карточки.",
  "",
  '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
  '{@body const [note, setNote] = DIL.useState("исходная заметка", { key: "note" })}',
  "<box gap={2}>",
  "  <title>Сравнение</title>",
  "  <radio-group value={choice} onChange={setChoice}>",
  '    <radio value="a">Локально</radio>',
  '    <radio value="b">На сервере</radio>',
  "  </radio-group>",
  '  {#if choice === "a"}',
  "    <text>Данные остаются на устройстве.</text>",
  "  {:else}",
  "    <text>Данные уходят на сервер.</text>",
  "  {/if}",
  '  <textarea value={note} placeholder="Заметка" rows={3} />',
  '  <button onClick={() => GenUI.issueNewTurn(`Выбрано: ${choice}`)}>В черновик</button>',
  "</box>",
  "",
  "Текст между карточками.",
  "",
  "<box><title>Вторая карточка</title><text>Вторая часть ответа</text></box>",
  "",
  "Обычный текст после карточки.",
].join("\n");

function dilBlock(id: string, source: string): BlockModel {
  const block = new BlockModel(id, "text");
  block.body = source;
  block.text = source;
  block.parentId = null;
  block.state = "final";
  block.mainAssistantText = true;
  return block;
}

// Живой DOM в точности как будущая форма #97: несохранённые правки лежат в
// свойствах полей, атрибутах, выбранной ветке условия и открытом исходнике.
function liveDilAnswer(blockId: string): HTMLDivElement {
  const root = document.createElement("div");
  root.className = "text prose dil-answer";
  root.dataset.block = blockId;
  root.dataset.dilDocument = "final";

  const before = document.createElement("p");
  before.textContent = "Обычный текст до карточки.";
  root.appendChild(before);

  const part = document.createElement("div");
  part.className = "dil-part";
  part.dataset.draft = SENTINEL;

  const figure = document.createElement("figure");
  figure.className = "dil-card";
  figure.dataset.dil = "card";
  figure.dataset.note = SENTINEL;

  const title = document.createElement("h3");
  title.textContent = "Сравнение";
  figure.appendChild(title);

  const group = document.createElement("div");
  group.className = "radio-group";
  for (const [label, picked] of [
    ["Локально", false],
    ["На сервере", true],
  ] as const) {
    const radioLabel = document.createElement("label");
    radioLabel.className = "radio";
    const input = document.createElement("input");
    input.type = "radio";
    input.disabled = true;
    input.checked = picked;
    const span = document.createElement("span");
    span.textContent = label;
    radioLabel.append(input, span);
    group.appendChild(radioLabel);
  }
  figure.appendChild(group);

  // Живая форма уже выбрала ветку «b»: в экспорте ей делать нечего.
  const branch = document.createElement("span");
  branch.className = "text";
  branch.textContent = "Данные уходят на сервер.";
  figure.appendChild(branch);

  const area = document.createElement("textarea");
  area.className = "preview-area";
  area.value = SENTINEL;
  area.setAttribute("placeholder", SENTINEL);
  area.dataset.value = SENTINEL;
  area.textContent = SENTINEL;
  figure.appendChild(area);

  const button = document.createElement("button");
  button.type = "button";
  button.textContent = `В черновик ${SENTINEL}`;
  figure.appendChild(button);

  part.appendChild(figure);

  const toggle = document.createElement("button");
  toggle.type = "button";
  toggle.className = "dil-source-toggle";
  toggle.textContent = "Исходник";
  part.appendChild(toggle);

  const sourcePre = document.createElement("pre");
  sourcePre.className = "dil-source";
  sourcePre.dataset.dil = "source";
  sourcePre.textContent = DIL_SOURCE;
  part.appendChild(sourcePre);

  const secondPart = document.createElement("div");
  secondPart.className = "dil-part";
  const secondFigure = document.createElement("figure");
  secondFigure.className = "dil-card";
  const secondTitle = document.createElement("h3");
  secondTitle.textContent = "Вторая карточка";
  const secondText = document.createElement("span");
  secondText.textContent = "Вторая часть ответа";
  secondFigure.append(secondTitle, secondText);
  secondPart.appendChild(secondFigure);

  const between = document.createElement("p");
  between.textContent = "Текст между карточками.";
  const after = document.createElement("p");
  after.textContent = "Обычный текст после карточки.";

  root.append(part, between, secondPart, after);
  return root;
}

function exportedText(): string {
  return imageCapture.snapshots.join("\n---PAGE---\n");
}

async function runExportAction(props: {
  blocks?: BlockModel[];
  answerElement?: HTMLElement | null;
  dilContextOk?: boolean;
}): Promise<string> {
  imageCapture.snapshots.length = 0;
  const ui = document.createElement("div");
  document.body.appendChild(ui);
  const actions = mount(ExportActions, { target: ui, props });
  flushSync();
  const old = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  const write = vi.fn().mockResolvedValue(undefined);
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { write } });
  try {
    const button = [...ui.querySelectorAll("button")].find((el) => el.textContent?.includes("картинкой"));
    expect(button).toBeDefined();
    button!.click();
    await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
    expect(document.querySelector(".export-block")).toBeNull();
    return exportedText();
  } finally {
    if (old) Object.defineProperty(navigator, "clipboard", old);
    else Reflect.deleteProperty(navigator, "clipboard");
    await unmount(actions);
    ui.remove();
  }
}

beforeEach(() => {
  imageCapture.snapshots.length = 0;
  imageCapture.onCall = null;
  document.body.replaceChildren();
});

describe("export", () => {
  test("answer_to_markdown_exports_main_text_blocks_and_one_line_tool_summaries_in_order", () => {
    const text1 = new BlockModel("b1", "text");
    text1.body = "Проверь поток после обрыва. Дубликатов быть не должно.";
    text1.parentId = null;

    const tool1 = new BlockModel("b2", "tool_call");
    tool1.toolName = "Read";
    tool1.summary = "src/streams/replay.rs";
    tool1.parentId = null;

    // Subagent block - should be omitted from main export
    const subagentText = new BlockModel("b3", "text");
    subagentText.body = "Это скрытый текст субагента.";
    subagentText.parentId = "subagent-tool";

    const tool2 = new BlockModel("b4", "tool_call");
    tool2.toolName = "Bash";
    tool2.summary = "cargo test replay";
    tool2.parentId = null;

    const text2 = new BlockModel("b5", "text");
    text2.body = "Между снимком и подпиской есть окно.";
    text2.parentId = null;

    const markdown = answerToMarkdown([
      text1,
      tool1,
      subagentText,
      tool2,
      text2,
    ]);

    expect(markdown).toBe(
      "Проверь поток после обрыва. Дубликатов быть не должно.\n\n_Read: src/streams/replay.rs_\n\n_Bash: cargo test replay_\n\nМежду снимком и подпиской есть окно.",
    );
  });

  test("deliver_image_prefers_share_then_clipboard_then_download", async () => {
    const blob = new Blob(["fake-png-data"], { type: "image/png" });

    // 1. Share supported and succeeds
    const shareMock = vi.fn().mockResolvedValue(undefined);
    const downloadMock = vi.fn();
    const clipboardMock = { write: vi.fn().mockResolvedValue(undefined) };

    let result: Delivery = await deliverImage([blob], {
      canShare: () => true,
      share: shareMock,
      clipboard: clipboardMock as unknown as Clipboard,
      download: downloadMock,
    });
    expect(result).toBe("shared");
    expect(shareMock).toHaveBeenCalled();
    expect(clipboardMock.write).not.toHaveBeenCalled();
    expect(downloadMock).not.toHaveBeenCalled();

    // 2. Share supported but throws NotAllowedError (user gesture expired)
    const notAllowedErr = new Error("User gesture required");
    notAllowedErr.name = "NotAllowedError";
    const shareGestureMock = vi.fn().mockRejectedValue(notAllowedErr);

    result = await deliverImage([blob], {
      canShare: () => true,
      share: shareGestureMock,
      clipboard: clipboardMock as unknown as Clipboard,
      download: downloadMock,
    });
    expect(result).toBe("needs_gesture");

    // 3. Share not available, clipboard succeeds
    result = await deliverImage([blob], {
      canShare: () => false,
      clipboard: clipboardMock as unknown as Clipboard,
      download: downloadMock,
    });
    expect(result).toBe("copied");
    expect(clipboardMock.write).toHaveBeenCalled();
    expect(downloadMock).not.toHaveBeenCalled();

    // 4. Multiple pages -> falls back to download
    const page1 = new Blob(["p1"], { type: "image/png" });
    const page2 = new Blob(["p2"], { type: "image/png" });
    result = await deliverImage([page1, page2], {
      clipboard: clipboardMock as unknown as Clipboard,
      download: downloadMock,
    });
    expect(result).toBe("downloaded");
    expect(downloadMock).toHaveBeenCalledTimes(2);
    expect(downloadMock.mock.calls[0]?.[1]).toMatch(
      /^canterlot-\d{4}-\d{2}-\d{2}-\d{4}-1\.png$/,
    );
    expect(downloadMock.mock.calls[1]?.[1]).toMatch(
      /^canterlot-\d{4}-\d{2}-\d{2}-\d{4}-2\.png$/,
    );
  });

  test("image_pages_never_exceed_the_pixel_cap", async () => {
    const container = document.createElement("div");
    container.style.width = "640px";

    // Create three child blocks
    for (let i = 0; i < 3; i++) {
      const child = document.createElement("div");
      child.className = "export-block";
      child.style.height = "100px";
      child.textContent = `Block ${i}`;
      container.appendChild(child);
    }
    document.body.appendChild(container);

    const pages = await renderAnswerPages(container, { pageMaxPx: 150 });
    expect(pages.length).toBeGreaterThan(1);
    document.body.removeChild(container);
  });

  test("image_export_rebuilds_dil_from_original_source_without_unsent_form_data", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    const article = document.createElement("article");
    article.className = "card";

    const plain = document.createElement("div");
    plain.dataset.block = "plain-1";
    plain.style.height = "100px";
    plain.textContent = "Обычный блок ответа";
    article.appendChild(plain);

    const live = liveDilAnswer("dil-1");
    live.style.height = "100px";
    article.appendChild(live);
    document.body.appendChild(article);

    const submissions: string[] = [];
    article.addEventListener("submit", () => submissions.push("submit"));

    await renderAnswerPages(article, { pageMaxPx: 150, blocks: [block] });

    const exported = exportedText();
    // Ни текста полей, ни атрибутов, ни живой ветки условия, ни открытого исходника.
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("Данные уходят на сервер.");
    expect(exported).not.toContain("dil-source");
    // Исходные данные сохранены: проза вокруг, значения по умолчанию обеих карточек.
    expect(exported).toContain("Обычный блок ответа");
    expect(exported).toContain("Обычный текст до карточки.");
    expect(exported).toContain("Сравнение");
    expect(exported).toContain("Локально");
    expect(exported).toContain("На сервере");
    expect(exported).toContain("Данные остаются на устройстве.");
    expect(exported).toContain("исходная заметка");
    expect(exported).toContain("Текст между карточками.");
    expect(exported).toContain("Вторая карточка");
    expect(exported).toContain("Вторая часть ответа");
    expect(exported).toContain("Обычный текст после карточки.");
    expect(exported).toContain('data-block=dil-1');
    // Экспорт ничего не отправлял и живую форму не тронул.
    expect(submissions).toEqual([]);
    const liveArea = live.querySelector("textarea");
    expect(liveArea?.value).toBe(SENTINEL);
    expect(live.textContent).toContain("Данные уходят на сервер.");

    // Markdown и раньше брался из исходного текста блока: сентинела там нет.
    const markdown = answerToMarkdown([block]);
    expect(markdown).not.toContain(SENTINEL);
    expect(markdown).toContain("Данные остаются на устройстве.");
    expect(markdown).toContain("Данные уходят на сервер.");
  });

  test("image_export_snapshots_all_pages_before_later_live_mutations", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    const article = document.createElement("article");
    article.className = "card";
    const live = liveDilAnswer("dil-1");
    // Две страницы: каждая дочерняя часть — на своей.
    for (const label of ["Первая страница", "Вторая страница"]) {
      const section = document.createElement("div");
      section.style.height = "100px";
      section.textContent = label;
      article.appendChild(section);
    }
    const liveSection = document.createElement("div");
    liveSection.style.height = "100px";
    liveSection.appendChild(live);
    article.appendChild(liveSection);
    document.body.appendChild(article);

    // Пока печатается первая страница, живая форма успевает измениться.
    imageCapture.onCall = () => {
      const area = live.querySelector("textarea");
      if (area) area.value = SENTINEL_LATE;
      const branch = live.querySelector(".dil-part .text");
      if (branch) branch.textContent = SENTINEL_LATE;
    };

    await renderAnswerPages(article, { pageMaxPx: 150, blocks: [block] });

    expect(imageCapture.snapshots.length).toBeGreaterThan(1);
    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain(SENTINEL_LATE);
    expect(exported).toContain("Данные остаются на устройстве.");
  });

  test("image_export_fails_closed_when_no_matching_original_source", async () => {
    const article = document.createElement("article");
    article.className = "card";
    const live = liveDilAnswer("ghost-1");
    live.style.height = "100px";
    article.appendChild(live);
    document.body.appendChild(article);

    // Источника блока нет среди переданных: живой DOM целиком использовать нельзя.
    await renderAnswerPages(article, { blocks: [] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("Данные уходят на сервер.");
    expect(exported).not.toContain("Сравнение");
    expect(exported).toContain("data-block=ghost-1");
    expect(exported).toContain("недоступна в экспорте");
  });

  test("image_export_fails_closed_when_stored_source_is_not_the_live_dil_block", async () => {
    const block = dilBlock("dil-1", "Совсем другой сохранённый текст без карточки.");
    const article = document.createElement("article");
    article.className = "card";
    const live = liveDilAnswer("dil-1");
    live.style.height = "100px";
    article.appendChild(live);
    document.body.appendChild(article);

    await renderAnswerPages(article, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("Данные уходят на сервер.");
    expect(exported).toContain("data-block=dil-1");
    expect(exported).toContain("недоступна в экспорте");
  });

  test("image_export_keeps_rejected_dil_source_as_static_text", async () => {
    const source = "<box><text>Буквально</text><script>alert(1)</script></box>";
    const block = dilBlock("dil-literal", source);
    const article = document.createElement("article");
    article.className = "card";
    const live = document.createElement("div");
    live.className = "text prose dil-answer";
    live.dataset.block = "dil-literal";
    live.dataset.dilDocument = "final";
    live.style.height = "100px";
    const pre = document.createElement("pre");
    pre.className = "dil-literal";
    pre.dataset.dil = "literal";
    pre.textContent = `${source} ${SENTINEL}`;
    live.appendChild(pre);
    article.appendChild(live);
    document.body.appendChild(article);

    await renderAnswerPages(article, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).toContain("Буквально");
    expect(exported).toContain(source);
    expect(exported).not.toContain("Схема не показана");
    expect(exported).toContain("data-block=dil-literal");
  });

  test("image_export_marks_diagram_omission_instead_of_flattening_labels_or_raw_tags", async () => {
    const source = [
      "Обычный текст до схемы.",
      "",
      "<box>",
      "  <title>Сравнение</title>",
      '  <svg viewBox="0 0 320 226">',
      '    <rect x={12} y={5} width={110} height={72} rx={4} fill="accent"/>',
      '    <text x={135} y={100} font-size={10} text-anchor="middle" fill="default">ПодписьСхемыА</text>',
      "  </svg>",
      "  <text>Вывод в прозе после схемы.</text>",
      "</box>",
      "",
      "Обычный текст после карточки."
    ].join("\n");
    const block = dilBlock("dil-diagram", source);
    const article = document.createElement("article");
    article.className = "card";
    const live = liveDilAnswer("dil-diagram");
    live.style.height = "100px";
    article.appendChild(live);
    document.body.appendChild(article);

    await renderAnswerPages(article, { blocks: [block] });

    const exported = exportedText();
    expect(exported).toContain("Обычный текст до схемы.");
    expect(exported).toContain("Обычный текст после карточки.");
    expect(exported).toContain("Сравнение");
    expect(exported).toContain("Вывод в прозе после схемы.");
    expect(exported).toContain("Схема не показана. Исходник — в Markdown.");
    expect(exported).not.toContain("ПодписьСхемыА");
    expect(exported).not.toContain("<box");
    expect(exported).not.toContain("<svg");
    expect(exported).not.toContain("<rect");
    expect(exported).not.toContain(SENTINEL);
  });

  test("image_export_shape_only_diagram_uses_omission_notice_instead_of_raw_markup", async () => {
    const source =
      '<box><svg viewBox="0 0 90 24"><rect x={2} y={4} width={24} height={16} fill="accent"/></svg></box>';
    const block = dilBlock("dil-shape-only", source);
    const article = document.createElement("article");
    article.className = "card";
    const live = liveDilAnswer("dil-shape-only");
    live.style.height = "100px";
    article.appendChild(live);
    document.body.appendChild(article);

    await renderAnswerPages(article, { blocks: [block] });

    const exported = exportedText();
    expect(exported).toContain("Схема не показана. Исходник — в Markdown.");
    expect(exported).not.toContain("<box");
    expect(exported).not.toContain("<svg");
    expect(exported).not.toContain("<rect");
    expect(exported).not.toContain(SENTINEL);
  });

  test("image_export_of_default_choice_diagram_omits_live_branch_labels_and_previews", async () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      "<box>",
      "  <title>Выбор</title>",
      '  <radio-group value={choice} onChange={setChoice}>',
      '    <radio value="a">А</radio>',
      '    <radio value="b">Б</radio>',
      "  </radio-group>",
      '  {#if choice === "a"}',
      '    <svg viewBox="0 0 100 60"><rect x={2} y={2} width={20} height={20} fill="accent"/><text x={5} y={40}>ПодписьА</text></svg>',
      "    <text>Текст ветки А</text>",
      "  {:else}",
      "    <text>Текст ветки Б СЕКРЕТ</text>",
      "  {/if}",
      '  <button onClick={() => GenUI.issueNewTurn(`Выбрано: ${choice}`)}>Ответ</button>',
      "</box>"
    ].join("\n");
    const block = dilBlock("dil-choice-diagram", source);
    const article = document.createElement("article");
    article.className = "card";
    const live = liveDilAnswer("dil-choice-diagram");
    live.style.height = "100px";
    article.appendChild(live);
    document.body.appendChild(article);

    await renderAnswerPages(article, { blocks: [block] });

    const exported = exportedText();
    expect(exported).toContain("Схема не показана. Исходник — в Markdown.");
    expect(exported).toContain("Текст ветки А");
    expect(exported).not.toContain("ПодписьА");
    expect(exported).not.toContain("Текст ветки Б СЕКРЕТ");
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("<input");
    expect(exported).not.toContain("<textarea");
    expect(exported).not.toContain('data-dil=preview');
    expect(exported).not.toContain("<box");
  });

  test("markdown_export_keeps_diagram_and_rejected_source_unchanged", () => {
    const diagram =
      '<box><title>Сравнение</title><svg viewBox="0 0 10 10"><rect width={8} height={8} fill="accent"/></svg></box>';
    expect(answerToMarkdown([dilBlock("dil-md-diagram", diagram)])).toBe(diagram);
    const rejected = "<box><unknown/></box>";
    expect(answerToMarkdown([dilBlock("dil-md-rejected", rejected)])).toBe(rejected);
  });

  test("image_export_protects_dil_document_passed_as_root_itself", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    const live = liveDilAnswer("dil-1");
    for (const child of Array.from(live.children)) {
      (child as HTMLElement).style.height = "100px";
    }
    document.body.appendChild(live);

    await renderAnswerPages(live, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("Данные уходят на сервер.");
    expect(exported).toContain("data-block=dil-1");
    expect(exported).toContain("Данные остаются на устройстве.");
  });

  test("image_export_fails_closed_when_root_is_dil_part_itself", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    const live = liveDilAnswer("dil-1");
    document.body.appendChild(live);
    const part = live.querySelector<HTMLElement>(".dil-part");
    expect(part).not.toBeNull();
    for (const child of Array.from(part!.children)) {
      (child as HTMLElement).style.height = "100px";
    }

    // Корень — сама .dil-part: резать её по детям нельзя, источник уже не найти.
    await renderAnswerPages(part!, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("Сравнение");
    expect(exported).not.toContain("textarea");
    expect(exported).not.toContain("input");
    expect(exported).toContain("недоступна в экспорте");
  });

  test("image_export_fails_closed_when_root_is_inside_dil_part", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    const live = liveDilAnswer("dil-1");
    document.body.appendChild(live);
    const figure = live.querySelector<HTMLElement>(".dil-part figure");
    expect(figure).not.toBeNull();
    for (const child of Array.from(figure!.children)) {
      (child as HTMLElement).style.height = "100px";
    }

    // Корень — элемент внутри .dil-part: предки в клон детей не попадают.
    await renderAnswerPages(figure!, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("Сравнение");
    expect(exported).not.toContain("Данные уходят на сервер.");
    expect(exported).not.toContain("textarea");
    expect(exported).toContain("data-block=dil-1");
    expect(exported).toContain("недоступна в экспорте");
  });

  test("image_export_fails_closed_for_detached_dil_part_wrapper_root", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    // Отключённая обёртка без [data-dil-document]: маркеров документа нет,
    // но класс .dil-part у корня обязан закрывать фрагмент целиком.
    const part = document.createElement("div");
    part.className = "dil-part";
    part.dataset.draft = SENTINEL;
    const area = document.createElement("textarea");
    area.value = SENTINEL;
    area.style.height = "100px";
    const caption = document.createElement("p");
    caption.style.height = "100px";
    caption.textContent = SENTINEL;
    part.append(area, caption);

    await renderAnswerPages(part, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).not.toContain("textarea");
    expect(exported).toContain("недоступна в экспорте");
  });

  test("image_export_marks_default_radio_wrapped_in_conditional", async () => {
    const source = [
      '{@body const [choice, setChoice] = DIL.useState("a", { key: "choice" })}',
      "<box>",
      "  <radio-group value={choice} onChange={setChoice}>",
      '    {#if choice === "a"}',
      '      <radio value="a">Локально</radio>',
      '      <radio value="b">На сервере</radio>',
      "    {/if}",
      "  </radio-group>",
      "</box>",
    ].join("\n");
    const block = dilBlock("dil-radio", source);
    const article = document.createElement("article");
    article.className = "card";
    const live = document.createElement("div");
    live.className = "text prose dil-answer";
    live.dataset.block = "dil-radio";
    live.dataset.dilDocument = "final";
    live.style.height = "100px";
    const part = document.createElement("div");
    part.className = "dil-part";
    part.textContent = SENTINEL;
    live.appendChild(part);
    article.appendChild(live);
    document.body.appendChild(article);

    await renderAnswerPages(article, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).toContain("[x] Локально");
    expect(exported).toContain("[ ] На сервере");
  });

  test("diagram PNG from the actual export action", async () => {
    for (const virtual of [false, true]) {
      const source = [
        "До схемы.",
        "",
        '<box><title>График</title><svg width="100%" viewBox="0 0 90 60"><rect x="2" y="3" width={20} height={30} fill="#5080aa"/><text x={4} y={45}>ONLY_IN_SHAPE</text></svg><text>Вывод карточки.</text></box>',
        "",
        "После схемы."
      ].join("\n");
      const block = dilBlock("export-real-action", source);
      block.agent = "main";
      block.rev = 1;
      block.inputCommandId = "export-run";
      const card = document.createElement("article");
      card.className = "card";
      const ui = document.createElement("div");
      document.body.append(card, ui);
      const live = mount(DilAnswer, { target: card, props: { block, contextOk: true } });
      const actions = mount(ExportActions, { target: ui, props: { blocks: [block], dilContextOk: true } });
      flushSync();
      const old = Object.getOwnPropertyDescriptor(navigator, "clipboard");
      const write = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { write } });
      try {
        expect(card.querySelector('[data-dil="svg"]')).not.toBeNull();
        if (virtual) card.remove();
        const button = [...ui.querySelectorAll("button")].find((el) => el.textContent?.includes("картинкой"));
        expect(button, virtual ? "after virtualization" : "with live card").toBeDefined();
        button!.click();
        await vi.waitFor(() => expect(write).toHaveBeenCalledTimes(1));
        const result = exportedText();
        expect(result).toContain("До схемы.");
        expect(result).toContain("После схемы.");
        expect(result).toContain("Вывод карточки.");
        expect(result).toContain("Схема не показана. Исходник — в Markdown.");
        expect(result).not.toMatch(/<svg|<box|ONLY_IN_SHAPE/);
        expect(answerToMarkdown([block])).toBe(source);
      } finally {
        if (old) Object.defineProperty(navigator, "clipboard", old);
        else Reflect.deleteProperty(navigator, "clipboard");
        await unmount(actions);
        await unmount(live);
        card.remove();
        ui.remove();
      }
    }
  });

  test("image_export_fallback_never_enables_dil_without_trusted_context_or_positive_block_gate", async () => {
    const source =
      '<box><title>График</title><svg viewBox="0 0 90 60"><rect width={20} height={30} fill="accent"/><text x={4} y={45}>ONLY_IN_SHAPE</text></svg></box>';
    const blockWith = (
      opts: {
        main?: boolean;
        agent?: string;
        parent?: string | null;
        state?: BlockModel["state"];
        truncated?: boolean;
        provisional?: boolean;
        sawGap?: boolean;
        rewoundBy?: string | null;
        revisionGap?: boolean;
      } = {}
    ) => {
      const block = dilBlock("dil-negative", source);
      block.agent = opts.agent ?? "main";
      block.parentId = opts.parent ?? null;
      block.mainAssistantText = opts.main ?? true;
      block.state = opts.state ?? "final";
      block.truncated = opts.truncated ?? false;
      block.provisional = opts.provisional ?? false;
      block.sawGap = opts.sawGap ?? false;
      block.rewoundBy = opts.rewoundBy ?? null;
      block.revisionGap = opts.revisionGap ?? false;
      return block;
    };

    for (const props of [
      { blocks: [blockWith()] },
      { blocks: [blockWith()], dilContextOk: false }
    ]) {
      const result = await runExportAction(props);
      expect(result).not.toContain("Схема не показана");
      expect(result).toContain("ONLY_IN_SHAPE");
      expect(result).toContain("<box");
    }

    const negativeBlocks: Array<[string, Parameters<typeof blockWith>[0]]> = [
      ["main_flag", { main: false }],
      ["foreign_agent", { agent: "worker-x" }],
      ["foreign_parent", { parent: "p1" }],
      ["truncated", { truncated: true }],
      ["gap", { sawGap: true }],
      ["revision_gap", { revisionGap: true }],
      ["provisional", { provisional: true }],
      ["rewound", { rewoundBy: "rw1" }],
      ["stale", { state: "stale" }],
      ["incomplete", { state: "incomplete" }]
    ];
    for (const [name, opts] of negativeBlocks) {
      const result = await runExportAction({ blocks: [blockWith(opts)], dilContextOk: true });
      expect(result, name).not.toContain("Схема не показана");
      expect(result, name).toContain("ONLY_IN_SHAPE");
      expect(result, name).toContain("<box");
    }
  });

  test("image_export_from_virtualized_fallback_uses_only_stored_text", async () => {
    const block = dilBlock("dil-1", DIL_SOURCE);
    // Путь виртуализированной ленты: карточки в DOM нет, ExportActions
    // собирает временный узел из сохранённого текста блоков.
    const target = document.createElement("div");
    for (const item of [block]) {
      const div = document.createElement("div");
      div.className = "export-block";
      div.style.height = "100px";
      div.dataset.block = item.id;
      div.textContent = item.text || item.summary || "";
      target.appendChild(div);
    }
    document.body.appendChild(target);

    await renderAnswerPages(target, { blocks: [block] });

    const exported = exportedText();
    expect(exported).not.toContain(SENTINEL);
    expect(exported).toContain("Данные остаются на устройстве.");
    expect(exported).toContain("Вторая карточка");
  });
});
