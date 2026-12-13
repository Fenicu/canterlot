import { harnessLabel, modelLabel, resolvedModelLabel } from "#lib/format/labels.js";
import { costMoney } from "#lib/format/cost.js";
import { fmt } from "#lib/format/ru.js";
import type { RunInfo } from "#lib/stores/run.js";
import { isMainAgent } from "#lib/timeline/present.js";

export interface InfoModel {
  parts: { title: string; sub: string; model: string }[];
  tokens: { label: string; main: number; sub: number | null }[];
  /** Деньги по моделям хода; источник — «по данным CLI» или «по таблице цен». */
  costs: { model: string; money: string; source: string | null }[];
  duration: string | null;
  /** Окно неизвестно — только занятые токены, без выдуманного знаменателя. */
  context: { used: number; window: number | null } | null;
  limit: { text: string; note: string | null } | null;
  /** Строки скорости по моделям; модель называется, только если их несколько. */
  speed: string[];
  pending: boolean;
}

export function formatDuration(ms: number): string {
  const totalSecs = Math.round(ms / 1000);
  if (totalSecs < 60) {
    return `${totalSecs} с`;
  }
  const mins = Math.floor(totalSecs / 60);
  const secs = totalSecs % 60;
  if (mins < 60) {
    return secs > 0 ? `${mins} мин ${secs} с` : `${mins} мин`;
  }
  const hours = Math.floor(mins / 60);
  const remainingMins = mins % 60;
  return remainingMins > 0 ? `${hours} ч ${remainingMins} мин` : `${hours} ч`;
}

/**
 * Лист хода называет конкретную версию, как шапка: `claude-fable-5-2` у сессии
 * на `fable[1m]` — «Fable 5.2 1M». Модель другого семейства называется как есть.
 */
function mainModelLabel(model: string, sessionModel?: string | null): string {
  const label = modelLabel(model);
  if (!sessionModel) return label;
  const family = (value: string) => value.split(" ")[0]?.toLowerCase();
  return family(modelLabel(sessionModel)) === family(label) ? resolvedModelLabel(sessionModel, model) : label;
}

export function summarizeRun(
  info: RunInfo,
  harness?: { title?: string; provider?: string } | null,
  sessionModel?: string | null,
): InfoModel {
  const pending = !info.finished_at || info.duration_ms == null;

  const duration =
    info.duration_ms != null ? formatDuration(info.duration_ms) : null;

  // Старые ходы приходят с нулевыми счётчиками: расход не показан вовсе, а не «0 из 0».
  const used = info.context?.tokens;
  const windowTokens = info.context?.window_tokens;
  const context =
    typeof used === "number" && used > 0
      ? {
          used,
          window:
            typeof windowTokens === "number" && windowTokens > 0 ? windowTokens : null,
        }
      : null;

  let limit: { text: string; note: string | null } | null = null;
  if (info.limit) {
    const pct = (info.limit.weekly_delta_permille / 10).toLocaleString(
      "ru-RU",
      {
        minimumFractionDigits: 1,
        maximumFractionDigits: 1,
      },
    );
    const text = info.limit.weekly_delta_permille < 1 ? "меньше 0,1% недели" : `≈ ${pct}% недели`;
    const note =
      info.limit.exact === false
        ? "Оценка приблизительная"
        : "Оценка по изменению квоты";
    limit = { text, note };
  }

  const parts: { title: string; sub: string; model: string }[] = [];
  const seenParts = new Set<string>();
  for (const p of info.parts ?? []) {
    if (
      p.kind === "main" ||
      !p.agent ||
      p.agent === "main" ||
      p.agent === "Claude Code" ||
      p.agent === "Codex" ||
      p.agent === "orchestrator"
    ) {
      parts.push({
        title: "Основной ответ",
        sub: isMainAgent(p.agent ?? "") ? harnessLabel(harness) : p.agent,
        model: mainModelLabel(p.model, sessionModel),
      });
    } else {
      parts.push({
        title: p.task || p.agent,
        sub: `Субагент · ${p.agent}`,
        model: modelLabel(p.model),
      });
    }
    // Хаб отдаёт часть на каждый блок: одинаковые строки сворачиваются в одну, иначе ключи списка совпадают.
    const added = parts[parts.length - 1]!;
    const signature = `${added.title}\u0000${added.sub}\u0000${added.model}`;
    if (seenParts.has(signature)) parts.pop();
    else seenParts.add(signature);
  }

  let mainInput = 0;
  let mainOutput = 0;
  let mainCacheRead = 0;
  let mainCacheWrite = 0;

  let subInput = 0;
  let subOutput = 0;
  let subCacheRead = 0;
  let subCacheWrite = 0;
  let hasSub = false;

  const usageList = info.usage ?? [];
  for (const u of usageList) {
    const isMain =
      u.kind === "main" ||
      !u.agent ||
      u.agent === "main" ||
      u.agent === "Claude Code" ||
      u.agent === "Codex" ||
      u.agent === "orchestrator";

    if (isMain) {
      mainInput += u.input_tokens ?? 0;
      mainOutput += u.output_tokens ?? 0;
      mainCacheRead += u.cache_read_tokens ?? 0;
      mainCacheWrite += u.cache_write_tokens ?? 0;
    } else {
      hasSub = true;
      subInput += u.input_tokens ?? 0;
      subOutput += u.output_tokens ?? 0;
      subCacheRead += u.cache_read_tokens ?? 0;
      subCacheWrite += u.cache_write_tokens ?? 0;
    }
  }

  const tokens = [
    { label: "Вход", main: mainInput, sub: hasSub ? subInput : null },
    { label: "Выход", main: mainOutput, sub: hasSub ? subOutput : null },
    {
      label: "Прочитано из кэша",
      main: mainCacheRead,
      sub: hasSub ? subCacheRead : null,
    },
    {
      label: "Записано в кэш",
      main: mainCacheWrite,
      sub: hasSub ? subCacheWrite : null,
    },
  ];

  const measured = (info.speed ?? []).filter(
    (s) => s.tokens_per_second != null || s.first_token_ms != null,
  );
  const speed = measured.map((s) => {
    const line = fmt.speed(s.tokens_per_second, s.first_token_ms);
    return measured.length > 1 ? `${modelLabel(s.model)}: ${line}` : line;
  });

  const costs: InfoModel["costs"] = [];
  for (const u of usageList) {
    if (!u.model || (u.input_tokens ?? 0) + (u.output_tokens ?? 0) + (u.cache_read_tokens ?? 0) + (u.cache_write_tokens ?? 0) === 0) continue;
    const source = u.cost_source === "cli" ? "по данным CLI" : u.cost_source === "prices" ? "по таблице цен" : null;
    costs.push({ model: modelLabel(u.model), money: costMoney(u.cost_micro_usd, u.cost_complete !== false), source });
  }

  return {
    parts,
    tokens,
    costs,
    ["duration"]: duration,
    context,
    limit,
    speed,
    pending,
  };
}
