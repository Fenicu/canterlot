import { modelLabel, modelProviderLabel } from '#lib/format/labels.js';
import type { components } from '#lib/api/generated/openapi.js';

/** Контракт ответа хаба из сгенерированного OpenAPI: счётчики — десятичные строки, точны за пределами 2^53. */
export type ModelUsageRow = components['schemas']['ModelUsageRow'];

export type ModelUsageReport = components['schemas']['ModelUsageReport'];

export type ModelUsagePeriod = 'today' | '7d' | '30d' | 'all';
export type ModelUsageSort = 'total' | 'input' | 'output';
export interface ModelUsageRange {
  from: string;
  to: string;
}

/**
 * Период экрана в диапазон для хаба: границы — местные полуночи устройства,
 * момент «сейчас» даёт серверные часы (как в истории лимитов). «Всё время» — без диапазона.
 */
export function periodRange(period: ModelUsagePeriod, nowMs: number): ModelUsageRange | undefined {
  if (period === 'all') return undefined;
  const daysBack = period === 'today' ? 0 : period === '7d' ? 6 : 29;
  const from = new Date(nowMs);
  from.setHours(0, 0, 0, 0);
  from.setDate(from.getDate() - daysBack);
  const to = new Date(nowMs);
  to.setHours(0, 0, 0, 0);
  to.setDate(to.getDate() + 1);
  return { from: from.toISOString(), to: to.toISOString() };
}

/** Точный разбор десятичной строки счётчика: каноническая запись без Number и молчаливого приведения. */
export function parseCount(value: string): bigint {
  if (typeof value !== 'string' || !/^(0|[1-9]\d*)$/.test(value)) {
    throw new TypeError('Некорректное значение токенов');
  }
  return BigInt(value);
}

/**
 * Проверка формы ответа целиком: экран обязан уйти в ошибку, а не падать на рендере.
 * Сообщения без сырых значений — в лог и на экран они не должны попадать.
 */
function validateReport(report: ModelUsageReport): void {
  if (report === null || typeof report !== 'object') throw new TypeError('Некорректный ответ о расходе');
  if (!Array.isArray(report.models)) throw new TypeError('Некорректный ответ о расходе');
  if (typeof report.has_undated_usage !== 'boolean') throw new TypeError('Некорректный ответ о расходе');
  const seen = new Set<string>();
  for (const row of report.models) {
    if (row === null || typeof row !== 'object' || typeof row.model !== 'string') {
      throw new TypeError('Некорректный ответ о расходе');
    }
    if (seen.has(row.model)) throw new TypeError('Некорректный ответ о расходе');
    seen.add(row.model);
    parseCount(row.input_tokens);
    parseCount(row.output_tokens);
    parseCount(row.cache_read_tokens);
    parseCount(row.cache_write_tokens);
  }
}

/** Группировка тысяч пробелами прямо из BigInt: Number здесь потерял бы младшие разряды. */
export function exactTokens(value: bigint): string {
  const digits = value.toString();
  const groups: string[] = [];
  for (let end = digits.length; end > 0; end -= 3) {
    groups.unshift(digits.slice(Math.max(0, end - 3), end));
  }
  return groups.join(' ');
}

const COMPACT_UNITS: readonly { divisor: bigint; label: string }[] = [
  { divisor: 1_000_000n, label: 'млн' },
  { divisor: 1_000_000_000n, label: 'млрд' },
  { divisor: 1_000_000_000_000n, label: 'трлн' },
  { divisor: 1_000_000_000_000_000n, label: 'квадрлн' },
  { divisor: 1_000_000_000_000_000_000n, label: 'квинтлн' },
];

/**
 * Компактная подпись для узких колонок рейтинга, как `fmt.tokensCompact`, но на BigInt:
 * до миллиона — точно, дальше три значащие цифры в единицах млн/млрд. Округление до
 * тысячи единиц поднимает на следующую ступень («999 950 000» — уже «1 млрд»).
 */
export function compactTokens(value: bigint): string {
  if (value < 1_000_000n) return exactTokens(value);
  let unitIndex = COMPACT_UNITS.findIndex((unit) => value < unit.divisor * 1000n);
  if (unitIndex < 0) unitIndex = COMPACT_UNITS.length - 1;
  for (;;) {
    const unit = COMPACT_UNITS[unitIndex]!;
    const whole = value / unit.divisor;
    const decimals = whole < 10n ? 2 : 1;
    const factor = 10n ** BigInt(decimals);
    const scaled = (value * factor + unit.divisor / 2n) / unit.divisor;
    const intPart = scaled / factor;
    if (intPart >= 1000n && unitIndex < COMPACT_UNITS.length - 1) {
      unitIndex += 1;
      continue;
    }
    const frac = (scaled % factor).toString().padStart(decimals, '0').replace(/0+$/, '');
    return `${exactTokens(intPart)}${frac ? `,${frac}` : ''} ${unit.label}`;
  }
}

export interface ModelUsageViewRow {
  /** Полный записанный id модели; пустая строка — расход без модели. */
  model: string;
  label: string;
  /** Префикс провайдера, когда краткая подпись совпала с другой строкой; иначе пусто. */
  providerHint: string;
  inputRaw: bigint;
  cacheRead: bigint;
  cacheWrite: bigint;
  output: bigint;
  /** Вход в выбранном режиме: с кэшем — сумма трёх счётчиков, без — только `input_tokens`. */
  input: bigint;
  total: bigint;
  exact: { input: string; output: string; inputRaw: string; cacheRead: string; cacheWrite: string };
  compact: { input: string; output: string };
  /** Доля выбранной меры от лидера той же меры, 0..1; лидер — ровно 1. */
  share: number;
}

export interface ModelUsageView {
  rows: ModelUsageViewRow[];
  totals: { input: bigint; output: bigint; total: bigint };
  exactTotals: { input: string; output: string; total: string };
  /** Видимая сводка: точная пара целиком, либо компактная пара целиком. */
  summary: { input: string; output: string; total: string };
  modelCount: number;
  hasUndated: boolean;
}

/** Фирменный регистр брендов, который обычная капитализация ломает («DeepSeek», не «Deepseek»). */
function brandCasing(label: string): string {
  return label.replace(/\bdeepseek\b/gi, 'DeepSeek');
}

/** Человеческая подпись: известные семейства — через `modelLabel`, остальные слаги — словами с заглавных. */
function friendlyLabel(model: string): string {
  const bare = model.slice(model.indexOf('/') + 1);
  const known = modelLabel(bare);
  if (known !== bare) return brandCasing(known);
  return brandCasing(bare
    .replace(/[-_]+/g, ' ')
    .split(' ')
    .filter(Boolean)
    .map((word) => word.charAt(0).toUpperCase() + word.slice(1))
    .join(' ')) || bare;
}

/** Префикс провайдера сырого id (часть до первого `/`); без слеша провайдера нет. */
function providerPrefix(model: string): string {
  const slash = model.indexOf('/');
  return slash >= 0 ? model.slice(0, slash) : '';
}

/** Подпись провайдера для строки рейтинга: фирменный регистр DeepSeek сохраняется. */
function providerHintLabel(model: string): string {
  const prefix = providerPrefix(model);
  return prefix.toLowerCase() === 'deepseek' ? 'DeepSeek' : modelProviderLabel(model);
}

function shareOf(value: bigint, leader: bigint): number {
  if (leader === 0n || value === 0n) return 0;
  if (value >= leader) return 1;
  // Доля в промилле на BigInt: Number здесь нужен только CSS-полосе, не сумме.
  return Number((value * 10000n) / leader) / 10000;
}

/**
 * Сводка и рейтинг из одного ответа в выбранном режиме кэша: вход и выход видны всегда,
 * сумма — только дополнение. Кэш прибавляется ко входу один раз, выход не меняется.
 * Порядок: выбранная мера по убыванию, дальше сумма, дальше полный id — стабильно и предсказуемо.
 */
export function buildUsageView(
  report: ModelUsageReport,
  opts: { withCache: boolean; sort: ModelUsageSort },
): ModelUsageView {
  validateReport(report);
  const parsed = report.models.map((row) => {
    const inputRaw = parseCount(row.input_tokens);
    const cacheRead = parseCount(row.cache_read_tokens);
    const cacheWrite = parseCount(row.cache_write_tokens);
    const output = parseCount(row.output_tokens);
    const input = opts.withCache ? inputRaw + cacheRead + cacheWrite : inputRaw;
    return {
      model: row.model,
      label: row.model === '' ? 'Модель не указана' : friendlyLabel(row.model),
      inputRaw,
      cacheRead,
      cacheWrite,
      output,
      input,
      total: input + output,
    };
  });

  const labelCounts = new Map<string, number>();
  for (const row of parsed) labelCounts.set(row.label, (labelCounts.get(row.label) ?? 0) + 1);
  // Одинаковая подпись под одним провайдером подсказкой не различается: там нужен полный id.
  const sameProviderCounts = new Map<string, number>();
  for (const row of parsed) {
    const key = `${row.label}\u0000${providerPrefix(row.model)}`;
    sameProviderCounts.set(key, (sameProviderCounts.get(key) ?? 0) + 1);
  }

  const totals = parsed.reduce(
    (sum, row) => ({ input: sum.input + row.input, output: sum.output + row.output, total: sum.total + row.total }),
    { input: 0n, output: 0n, total: 0n },
  );
  const leader = parsed.reduce(
    (max, row) => {
      const value = opts.sort === 'input' ? row.input : opts.sort === 'output' ? row.output : row.total;
      return value > max ? value : max;
    },
    0n,
  );

  const measure = (row: (typeof parsed)[number]): bigint =>
    opts.sort === 'input' ? row.input : opts.sort === 'output' ? row.output : row.total;

  const rows: ModelUsageViewRow[] = parsed
    .toSorted((a, b) => {
      const byMeasure = measure(b) - measure(a);
      if (byMeasure !== 0n) return byMeasure < 0n ? -1 : 1;
      const byTotal = b.total - a.total;
      if (byTotal !== 0n) return byTotal < 0n ? -1 : 1;
      return a.model < b.model ? -1 : a.model > b.model ? 1 : 0;
    })
    .map((row) => {
      const sameProvider =
        row.model !== '' &&
        (sameProviderCounts.get(`${row.label}\u0000${providerPrefix(row.model)}`) ?? 0) > 1;
      return {
      ...row,
      // Полный id вместо подписи, когда краткая подпись совпала у того же провайдера.
      label: sameProvider ? row.model : row.label,
      providerHint:
        !sameProvider && row.model !== '' && (labelCounts.get(row.label) ?? 0) > 1 && row.model.includes('/')
          ? providerHintLabel(row.model)
          : '',
      exact: {
        input: exactTokens(row.input),
        output: exactTokens(row.output),
        inputRaw: exactTokens(row.inputRaw),
        cacheRead: exactTokens(row.cacheRead),
        cacheWrite: exactTokens(row.cacheWrite),
      },
      compact: { input: compactTokens(row.input), output: compactTokens(row.output) },
      share: shareOf(measure(row), leader),
      };
    });

  // Пара сводки — целиком точная или целиком компактная: смешанная запись читается хуже обеих.
  const exactPair = totals.input < 100_000_000n && totals.output < 100_000_000n;
  return {
    rows,
    totals,
    exactTotals: {
      input: exactTokens(totals.input),
      output: exactTokens(totals.output),
      total: exactTokens(totals.total),
    },
    summary: exactPair
      ? { input: exactTokens(totals.input), output: exactTokens(totals.output), total: exactTokens(totals.total) }
      : {
          input: compactTokens(totals.input),
          output: compactTokens(totals.output),
          total: compactTokens(totals.total),
        },
    modelCount: rows.length,
    hasUndated: report.has_undated_usage,
  };
}
