<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import type { AttachmentRef } from '#lib/stores/inputs.js';
  import { attachmentKind, attachmentPreviewUrl, attachmentUrl, isOfficeKind, officeLabel, showsThumb, type OfficeKind } from '#lib/timeline/attachments.js';
  import Icon from '#lib/ui/Icon.svelte';
  import { opensViewer } from '#lib/viewer/shots.js';
  import type { Component } from 'svelte';

  // Без `onopen` у ролика остаётся прежнее скачивание: полоска правки сообщения просмотрщика не держит.
  let { file, onopen }: { file: AttachmentRef; onopen?: () => void } = $props();
  let broken = $state(false);
  // Просмотрщик документа грузится при первом открытии: в ленте он нужен редко.
  let DocViewer = $state<Component<{ file: AttachmentRef; onclose: () => void }> | null>(null);
  let reading = $state(false);
  // Word и Excel — свой просмотрщик: разборщики тяжелее, грузятся ещё позже, в фоновом потоке.
  let OfficeViewer = $state<Component<{ file: AttachmentRef; kind: OfficeKind; onclose: () => void }> | null>(null);

  const kind = $derived(attachmentKind(file));
  const name = $derived(file.name || 'Вложение');
  const url = $derived(attachmentUrl(file.attachment_id));
  // Миниатюра качает уменьшенный показ: оригинал остаётся ссылке и просмотрщику.
  const preview = $derived(attachmentPreviewUrl(file.attachment_id));
  const thumb = $derived(showsThumb(file) && !broken);
  // Заготовка без метаданных (`blankAttachment`) несёт размер 0 без имени: её размер неизвестен.
  // Пустой файл с именем — настоящие «0 Б».
  const size = $derived(file.size > 0 || (file.size === 0 && file.name !== '') ? fmt.bytes(file.size) : '');
  const office = $derived(isOfficeKind(kind) ? kind : null);
  const meta = $derived([office ? officeLabel(office) : '', size].filter(Boolean).join(' · '));
  const extension = $derived.by(() => {
    const dot = name.lastIndexOf('.');
    return dot > 0 ? name.slice(dot + 1, dot + 5).toLocaleUpperCase('ru-RU') : 'ФАЙЛ';
  });

  async function openDocument(): Promise<void> {
    DocViewer ??= (await import('#lib/timeline/DocumentViewer.svelte')).default;
    reading = true;
  }

  async function openOffice(): Promise<void> {
    OfficeViewer ??= (await import('#lib/timeline/office/OfficeViewer.svelte')).default;
    reading = true;
  }
</script>

{#if thumb}
  <!-- Ссылка на сам файл: долгое нажатие и правая кнопка дают меню браузера с картинкой. -->
  <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
  <a class="thumb" href={url} aria-label={`Открыть картинку ${name}`} onclick={(event) => { if (!opensViewer(event)) return; event.preventDefault(); onopen?.(); }}>
    <img src={preview} alt="" loading="lazy" decoding="async" fetchpriority="low" data-viewer-thumb={file.attachment_id} onerror={() => { broken = true; }} />
  </a>
{:else if kind === 'image'}
  <button type="button" class="tile" aria-label={`Открыть картинку ${name}`} onclick={onopen}>
    <span class="glyph" aria-hidden="true">{extension}</span>
    <span class="info"><span class="name">{name}</span>{#if size}<span class="meta">{size}</span>{/if}</span>
  </button>
{:else if kind === 'audio'}
  <span class="audio-tile">
    <span class="document-tile">
      <span class="info"><span class="name">{name}</span>{#if size}<span class="meta">{size}</span>{/if}</span>
      <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
      <a class="save" href={url} download={name} aria-label={`Скачать ${name}`}><Icon name="download" /></a>
    </span>
    <audio controls preload="none" src={url} aria-label={name}></audio>
  </span>
{:else if kind === 'markdown' || office}
  <span class="document-tile">
    <button type="button" class="tile" data-kind={kind} aria-label={`${kind === 'excel' ? 'Открыть таблицу' : 'Открыть документ'} ${name}`} onclick={() => void (office ? openOffice() : openDocument())}>
      <span class="glyph" aria-hidden="true">{extension}</span>
      <span class="info"><span class="name">{name}</span>{#if meta}<span class="meta">{meta}</span>{/if}</span>
    </button>
    <!-- Адрес служебный, маршрутизатор здесь не участвует. -->
    <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
    <a class="save" href={url} download={name} aria-label={`Скачать ${name}`}><Icon name="download" /></a>
  </span>
  {#if reading && office && OfficeViewer}
    <OfficeViewer {file} kind={office} onclose={() => { reading = false; }} />
  {:else if reading && !office && DocViewer}
    <DocViewer {file} onclose={() => { reading = false; }} />
  {/if}
{:else}
  <!-- Адрес служебный, маршрутизатор здесь не участвует. Ролик открывается в просмотрщике, а ссылка остаётся: меню браузера, средняя кнопка и ctrl+щелчок скачивают файл. -->
  <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -->
  <a class="tile" data-kind={kind} href={url} download={name} aria-label={kind === 'video' && onopen ? `Смотреть видео ${name}` : undefined} onclick={(event) => { if (kind !== 'video' || !onopen || !opensViewer(event)) return; event.preventDefault(); onopen(); }}>
    <span class="glyph" aria-hidden="true">{#if kind === 'video'}<Icon name="play" />{:else}{extension}{/if}</span>
    <span class="info"><span class="name">{name}</span>{#if size}<span class="meta">{size}</span>{/if}</span>
  </a>
{/if}

<style>
  .thumb { display: block; flex: none; width: calc(var(--s15) * 2.5); max-width: 100%; aspect-ratio: 1; padding: var(--s0); overflow: hidden; border-radius: var(--radius-sm); background: var(--chat-bg); }
  /* Ссылка нажимается так же, как кнопка. */
  .thumb:active { transform: scale(var(--scale-press)); }
  img { display: block; width: 100%; height: 100%; object-fit: cover; }
  .tile { display: flex; align-items: center; gap: var(--s4); min-width: 0; max-width: 100%; min-height: var(--target); padding: var(--s2) var(--s6) var(--s2) var(--s2); border-radius: var(--radius-sm); background: var(--raised); color: inherit; text-align: left; }
  .document-tile { display: flex; align-items: center; gap: var(--s2); min-width: 0; max-width: 100%; }
  .audio-tile { display: grid; gap: var(--s2); width: 100%; min-width: 0; max-width: 100%; }
  .audio-tile .info { flex: 1; }
  audio { width: 100%; min-width: 0; }
  .document-tile .tile { flex: 1 1 auto; }
  .save { display: inline-flex; align-items: center; justify-content: center; flex: none; width: var(--target); height: var(--target); border-radius: var(--radius-round); background: var(--chat-bg); color: var(--secondary); }
  .glyph { display: inline-flex; align-items: center; justify-content: center; flex: none; width: var(--s14); height: var(--s14); border-radius: var(--radius-sm); background: var(--code); color: var(--secondary); font-size: var(--fs-xs); font-weight: var(--weight-semibold); }
  .tile[data-kind='video'] .glyph { background: var(--chat-bg); color: var(--accent-link); }
  .glyph :global(svg) { width: var(--icon); height: var(--icon); fill: currentColor; }
  .info { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .name { overflow: hidden; font-size: var(--fs-meta); text-overflow: ellipsis; white-space: nowrap; }
  .meta { color: var(--secondary); font-size: var(--fs-sm); }
</style>
