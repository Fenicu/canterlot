import type { BlockModel } from "#lib/stores/blocks.js";
import {
  tryDilDocument,
  type DilCard,
  type DilDocument,
  type DilNode,
} from "#lib/render/dil/index.js";
import {
  attrValue,
  conditionHolds,
  plainText,
  stateDefaults,
  stringAttr,
} from "#lib/render/dil/presentation.js";
import { dilBlockEligible } from "#lib/timeline/dilGate.js";

// Экспорт картинки не имеет права видеть живую форму: несохранённые
// правки будут жить в свойствах полей, атрибутах и выбранной ветке условия
// внутри .dil-part, и клон живого DOM унёс бы их в файл. Поэтому весь узел
// [data-dil-document] целиком заменяется статичной проекцией, собранной
// только из сохранённого текста блока и объявленных значений по умолчанию.
const BLOCKED_TEXT = "Карточка недоступна в экспорте";
const DIAGRAM_OMISSION = "Схема не показана. Исходник — в Markdown.";
const EMPTY_CARD_TEXT = "Содержимое карточки не показано. Исходник — в Markdown.";

const BLOCK_TAGS = new Set([
  "box",
  "row",
  "col",
  "grid",
  "grid-item",
  "title",
  "caption",
  "label",
  "button",
]);

function collectNode(
  node: DilNode,
  state: ReadonlyMap<string, string>,
  groupValue: string | null,
): string {
  if (node.kind === "text") return node.text;
  if (node.kind === "conditional") {
    const branch = conditionHolds(node.condition, state)
      ? node.consequent
      : node.alternate;
    return branch.map((child) => collectNode(child, state, groupValue)).join("\n");
  }
  const element = node;
  if (element.tag === "textarea") {
    const bound = attrValue(element, "value");
    let value =
      bound?.kind === "variable"
        ? (state.get(bound.name) ?? "")
        : bound?.kind === "string"
          ? bound.value
          : "";
    if (!value) value = stringAttr(element, "placeholder") ?? "";
    return value ? `\n${value}\n` : "";
  }
  if (element.tag === "radio-group") {
    const bound = attrValue(element, "value");
    const current = bound?.kind === "variable" ? (state.get(bound.name) ?? "") : "";
    return element.children.map((child) => collectNode(child, state, current)).join("\n");
  }
  // Отметка выбора считается у самой радио-точки по groupValue: условные
  // узлы между группой и точкой ({#if}) это значение уже пробрасывают.
  if (element.tag === "radio" && groupValue !== null) {
    const marker =
      stringAttr(element, "value") === groupValue && groupValue !== "" ? "[x] " : "[ ] ";
    const inner = element.children
      .map((child) => collectNode(child, state, groupValue))
      .join("");
    return `\n${marker}${inner}`;
  }
  if (element.tag === "divider") return "\n---\n";
  if (element.tag === "icon") return "";
  if (element.tag === "CodeBlock") return `\n${plainText(element.children)}\n`;
  // Геометрия и цвета схемы не переносятся в статический текст: подписи без
  // формы вводили бы в заблуждение, а сырые теги — тем более.
  if (element.tag === "svg") return `\n${DIAGRAM_OMISSION}\n`;
  if (element.tag === "g") return "";
  const joiner = BLOCK_TAGS.has(element.tag) ? "\n" : "";
  const inner = element.children
    .map((child) => collectNode(child, state, groupValue))
    .join(joiner);
  return BLOCK_TAGS.has(element.tag) ? `\n${inner}\n` : inner;
}

function cardStaticText(card: DilCard): string {
  const state = stateDefaults(card);
  const raw = collectNode(card.root, state, null);
  const lines = raw
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "");
  return lines.length > 0 ? lines.join("\n") : EMPTY_CARD_TEXT;
}

function staticPre(className: string, text: string): HTMLPreElement {
  const pre = document.createElement("pre");
  pre.className = className;
  // Статичная проекция не наследует scoped-стили живой карточки: переносы
  // строк исходного текста должны оставаться читаемыми в картинке.
  pre.style.whiteSpace = "pre-wrap";
  pre.style.overflowWrap = "anywhere";
  pre.style.margin = "0";
  pre.style.font = "inherit";
  pre.textContent = text;
  return pre;
}

/**
 * Корень экспорта оказался внутри живой формы: сама .dil-part, любой потомок
 * [data-dil-document] или потомок .dil-part. Предков в клоне детей
 * уже не будет, сопоставить источник не с чем — фрагмент закрывается целиком,
 * а не режется на страницы по детям. Целый документ DIL сюда не попадает:
 * его статичная проекция собирается из сохранённого источника.
 */
export function dilBlockedForRoot(root: HTMLElement): HTMLElement | null {
  if (root.hasAttribute("data-dil-document")) return null;
  const doc = root.closest("[data-dil-document]");
  if (!doc && !root.closest(".dil-part")) return null;
  const blockId =
    doc?.getAttribute("data-block") ??
    root.closest("[data-block]")?.getAttribute("data-block") ??
    null;
  return blockedElement(blockId);
}

function blockedElement(blockId: string | null): HTMLDivElement {
  const div = document.createElement("div");
  div.className = "dil-export-blocked";
  if (blockId) div.dataset.block = blockId;
  div.textContent = BLOCKED_TEXT;
  return div;
}

function projectDilDocument(
  doc: DilDocument,
  source: string,
  blockId: string,
  marker: "final" | "streaming",
): HTMLElement {
  const wrap = document.createElement("div");
  wrap.className = "text prose dil-answer dil-export-static";
  wrap.dataset.block = blockId;
  wrap.dataset.dilDocument = marker;
  for (const part of doc.parts) {
    if (part.kind === "markdown") {
      const div = document.createElement("div");
      // Разбираем очищенный Markdown из сохранённого ответа, чтобы не перенести
      // в экспорт значения полей из открытой формы.
      const parsed = new DOMParser().parseFromString(part.html, "text/html");
      for (const node of Array.from(parsed.body.childNodes)) {
        div.appendChild(document.importNode(node, true));
      }
      wrap.appendChild(div);
    } else if (part.kind === "card") {
      wrap.appendChild(staticPre("dil-export-card", cardStaticText(part.card)));
    } else if (part.kind === "literal") {
      wrap.appendChild(staticPre("dil-export-literal", source.slice(part.start, part.end)));
    } else {
      wrap.appendChild(staticPre("dil-export-pending", source.slice(part.start, part.end)));
    }
  }
  return wrap;
}

function staticReplacement(
  live: HTMLElement,
  blocks: ReadonlyMap<string, BlockModel>,
): HTMLElement {
  const blockId = live.getAttribute("data-block");
  const marker = live.getAttribute("data-dil-document");
  const block = blockId ? blocks.get(blockId) : undefined;
  // Нет совпавшего сохранённого источника — закрываем фрагмент заглушкой,
  // а не молча берём текст и значения из живого DOM.
  if (!blockId || !block || (marker !== "final" && marker !== "streaming")) {
    return blockedElement(blockId);
  }
  const mode = marker === "final" ? "final" : "streaming";
  if (block.kind !== "text" || block.state !== mode) {
    return blockedElement(blockId);
  }
  const final = mode === "final";
  const source = block.text || block.body || "";
  if (!source) return blockedElement(blockId);
  const doc = tryDilDocument(source, final);
  if (!doc || doc.final !== final || doc.source !== source) {
    return blockedElement(blockId);
  }
  return projectDilDocument(doc, source, blockId, mode);
}

/**
 * Статическая проекция DIL из сохранённого источника для виртуализированного
 * экспорта. Контекст и блок подтверждает доверенный вызывающий; по разметке,
 * имени агента или живому DOM допуск не выводится. Для обычного текста без DIL
 * возвращает null, чтобы остался прежний текстовый экспорт блока.
 */
export function staticDilBlockProjection(
  block: BlockModel,
  contextOk: boolean,
): HTMLElement | null {
  if (!dilBlockEligible(block, contextOk)) return null;
  const mode = block.state === "final" ? "final" : "streaming";
  const final = mode === "final";
  const source = block.text || block.body || "";
  if (!source) return null;
  const doc = tryDilDocument(source, final);
  if (!doc || doc.final !== final || doc.source !== source) return null;
  return projectDilDocument(doc, source, block.id, mode);
}

/**
 * Заменяет в клоне каждое поддерево [data-dil-document] (включая сам корень)
 * статичной проекцией из сохранённых блоков и возвращает узел для вставки.
 * Остатки .dil-part вне такого корня закрываются заглушкой: живая форма не
 * должна попасть в экспорт ни одним потомком.
 */
export function sanitizeDilExportClone(
  clone: HTMLElement,
  blocks: readonly BlockModel[],
): HTMLElement {
  const byId = new Map(blocks.map((block) => [block.id, block]));
  let root: HTMLElement = clone;
  const targets: HTMLElement[] = clone.hasAttribute("data-dil-document")
    ? [clone]
    : Array.from(clone.querySelectorAll<HTMLElement>("[data-dil-document]"));
  for (const target of targets) {
    const replacement = staticReplacement(target, byId);
    if (target === clone) {
      root = replacement;
    } else {
      target.replaceWith(replacement);
    }
  }
  // Сам корень клона — .dil-part: его предка [data-dil-document] в клоне уже
  // нет, сопоставить источник не с чем, поэтому закрываем фрагмент целиком.
  if (root.matches(".dil-part")) {
    return blockedElement(root.getAttribute("data-block"));
  }
  for (const leftover of Array.from(root.querySelectorAll<HTMLElement>(".dil-part"))) {
    leftover.replaceWith(blockedElement(leftover.closest("[data-block]")?.getAttribute("data-block") ?? null));
  }
  return root;
}
