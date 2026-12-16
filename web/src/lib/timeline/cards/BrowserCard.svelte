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
  const VISIBLE_ROWS = 4;

  // Просмотрщик грузится при первом касании, как у вложений и обычных блоков с картинкой.
  let Viewer = $state<Component<{ shots: ViewerShot[]; start?: number; title: string; heading: string; anchor?: GalleryAnchor | null; onclose: () => void }> | null>(null);
  let viewing = $state<{ index: number; anchor: GalleryAnchor | null } | null>(null);
  let findExpanded = $state(false);
  let tabsExpanded = $state(false);

  const shots = $derived(call.result?.media ?? []);
  const readyShots = $derived(shots.filter((shot) => shot.ready));
  const codeLines = $derived(data.code.split('\n').map((text) => ({ text })));
  const findItems = $derived(data.find?.items ?? []);
  const shownFind = $derived(findExpanded ? findItems : findItems.slice(0, VISIBLE_ROWS));
  const hiddenFind = $derived(findItems.length - shownFind.length);
  const tabs = $derived(data.tabs ?? []);
  const shownTabs = $derived(tabsExpanded ? tabs : tabs.slice(0, VISIBLE_ROWS));
  const hiddenTabs = $derived(tabs.length - shownTabs.length);
  const findPartialText = $derived.by(() => {
    const result = data.find;
    if (!result?.partial) return '';
    return result.shown < result.total ? `Показано ${result.shown} из ${result.total}` : 'Список неполный';
  });
  const specialResult = $derived(Boolean(data.find || data.tabs || data.consoleSummary || data.networkSummary));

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
      {#if data.title || data.domain}
        <p class="preview-caption" data-role="browser-preview-caption">
          {#if data.title}<span class="preview-title">{data.title}</span>{/if}
          {#if data.domain}<span class="preview-domain">{data.domain}</span>{/if}
        </p>
      {/if}
      <div class="shot-grid">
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
    </div>
  {/if}
  {#snippet fold()}
    {#if data.server}
      <p class="identity" data-role="browser-identity">Браузер: {data.server}</p>
    {/if}
    {#if data.title || data.url}
      <p class="tab" data-role="browser-tab">
        {#if data.title}<span class="title">{data.title}</span>{/if}
        {#if data.url}<span class="url">{data.url}</span>{/if}
      </p>
    {/if}
    {#if data.error}<p class="danger" data-role="browser-error">{data.error}</p>{/if}
    {#if data.effects.length > 0}<p class="effects" data-role="browser-effects">{data.effects.join('; ')}</p>{/if}
    {#if data.find}
      <div class="browser-list" data-role="browser-find">
        {#if findItems.length > 0}
          <ul data-role="browser-find-list">
            {#each shownFind as item, index (index)}<li>{item}</li>{/each}
          </ul>
        {:else}
          <p class="none">Совпадений нет</p>
        {/if}
        {#if data.find.partial}
          <p class="partial" data-role="browser-find-partial">{findPartialText}</p>
        {/if}
        {#if hiddenFind > 0}
          <button type="button" class="more" onclick={() => { findExpanded = true; }}>Показать ещё {hiddenFind}</button>
        {/if}
      </div>
    {/if}
    {#if data.tabs}
      <div class="browser-list" data-role="browser-tabs-wrap">
        {#if tabs.length > 0}
          <ul data-role="browser-tabs">
            {#each shownTabs as tab, index (index)}
              <li>
                {#if tab.url}
                  <!-- Внешний адрес: маршрутизатор здесь не участвует. -->
                  <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
                  <a class="tab-title" href={tab.url} target="_blank" rel="noopener noreferrer">{tab.title || tab.domain}</a>
                {:else}
                  <span class="tab-title">{tab.title || tab.domain}</span>
                {/if}
                {#if tab.domain}<span class="domain">{tab.domain}</span>{/if}
                {#if tab.current}<span class="current">текущая</span>{/if}
              </li>
            {/each}
          </ul>
        {:else}
          <p class="none">Открытых вкладок нет</p>
        {/if}
        {#if hiddenTabs > 0}
          <button type="button" class="more" onclick={() => { tabsExpanded = true; }}>Показать ещё {hiddenTabs}</button>
        {/if}
      </div>
    {/if}
    {#if data.consoleSummary}
      <div class="status-list" data-role="browser-console">
        {#if data.consoleSummary.errors > 0}
          <div class="status-row" data-tone="danger"><span>Ошибки</span><span>{data.consoleSummary.errors}</span></div>
        {/if}
        {#if data.consoleSummary.warnings > 0}
          <div class="status-row" data-tone="warning"><span>Предупреждения</span><span>{data.consoleSummary.warnings}</span></div>
        {/if}
        {#if data.consoleSummary.messages > 0}
          <div class="status-row" data-tone="muted"><span>Сообщения</span><span>{data.consoleSummary.messages}</span></div>
        {/if}
      </div>
    {/if}
    {#if data.networkSummary}
      <div class="status-list" data-role="browser-network">
        {#if data.networkSummary.success > 0}
          <div class="status-row" data-tone="success"><span>Успешные</span><span>{data.networkSummary.success}</span></div>
        {/if}
        {#if data.networkSummary.redirects > 0}
          <div class="status-row" data-tone="blue"><span>Перенаправления</span><span>{data.networkSummary.redirects}</span></div>
        {/if}
        {#if data.networkSummary.clientErrors > 0}
          <div class="status-row" data-tone="warning"><span>Ошибки клиента</span><span>{data.networkSummary.clientErrors}</span></div>
        {/if}
        {#if data.networkSummary.serverErrors > 0}
          <div class="status-row" data-tone="danger"><span>Ошибки сервера</span><span>{data.networkSummary.serverErrors}</span></div>
        {/if}
        {#if data.networkSummary.failed > 0}
          <div class="status-row" data-tone="muted"><span>Не выполнены</span><span>{data.networkSummary.failed}</span></div>
        {/if}
      </div>
    {/if}
    {#if data.result && !data.error && !specialResult}<p class="result" data-role="browser-result">{data.result}</p>{/if}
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
  .shots { display: flex; flex-direction: column; gap: var(--s2); margin: var(--s0); padding: var(--s0); }
  .preview-caption { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s2); min-width: 0; margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); }
  .preview-title { color: var(--secondary); overflow-wrap: anywhere; }
  .preview-domain { color: var(--muted); overflow-wrap: anywhere; }
  .shot-grid { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s2); }
  .shot { min-width: 0; margin: var(--s0); border-radius: var(--radius-sm); background: var(--code); overflow: hidden; }
  .shot img { display: block; width: 100%; max-width: 100%; height: auto; }
  .shot span { display: block; padding: var(--s3) var(--s4); color: var(--secondary); font-size: var(--fs-sm); }
  .identity { margin: var(--s0); color: var(--muted); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .tab { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); }
  .title { color: var(--text); font-weight: var(--weight-medium); overflow-wrap: anywhere; }
  .url { color: var(--muted); font-family: var(--font-mono); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .effects, .result { margin: var(--s0); color: var(--secondary); overflow-wrap: anywhere; white-space: pre-wrap; }
  .danger { margin: var(--s0); color: var(--danger); overflow-wrap: anywhere; }
  .browser-list { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; margin: var(--s0); color: var(--text); font-size: var(--fs-sm); }
  .browser-list ul { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding-inline-start: var(--s5); }
  .browser-list li { min-width: 0; overflow-wrap: anywhere; }
  [data-role='browser-tabs'] li { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s1) var(--s2); min-height: var(--target); }
  .tab-title { display: inline-flex; align-items: center; min-width: var(--target); min-height: var(--target); color: var(--accent-link); overflow-wrap: anywhere; text-decoration: none; }
  a.tab-title:hover, a.tab-title:focus-visible { text-decoration: underline; text-underline-offset: var(--s1); }
  .domain { color: var(--muted); font-family: var(--font-mono); font-size: var(--fs-sm); overflow-wrap: anywhere; }
  .current { color: var(--secondary); font-size: var(--fs-sm); }
  .partial, .none { margin: var(--s0); color: var(--muted); }
  .more { align-self: flex-start; min-height: var(--target); padding: var(--s0) var(--s3); color: var(--accent-link); font-size: var(--fs-sm); }
  .status-list { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding: var(--s0); }
  .status-row { display: flex; align-items: baseline; justify-content: space-between; gap: var(--s3); min-width: 0; color: var(--secondary); font-size: var(--fs-sm); }
  .status-row span:first-child { min-width: 0; overflow-wrap: anywhere; }
  .status-row span:last-child { flex: none; color: var(--text); font-variant-numeric: tabular-nums; }
  .status-row[data-tone='success'] span:first-child { color: var(--success); }
  .status-row[data-tone='blue'] span:first-child { color: var(--blue); }
  .status-row[data-tone='warning'] span:first-child { color: var(--warning); }
  .status-row[data-tone='danger'] span:first-child { color: var(--danger); }
  .status-row[data-tone='muted'] span:first-child { color: var(--muted); }
  .changes { margin: var(--s0); color: var(--secondary); font-size: var(--fs-sm); }
  .changes summary { min-height: var(--target); color: var(--accent-link); }
  .changes ul { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding-inline-start: var(--s5); }
  .changes li { overflow-wrap: anywhere; }
</style>
