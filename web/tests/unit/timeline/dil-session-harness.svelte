<script lang="ts">
  import { untrack } from 'svelte';
  import DilAnswer from '#lib/timeline/DilAnswer.svelte';
  import { setDilSession } from '#lib/timeline/dilContext.js';
  import type { DilSession } from '#lib/timeline/dilSession.svelte.js';
  import type { BlockModel } from '#lib/stores/blocks.js';

  let { session, block }: { session: DilSession; block: BlockModel } = $props();
  untrack(() => setDilSession(session));
</script>

<DilAnswer {block} contextOk={true} />
