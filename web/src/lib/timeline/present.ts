import { harnessLabel, modelLabel } from "#lib/format/labels.js";
import { fmt } from "#lib/format/ru.js";
import { utf8Length } from "#lib/stores/blocks.js";
import type { BackgroundFact } from "#lib/stores/background.svelte.js";
import type { BlockModel } from "#lib/stores/blocks.js";
import { subagentVerb } from "#lib/stores/delegation.js";
import { isObject, parseJson, str } from "#lib/timeline/cards/json.js";
import type { InputUiState } from "#lib/stores/inputs.js";

export const TOOL_PAGE_BYTES = 256 * 1024;
export const TOOL_DOM_CAP = 2 * 1024 * 1024;
const TOOL_MS_BELOW = 100;
const TOOL_PILL_FROM_MS = 1000;
/** У Claude Code между началом и финалом вызова только запись в журнал: дольше живут вызовы, которые считают время сами. */
const TOOL_OWN_TIME_MIN_MS = 100;
/** Так воркер помечает сводку результата, завершившегося ошибкой. */
const TOOL_FAILED_MARK = "error";
const CLI_ERROR_OPEN = "<tool_use_error>";
/** Так воркер помечает ответ CLI на запуск фоновой задачи: это ещё не результат. */
const TOOL_LAUNCHED_MARK = "async_launched";
const TOOL_INTERRUPTED_MARK = "interrupted";

export function isLaunchResult(result: BlockModel | null): boolean {
  // Сводка приходит с финалом блока и сама по себе не реактивна.
  return !!result && result.state !== "streaming" && result.summary === TOOL_LAUNCHED_MARK;
}

export function deliveryLabel(
  state: InputUiState,
  agentWorking = false,
  waitingForLink = false,
): string {
  switch (state) {
    case "saving":
      return waitingForLink ? "Ждёт связи" : "Сохраняется";
    case "queued":
      return "В очереди";
    case "dispatched":
    case "on_machine":
      return "На машине";
    case "transmitting":
      return "Передаётся";
    case "acceptance_unconfirmed":
      return "Приём не подтверждён";
    case "accepted":
      return agentWorking ? "Агент работает" : "Принято агентом";
    case "rejected":
      return "Отклонено";
    case "cancelled":
      return "Отменено";
    case "unknown":
      return "Неизвестно";
  }
}

export function deliveryIndex(state: InputUiState): number {
  switch (state) {
    case "saving":
    case "queued":
      return 0;
    case "dispatched":
    case "on_machine":
      return 1;
    case "transmitting":
      return 2;
    case "acceptance_unconfirmed":
    case "rejected":
      return 3;
    case "accepted":
    case "cancelled":
      return 4;
    case "unknown":
      return 1;
  }
}

/** Часы живой строки и шапки рассуждения идут от одного счёта: иначе две надписи расходятся. */
export function liveElapsed(elapsedMs: number): number {
  return Math.max(0, Math.floor(elapsedMs / 1000) * 1000);
}

export function liveLineText(
  phase: string,
  elapsedMs: number,
  tool = "",
): string {
  const whole = liveElapsed(elapsedMs);
  const label =
    phase === "error"
      ? "Ошибка в ответе"
      : phase === "done"
        ? "Ответ завершён"
        : phase === "starting"
          ? "Запускается"
          : phase === "tool"
            ? `Выполняет ${tool || "инструмент"}`
            : phase === "thinking"
              ? "Рассуждает"
              : "Генерирует";
  return `${label} · ${fmt.duration(whole)}`;
}

export interface LiveTurnLine {
  /** Фаза строки хода: `starting`, `tool` или `working`. */
  phase: string;
  tool: string;
  startedAt: number;
}

/**
 * Строка хода до первого ответа: пока блоков нет, чем занят агент, говорит
 * активность хаба. Часы хода считаются от его начала: отметка фазы уточняет
 * начало внутри хода, но не может стоять раньше него — между ходами исполнение
 * стоит в прежней фазе, и её отметка относится к прошлому ходу.
 */
export function activityLiveLine(
  activity: unknown,
  now: number,
  turnStartedAt: number | null = null,
): LiveTurnLine {
  const state = (activity ?? {}) as {
    evidence?: {
      phase?: unknown;
      tool_name?: unknown;
      summary?: unknown;
      phase_since?: unknown;
    };
    since?: unknown;
  };
  const evidence = state.evidence ?? {};
  const phase = typeof evidence.phase === "string" ? evidence.phase : "";
  const turn = Number.isFinite(turnStartedAt)
    ? (turnStartedAt as number)
    : Date.parse(String(state.since ?? ""));
  const phaseSince = Date.parse(String(evidence.phase_since ?? ""));
  const startedAt = Number.isFinite(phaseSince)
    ? Number.isFinite(turn)
      ? Math.max(phaseSince, turn)
      : phaseSince
    : Number.isFinite(turn)
      ? turn
      : now;
  return {
    phase:
      phase === "starting"
        ? "starting"
        : phase === "running_tool"
          ? "tool"
          : "working",
    tool:
      phase === "running_tool"
        ? String(evidence.summary || evidence.tool_name || "")
        : "",
    startedAt,
  };
}

/**
 * Строка хода внутри карточки, которая держит идущий ход. В основной ленте, что агент делает
 * сейчас, говорит активность хаба (`turn`, тот же источник, что у шапки и у строки до первого
 * блока): строка не спорит с шапкой. Единственное уточнение: пока хаб говорит «генерирует»,
 * идущее рассуждение называется «Рассуждает» — это тот же этап, только точнее. У ветки
 * субагента своей активности нет (`turn` пуст): фазу дают блоки — идущий блок или вызов
 * инструмента без результата в конце карточки. В основной ленте вызов без результата бывает
 * и ожиданием разрешения, поэтому там это правило не действует.
 */
export function cardLiveLine(opts: {
  blocks: BlockModel[];
  links: { result(id: string): unknown };
  turn: LiveTurnLine | null;
  lane: boolean;
  now: number;
}): LiveTurnLine {
  const { blocks, turn } = opts;
  const active = blocks.findLast((block) => block.state === "streaming");
  if (turn) {
    if (turn.phase === "working" && active?.kind === "reasoning")
      return { phase: "thinking", tool: "", startedAt: active.startedAt ?? turn.startedAt };
    return turn;
  }
  const head = blocks[0]?.createdAt ?? opts.now;
  if (active) {
    const phase =
      active.kind === "tool_call" || active.kind === "tool_result"
        ? "tool"
        : active.kind === "reasoning"
          ? "thinking"
          : "working";
    const first = blocks.find((block) => block.state === "streaming");
    return { phase, tool: toolTitle(active).name, startedAt: first?.startedAt ?? head };
  }
  const last = blocks.findLast((block) => block.kind !== "tool_result");
  if (opts.lane && last?.kind === "tool_call" && !opts.links.result(last.id))
    return { phase: "tool", tool: toolTitle(last).name, startedAt: last.startedAt ?? last.createdAt };
  return { phase: "working", tool: "", startedAt: head };
}

export function toolStatusText(opts: {
  running: boolean;
  error: boolean;
  startedAt: number;
  finishedAt: number | null;
  now: number;
}): string {
  if (opts.error) return "Ошибка";
  // Завершённый инструмент без отметки конца считал бы время вечно.
  if (!opts.running && opts.finishedAt === null) return "";
  const end = opts.running ? opts.now : (opts.finishedAt as number);
  const elapsed = Math.max(0, end - opts.startedAt);
  if (!opts.running && elapsed < TOOL_MS_BELOW)
    return `${Math.max(1, Math.round(elapsed))} мс`;
  const shown = opts.running ? Math.floor(elapsed / 1000) * 1000 : elapsed;
  return fmt.duration(shown);
}

/** В строке время важно, пока идёт работа или если её было заметно: сотни миллисекунд ни о чём не говорят. */
export function toolPillText(opts: Parameters<typeof toolStatusText>[0]): string {
  const quick =
    !opts.error &&
    !opts.running &&
    opts.finishedAt !== null &&
    opts.finishedAt - opts.startedAt < TOOL_PILL_FROM_MS;
  return quick ? "" : toolStatusText(opts);
}

const BACKGROUND_START = /^Command running in background with ID: /;

/** Результат такого запуска приходит сразу: время строки говорит о запуске, а не о работе команды. */
export function toolBackground(result: Pick<BlockModel, "text"> | null): boolean {
  return result !== null && BACKGROUND_START.test(result.text);
}

/** Начало и конец работы инструмента. Вызов у Claude Code финален сразу, время даёт результат. */
export function toolTiming(
  call: BlockModel,
  result: BlockModel | null,
  working: boolean,
  background?: BackgroundFact | null,
): { running: boolean; startedAt: number; finishedAt: number | null } {
  const startedAt = call.startedAt ?? call.createdAt;
  if (background) {
    const running = background.state === "running";
    return { running, startedAt, finishedAt: running ? null : background.endedAt };
  }
  if (isLaunchResult(result)) return toolTiming(call, null, working);
  // Такой вызов воркер придержал до результата: начало в ленте не совпадает с настоящим.
  if (call.approvedBy === "cli_policy" || call.kind === "tool_result")
    return { running: false, startedAt, finishedAt: null };
  if (result) {
    const done = result.state === "final" || result.state === "incomplete";
    return {
      running: !done,
      startedAt,
      finishedAt: done ? (result.finishedAt ?? result.createdAt) : null,
    };
  }
  const own = (call.finishedAt ?? startedAt) - startedAt;
  if (call.state !== "streaming" && own >= TOOL_OWN_TIME_MIN_MS)
    return { running: false, startedAt, finishedAt: call.finishedAt };
  return {
    running: call.state === "streaming" || working,
    startedAt,
    finishedAt: null,
  };
}

/** Субагент оборван: его ход кончился без итога, но это не ошибка. */
export function toolInterrupted(result: BlockModel | null): boolean {
  return result?.summary === TOOL_INTERRUPTED_MARK;
}

export function toolFailed(result: BlockModel | null): boolean {
  if (!result) return false;
  return result.summary === TOOL_FAILED_MARK || result.text.startsWith(CLI_ERROR_OPEN);
}

/** Вызов неудачен по результату или по старой строке без вызова; оборванный ход — это «Прервано», не ошибка. */
export function toolError(block: BlockModel, result: BlockModel | null): boolean {
  return (
    block.kind === "error" ||
    toolFailed(result ?? (block.kind === "tool_result" ? block : null))
  );
}

/** Обёртку CLI вокруг текста ошибки владельцу показывать незачем. */
export function cleanToolOutput(text: string): string {
  if (/^\(\w+ completed with no output\)\s*$/.test(text)) return "";
  const inner = /^<tool_use_error>([\s\S]*?)<\/tool_use_error>\s*$/.exec(text);
  return inner ? (inner[1] ?? "") : text;
}

/**
 * Ответ агентского инструмента приходит сжатым JSON: владельцу показываем его с отступами.
 * Хранимый текст не меняется, разбор карточек (`call.answer`) по-прежнему идёт по сырому.
 */
export function prettyToolOutput(text: string): string {
  const whole = prettyJson(text.trim());
  if (whole !== null) return whole;
  const at = Math.max(text.lastIndexOf("\n{"), text.lastIndexOf("\n["));
  if (at === -1) return text;
  const tail = prettyJson(text.slice(at + 1).trim());
  return tail === null ? text : text.slice(0, at + 1) + tail;
}

/** Сжатый JSON с начала строки — с отступами; хвост (подсказка, текст) не трогаем. */
function prettyJson(text: string): string | null {
  if (!text.startsWith("{") && !text.startsWith("[")) return null;
  const end = jsonValueEnd(text);
  if (end === null) return null;
  try {
    return JSON.stringify(JSON.parse(text.slice(0, end)), null, 2) + text.slice(end);
  } catch {
    return null;
  }
}

/** Конец первого JSON-значения: учитывает строки и экранирование. */
function jsonValueEnd(text: string): number | null {
  let depth = 0;
  let quoted = false;
  for (let at = 0; at < text.length; at++) {
    const char = text[at];
    if (quoted) {
      if (char === "\\") at++;
      else if (char === '"') quoted = false;
      continue;
    }
    if (char === '"') quoted = true;
    else if (char === "{" || char === "[") depth++;
    else if (char === "}" || char === "]") {
      depth--;
      if (depth === 0) return at + 1;
      if (depth < 0) return null;
    }
  }
  return null;
}


const MAIN_AGENTS = new Set(["orchestrator", "main", ""]);

/** `orchestrator` — внутренняя метка хаба и адаптеров, владелец видит название инструмента сессии. */
export function isMainAgent(agent: string): boolean {
  return MAIN_AGENTS.has(agent);
}

export function agentTitle(
  agent: string,
  harness: { title?: string; provider?: string } | null | undefined,
): string {
  if (isMainAgent(agent)) return harnessLabel(harness);
  return agent.charAt(0).toLocaleUpperCase("ru-RU") + agent.slice(1);
}

export const ASK_TOOL = "AskUserQuestion";
const TOOL_NAMES: Record<string, string> = { [ASK_TOOL]: "Вопрос", image_generation: "Картинка" };

export interface ToolTitle {
  name: string;
  server: string;
  argument: string;
}

function mcpServer(raw: string): string {
  const plugin = /^plugin_(.+)_\1$/.exec(raw);
  return plugin?.[1] ?? raw.replace(/^plugin_/, "");
}

/**
 * Служебный статус в сводке вызова: OpenCode при завершении дописывает `, {status}` к готовой
 * сводке, Pi пишет только `{name}, {status}` и голое `interrupted` у незакрытого вызова.
 * Набор слов — те, что адаптеры реально дописывают; неизвестный хвост не статус, а текст.
 */
const SUMMARY_STATUS = /^(?:completed|failed|declined|interrupted|exit -?\d+)$/;
const SUMMARY_STATUS_TAIL = /, (?:completed|failed|declined|interrupted|exit -?\d+)$/;

/** Сводка воркера начинается с имени инструмента, а имя MCP несёт служебный префикс: в строке всё это по одному разу. */
export function toolTitle(
  block: Pick<BlockModel, "toolName" | "summary"> & { state?: BlockModel["state"]; text?: string },
): ToolTitle {
  const raw = block.toolName ?? "";
  const mcp = /^mcp__(.+?)__(.+)$/.exec(raw);
  const name = mcp?.[2] ?? TOOL_NAMES[raw] ?? raw;
  const server = mcp ? mcpServer(mcp[1] ?? "") : "";
  let argument = block.summary ?? "";
  if (raw && argument === raw) argument = "";
  else if (raw && argument.startsWith(raw + ": ")) {
    argument = argument.slice(raw.length + 2);
    // Идущий вызов статус ещё не получил: хвост вида `, completed` — часть настоящего аргумента.
    if (block.state !== "streaming") argument = argument.replace(SUMMARY_STATUS_TAIL, "");
  } else if (raw && argument.startsWith(raw + ", ")) {
    argument = argument.slice(raw.length + 2);
    // Pi аргумент в сводку не кладёт: после запятой остаётся только статус, аргумента нет.
    if (SUMMARY_STATUS.test(argument)) argument = "";
  } else if (SUMMARY_STATUS.test(argument)) {
    // Голый статус без имени пишет только Pi; настоящий текст без префикса (Codex) — не JSON и не пуст.
    const text = block.text?.trim();
    if (text === "" || text?.startsWith("{")) argument = "";
  }
  return { name, server: name.includes(server) ? "" : server, argument };
}

/**
 * Задача субагента из структурированного входа, когда он завершён и разобран; иначе аргумент
 * сводки уже без служебного статуса. Описание, само заканчивающееся словом статуса, при этом цело.
 */
export function subagentTask(block: BlockModel): string {
  if (block.state === "final" || block.state === "incomplete") {
    const parsed = parseJson(block.text);
    if (isObject(parsed.value)) {
      const description = str(parsed.value.description).trim();
      if (description) return description;
      const prompt = str(parsed.value.prompt).trim();
      if (prompt) return prompt.split("\n")[0]?.trim() ?? "";
    }
  }
  return toolTitle(block).argument;
}

/** Отчёт субагента без служебной рамки CLI: она адресована модели, а не владельцу. */
export function handBackText(text: string): string {
  const frame = /^\[Subagent hand-back\][\s\S]*?The report follows:\n/.exec(text);
  return frame ? text.slice(frame[0].length).replace(/^ {2}/gm, "") : text;
}

export function firstLine(text: string): string {
  return cleanToolOutput(text).split("\n").find((line) => line.trim().length > 0)?.trim() ?? "";
}

const FILE_TOOLS = new Set(["Read", "Edit", "MultiEdit", "Write", "NotebookEdit"]);
const COMMAND_TOOL = /bash|shell|exec|command/i;

/** Строка вызова: у файла сначала имя, у команды только первая строка, и в старых сводках тоже. */
export function toolLabel(title: ToolTitle): { text: string; dir: string } {
  if (FILE_TOOLS.has(title.name)) {
    const slash = title.argument.lastIndexOf("/");
    if (slash > 0)
      return { text: title.argument.slice(slash + 1), dir: title.argument.slice(0, slash) };
  }
  const first = title.argument.split("\n")[0] ?? "";
  return { text: (first.split("<<")[0] ?? "").trimEnd(), dir: "" };
}

export function callCaption(block: Pick<BlockModel, "toolName">): string {
  return COMMAND_TOOL.test(block.toolName ?? "") ? "Команда" : "Вызов";
}

export function takeToolPage(
  shown: string,
  page: string,
): { text: string; capped: boolean; saveAsFile: boolean } {
  if (utf8Length(shown) + utf8Length(page) > TOOL_DOM_CAP)
    return { text: shown, capped: true, saveAsFile: true };
  return { text: shown + page, capped: false, saveAsFile: false };
}


const SUBAGENT_END = { done: "Готово", error: "Ошибка", stopped: "Прервано" };

export type SubagentState = "running" | "done" | "error" | "stopped";

/** Одни слова и цвета итога для ленты, панели делегирования и линии субагента. */
export const STATUS_WORD: Record<SubagentState | "waiting", string> = { running: "Работает", waiting: "Ждёт", ...SUBAGENT_END };
export const STATUS_TONE: Record<SubagentState | "waiting", "accent" | "warning" | "danger" | "muted"> = {
  running: "accent",
  waiting: "warning",
  stopped: "warning",
  error: "danger",
  done: "muted",
};

/** Состояние узла делегирования из хаба или живой ленты в том же словаре. */
export function nodeStatus(state: string): SubagentState | "waiting" {
  if (state === "waiting") return "waiting";
  if (state === "done" || state === "final" || state === "completed") return "done";
  if (state === "failed" || state === "error") return "error";
  if (state === "aborted" || state === "stopped" || state === "incomplete" || state === "stale") return "stopped";
  return "running";
}

const BACKGROUND_STATE: Record<string, SubagentState> = {
  running: "running",
  completed: "done",
  failed: "error",
  stopped: "stopped",
};

export function subagentCopy(
  call: BlockModel,
  children: BlockModel[],
  end: {
    result: BlockModel | null;
    working: boolean;
    background?: BackgroundFact | null;
  },
): { title: string; detail: string; state: SubagentState } {
  const own = children.filter((child) => !isMainAgent(child.agent));
  const lead = own[0];
  const action = own.findLast((child) => child.toolName) ?? null;
  const model = lead?.model || call.model;
  const running = toolTiming(call, end.result, end.working, end.background).running;
  const result = isLaunchResult(end.result) ? null : end.result;
  const state: SubagentState = end.background
    ? BACKGROUND_STATE[end.background.state] ?? "stopped"
    : toolFailed(result)
      ? "error"
      : running
        ? "running"
        : result && !toolInterrupted(result)
          ? "done"
          : "stopped";
  const doing = action ? toolTitle(action) : null;
  const object = doing?.argument || doing?.name || "";
  const task = subagentTask(call);
  const verb = subagentVerb(action?.toolName ?? (lead || end.background ? null : call.toolName));
  const line =
    state === "running"
      ? [verb, object].filter((part) => part.length > 0).join(" ")
      : SUBAGENT_END[state];
  return {
    title: ["Субагент", lead?.agent ?? "", model ? modelLabel(model) : ""]
      .filter((part) => part.length > 0)
      .join(" · "),
    detail: task ? `${line} · ${task}` : line,
    state,
  };
}

export function scheduledLabel(sendAt: number, now: number = Date.now()): string {
  return `Отправится ${fmt.whenAt(sendAt, now)}`;
}
