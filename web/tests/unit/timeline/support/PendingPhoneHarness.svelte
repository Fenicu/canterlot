<script lang="ts">
	import { untrack } from 'svelte';
	import PendingStrip from '#lib/timeline/PendingStrip.svelte';
	import type { ChatStore } from '#lib/stores/chat.svelte.js';

	let { withScheduled = false }: { withScheduled?: boolean } = $props();

	let items = $state(
		['первое', 'второе', 'третье', 'четвёртое'].map((text, index) => ({
			key: `k${index}`,
			id: `input-${index}`,
			text,
			attachments: [] as { attachment_id: string; name: string; size: number }[],
			state: 'queued',
			revision: 1,
			cancelRequested: false
		}))
	);
	const scheduled = untrack(() => withScheduled)
		? [
				{
					id: 'job-1',
					conversation_id: 'conv-1',
					run_at: '2026-10-30T12:00:00.000Z',
					content: [{ type: 'text', text: 'отложенное' }],
					attachment_ids: [] as string[],
					state: 'pending',
					input_id: null,
					attempts: 1
				}
			]
		: [];
	const chat = {
		id: 'conv-1',
		scheduled,
		inputs: untrack(() => new Map(items.map((item) => [item.key, item]))),
		strip: () => items,
		queue: { run_slot: 'free' },
		activity: null,
		detail: null,
		stripEdit: null
	} as unknown as ChatStore;
	let phone = $state(true);
	let open = $state(false);
	let queueProblem = $state<string | null>(null);

	function removeFirst() {
		items = items.slice(1);
	}

	function add() {
		items = [
			...items,
			{
				key: `k${items.length}`,
				id: `input-${items.length}`,
				text: 'пришедшее позже',
				attachments: [],
				state: 'queued',
				revision: 1,
				cancelRequested: false
			}
		];
	}
</script>

<button type="button" data-harness="open" onclick={() => (open = true)}>Открыть очередь</button>
<button type="button" data-harness="add" onclick={add}>Добавить сообщение</button>
<button type="button" data-harness="flip" onclick={() => (phone = !phone)}>Сменить вид</button>
<button type="button" data-harness="remove-first" onclick={removeFirst}>Убрать первое сообщение</button>
<output data-harness="problem">{queueProblem ?? ''}</output>
<PendingStrip {chat} {phone} bind:sheetOpen={open} bind:queueProblem />
