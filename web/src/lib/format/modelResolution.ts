import { modelAliasNote, modelLabel, resolvedModelLabel } from './labels.js';
import { fmt } from './ru.js';

export type ModelDirection = 'upgrade' | 'downgrade' | 'unknown';

/** С чем сравнивать конкретную модель сессии (`model_change` карточки). */
export interface PreviousResolution {
  previous: string;
  direction: ModelDirection;
}

export interface ModelChangeFacts {
  previous: string;
  resolved: string;
  direction: ModelDirection;
}

export const DOWNGRADE_LABEL = 'Псевдоним отдал более старую версию';

/** Подпись пометки понижения с прежней версией. */
export function downgradeTitle(previous: string): string {
  return `${DOWNGRADE_LABEL}, раньше была ${modelLabel(previous)}`;
}

/** Строка ленты о смене модели; одинаковые подписи разных имён заменяются именами. */
export function modelChangeLine(change: ModelChangeFacts): string {
  let from = modelLabel(change.previous);
  let to = modelLabel(change.resolved);
  if (from === to) [from, to] = [change.previous, change.resolved];
  const older = change.direction === 'downgrade' ? ' (более старая версия)' : '';
  return `Модель сессии: ${from} → ${to}${older}`;
}

/** Версия, на которой сессия работает, под выбором модели. */
export function sessionResolutionNote(
  model: string,
  resolved: string,
  change: PreviousResolution | null | undefined,
): string {
  const alias = modelAliasNote(model, resolved);
  const line = `В этой сессии: ${resolvedModelLabel(model, resolved)}${alias ? ` (${alias})` : ''}`;
  if (change?.direction !== 'downgrade') return line;
  return `${line}. Это более старая версия, чем ${modelLabel(change.previous)}.`;
}

/** Последнее разрешение псевдонима на машине (`ModelView.resolved` хаба). */
export interface ModelResolution {
  model: string;
  observed_at: string;
  previous?: string | null;
  changed_at?: string | null;
  direction?: ModelDirection | null;
}

export interface CatalogModelLike {
  id: string;
  title: string;
  resolved?: ModelResolution | null;
}

/** Смена версии за псевдонимом заметна неделю: дальше она уже не новость. */
const CHANGE_FRESH_MS = 7 * 24 * 60 * 60 * 1000;
const SEEN_PREFIX = 'canterlot.model-change-seen:';

/** Пункт выбора: «Fable 1M — сейчас Fable 5.2», пока разрешение не наблюдали — просто «Fable 1M». */
export function catalogModelLabel(entry: CatalogModelLike): string {
  const resolved = entry.resolved?.model;
  if (!resolved || resolved === entry.id) return entry.title || modelLabel(entry.id);
  return `${entry.title || modelLabel(entry.id)} — сейчас ${modelLabel(resolved)}`;
}

/** Каталог машины так, как его читает пикер модели: название модели — `title`. */
export interface CatalogMachine {
  harnesses?: { id: string; models: { id: string; title: string }[] }[];
}

/** Название модели из каталога машины, на которой идёт сессия; `null` — каталог её не знает. */
export function catalogModelTitle(
  harness: string,
  model: string,
  machine?: CatalogMachine | null,
): string | null {
  const entry = machine?.harnesses?.find((item) => item.id === harness);
  return entry?.models.find((item) => item.id === model)?.title?.trim() || null;
}

/**
 * Имя модели для списков и шапки: каталог машины, где он её знает, иначе подпись
 * по идентификатору (`modelLabel`).
 */
export function catalogModelName(harness: string, model: string, machine?: CatalogMachine | null): string {
  return catalogModelTitle(harness, model, machine) ?? modelLabel(model);
}

/**
 * Имя модели сессии с конкретной версией: псевдоним остаётся, когда версии ещё нет,
 * а `1M` не теряется, если каталог не назвал его сам.
 */
export function resolvedCatalogModelName(
  model: string,
  resolved: string | null | undefined,
  harness: string,
  machine?: CatalogMachine | null,
): string {
  if (!resolved || resolved === model) return catalogModelName(harness, model, machine);
  const wide = /\[1m\]$/i.test(model) && !/\[1m\]$/i.test(resolved);
  return `${catalogModelName(harness, resolved, machine)}${wide ? ' 1M' : ''}`;
}

/** Строка под выбором: во что псевдоним разрешился и когда это видели. */
export function resolutionHint(entry: CatalogModelLike | null | undefined, now: number): string {
  const resolution = entry?.resolved;
  if (!entry || !resolution || resolution.model === entry.id) return '';
  const at = Date.parse(resolution.observed_at);
  const when = Number.isFinite(at) ? ` (по ходу ${fmt.stamp(at, now)})` : '';
  const tail =
    resolution.direction === 'downgrade' && resolution.previous
      ? `${downgradeTitle(resolution.previous)}.`
      : 'Псевдоним переходит на новую версию сам.';
  return `${entry.id} → ${resolution.model}${when}. ${tail}`;
}

export interface ResolutionChange {
  key: string;
  text: string;
}

/** Псевдоним недавно стал разрешаться в другую версию: «fable[1m] теперь Fable 5.2, было Fable 5.1». */
export function resolutionChange(entry: CatalogModelLike | null | undefined, now: number): ResolutionChange | null {
  const resolution = entry?.resolved;
  if (!entry || !resolution?.previous || !resolution.changed_at) return null;
  const changed = Date.parse(resolution.changed_at);
  if (!Number.isFinite(changed) || now - changed > CHANGE_FRESH_MS) return null;
  const current = modelLabel(resolution.model);
  const before = modelLabel(resolution.previous);
  return {
    key: `${entry.id}:${resolution.model}`,
    text:
      resolution.direction === 'downgrade'
        ? `${entry.id} теперь ${current}, это более старая версия, чем ${before}`
        : `${entry.id} теперь ${current}, было ${before}`,
  };
}

function storage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export function changeSeen(key: string): boolean {
  return storage()?.getItem(SEEN_PREFIX + key) === '1';
}

/** Уведомление показывается один раз: следующее открытие его уже не повторяет. */
export function markChangeSeen(key: string): void {
  try {
    storage()?.setItem(SEEN_PREFIX + key, '1');
  } catch {
    // Хранилище недоступно (приватный режим): уведомление повторится, это не ошибка.
  }
}
