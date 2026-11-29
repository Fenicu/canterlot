import { fmt } from "#lib/format/ru.js";
import type { BlockModel } from "#lib/stores/blocks.js";
import type { TimelineEntry } from "#lib/stores/timeline.js";
import { BROWSER_FOLD } from "#lib/timeline/cards/defs/browser.js";
import type { FeedFolds } from "./folds";
import { toolError, toolTiming, toolTitle } from "./present";
import { isSubagentCall, type BlockLinks } from "./rows";

export type BlockEntry = Extract<TimelineEntry, { kind: "block" }>;

/** Подряд идущий шум одного агента одной строкой сводки. */
export interface StepGroup {
  kind: "group";
  key: string;
  entries: TimelineEntry[];
  /** «5 шагов»: считаются вызовы, рассуждения едут внутри. */
  label: string;
  /** «Чтение 5 · Поиск 2». */
  tally: string;
  failed: number;
  elapsed: number;
  /** Все вызовы — чтения и поиски: строка говорит «Изучает код». */
  explore: boolean;
  /** Все вызовы — чтения браузера: строка говорит «Смотрит в браузере». */
  browser: boolean;
  /** Идущий вызов внутри свёртки: строка называет его и крутится, отдельной строки у него нет. */
  current: BlockModel | null;
}

export interface PlainItem {
  kind: "entry";
  key: string;
  entry: TimelineEntry;
}

/** Семейство чтений и поисков: свёрнутая строка «Изучает код». */
export const EXPLORE = "explore";

export type CardItem = StepGroup | PlainItem;

export interface FoldContext {
  links: BlockLinks;
  /** Ход этой карточки идёт: вызов без результата ещё работает. */
  working: boolean;
  folds: FeedFolds;
  /** Вызов — шум хода (`cardNoise` реестра); остальные вызовы значимые и стоят своей строкой. */
  noise: (block: BlockModel) => boolean;
  /** Строка, которая остаётся на виду, даже если похожа на шум (итог ветки). */
  stays?: (block: BlockModel) => boolean;
  /** Имя шага для подсчёта в свёрнутой группе: у карточек оно своё. */
  label?: (block: BlockModel) => string | null;
  /** Семейство сворачивания карточки: `explore` у чтений и поисков. */
  fold?: (block: BlockModel) => string | null;
}

function isTool(entry: TimelineEntry): entry is BlockEntry {
  return entry.kind === "block" && (entry.block.kind === "tool_call" || entry.block.kind === "tool_result");
}

function isRequest(entry: TimelineEntry | undefined): boolean {
  return entry?.kind === "request" || entry?.kind === "secret_request";
}

/**
 * Шум хода: вызов без смысла для владельца, законченное рассуждение и результат, чей вызов
 * остался в другой карточке. Идущее рассуждение показывает своё живое окно и шумом не считается.
 */
function noisy(entry: TimelineEntry, ctx: FoldContext): entry is BlockEntry {
  if (entry.kind !== "block" || ctx.stays?.(entry.block)) return false;
  const { block } = entry;
  if (block.kind === "reasoning") return block.state !== "streaming" && block.state !== "stale";
  if (block.kind === "tool_result") return true;
  return block.kind === "tool_call" && ctx.noise(block);
}

function running(block: BlockModel, ctx: FoldContext): boolean {
  if (block.state === "streaming" || block.state === "stale") return true;
  return toolTiming(block, ctx.links.result(block.id), ctx.working, ctx.links.background(block.id)).running;
}

/** Имя шага в счётчике: у субагента «Субагент», у карточки её короткое имя. */
export function stepName(block: BlockModel, ctx: Pick<FoldContext, "label">): string {
  if (isSubagentCall(block)) return "Субагент";
  return ctx.label?.(block) || toolTitle(block).name || "Шаг";
}

/** Счётчик вызовов: «Чтение 5 · Поиск 2». */
export function tallyOf(tools: BlockEntry[], ctx: Pick<FoldContext, "label">): string {
  const counts = new Map<string, number>();
  for (const { block } of tools) counts.set(stepName(block, ctx), (counts.get(stepName(block, ctx)) ?? 0) + 1);
  return [...counts]
    .sort((a, b) => b[1] - a[1])
    .map(([name, count]) => `${name} ${count}`)
    .join(" · ");
}

function group(entries: BlockEntry[], ctx: FoldContext, taken: Set<string>): StepGroup {
  const tools = entries.filter(isTool);
  let start = Number.POSITIVE_INFINITY;
  let end = 0;
  let failed = 0;
  let current: BlockModel | null = null;
  for (const { block } of entries) {
    const result = block.kind === "tool_call" ? ctx.links.result(block.id) : null;
    start = Math.min(start, block.startedAt ?? block.createdAt);
    end = Math.max(end, result?.finishedAt ?? result?.createdAt ?? block.finishedAt ?? block.createdAt);
    if (block.kind !== "reasoning" && toolError(block, result)) failed += 1;
    if (block.kind === "tool_call" && running(block, ctx)) current = block;
  }
  return {
    kind: "group",
    key: ctx.folds.groupKey(entries.map((entry) => entry.key), taken),
    entries,
    label: `${tools.length} ${fmt.plural(tools.length, ["шаг", "шага", "шагов"])}`,
    tally: tallyOf(tools, ctx),
    failed,
    elapsed: Math.max(0, end - start),
    explore: tools.every(({ block }) => block.kind === "tool_call" && ctx.fold?.(block) === EXPLORE),
    browser: tools.every(({ block }) => block.kind === "tool_call" && ctx.fold?.(block) === BROWSER_FOLD),
    current,
  };
}

/**
 * Сворачивает ход по смыслу. Значимые строки — карточки реестра, текст, ошибки, запросы и
 * идущее рассуждение — всегда стоят своей строкой. Подряд идущий шум одного агента между
 * ними — одна строка сводки; если вызов в нём один, он стоит своей строкой. Идущий вызов шума
 * живёт внутри сводки. Вызов, за которым стоит запрос владельца, остаётся своей строкой.
 * Разбор не зависит от того, идёт ли ход: на конце хода строки не переезжают, гаснут только
 * крутилки.
 */
export function foldSteps(list: TimelineEntry[], ctx: FoldContext): CardItem[] {
  const items: CardItem[] = [];
  const taken = new Set<string>();
  let run: BlockEntry[] = [];
  const plain = (entry: TimelineEntry): void => {
    items.push({ kind: "entry", key: entry.key, entry });
  };
  const close = (): void => {
    if (run.filter(isTool).length >= 2) items.push(group(run, ctx, taken));
    else run.forEach(plain);
    run = [];
  };
  list.forEach((entry, index) => {
    if (!noisy(entry, ctx) || isRequest(list[index + 1])) {
      close();
      plain(entry);
      return;
    }
    if (run.length > 0 && run[0]!.block.agent !== entry.block.agent) close();
    run.push(entry);
  });
  close();
  return items;
}
