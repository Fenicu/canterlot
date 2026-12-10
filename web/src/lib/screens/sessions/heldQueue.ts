import { fmt } from '#lib/format/ru.js';
import { failureLabel, pauseReasonLabel } from '#lib/format/labels.js';

interface QueueView {
	queued?: number;
	pause_reasons?: unknown[];
}

type Pause = { reason?: string };

function pauses(queue: QueueView | null | undefined): string[] {
	return (queue?.pause_reasons ?? [])
		.map((pause) => (pause as Pause | null)?.reason)
		.filter((value): value is string => typeof value === 'string' && value.length > 0);
}

const UNKNOWN_FAILURE = 'причина неизвестна';

/** Причина остановки: исход исполнения точнее общего `fatal_error`. */
function stopReason(reasons: string[], outcome?: string | null): string | null {
	const has = (reason: string) => reasons.includes(reason);
	if (has('repeated_failure')) return pauseReasonLabel('repeated_failure');
	if (has('owner_lost')) return pauseReasonLabel('owner_lost');
	if (has('restore_pending')) return pauseReasonLabel('restore_pending');
	if (has('context_exhausted')) return pauseReasonLabel('context_exhausted');
	// Явная остановка владельцем важнее ошибки, которая стоит рядом.
	if (has('user_stop')) return pauseReasonLabel('user_stop');
	if (has('fatal_error')) {
		const known = outcome ? failureLabel(outcome) : null;
		if (known && known !== UNKNOWN_FAILURE) return known;
		// Без исхода лимит говорит больше, чем общее «ошибка агента».
		if (has('limit_reached')) return pauseReasonLabel('limit_reached');
		return pauseReasonLabel('fatal_error');
	}
	if (has('limit_reached')) return pauseReasonLabel('limit_reached');
	return reasons.length > 0 ? pauseReasonLabel(reasons[0]) : null;
}

/**
 * Строка остановленной очереди для шапки чата и списка: сколько сообщений ждёт и
 * почему выдача встала. Для терминального отказа называется его исход
 * (`provider_billing`, `auth_required`, …), а не общее «ошибка агента».
 */
export function heldQueueLine(
	queue: QueueView | null | undefined,
	outcome?: string | null,
): string | null {
	const queued = queue?.queued ?? 0;
	if (queued <= 0) return null;
	const reason = stopReason(pauses(queue), outcome);
	if (!reason) return null;
	const word = queued === 1 ? 'Ждёт' : 'Ждут';
	const messages = fmt.plural(queued, ['сообщение', 'сообщения', 'сообщений']);
	return `${word} ${queued} ${messages} · ${reason}`;
}

/** Действие у строки: живое исполнение продолжает очередь, мёртвое запускается заново. */
export function heldQueueAction(
	queue: QueueView | null | undefined,
	live: boolean,
): 'continue' | 'resume' | null {
	if ((queue?.queued ?? 0) <= 0) return null;
	const reasons = pauses(queue);
	if (reasons.length === 0) return null;
	// Эти паузы требуют своего действия: закрыть потерянное исполнение, дождаться
	// сверки restore, сначала сжать контекст. «Продолжить» их не обходит.
	if (
		reasons.includes('owner_lost') ||
		reasons.includes('restore_pending') ||
		reasons.includes('context_exhausted')
	) {
		return null;
	}
	return live ? 'continue' : 'resume';
}
