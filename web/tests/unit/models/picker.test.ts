import { describe, expect, it } from 'vitest';
import { benchmarkLine, groupModels, type ModelOption } from '../../../src/lib/models/picker.js';

const option = (value: string): ModelOption => ({ value, label: value });

const ids = (items: ModelOption[]): string[] => items.map((item) => item.value);

/** Провайдер с моделями `provider/vendor/model`; `count` моделей на каждый вендор. */
function vendorModels(provider: string, vendors: string[], count = 1): ModelOption[] {
	return vendors.flatMap((vendor) =>
		Array.from({ length: count }, (_, n) => option(`${provider}/${vendor}/model-${n}`))
	);
}

describe('группы выбора модели', () => {
	it('небольшой список остаётся одной группой провайдера', () => {
		const groups = groupModels(vendorModels('openrouter', ['anthropic', 'google'], 10), '');
		expect(groups.map((group) => [group.provider, group.vendor])).toEqual([['openrouter', undefined]]);
		expect(groups[0]!.items).toHaveLength(20);
	});

	it('большой список провайдера делится по вендору', () => {
		const groups = groupModels(vendorModels('openrouter', ['anthropic', 'google'], 11), '');
		expect(groups.map((group) => [group.provider, group.vendor])).toEqual([
			['openrouter', 'anthropic'],
			['openrouter', 'google']
		]);
		expect(ids(groups[0]!.items)).toHaveLength(11);
	});

	it('текущий провайдер и текущий вендор идут первыми, дальше по алфавиту', () => {
		const options = [
			...vendorModels('opencode', ['openai'], 21),
			...vendorModels('openrouter', ['google', 'anthropic'], 11),
			...vendorModels('anthropic', ['claude'], 21),
			option('legacy-model')
		];
		const groups = groupModels(options, 'openrouter/google/model-0');
		expect(groups.map((group) => [group.provider, group.vendor])).toEqual([
			['', undefined],
			['openrouter', 'google'],
			['openrouter', 'anthropic'],
			['anthropic', 'claude'],
			['opencode', 'openai']
		]);
	});

	it('модели без вендора остаются отдельной группой своего провайдера', () => {
		const options = [
			...vendorModels('openrouter', ['google', 'anthropic'], 11),
			option('openrouter/legacy-one'),
			option('openrouter/legacy-two')
		];
		const groups = groupModels(options, 'openrouter/legacy-one');
		expect(groups.map((group) => [group.provider, group.vendor])).toEqual([
			['openrouter', 'anthropic'],
			['openrouter', 'google'],
			['openrouter', undefined]
		]);
		expect(ids(groups[2]!.items)).toEqual(['openrouter/legacy-one', 'openrouter/legacy-two']);
	});
});

describe('строка справки Artificial Analysis', () => {
	it('собирает известные части и округляет', () => {
		expect(
			benchmarkLine({ intelligence_index: 59.4, output_tokens_per_second: 85.2, price_input_per_1m: 5, price_output_per_1m: 25 })
		).toBe('интеллект 59 · 85 ток/с · API $5 / $25 за 1M');
	});

	it('показывает только то, что известно', () => {
		expect(benchmarkLine({ intelligence_index: 47 })).toBe('интеллект 47');
		expect(benchmarkLine({ output_tokens_per_second: 115.6 })).toBe('116 ток/с');
		expect(benchmarkLine({ price_input_per_1m: 0.8 })).toBe('API $0.8 за 1M');
		expect(benchmarkLine({ price_output_per_1m: 3.125 })).toBe('API $3.13 за 1M');
		expect(benchmarkLine(null)).toBe('');
		expect(benchmarkLine({})).toBe('');
	});
});
