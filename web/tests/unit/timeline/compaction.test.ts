import { describe, expect, it } from 'vitest';
import {
	compactionLine,
	compactionRunningLine,
	contextBadge,
	contextDetails,
	contextPercent,
	contextRemaining,
	contextTone,
	formatCompactionDuration,
	liveCompactionDuration,
	terminalCompactionDuration
} from '#lib/timeline/compaction.js';

const START = Date.parse('2026-12-14T10:00:00.000Z');

describe('compaction line', () => {
	it('names the trigger and the reported size', () => {
		expect(compactionLine({ trigger: 'auto', ok: true, pre_tokens: 980_000 })).toBe(
			'Контекст сжат автоматически, было 980 тыс. токенов'
		);
		expect(compactionLine({ trigger: 'manual', ok: true, pre_tokens: 980_000 })).toBe(
			'Контекст сжат вручную, было 980 тыс. токенов'
		);
	});
	it('has no number when the CLI gave none', () => {
		expect(compactionLine({ trigger: 'auto', ok: true, pre_tokens: null })).toBe(
			'Контекст сжат автоматически'
		);
		expect(compactionLine({ trigger: 'auto', ok: true })).toBe('Контекст сжат автоматически');
	});
	it('reports failure in words', () => {
		expect(compactionLine({ trigger: 'auto', ok: false, pre_tokens: 5 })).toBe(
			'Сжатие контекста не удалось'
		);
	});
	it('running line is a service phrase', () => {
		expect(compactionRunningLine()).toBe('Сжимает контекст');
	});
	it('appends the elapsed time to the quiet line', () => {
		expect(compactionRunningLine(223_000)).toBe('Сжимает контекст · 03:43');
		expect(compactionLine({ trigger: 'manual', ok: true, pre_tokens: 980_000, elapsedMs: 223_000 })).toBe(
			'Контекст сжат вручную, было 980 тыс. токенов · 03:43'
		);
		expect(compactionLine({ trigger: 'auto', ok: true, pre_tokens: null, elapsedMs: 223_000 })).toBe(
			'Контекст сжат автоматически · 03:43'
		);
		expect(compactionLine({ trigger: 'auto', ok: false, elapsedMs: 223_000 })).toBe(
			'Сжатие контекста не удалось · 03:43'
		);
		expect(compactionLine({ trigger: 'auto', ok: true, elapsedMs: null })).toBe(
			'Контекст сжат автоматически'
		);
	});
});

describe('compaction timer', () => {
	it('formats seconds, minutes and hours with stable two-digit fields', () => {
		expect(formatCompactionDuration(0)).toBe('00:00');
		expect(formatCompactionDuration(999)).toBe('00:00');
		expect(formatCompactionDuration(1_000)).toBe('00:01');
		expect(formatCompactionDuration(223_999)).toBe('03:43');
		expect(formatCompactionDuration(3_723_000)).toBe('1:02:03');
		expect(formatCompactionDuration(36_000_000)).toBe('10:00:00');
	});
	it('rejects nonfinite, negative and implausibly huge durations', () => {
		expect(formatCompactionDuration(Number.NaN)).toBeNull();
		expect(formatCompactionDuration(Infinity)).toBeNull();
		expect(formatCompactionDuration(-1)).toBeNull();
		expect(formatCompactionDuration(8 * 24 * 3_600_000)).toBeNull();
	});
	it('computes live elapsed from absolute timestamps and guards clock skew', () => {
		expect(liveCompactionDuration(START, START + 223_000)).toBe(223_000);
		expect(liveCompactionDuration(1_000, 224_000)).toBe(223_000);
		expect(liveCompactionDuration(START, START - 5_000)).toBe(0);
		expect(liveCompactionDuration(START, START - 10 * 60_000)).toBeNull();
		expect(liveCompactionDuration(Number.NaN, START)).toBeNull();
		expect(liveCompactionDuration(0, START)).toBeNull();
		expect(liveCompactionDuration(START, Number.NaN)).toBeNull();
		expect(liveCompactionDuration(START, START + 8 * 24 * 3_600_000)).toBeNull();
	});
	it('keeps terminal duration only for a credible non-zero interval', () => {
		expect(terminalCompactionDuration(START, START + 223_000)).toBe(223_000);
		expect(terminalCompactionDuration(1_000, 224_000)).toBe(223_000);
		expect(terminalCompactionDuration(START, START)).toBeNull();
		expect(terminalCompactionDuration(START, START - 1)).toBeNull();
		expect(terminalCompactionDuration(START, null)).toBeNull();
		expect(terminalCompactionDuration(Number.NaN, START)).toBeNull();
		expect(terminalCompactionDuration(START, Infinity)).toBeNull();
		expect(terminalCompactionDuration(0, START)).toBeNull();
		expect(terminalCompactionDuration(START, START + 8 * 24 * 3_600_000)).toBeNull();
	});
});

describe('context fill', () => {
	it('shows the remainder, matching the limit gauges', () => {
		expect(contextPercent(640_000, 1_000_000)).toBe(64);
		expect(contextRemaining(640_000, 1_000_000)).toBe(36);
		expect(contextBadge(640_000, 1_000_000)).toBe('Контекст: ост. 36%');
	});
	it('never invents a percent without a window', () => {
		expect(contextPercent(640_000, null)).toBeNull();
		expect(contextPercent(640_000, 0)).toBeNull();
		expect(contextRemaining(640_000, null)).toBeNull();
		expect(contextBadge(640_000, null)).toBe('Контекст: 640 тыс.');
		expect(contextDetails(640_000, null)).toBe('640 тыс. токенов');
	});
	it('details name used of the window', () => {
		expect(contextDetails(640_000, 1_000_000)).toBe('640 тыс. из 1 млн токенов');
	});
	it('tones switch at 70 and 90', () => {
		expect(contextTone(69)).toBe('accent');
		expect(contextTone(70)).toBe('warning');
		expect(contextTone(89)).toBe('warning');
		expect(contextTone(90)).toBe('danger');
		expect(contextTone(null)).toBe('accent');
	});
});
