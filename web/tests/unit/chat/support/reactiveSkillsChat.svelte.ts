/** Реактивные двойники чата и связи: лист навыков читает их поля через $derived. */
export function reactiveSkillsChat() {
	const chat = $state({
		id: '00000000-0000-4000-8000-0000000000c5',
		activity: {
			state: 'idle',
			since: '2026-12-14T00:00:00.000Z',
			evidence: { last_turn_at: '2026-12-14T00:00:00.000Z' }
		},
		execution: {
			execution_id: 'exec-1',
			generation: 3,
			state: 'running',
			native_conversation_id: 'thread-1'
		},
		settings: {
			effective: { model: 'gpt-demo', effort: 'medium', permission_mode: 'owner' },
			pending: null,
			rev: 1
		},
		queue: { run_slot: 'free', queued: 0, pause_reasons: [], hold_reasons: [] },
		detail: { side_of: null, spawn_depth: 0, model: 'detail-model' },
		turnRecorded: true
	});
	const connection = $state({
		phase: 'live' as string,
		since: 1000,
		lastFrameAt: 1000,
		attempt: 0,
		resyncs: 0
	});
	return { chat, connection };
}
