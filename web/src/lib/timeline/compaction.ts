import { fmt } from '#lib/format/ru.js';

export interface CompactionFacts {
	trigger: string;
	ok?: boolean | null;
	pre_tokens?: number | null;
	elapsedMs?: number | null;
}

/** Правдоподобное окно эпизода: защищает от секунд вместо миллисекунд и вечного счётчика. */
export const MAX_COMPACTION_MS = 7 * 24 * 3_600_000;
const MAX_VALID_AT = Date.UTC(2200, 0, 1);
/** Небольшое расхождение часов сервера и клиента не должно давать отрицательный счётчик. */
const MAX_CLOCK_SKEW_MS = 5 * 60_000;

function credibleAt(value: number | null | undefined): value is number {
	return typeof value === 'number' && Number.isFinite(value) && value > 0 && value <= MAX_VALID_AT;
}

/** «03:43» до часа, «1:02:03» дальше; негодное значение таймера не рисуется. */
export function formatCompactionDuration(ms: number): string | null {
	if (!Number.isFinite(ms) || ms < 0 || ms > MAX_COMPACTION_MS) return null;
	const total = Math.floor(ms / 1000);
	const hours = Math.floor(total / 3600);
	const minutes = Math.floor((total % 3600) / 60);
	const seconds = total % 60;
	const tail = `${String(minutes).padStart(2, '0')}:${String(seconds).padStart(2, '0')}`;
	return hours > 0 ? `${hours}:${tail}` : tail;
}

/** Идущее сжатие считается от серверной метки старта, а не от числа тиков таймера. */
export function liveCompactionDuration(createdAt: number, now: number): number | null {
	if (!credibleAt(createdAt) || !credibleAt(now)) return null;
	const elapsed = now - createdAt;
	if (elapsed < 0) return -elapsed <= MAX_CLOCK_SKEW_MS ? 0 : null;
	if (elapsed > MAX_COMPACTION_MS) return null;
	return elapsed;
}

/** Итоговая строка получает длительность только при правдоподобном ненулевом интервале. */
export function terminalCompactionDuration(
	createdAt: number,
	finishedAt: number | null | undefined
): number | null {
	if (!credibleAt(createdAt) || !credibleAt(finishedAt)) return null;
	const elapsed = finishedAt - createdAt;
	if (elapsed <= 0 || elapsed > MAX_COMPACTION_MS) return null;
	return elapsed;
}

function withDuration(base: string, elapsedMs: number | null | undefined): string {
	const duration = elapsedMs === null || elapsedMs === undefined ? null : formatCompactionDuration(elapsedMs);
	return duration ? `${base} · ${duration}` : base;
}

export const CONTEXT_WARN_PCT = 70;
export const CONTEXT_DANGER_PCT = 90;

export type ContextTone = 'accent' | 'warning' | 'danger';

/** Занятость контекста в процентах; `null` — окно неизвестно, процента нет. */
export function contextPercent(tokens: number, window: number | null | undefined): number | null {
	if (!window || window <= 0 || tokens < 0) return null;
	return Math.floor((tokens / window) * 100);
}

/** Остаток контекста: та же шкала «сколько осталось», что у лимитов провайдера. */
export function contextRemaining(tokens: number, window: number | null | undefined): number | null {
	const used = contextPercent(tokens, window);
	return used === null ? null : Math.max(0, 100 - used);
}

export function contextTone(percent: number | null): ContextTone {
	if (percent !== null && percent >= CONTEXT_DANGER_PCT) return 'danger';
	if (percent !== null && percent >= CONTEXT_WARN_PCT) return 'warning';
	return 'accent';
}

/** Короткая подпись индикатора: «Контекст: ост. 36%», без окна — токены. */
export function contextBadge(tokens: number, window: number | null | undefined): string {
	const remaining = contextRemaining(tokens, window);
	if (remaining === null) return `Контекст: ${fmt.tokensShort(tokens)}`;
	return `Контекст: ост. ${remaining}%`;
}

/** Раскрытие по нажатию: «640 тыс. из 1 млн токенов», без окна — только токены. */
export function contextDetails(tokens: number, window: number | null | undefined): string {
	const used = fmt.tokensShort(tokens);
	if (!window || window <= 0) return `${used} токенов`;
	return `${used} из ${fmt.tokensShort(window)} токенов`;
}

/** Тихая строка finished-эпизода; цифр нет, если CLI их не дал. */
export function compactionLine(facts: CompactionFacts): string {
	const base =
		facts.ok === false
			? 'Сжатие контекста не удалось'
			: `Контекст сжат ${facts.trigger === 'manual' ? 'вручную' : 'автоматически'}${
					facts.pre_tokens !== null && facts.pre_tokens !== undefined && facts.pre_tokens > 0
						? `, было ${fmt.tokensShort(facts.pre_tokens)} токенов`
						: ''
				}`;
	return withDuration(base, facts.elapsedMs);
}

/** Строка идущего сжатия. */
export function compactionRunningLine(elapsedMs?: number | null): string {
	return withDuration('Сжимает контекст', elapsedMs);
}
