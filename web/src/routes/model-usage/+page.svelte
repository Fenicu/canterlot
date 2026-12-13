<script lang="ts">
  import { getModelUsage } from '#lib/api/client.js';
  import ModelUsageScreen from '#lib/screens/model-usage/ModelUsageScreen.svelte';
  import type { ModelUsageRange, ModelUsageReport } from '#lib/screens/model-usage/model.js';

  async function loadUsage(range: ModelUsageRange | undefined, signal: AbortSignal): Promise<ModelUsageReport> {
    return (await getModelUsage(range, { signal })).data;
  }
</script>
<svelte:head><title>Использование моделей · Canterlot</title></svelte:head>
<ModelUsageScreen {loadUsage} />
