// Ответ canterlot_limits: строка на провайдера, окна в процентах расхода и время сброса.
import { remainingPct, remainingText, meterTone, type MeterTone } from '#lib/stores/limits.js';
import { hubError } from '../copy';
import type { CardLogic } from '../types';

export interface LimitMeter {
  window: 'five' | 'week' | 'fable' | 'month';
  /** Расход в промилле: так считает полоса лимитов. */
  usedPermille: number;
  remaining: number;
  text: string;
  tone: MeterTone;
  resetsAt: number | null;
}

export interface LimitRow {
  provider: string;
  label: string;
  /** Название тарифа подписки из отчёта, если хаб его знает. */
  plan?: string;
  meters: LimitMeter[];
  empty: boolean;
}

export interface LimitsData {
  rows: LimitRow[];
  /** Причина, по которой отчёт не пришёл; пусто у прочитанного. */
  error: string;
}

// Строка отчёта хаба: «<имя из реестра> API budget», у нескольких учётных записей — с меткой,
// у известного тарифа — с его названием после запятой.
const HEAD = /^([^:]+?) API budget(?: \(([^):]*)\))?(?:, plan ([^:]+))?:\s*(.*)$/;

const WINDOWS: Record<string, LimitMeter['window']> = { 'five-hour': 'five', 'Fable weekly': 'fable', weekly: 'week', monthly: 'month' };

function reset(text: string): number | null {
  const match = /(\d{4}-\d{2}-\d{2}) (\d{2}:\d{2}) UTC/.exec(text);
  if (!match) return null;
  const ts = Date.parse(`${match[1]}T${match[2]}:00Z`);
  return Number.isFinite(ts) ? ts : null;
}

/** Разбор текста отчёта. Незнакомая строка пропускается, а не ломает карточку. */
export function parseLimits(text: string): LimitRow[] {
  const rows: LimitRow[] = [];
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    const head = HEAD.exec(line);
    if (!head) continue;
    const [, name, account, plan, body] = head;
    const meters: LimitMeter[] = [];
    for (const part of body!.split(';')) {
      const match = /(five-hour|Fable weekly|weekly|monthly) window ([\d.]+)% used/.exec(part);
      if (!match) continue;
      const usedPermille = Math.round(Number(match[2]) * 10);
      const remaining = remainingPct(usedPermille);
      meters.push({ window: WINDOWS[match[1]!]!, usedPermille, remaining, text: remainingText(usedPermille), tone: meterTone(remaining), resetsAt: reset(part) });
    }
    rows.push({ provider: name!.toLowerCase(), label: account ? `${name} (${account})` : name!, plan: plan?.trim(), meters, empty: meters.length === 0 });
  }
  return rows;
}

const SHORT: Record<LimitMeter['window'], string> = { five: '5ч', week: 'нед', fable: 'Fable', month: 'мес' };

export function meterTag(window: LimitMeter['window']): string {
  return SHORT[window];
}

export const limits: CardLogic<LimitsData> = {
  label: 'Лимиты',
  parse(call) {
    if (call.state === 'error') return { rows: [], error: hubError(call.output) || 'ошибка' };
    if (call.state === 'running') return { rows: [], error: '' };
    if (/no limit data yet/i.test(call.output) && !/window/.test(call.output)) return { rows: [], error: '' };
    const rows = parseLimits(call.output);
    return rows.length > 0 ? { rows, error: '' } : null;
  },
  summary(_call, data) {
    if (data.error) return `Лимиты не прочитаны: ${data.error}`;
    if (data.rows.length === 0) return 'Лимиты: данных пока нет';
    const parts = data.rows.map((row) =>
      row.empty ? `${row.label} нет данных` : `${row.label} ${row.meters.map((meter) => `${SHORT[meter.window]} ${meter.text}`).join(', ')}`
    );
    return `Лимиты · ${parts.join(' · ')}`;
  }
};
