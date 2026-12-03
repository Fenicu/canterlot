import { describe, expect, it } from 'vitest';
import { fmt } from '#lib/format/ru.js';

const at = (day: number, hour: number, minute: number) =>
	new Date(2026, 10, day, hour, minute).getTime();

describe('fmt.messageTime', () => {
	it('shows only the clock for today', () => {
		expect(fmt.messageTime(at(5, 14, 3), at(5, 20, 0))).toBe('14:03');
	});

	it('names yesterday before the clock', () => {
		expect(fmt.messageTime(at(4, 9, 7), at(5, 20, 0))).toBe('вчера 09:07');
	});

	it('shows a short date before the clock for older days', () => {
		expect(fmt.messageTime(at(5, 14, 3), at(9, 8, 0))).toBe('5 нояб. 14:03');
	});

	it('dates the day before yesterday', () => {
		expect(fmt.messageTime(at(3, 23, 59), at(5, 0, 5))).toBe('3 нояб. 23:59');
	});

	it('adds the year when it is not the current one', () => {
		expect(fmt.messageTime(new Date(2025, 10, 5, 14, 3).getTime(), at(9, 8, 0))).toBe('5 нояб. 2025 14:03');
	});

	it('keeps yesterday without a year across New Year', () => {
		expect(fmt.messageTime(new Date(2025, 11, 31, 23, 59).getTime(), new Date(2026, 0, 1, 0, 5).getTime())).toBe('вчера 23:59');
	});

	it('turns into yesterday exactly at local midnight', () => {
		expect(fmt.messageTime(at(5, 23, 50), new Date(2026, 10, 5, 23, 59, 59, 999).getTime())).toBe('23:50');
		expect(fmt.messageTime(at(5, 23, 50), at(6, 0, 0))).toBe('вчера 23:50');
	});
});

describe('fmt.whenTime', () => {
	it('shows only the clock for today', () => {
		expect(fmt.whenTime(at(5, 23, 59), at(5, 0, 0))).toBe('23:59');
	});

	it('names tomorrow before the clock, from local midnight on', () => {
		expect(fmt.whenTime(at(6, 0, 0), at(5, 23, 59))).toBe('завтра 00:00');
		expect(fmt.whenTime(at(6, 9, 0), at(5, 8, 0))).toBe('завтра 09:00');
	});

	it('shows a date for later days', () => {
		expect(fmt.whenTime(at(7, 9, 0), at(5, 8, 0))).toBe('7 нояб. 09:00');
		expect(fmt.whenTime(at(12, 9, 0), at(5, 8, 0))).toBe('12 нояб. 09:00');
	});

	it('adds the year to a date in another year', () => {
		expect(fmt.whenTime(new Date(2027, 0, 3, 9, 0).getTime(), at(5, 8, 0))).toBe('3 янв. 2027 09:00');
	});

	it('reads past times like a message stamp', () => {
		expect(fmt.whenTime(at(4, 9, 7), at(5, 20, 0))).toBe('вчера 09:07');
		expect(fmt.whenTime(at(1, 9, 7), at(5, 20, 0))).toBe('1 нояб. 09:07');
	});
});

describe('fmt.whenAt', () => {
	it('puts the preposition between the day and the clock', () => {
		expect(fmt.whenAt(at(5, 14, 3), at(5, 8, 0))).toBe('в 14:03');
		expect(fmt.whenAt(at(6, 9, 0), at(5, 8, 0))).toBe('завтра в 09:00');
		expect(fmt.whenAt(at(4, 9, 0), at(5, 8, 0))).toBe('вчера в 09:00');
		expect(fmt.whenAt(at(12, 9, 0), at(5, 8, 0))).toBe('12 нояб. в 09:00');
		expect(fmt.whenAt(new Date(2027, 0, 3, 9, 0).getTime(), at(5, 8, 0))).toBe('3 янв. 2027 в 09:00');
	});
});
