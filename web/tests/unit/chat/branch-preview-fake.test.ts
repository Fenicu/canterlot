import { describe, expect, it } from 'vitest';
import { FakeHub, FakeHubApi, seedConversation, seedHistory, seedMachine } from '../../../testing/fake-hub';
import { seedInput } from '../../../testing/fake-hub/seed';

const HARNESSES = [
	{
		id: 'claude_code',
		title: 'Claude Code',
		provider: 'claude',
		models: [{ id: 'opus', title: 'Opus', efforts: ['high'] }],
		permission_modes: ['bypass']
	},
	{
		id: 'codex',
		title: 'Codex',
		provider: 'codex',
		models: [{ id: 'gpt-demo', title: 'GPT Demo', efforts: ['medium'] }],
		permission_modes: ['bypass']
	},
	{
		id: 'opencode',
		title: 'OpenCode',
		provider: 'opencode',
		models: [{ id: 'muse', title: 'Muse', efforts: ['default'] }],
		permission_modes: ['bypass']
	}
];

/** Источник как в браузере: один агент и одно доставленное сообщение владельца. */
function source(harness: 'claude_code' | 'opencode', model: string) {
	const api = new FakeHubApi(new FakeHub());
	const machine = seedMachine(api, { harnesses: HARNESSES });
	const conversation = seedConversation(api, {
		machine: { id: machine.id, name: machine.name },
		harness: { id: harness, title: harness, provider: harness === 'opencode' ? 'opencode' : 'claude' },
		model
	});
	seedHistory(api, conversation, 1);
	const input = api.id();
	seedInput(api, conversation, {
		kind: 'input',
		id: input,
		idempotency_key: `branch-${input}`,
		state: 'accepted',
		content: [{ type: 'text', text: 'С чего начнём?' }],
		attachments: [],
		created_seq: '2',
		feed_seq: '2',
		created_at: new Date().toISOString(),
		retry_of: null,
		origin: null,
		revision: 1
	});
	return { api, conversation, input };
}

describe('FakeHub: путь ветки как у хаба', () => {
	it('проверяет неподдерживаемого целевого агента раньше отличия от источника', () => {
		const { api, conversation, input } = source('claude_code', 'opus');
		expect(api.branchPreview(conversation, input, 'opencode', 'muse')).toMatchObject({
			start_path: 'text',
			start_reason: 'harness_unsupported'
		});
	});

	it('для источника OpenCode и целевого Claude называет отличие агента', () => {
		const { api, conversation, input } = source('opencode', 'muse');
		expect(api.branchPreview(conversation, input, 'claude_code', 'opus')).toMatchObject({
			start_path: 'text',
			start_reason: 'harness_differs'
		});
	});

	it('для источника OpenCode и того же агента оставляет неподдерживаемый харнесс', () => {
		const { api, conversation, input } = source('opencode', 'muse');
		expect(api.branchPreview(conversation, input, 'opencode', 'muse')).toMatchObject({
			start_path: 'text',
			start_reason: 'harness_unsupported'
		});
	});

	it('нативен только для того же Claude Code или Codex с известной моделью', () => {
		const { api, conversation, input } = source('claude_code', 'opus');
		expect(api.branchPreview(conversation, input, 'claude_code', 'opus')).toMatchObject({
			start_path: 'native',
			start_reason: null
		});
		expect(api.branchPreview(conversation, input, 'claude_code', 'unknown-model')).toMatchObject({
			start_path: 'text',
			start_reason: 'model_unknown'
		});
		expect(api.branchPreview(conversation, input, 'codex', 'gpt-demo')).toMatchObject({
			start_path: 'text',
			start_reason: 'harness_differs'
		});
	});

	it('возвращает пару источника, а не запрошенную', () => {
		const { api, conversation, input } = source('claude_code', 'opus');
		expect(api.branchPreview(conversation, input, 'codex', 'gpt-demo')).toMatchObject({
			harness: 'claude_code',
			model: 'opus'
		});
	});
});
