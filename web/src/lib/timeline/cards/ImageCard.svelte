<script lang="ts">
  import type { Component } from 'svelte';
  import { opensViewer, shotPreviewSrc, type ViewerShot } from '#lib/viewer/shots.js';
  import type { GalleryAnchor } from '#lib/viewer/gallery.js';
  import { firstLine } from '#lib/timeline/present.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import { imageErrorText, type ImageData } from './defs/image';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<ImageData> = $props();
  const shots = $derived(call.block.media);
  const readyShots = $derived(shots.filter((shot) => shot.ready));
  let viewing = $state<{ index: number; anchor: GalleryAnchor } | null>(null);
  let Viewer = $state<Component<{ shots: ViewerShot[]; start?: number; title: string; heading?: string; anchor?: GalleryAnchor | null; onclose: () => void }> | null>(null);

  async function view(index: number): Promise<void> {
    const media = readyShots[index];
    if (!media) return;
    Viewer ??= (await import('#lib/timeline/MediaViewer.svelte')).default;
    viewing = { index, anchor: { kind: 'block_media', id: media.media_id } };
  }
  const title = $derived(data.prompt ? firstLine(data.prompt) : 'Картинка');
</script>

<!-- Картинка Codex: подсказка в строке, снимок виден сразу, весь текст открывается по шеврону. -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="подсказку">
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#if data.error}<p class="danger" data-role="image-error">{imageErrorText(data.error)}</p>{/if}
  {#if shots.length > 0}
    <div class="shots">
      {#each shots as shot (shot.media_id)}
        <figure class="shot" data-state={shot.ready ? 'ready' : shot.failed ? 'failed' : 'loading'} style:max-width={`${shot.width}px`} style:aspect-ratio={`${shot.width} / ${shot.height}`}>
          {#if shot.ready}
            <!-- Ссылка на сам файл: долгое нажатие и правая кнопка дают меню браузера с картинкой. -->
            <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
            <a href={`/api/v1/media/${shot.media_id}`} aria-label="Открыть картинку" onclick={(event) => { if (!opensViewer(event)) return; event.preventDefault(); void view(readyShots.indexOf(shot)); }}>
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
  {#snippet fold()}
    <p class="prompt" data-role="image-prompt">{data.prompt || 'Подсказка не сохранилась'}</p>
    {#if data.cut}<p class="cut">Подсказка в истории оборвана</p>{/if}
  {/snippet}
</CardShell>
{#if viewing !== null && Viewer}
  <Viewer shots={readyShots} start={viewing.index} anchor={viewing.anchor} title={title} onclose={() => { viewing = null; }} />
{/if}

<style>
  .danger { margin: var(--s0); color: var(--danger); overflow-wrap: anywhere; }
  .shots { display: flex; flex-wrap: wrap; gap: var(--s2); }
  .shot { flex: 1 1 calc(50% - var(--s2)); min-width: 0; max-height: var(--preview-height); margin: 0; overflow: hidden; border-radius: var(--radius-sm); background: var(--chat-bg); }
  .shot[data-state='failed'] { background: var(--danger-soft); }
  .shot:not([data-state='ready']) { display: flex; align-items: center; justify-content: center; min-height: var(--target); padding: var(--s4); color: var(--secondary); font-size: var(--fs-sm); text-align: center; }
  .shot[data-state='failed'] { color: var(--danger); }
  .shot a { display: block; width: 100%; height: 100%; padding: var(--s0); border-radius: var(--radius-sm); background: var(--transparent); }
  /* Ссылка нажимается так же, как кнопка. */
  .shot a:active { transform: scale(var(--scale-press)); }
  img { display: block; width: 100%; height: 100%; object-fit: cover; }
  .prompt { margin: var(--s0); color: var(--text); overflow-wrap: anywhere; white-space: pre-wrap; }
  .cut { margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); }
</style>
