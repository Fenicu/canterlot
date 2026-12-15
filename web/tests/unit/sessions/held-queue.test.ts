import { describe, expect, it } from 'vitest';
import { heldQueueAction, heldQueueLine } from '#lib/screens/sessions/heldQueue.js';

const BILLING = 'оплата или баланс провайдера: проверьте баланс API или подписку';

describe('heldQueueLine', () => {
	const queue = (queued: number, reasons: string[]) => ({
		queued,
		pause_reasons: reasons.map((reason) => ({ reason })),
		hold_reasons: [],
	});

	it('называет число сообщений и причину остановки одной строкой', () => {
		expect(heldQueueLine(queue(2, ['repeated_failure']))).toBe(
			'Ждут 2 сообщения · одна и та же ошибка повторилась три раза подряд',
		);
	});

	it('склоняет сообщение по числу', () => {
		expect(heldQueueLine(queue(1, ['repeated_failure']))).toBe(
			'Ждёт 1 сообщение · одна и та же ошибка повторилась три раза подряд',
		);
		expect(heldQueueLine(queue(5, ['repeated_failure']))).toBe(
			'Ждут 5 сообщений · одна и та же ошибка повторилась три раза подряд',
		);
	});

	it('называет исход терминальной ошибки, а не общее «ошибка агента»', () => {
		expect(heldQueueLine(queue(1, ['fatal_error']), 'provider_billing')).toBe(
			`Ждёт 1 сообщение · ${BILLING}`,
		);
		expect(heldQueueLine(queue(2, ['fatal_error']), 'auth_required')).toBe(
			'Ждут 2 сообщения · агенту нужна авторизация',
		);
		expect(heldQueueLine(queue(1, ['fatal_error']))).toBe(
			'Ждёт 1 сообщение · ошибка агента',
		);
	});

	it('provider_billing не утверждает, что виновата только подписка', () => {
		const line = heldQueueLine(queue(1, ['fatal_error']), 'provider_billing');
		expect(line).toContain('оплата или баланс провайдера');
		expect(line).toContain('баланс API');
		expect(line).toContain('подписку');
		expect(line).not.toContain('не оплачена');
		expect(line).not.toContain('продлите');
	});

	it('повтор отказа важнее общего fatal_error рядом', () => {
		expect(
			heldQueueLine(queue(2, ['fatal_error', 'repeated_failure']), 'provider_billing'),
		).toContain('одна и та же ошибка повторилась три раза подряд');
	});

	it('исход ошибки виден в любом порядке пауз рядом с лимитом', () => {
		expect(heldQueueLine(queue(1, ['limit_reached', 'fatal_error']), 'provider_billing')).toBe(
			`Ждёт 1 сообщение · ${BILLING}`,
		);
		expect(heldQueueLine(queue(1, ['fatal_error', 'limit_reached']), 'provider_billing')).toBe(
			`Ждёт 1 сообщение · ${BILLING}`,
		);
		expect(heldQueueLine(queue(1, ['limit_reached', 'fatal_error']))).toBe(
			'Ждёт 1 сообщение · достигнут лимит провайдера',
		);
	});

	it('называет потерю владельца и ожидание restore', () => {
		expect(heldQueueLine(queue(1, ['owner_lost']))).toBe(
			'Ждёт 1 сообщение · потерян владелец исполнения',
		);
		expect(heldQueueLine(queue(1, ['restore_pending']))).toBe(
			'Ждёт 1 сообщение · ждёт сверки после восстановления',
		);
	});

	it('берёт первую причину паузы по порядку', () => {
		expect(heldQueueLine(queue(1, ['user_stop', 'fatal_error']))).toBe(
			'Ждёт 1 сообщение · вы остановили работу',
		);
	});

	it('молчит, когда очередь пуста', () => {
		expect(heldQueueLine(queue(0, ['repeated_failure']))).toBeNull();
	});

	it('молчит без причины паузы: удержание не остановка', () => {
		expect(heldQueueLine(queue(3, []))).toBeNull();
		expect(heldQueueLine(null)).toBeNull();
	});
});

describe('heldQueueAction', () => {
	const queue = (reasons: string[], queued = 1) => ({
		queued,
		pause_reasons: reasons.map((reason) => ({ reason })),
		hold_reasons: [],
	});

	it('живое исполнение продолжает очередь', () => {
		expect(heldQueueAction(queue(['repeated_failure']), true)).toBe('continue');
	});

	it('мёртвое исполнение запускается заново', () => {
		expect(heldQueueAction(queue(['fatal_error']), false)).toBe('resume');
	});

	it('потеря владельца и restore требуют своего действия, а не «Продолжить»', () => {
		expect(heldQueueAction(queue(['owner_lost']), true)).toBeNull();
		expect(heldQueueAction(queue(['fatal_error', 'owner_lost']), false)).toBeNull();
		expect(heldQueueAction(queue(['restore_pending']), true)).toBeNull();
		expect(heldQueueAction(queue(['fatal_error', 'restore_pending']), false)).toBeNull();
	});

	it('исчерпанный контекст сначала требует сжатия', () => {
		expect(heldQueueAction(queue(['context_exhausted']), true)).toBeNull();
		expect(heldQueueAction(queue(['user_stop', 'context_exhausted']), false)).toBeNull();
	});

	it('без ждущих сообщений или без паузы действия нет', () => {
		expect(heldQueueAction(queue(['repeated_failure'], 0), true)).toBeNull();
		expect(heldQueueAction(queue([]), true)).toBeNull();
	});
});
