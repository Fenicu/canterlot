import { fmt } from '#lib/format/ru.js';
import { unconfirmed, type Op } from '#lib/ops/journal.js';
import type { ChatStore, ScheduledMessage } from '#lib/stores/chat.svelte.js';
import type { InputView } from '#lib/stores/inputs.js';

export interface PendingSummary {
	items: InputView[];
	/** Отложенные отправки в ожидании. */
	scheduled: ScheduledMessage[];
	/** Отложенные отправки, которые не ушли. */
	failed: ScheduledMessage[];
	/** Все строки очереди: ввод, отложенные и неудавшиеся. Очередь стартов сессий сюда не входит. */
	total: number;
	/** Заметные снаружи проблемы одной фразой: «не отправлено: 1 · неизвестно: 1»; null, если всё чисто. */
	problem: string | null;
}

/**
 * Единый подсчёт очереди для полосы и телефонного дока: полоса и док не могут разойтись в цифрах.
 * Журнал операций необязателен: без него неподтверждённая отправка видна только по состоянию ввода.
 */
export function pendingSummary(
	chat: Pick<ChatStore, 'strip' | 'scheduled'>,
	ops?: ReadonlyMap<string, Op>
): PendingSummary {
	const items = chat.strip();
	const scheduled = chat.scheduled.filter((item) => item.state === 'pending');
	const failed = chat.scheduled.filter((item) => item.state === 'failed');
	const parts: string[] = [];
	if (failed.length > 0) parts.push(`не отправлено: ${failed.length}`);
	const unknown = items.filter(
		(item) =>
			item.state === 'unknown' ||
			item.state === 'acceptance_unconfirmed' ||
			(ops !== undefined && unconfirmed(ops.get(item.key)))
	).length;
	if (unknown > 0) parts.push(`неизвестно: ${unknown}`);
	const rejected = items.filter((item) => item.state === 'rejected').length;
	if (rejected > 0) parts.push(`отклонено: ${rejected}`);
	return {
		items,
		scheduled,
		failed,
		total: items.length + scheduled.length + failed.length,
		problem: parts.length > 0 ? parts.join(' · ') : null
	};
}

/** Локальные пометки полосы очереди: отказы отмены и влития живут только в её компоненте. */
export interface LocalPendingState {
	cancelNotes: Record<string, string>;
	lost: Record<string, boolean>;
	steerNotes: Record<string, string | null>;
	steered: Record<string, boolean>;
	notes: Record<string, string>;
}

/**
 * Предупреждение для свёрнутого счётчика по тем строкам, что ещё в очереди.
 * Только счётчики по категориям, без текста сообщений; ушедшая или разрешившаяся строка не считается.
 */
export function localPendingProblem(
	items: readonly InputView[],
	scheduledAll: readonly ScheduledMessage[],
	state: LocalPendingState
): string | null {
	let cancelFailed = 0;
	let lostCount = 0;
	let steerFailed = 0;
	for (const item of items) {
		if (state.steered[item.key]) continue;
		if (state.cancelNotes[item.key]) cancelFailed += 1;
		else if (state.lost[item.key]) lostCount += 1;
		else if ((item.state === 'queued' && item.steer === 'returned') || state.steerNotes[item.key]) steerFailed += 1;
	}
	let scheduledErrors = 0;
	for (const item of scheduledAll) {
		const note = state.notes[item.id];
		if (note && note !== 'Уже отправлено') scheduledErrors += 1;
	}
	const parts: string[] = [];
	if (cancelFailed > 0) parts.push(`отмена не удалась: ${cancelFailed}`);
	if (lostCount > 0) parts.push(`передача уже началась: ${lostCount}`);
	if (steerFailed > 0) parts.push(`влить не удалось: ${steerFailed}`);
	if (scheduledErrors > 0) parts.push(`ошибка в отложенной отправке: ${scheduledErrors}`);
	return parts.length > 0 ? parts.join(' · ') : null;
}

/** Подпись листа очереди: только число сообщений, без обещаний про текущий ход. */
export function pendingCountLabel(total: number): string {
	return `${total} ${fmt.plural(total, ['сообщение', 'сообщения', 'сообщений'])}`;
}
