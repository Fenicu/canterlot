// Выбор модели из длинного списка: поиск, группы провайдеров и недавние этого устройства.

export interface ModelOption {
  value: string;
  label: string;
  /** Метка «бесплатно» только при `true`; нет значения — харнесс этого не знает. */
  free?: boolean | null;
  /** Модели нет в каталоге: она стоит в списке только потому, что выбрана сейчас. */
  missing?: boolean;
}

export interface ModelGroup {
  /** Часть идентификатора до первого `/`; пусто у идентификаторов без провайдера. */
  provider: string;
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

/** Пункты без провайдера, за ними провайдер текущей модели, остальные по алфавиту. */
export function groupModels(options: ModelOption[], current: string): ModelGroup[] {
  const groups = new Map<string, ModelOption[]>();
  for (const option of options) {
    const provider = providerOf(option.value);
    const items = groups.get(provider);
    if (items) items.push(option);
    else groups.set(provider, [option]);
  }
  const first = providerOf(current);
  const rank = (provider: string): number => (provider === '' ? 0 : provider === first ? 1 : 2);
  return [...groups]
    .sort(([a], [b]) => rank(a) - rank(b) || a.localeCompare(b))
    .map(([provider, items]) => ({ provider, items }));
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
