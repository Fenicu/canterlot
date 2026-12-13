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

/** Подпись листа очереди: только число сообщений, без обещаний про текущий ход. */
export function pendingCountLabel(total: number): string {
	return `${total} ${fmt.plural(total, ['сообщение', 'сообщения', 'сообщений'])}`;
}
