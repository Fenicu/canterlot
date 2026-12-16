<script lang="ts">
  import type { Component } from 'svelte';
  import { opensViewer, shotPreviewSrc, type ViewerShot } from '#lib/viewer/shots.js';
  import type { GalleryAnchor } from '#lib/viewer/gallery.js';
  import type { BlockMedia } from '#lib/stores/blocks.js';

  let { shots, title = 'Снимок' }: { shots: BlockMedia[]; title?: string } = $props();
  const list = $derived.by(() => {
    const out: BlockMedia[] = [];
    for (const shot of shots) {
      if (out.some((seen) => seen.media_id === shot.media_id)) continue;
      out.push(shot);
    }
    return out;
  });
  const ready = $derived(list.filter((shot) => shot.ready));
  let Viewer = $state<Component<{ shots: ViewerShot[]; start?: number; title: string; heading?: string; anchor?: GalleryAnchor | null; onclose: () => void }> | null>(null);
  let viewing = $state<{ index: number; anchor: GalleryAnchor | null } | null>(null);

  async function view(id: string): Promise<void> {
    Viewer ??= (await import('#lib/timeline/MediaViewer.svelte')).default;
    viewing = {
      index: Math.max(0, ready.findIndex((shot) => shot.media_id === id)),
      anchor: { kind: 'block_media', id }
    };
  }
</script>

{#if list.length > 0}
  <div class="shots" data-role="card-media">
    {#each list as shot (shot.media_id)}
      <figure class="shot" data-state={shot.ready ? 'ready' : shot.failed ? 'failed' : 'loading'} style:max-width={`${shot.width}px`} style:aspect-ratio={`${shot.width} / ${shot.height}`}>
        {#if shot.ready}
          <!-- Ссылка ведёт на сам файл: меню браузера видит картинку, касание открывает просмотрщик. -->
          <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
          <a href={`/api/v1/media/${shot.media_id}`} aria-label="Открыть картинку" onclick={(event) => { if (!opensViewer(event)) return; event.preventDefault(); void view(shot.media_id); }}>
            <img src={shotPreviewSrc(shot)} alt="" width={shot.width} height={shot.height} loading="lazy" decoding="async" data-viewer-thumb={shot.media_id} />
          </a>
        {:else if shot.failed}
          <span>Картинка недоступна</span>
        {:else}
          <span>Картинка загружается</span>
        {/if}
      </figure>
    {/each}
  </div>
{/if}

{#if viewing !== null && Viewer}
  <Viewer shots={ready} start={viewing.index} anchor={viewing.anchor} {title} heading={title} onclose={() => { viewing = null; }} />
{/if}

<style>
  .shots { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s2); min-width: 0; margin: var(--s0); }
  .shot { flex: 1 1 calc(50% - var(--s2)); min-width: 0; max-width: 100%; max-height: var(--preview-height); margin: var(--s0); overflow: hidden; border-radius: var(--radius-sm); background: var(--chat-bg); }
  .shot[data-state='failed'] { background: var(--danger-soft); }
  .shot:not([data-state='ready']) { display: flex; align-items: center; justify-content: center; min-height: var(--target); padding: var(--s4); color: var(--secondary); font-size: var(--fs-sm); text-align: center; }
  .shot[data-state='failed'] { color: var(--danger); }
  .shot a { display: block; width: 100%; height: 100%; padding: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); }
  .shot a:active { transform: scale(var(--scale-press)); }
  img { display: block; width: 100%; height: 100%; object-fit: cover; }
</style>
