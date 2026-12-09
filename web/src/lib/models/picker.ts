// Выбор модели из длинного списка: поиск, группы провайдеров и недавние этого устройства.

/** Справочные данные Artificial Analysis у модели каталога (`ModelView.benchmarks`). */
export interface ModelBenchmarks {
  intelligence_index?: number | null;
  output_tokens_per_second?: number | null;
  time_to_first_token_seconds?: number | null;
  price_input_per_1m?: number | null;
  price_output_per_1m?: number | null;
  source_slug?: string;
  source_name?: string;
  fetched_at?: string;
}

export interface ModelOption {
  value: string;
  label: string;
  /** Метка «бесплатно» только при `true`; нет значения — харнесс этого не знает. */
  free?: boolean | null;
  /** Справка Artificial Analysis; нет данных — строки под названием нет. */
  benchmarks?: ModelBenchmarks | null;
  /** Модели нет в каталоге: она стоит в списке только потому, что выбрана сейчас. */
  missing?: boolean;
}

const ADDRESS = 'https://artificialanalysis.ai';
export const BENCHMARK_SOURCE = 'Данные: Artificial Analysis';
export const BENCHMARK_SOURCE_URL = ADDRESS;

/** Число без хвостовых нулей: 5, 5.5, 0.8. */
const number = (value: number): string => {
  const rounded = Math.round(value * 100) / 100;
  return String(rounded);
};

/**
 * Одна строка справки под названием модели: только известные части через «·».
 * Цена подписана как цена API: у подписки это ориентир, а не счёт.
 */
export function benchmarkLine(benchmarks?: ModelBenchmarks | null): string {
  if (!benchmarks) return '';
  const parts: string[] = [];
  if (benchmarks.intelligence_index != null) parts.push(`интеллект ${Math.round(benchmarks.intelligence_index)}`);
  if (benchmarks.output_tokens_per_second != null) parts.push(`${Math.round(benchmarks.output_tokens_per_second)} ток/с`);
  const input = benchmarks.price_input_per_1m;
  const output = benchmarks.price_output_per_1m;
  if (input != null && output != null) parts.push(`API $${number(input)} / $${number(output)} за 1M`);
  else if (input != null) parts.push(`API $${number(input)} за 1M`);
  else if (output != null) parts.push(`API $${number(output)} за 1M`);
  return parts.join(' · ');
}

export interface ModelGroup {
  /** Часть идентификатора до первого `/`; пусто у идентификаторов без провайдера. */
  provider: string;
  /** Вендор внутри большого провайдера: вторая часть `provider/vendor/model`. */
  vendor?: string;
  items: ModelOption[];
}

export const RECENT_LIMIT = 6;
/** Префикс `canterlot.` забирает `clearOwnerPreferences` при выходе. */
const RECENT_PREFIX = 'canterlot.recent-models:';

// «Выбрать» и «Модель по умолчанию» — не модели: в недавние они не попадают.
const isModel = (value: string): boolean => value !== '' && value !== 'default';

/** Каждое слово запроса должно найтись в названии или идентификаторе. */
export function searchModels(options: ModelOption[], query: string): ModelOption[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  return options.filter((option) => {
    const text = `${option.label} ${option.value}`.toLowerCase();
    return words.every((word) => text.includes(word));
  });
}

const providerOf = (id: string): string => (id.includes('/') ? id.slice(0, id.indexOf('/')) : '');

const vendorOf = (id: string, provider: string): string | undefined => {
  if (!provider) return undefined;
  const rest = id.slice(provider.length + 1);
  return rest.includes('/') ? rest.slice(0, rest.indexOf('/')) : undefined;
};

/** Провайдер, у которого больше стольки моделей, делится по вендорам. */
const SPLIT_ABOVE = 20;

/** Пункты без провайдера, за ними провайдер текущей модели, остальные по алфавиту. */
export function groupModels(options: ModelOption[], current: string): ModelGroup[] {
  const groups = new Map<string, ModelOption[]>();
  for (const option of options) {
    const provider = providerOf(option.value);
    const items = groups.get(provider);
    if (items) items.push(option);
    else groups.set(provider, [option]);
  }
  const firstProvider = providerOf(current);
  const firstVendor = vendorOf(current, firstProvider);
  const rank = (provider: string): number => (provider === '' ? 0 : provider === firstProvider ? 1 : 2);
  return [...groups]
    .sort(([a], [b]) => rank(a) - rank(b) || a.localeCompare(b))
    .flatMap(([provider, items]): ModelGroup[] => {
      const vendors = new Map<string, ModelOption[]>();
      const plain: ModelOption[] = [];
      for (const item of items) {
        const vendor = vendorOf(item.value, provider);
        if (!vendor) {
          plain.push(item);
          continue;
        }
        const known = vendors.get(vendor);
        if (known) known.push(item);
        else vendors.set(vendor, [item]);
      }
      if (items.length <= SPLIT_ABOVE || vendors.size === 0) return [{ provider, items }];
      const vendorRank = (vendor: string): number =>
        provider === firstProvider && vendor === firstVendor ? 0 : 1;
      const ordered: ModelGroup[] = [...vendors]
        .sort(([a], [b]) => vendorRank(a) - vendorRank(b) || a.localeCompare(b))
        .map(([vendor, entries]) => ({ provider, vendor, items: entries }));
      if (plain.length > 0) ordered.push({ provider, items: plain });
      return ordered;
    });
}

function stored(harness: string): string[] {
  try {
    const value: unknown = JSON.parse(globalThis.localStorage?.getItem(RECENT_PREFIX + harness) ?? '[]');
    return Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : [];
  } catch {
    return [];
  }
}

/** Недавно выбранные на этом устройстве модели харнесса, которые ещё есть в каталоге. */
export function recentModels(harness: string, options: ModelOption[]): ModelOption[] {
  const known = new Map(options.filter((option) => !option.missing).map((option) => [option.value, option]));
  return stored(harness)
    .map((id) => known.get(id))
    .filter((option): option is ModelOption => option !== undefined)
    .slice(0, RECENT_LIMIT);
}

export function rememberModel(harness: string, id: string): void {
  if (!harness || !isModel(id)) return;
  try {
    const next = [id, ...stored(harness).filter((item) => item !== id)].slice(0, RECENT_LIMIT);
    globalThis.localStorage?.setItem(RECENT_PREFIX + harness, JSON.stringify(next));
  } catch {
    // Хранилище недоступно (приватный режим): раздел «Недавние» просто не появится.
  }
}
