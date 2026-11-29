<script lang="ts">
  import type { Component } from 'svelte';
  import { opensViewer, shotPreviewSrc, type ViewerShot } from '#lib/viewer/shots.js';
  import type { GalleryAnchor } from '#lib/viewer/gallery.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import CodeLines from './CodeLines.svelte';
  import type { BrowserData } from './defs/browser';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<BrowserData> = $props();
  const shots = $derived(call.result?.media ?? []);
  const readyShots = $derived(shots.filter((shot) => shot.ready));
  const codeLines = $derived(data.code.split('\n').map((text) => ({ text })));

  // Просмотрщик грузится при первом касании, как у вложений и обычных блоков с картинкой.
  let Viewer = $state<Component<{ shots: ViewerShot[]; start?: number; title: string; heading: string; anchor?: GalleryAnchor | null; onclose: () => void }> | null>(null);
  let viewing = $state<{ index: number; anchor: GalleryAnchor | null } | null>(null);

  async function view(id: string): Promise<void> {
    Viewer ??= (await import('#lib/timeline/MediaViewer.svelte')).default;
    viewing = {
      index: Math.max(0, readyShots.findIndex((shot) => shot.media_id === id)),
      anchor: { kind: 'block_media', id }
    };
  }
</script>

<!-- Карточка Agent F: вкладка, эффекты и очищенный ответ; снимок виден миниатюрой сразу. -->
<CardShell {call} {env} {line} {grows} {quiet} status={word?.word ?? ''} tone={word?.tone ?? 'muted'} reveal="подробности">
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#if shots.length > 0}
    <div class="shots" data-role="browser-shots">
      {#each shots as shot (shot.media_id)}
        <figure class="shot" data-state={shot.ready ? 'ready' : shot.failed ? 'failed' : 'loading'} style:max-width={`${shot.width}px`} style:aspect-ratio={`${shot.width} / ${shot.height}`}>
          {#if shot.ready}
            <!-- Ссылка на сам файл: меню браузера видит картинку, а касание открывает просмотрщик. -->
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
  {#snippet fold()}
    {#if data.title || data.url}
      <p class="tab" data-role="browser-tab">
        {#if data.title}<span class="title">{data.title}</span>{/if}
        {#if data.url}<span class="url">{data.url}</span>{/if}
      </p>
    {/if}
    {#if data.error}<p class="danger" data-role="browser-error">{data.error}</p>{/if}
    {#if data.effects.length > 0}<p class="effects" data-role="browser-effects">{data.effects.join('; ')}</p>{/if}
    {#if data.result && !data.error}<p class="result" data-role="browser-result">{data.result}</p>{/if}
    {#if data.changes.length > 0}
      <details class="changes" data-role="browser-changes">
        <summary>Что изменилось</summary>
        <ul>
          {#each data.changes as change, index (index)}<li>{change}</li>{/each}
        </ul>
      </details>
    {/if}
    {#if data.code}
      <CodeLines lines={codeLines} lang="javascript" label="Скрипт Agent F" />
    {/if}
  {/snippet}
</CardShell>
{#if viewing !== null && Viewer}
  <Viewer shots={readyShots} start={viewing.index} anchor={viewing.anchor} title="Снимок вкладки" heading="Снимок" onclose={() => { viewing = null; }} />
{/if}

<style>
  .shots { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s2); margin: var(--s0); padding: var(--s0); }
  .shot { min-width: 0; margin: var(--s0); border-radius: var(--radius-sm); background: var(--code); overflow: hidden; }
  .shot img { display: block; width: 100%; max-width: 100%; height: auto; }
  .shot span { display: block; padding: var(--s3) var(--s4); color: var(--secondary); font-size: var(--fs-sm); }
  .tab { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); }
  .title { color: var(--text); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .url { color: var(--muted); font-family: var(--font-mono); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .effects, .result { margin: var(--s0); color: var(--secondary); overflow-wrap: anywhere; white-space: pre-wrap; }
  .danger { margin: var(--s0); color: var(--danger); overflow-wrap: anywhere; }
  .changes { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .changes summary { min-height: var(--target); color: var(--accent-link); }
  .changes ul { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding-inline-start: var(--s5); }
  .changes li { overflow-wrap: anywhere; }
</style>
