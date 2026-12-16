<script lang="ts">
  import ToolOutput from '#lib/timeline/ToolOutput.svelte';
  import type { BlockPage } from '#lib/stores/blocks.js';
  import { parseJson } from './json';
  import { blockIncomplete } from './defs/mcpText';
  import CopyButton from './CopyButton.svelte';
  import type { CardCall } from './types';

  let {
    call,
    load
  }: {
    call: CardCall;
    load: (blockId: string, offset: number) => Promise<BlockPage>;
  } = $props();
  function partialJson(text: string): boolean {
    const trimmed = text.trim();
    if (!trimmed.startsWith('{') && !trimmed.startsWith('[')) return false;
    return parseJson(trimmed).partial;
  }
  const called = $derived(call.block.text.trim().length > 0 && call.block.state !== 'streaming');
  const callIncomplete = $derived(call.partial || blockIncomplete(call.block) || partialJson(call.block.text));
  const resultIncomplete = $derived(call.result ? blockIncomplete(call.result) || partialJson(call.result.text) : callIncomplete);
  const whole = $derived(!callIncomplete && !resultIncomplete);
  const callLabel = $derived(whole ? 'Точный вызов' : 'Видимая часть вызова');
  const resultLabel = $derived(call.result ? (whole ? 'Точный ответ' : 'Видимая часть ответа') : (whole ? 'Вызов' : 'Видимая часть вызова'));
  const copyCallLabel = $derived(whole ? 'Копировать вызов' : 'Копировать видимую часть вызова');
  const copyResultLabel = $derived(whole ? 'Копировать ответ' : 'Копировать видимую часть ответа');
</script>

<div class="raw-pair" data-role="raw-details">
  {#if called}
    <div class="raw-block" data-role="raw-call">
      <div class="raw-head">
        <span>{callLabel}</span>
        <CopyButton text={call.block.text} label={copyCallLabel} />
      </div>
      <ToolOutput block={call.block} caption="Вызов" {load} />
    </div>
  {/if}
  {#if call.result || !called}
    <div class="raw-block" data-role="raw-result">
      <div class="raw-head">
        <span>{resultLabel}</span>
        {#if call.result && call.result.text.trim().length > 0}
          <CopyButton text={call.result.text} label={copyResultLabel} />
        {/if}
      </div>
      <ToolOutput block={call.result ?? call.block} running={call.state === 'running'} {load} />
    </div>
  {/if}
</div>

<style>
  .raw-pair { display: flex; flex-direction: column; gap: var(--s2); min-width: 0; }
  .raw-block { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .raw-head { display: flex; align-items: center; gap: var(--s2); min-height: var(--target); padding-inline: var(--s2); color: var(--secondary); font-size: var(--fs-sm); }
  .raw-head span { flex: 1 1 auto; min-width: 0; overflow-wrap: anywhere; }
</style>
