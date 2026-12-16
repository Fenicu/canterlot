import { fmt } from "#lib/format/ru.js";

/** Как владелец хочет видеть рассуждения: строкой, живым окном или целиком. */
export type ReasoningPref = "line" | "live" | "expanded";
/** Что сейчас на экране: строка с началом, живое окно хвоста или полный текст. */
export type ReasoningPresentation = "collapsed" | "live" | "expanded";
/** Явный выбор владельца для одного блока; `null` — блока не касались. */
export type ReasoningChoice = "open" | "closed" | null;

/** Короткое рассуждение после ответа остаётся раскрытым: до сорока слов его видно целиком. */
export const SHORT_REASONING_WORDS = 40;

const PREVIEW_CHARS = 120;
/** Предел исходника в живом окне: хвост длиннее обрезается по целым строкам. */
export const REASONING_TAIL_CHARS = 2000;
const LIST_MARKER = /^(?:#{1,6}\s+|>\s?|[-*+]\s+|\d+\.\s*)+/;
const FENCE = /^(?:`{3,}|~{3,})/;
const RULE = /^(?:[-*_]\s*){3,}$/;

/** Число слов в рассуждении: пустой текст считается нулём слов. */
export function reasoningWordCount(text: string): number {
  const trimmed = text.trim();
  return trimmed ? trimmed.split(/\s+/).length : 0;
}

/**
 * Тап владельца сильнее настройки: раскрытый блок остаётся раскрытым, закрытый —
 * закрытым, чем бы ни кончился поток. Без выбора решает настройка устройства, а
 * законченное короткое рассуждение остаётся раскрытым даже в строке и вживую.
 */
export function reasoningPresentation(
  preference: ReasoningPref,
  streaming: boolean,
  choice: ReasoningChoice,
  words: number,
): ReasoningPresentation {
  if (choice === "open") return "expanded";
  if (choice === "closed") return "collapsed";
  if (preference === "expanded") return "expanded";
  if (streaming) return preference === "live" ? "live" : "collapsed";
  return words >= 1 && words <= SHORT_REASONING_WORDS ? "expanded" : "collapsed";
}

/** Строка рассуждения без служебных знаков Markdown: в строке ленты это мысль, а не разметка. */
function stripLine(line: string): string {
  let text = line.trim();
  if (FENCE.test(text) || RULE.test(text)) return "";
  // Одни решётки — недописанный заголовок, а не мысль.
  if (/^#{1,6}\s*$/u.test(text)) return "";
  text = text.replace(LIST_MARKER, "");
  const stripped = inlineSpans(text, "plain")
    .map((span) => span.text)
    .join("");
  return stripped.replace(/\s+/g, " ").trim();
}

function meaningfulLines(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map(stripLine)
    .filter((line) => line.length > 0);
}

/**
 * Начало мысли для свёрнутой строки: первая непустая строка без разметки.
 * В живом потоке важнее последняя строка — по ней видно, о чём агент думает сейчас.
 */
export function reasoningPreview(
  text: string,
  mode: "first" | "live" = "first",
): string {
  const lines = meaningfulLines(text);
  const line = mode === "live" ? lines.at(-1) : lines[0];
  return line ? [...line].slice(0, PREVIEW_CHARS).join("") : "";
}

export interface ReasoningTailRange {
  start: number;
  end: number;
}

/** Границы хвоста живого окна: последние 2000 знаков, по возможности с начала целой строки. */
export function reasoningTailRange(text: string, limit = text.length): ReasoningTailRange {
  // Хвостовые переводы строк не занимают шесть строк окна пустотой: Pi закрывает сводку двумя.
  let end = Math.max(0, Math.min(limit, text.length));
  if (end > 0 && end < text.length) {
    const before = text.charCodeAt(end - 1);
    const after = text.charCodeAt(end);
    // Предел показа не режет суррогатную пару пополам.
    if (before >= 0xd800 && before <= 0xdbff && after >= 0xdc00 && after <= 0xdfff) end -= 1;
  }
  while (end > 0) {
    const code = text.charCodeAt(end - 1);
    if (code !== 10 && code !== 13) break;
    end -= 1;
  }
  if (end === 0) return { start: 0, end: 0 };
  let start = end > REASONING_TAIL_CHARS ? end - REASONING_TAIL_CHARS : 0;
  if (start > 0) {
    // Окно не начинается с младшего суррогата: половина пары — не текст.
    const code = text.charCodeAt(start);
    if (code >= 0xdc00 && code <= 0xdfff) start += 1;
    const relative = text.slice(start, end).indexOf("\n");
    const line = relative < 0 ? -1 : start + relative;
    // Длинный абзац не отдаём одним хвостом после последнего перевода строки: если целая
    // строка заняла почти всё окно, оставляем и её начало, а не пустоту или обрывок.
    if (line >= 0 && end - (line + 1) >= REASONING_TAIL_CHARS / 2) {
      start = line + 1;
      while (start < end && (text[start] === "\n" || text[start] === "\r")) start += 1;
    }
  }
  return { start, end };
}

/** Хвост для живого окна: весь поток не нужен, окно всё равно показывает последние строки. */
export function reasoningTail(text: string, limit = text.length): string {
  const { start, end } = reasoningTailRange(text, limit);
  return text.slice(start, end);
}

/** Видимое окно от устойчивого начала исходника до показанного предела, без хвостовых пустых строк. */
export function reasoningWindow(text: string, start: number, limit = text.length): string {
  let begin = Math.max(0, Math.min(start, text.length));
  let end = Math.max(0, Math.min(limit, text.length));
  if (end <= begin) return "";
  if (end < text.length) {
    const before = text.charCodeAt(end - 1);
    const after = text.charCodeAt(end);
    if (before >= 0xd800 && before <= 0xdbff && after >= 0xdc00 && after <= 0xdfff) end -= 1;
  }
  if (begin > 0) {
    const code = text.charCodeAt(begin);
    if (code >= 0xdc00 && code <= 0xdfff) begin += 1;
  }
  while (end > begin) {
    const code = text.charCodeAt(end - 1);
    if (code !== 10 && code !== 13) break;
    end -= 1;
  }
  return end > begin ? text.slice(begin, end) : "";
}

/** Куски живой строки: обычный текст, жирный, код и строка-заголовок. */
export type ReasoningLiveStyle = "plain" | "bold" | "code" | "heading";

export interface ReasoningLiveSpan {
  text: string;
  style: ReasoningLiveStyle;
}

export interface ReasoningLiveLine {
  heading: boolean;
  spans: ReasoningLiveSpan[];
}

export interface ReasoningMarkedSpan extends ReasoningLiveSpan {
  /** Слово только что проявилось: получает короткий вход прозрачности. */
  reveal?: boolean;
}

export interface ReasoningMarkedLine {
  heading: boolean;
  spans: ReasoningMarkedSpan[];
}

/**
 * Самый длинный суффикс прошлой разметки, который совпадает с началом новой:
 * скользящее окно не считается заменой, а старые слова не переигрываются.
 */
export function suffixPrefixOverlap(previous: string, next: string): number {
  if (!previous || !next) return 0;
  const pattern = next;
  const lps = new Int32Array(pattern.length);
  for (let index = 1, matched = 0; index < pattern.length; index++) {
    while (matched > 0 && pattern[index] !== pattern[matched]) matched = lps[matched - 1]!;
    if (pattern[index] === pattern[matched]) matched += 1;
    lps[index] = matched;
  }
  let matched = 0;
  for (let index = 0; index < previous.length; index++) {
    const code = previous[index]!;
    while (matched > 0 && code !== pattern[matched]) matched = lps[matched - 1]!;
    if (code === pattern[matched]) matched += 1;
    if (matched === pattern.length && index === previous.length - 1) return matched;
    if (matched === pattern.length) matched = lps[matched - 1]!;
  }
  return matched;
}

/** Помечает только последние новые слова живой разметки, не трогая старый текст. */
export function markLiveWords(lines: ReasoningLiveLine[], count: number): ReasoningMarkedLine[] {
  if (count <= 0) return lines;
  let total = 0;
  for (const line of lines)
    for (const span of line.spans) total += span.text.match(/\S+/g)?.length ?? 0;
  const skip = Math.max(0, total - Math.min(count, total));
  let seen = 0;
  const out: ReasoningMarkedLine[] = [];
  for (const line of lines) {
    const spans: ReasoningMarkedSpan[] = [];
    const pushPlain = (text: string, style: ReasoningLiveStyle): void => {
      if (!text) return;
      const last = spans[spans.length - 1];
      if (last && !last.reveal && last.style === style) last.text += text;
      else spans.push({ text, style });
    };
    for (const span of line.spans) {
      let cursor = 0;
      for (const match of span.text.matchAll(/\S+/g)) {
        const index = match.index ?? 0;
        pushPlain(span.text.slice(cursor, index), span.style);
        const word = match[0];
        if (seen >= skip) spans.push({ text: word, style: span.style, reveal: true });
        else pushPlain(word, span.style);
        seen++;
        cursor = index + word.length;
      }
      pushPlain(span.text.slice(cursor), span.style);
    }
    out.push({ heading: line.heading, spans });
  }
  return out;
}

function pushSpan(spans: ReasoningLiveSpan[], text: string, style: ReasoningLiveStyle): void {
  if (!text) return;
  const last = spans[spans.length - 1];
  // Соседние куски одного вида сливаются: на каждую дельту не плодятся лишние узлы.
  if (last && last.style === style) last.text += text;
  else spans.push({ text, style });
}

function closingUnderscore(text: string, from: number): number {
  let at = from;
  while ((at = text.indexOf("__", at)) >= 0) {
    if (at + 2 >= text.length || !/[\p{L}\p{N}_]/u.test(text[at + 2]!)) return at;
    at += 2;
  }
  return -1;
}

/** Разметка одной строки: **жирный**, __жирный__ и `код`; звёздочки вне пар остаются текстом. */
function inlineSpans(text: string, base: "plain" | "heading" | "bold"): ReasoningLiveSpan[] {
  const spans: ReasoningLiveSpan[] = [];
  let plain = "";
  let i = 0;
  const flush = (): void => {
    if (plain) {
      pushSpan(spans, plain, base);
      plain = "";
    }
  };
  while (i < text.length) {
    const ch = text[i]!;
    const next = text[i + 1] ?? "";
    if (ch === "`") {
      const end = text.indexOf("`", i + 1);
      if (end > i + 1) {
        flush();
        pushSpan(spans, text.slice(i + 1, end), "code");
        i = end + 1;
        continue;
      }
      const rest = text.slice(i + 1);
      // Недописанный код не ждёт закрывающей кавычки: содержимое уже код, а знак не мигает.
      if (end < 0 && rest && !/^\s/.test(rest)) {
        flush();
        pushSpan(spans, rest, "code");
        i = text.length;
        continue;
      }
      if (end < 0 && !rest) {
        i += 1;
        continue;
      }
      plain += ch;
      i += 1;
      continue;
    }
    const strong = (ch === "*" && next === "*") || (ch === "_" && next === "_");
    if (strong) {
      const marker = `${ch}${ch}`;
      const wordBoundary = ch === "_" && i > 0 && /[\p{L}\p{N}_]/u.test(text[i - 1]!);
      const end = ch === "*" ? text.indexOf(marker, i + 2) : closingUnderscore(text, i + 2);
      const content = end >= 0 ? text.slice(i + 2, end) : text.slice(i + 2);
      // Открывающая пара перед пробелом или без слов — это обычные звёздочки, а не разметка.
      const opens = !wordBoundary && content.length > 0 && !/^\s/.test(content) && !/^[ *_]+$/.test(content);
      if (opens) {
        flush();
        for (const inner of inlineSpans(content, "bold")) pushSpan(spans, inner.text, inner.style);
        i = end >= 0 ? end + 2 : text.length;
        continue;
      }
      // Пара без содержимого в начале строки — только что начатая разметка, а не текст.
      // Закрывающая пара после слов остаётся текстом: «** два **» — это не жирный.
      if (end < 0 && content.length === 0 && !/\S/.test(text.slice(0, i))) {
        i += 2;
        continue;
      }
      plain += marker;
      i += 2;
      continue;
    }
    plain += ch;
    i += 1;
  }
  flush();
  return spans;
}

/**
 * Живой хвост без сырых знаков Markdown: заголовки и жирный текст видны своей мыслью,
 * код остаётся кодом, а одиночные звёздочки — текстом. Разбирается только хвост (не весь
 * поток) и только строками: открытая разметка не ждёт закрывающей пары, чтобы не мигать.
 */
export function reasoningLiveLines(text: string): ReasoningLiveLine[] {
  // Завершающие переводы строк не должны занимать строки окна пустотой.
  const body = text.replace(/[\r\n]+$/u, "");
  if (!body) return [];
  const lines: ReasoningLiveLine[] = [];
  let fence = false;
  for (const line of body.split(/\r?\n/)) {
    if (/^\s{0,3}(?:`{3,}|~{3,})/.test(line)) {
      fence = !fence;
      continue;
    }
    if (fence) {
      lines.push({ heading: false, spans: [{ text: line, style: "code" }] });
      continue;
    }
    // Один-два знака ограды — недописанный код, а не текст: дельта могла разрезать ``` пополам.
    if (/^\s{0,3}(?:`{1,2}|~{1,2})\s*$/u.test(line)) continue;
    // Одни решётки — недописанный заголовок, а не текст.
    if (/^\s{0,3}#{1,6}\s*$/u.test(line)) continue;
    const heading = /^\s{0,3}#{1,6}\s+(.*)$/.exec(line);
    if (heading) {
      const title = heading[1]!.replace(/\s+#+\s*$/, "").trimEnd();
      if (!title) continue;
      lines.push({ heading: true, spans: inlineSpans(title, "heading") });
      continue;
    }
    lines.push({ heading: false, spans: inlineSpans(line, "plain") });
  }
  return lines;
}

/** Длительность законченного блока; без отметки конца её не показывают. */
export function reasoningDuration(block: {
  startedAt: number | null;
  createdAt: number;
  finishedAt: number | null;
}): string {
  if (block.finishedAt === null) return "";
  const start = block.startedAt ?? block.createdAt;
  if (!start) return "";
  return fmt.duration(Math.max(0, block.finishedAt - start));
}

/**
 * Отдельная строка хода не повторяет «Рассуждает», пока о нём говорит само
 * рассуждение: два одинаковых часа на экране расходились бы на полкадра.
 * Строка остаётся на месте с прерыванием и уходит в скрытый текст для диктора.
 */
export function liveLineQuiet(phase: string, ownReasoning: boolean): boolean {
  return phase === "thinking" && ownReasoning;
}
