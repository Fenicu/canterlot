<script module lang="ts">
  import { loadLazy } from '#lib/pwa/lazy.js';
  import { BASE_LOGOS, type Logo } from './baseLogos';
  import type { Vendor } from './vendor';

  // Один запрос на все строки и карточки. Пока нет связи, на месте знака остаётся буква.
  let logos = $state.raw<Partial<Record<Vendor, Logo>>>(BASE_LOGOS);
  let loading = false;

  async function loadLogos() {
    if (loading) return;
    loading = true;
    await loadLazy(() => import('./logos').then(({ LOGOS }) => ({ default: LOGOS })), (value) => { logos = value; });
    loading = false;
  }
</script>

<script lang="ts">
  import { vendorLetter } from './vendor';

  let {
    vendor,
    model = '',
    title = '',
    tone = 'default',
    size = 'row',
    halo = null,
    dashed = false,
    dim = false,
    breathe = false
  }: {
    vendor: Vendor | null;
    model?: string;
    title?: string;
    /** Цвет точки состояния: работа, ожидание владельца, сбой или покой. */
    tone?: string;
    size?: 'row' | 'small';
    /** Кольцо вокруг аватара цветом состояния: идёт ход, ждёт владельца, беда, пауза. */
    halo?: string | null;
    /** Пунктирное кольцо: сессию держат лимиты. */
    dashed?: boolean;
    /** Процесса нет: аватар серый и приглушённый. */
    dim?: boolean;
    /** Кольцо дышит: сессия работает прямо сейчас и строка в окне. Ждущее и упавшее кольцо не дышит. */
    breathe?: boolean;
  } = $props();

  const logo = $derived(vendor ? logos[vendor] : undefined);
  $effect(() => {
    if (vendor && !logo) void loadLogos();
  });
  const letter = $derived(vendorLetter(model, title));
  const breathing = $derived(breathe && !!halo && !dashed);
</script>

<span class="avatar size-{size}" class:haloed={halo} class:dashed class:dim class:breathe={breathing} data-breathe={breathing ? '' : undefined} data-halo={halo} data-vendor={vendor ?? 'letter'} aria-hidden="true">
  {#if logo}
    <svg viewBox={logo.viewBox} fill-rule={logo.evenodd ? 'evenodd' : undefined} focusable="false">
      {#each logo.paths as d, index (index)}<path {d} />{/each}
    </svg>
  {:else}
    <span class="letter">{letter}</span>
  {/if}
  {#if tone !== 'none'}<span class="dot mark" data-token={tone}></span>{/if}
</span>

<style>
  .avatar { position: relative; flex: none; display: inline-flex; align-items: center; justify-content: center; width: var(--avatar); height: var(--avatar); border-radius: var(--radius-round); background: var(--chip); color: var(--chip-text); }
  .size-small { width: var(--avatar-small); height: var(--avatar-small); }
  svg { width: 56%; height: 56%; fill: currentColor; }
  .letter { font-size: var(--fs-title); font-weight: var(--weight-semibold); line-height: var(--lh-tight); }
  .size-small .letter { font-size: var(--fs-meta); }
  [data-vendor='anthropic'] { background: var(--vendor-anthropic); color: var(--vendor-mark); }
  [data-vendor='openai'] { background: var(--vendor-openai); color: var(--vendor-mark); }
  [data-vendor='mimo'] { background: var(--vendor-mimo); color: var(--vendor-mark); }
  [data-vendor='minimax'] { background: var(--vendor-minimax); color: var(--vendor-mark); }
  [data-vendor='gemini'] { background: var(--vendor-gemini); color: var(--vendor-mark); }
  [data-vendor='zai'], [data-vendor='xai'], [data-vendor='opencode'], [data-vendor='kimi'] { background: var(--vendor-dark); color: var(--vendor-mark); }
  [data-vendor='deepseek'] { background: var(--vendor-light); color: var(--vendor-deepseek); }
  [data-vendor='meta'] { background: var(--vendor-light); color: var(--vendor-meta); }
  [data-vendor='moonshot'], [data-vendor='pi'] { background: var(--vendor-light); color: var(--vendor-ink); }
  [data-vendor='qwen'] { background: var(--vendor-light); color: var(--vendor-qwen); }
  [data-vendor='mistral'] { background: var(--vendor-light); color: var(--vendor-mistral); }
  /* Тёмный и светлый круг на фоне той же светлоты держит тонкий контур линии темы. */
  [data-vendor='zai'], [data-vendor='xai'], [data-vendor='opencode'], [data-vendor='kimi'], [data-vendor='deepseek'], [data-vendor='meta'], [data-vendor='moonshot'], [data-vendor='pi'], [data-vendor='qwen'], [data-vendor='mistral'] { outline: var(--hairline) solid var(--line); outline-offset: calc(var(--hairline) * -1); }
  [data-vendor='anthropic'] svg, [data-vendor='zai'] svg, [data-vendor='xai'] svg, [data-vendor='opencode'] svg { width: 50%; height: 50%; }
  /* Кольцо точки — фон строки под ней, сама точка — внутренний слой цвета состояния. */
  .dot { position: absolute; right: calc(var(--s1) * -0.5); bottom: calc(var(--s1) * -0.5); width: var(--avatar-dot); height: var(--avatar-dot); box-sizing: border-box; padding: calc(var(--s1) + var(--hairline) / 2); border-radius: var(--radius-round); background: var(--avatar-ring, var(--bg)); }
  .dot::after { content: ''; display: block; width: 100%; height: 100%; border-radius: var(--radius-round); background: var(--muted); }
  .size-small .dot { width: var(--avatar-dot-small); height: var(--avatar-dot-small); padding: var(--s1); }
  .dot[data-token='--accent']::after { background: var(--accent); }
  .dot[data-token='--blue']::after { background: var(--blue); }
  .dot[data-token='--warning']::after { background: var(--warning); }
  .dot[data-token='--success']::after { background: var(--success); }
  .dot[data-token='--danger']::after { background: var(--danger); }
  /* Кольцо состояния снаружи аватара через зазор: размер аватара и высота строки не меняются. */
  .haloed { outline: var(--s1) solid var(--halo); outline-offset: var(--s1); }
  .size-small.haloed { outline-offset: var(--hairline); }
  .haloed.dashed { outline-style: dashed; }
  /* По неподвижному контуру проходит более насыщенная дуга. Без движения остаётся
     исходное сплошное кольцо, в том числе у снимка без связи. */
  @media (prefers-reduced-motion: no-preference) {
    :global(:root:not([data-motion=off])) .haloed.breathe {
      outline-color: color-mix(in srgb, var(--halo) 48%, var(--transparent));
    }
    :global(:root:not([data-motion=off])) .haloed.breathe::before {
      content: '';
      position: absolute;
      inset: calc(var(--s1) * -2);
      pointer-events: none;
      border: var(--s1) solid var(--transparent);
      border-top-color: var(--halo);
      border-right-color: var(--halo);
      border-radius: var(--radius-round);
      animation: avatar-ink var(--duration-orbit) var(--ease-stage-spin) infinite;
      animation-play-state: var(--loop-state, running);
    }
    :global(:root:not([data-motion=off])) .size-small.haloed.breathe::before { inset: calc((var(--s1) + var(--hairline)) * -1); }
  }
  @keyframes avatar-ink { to { transform: rotate(1turn); } }
  :global([data-stale]) .avatar.haloed.breathe { outline-color: var(--muted); }
  :global([data-stale]) .avatar.haloed.breathe::before { display: none; }
  [data-halo='--accent'] { --halo: var(--accent); }
  [data-halo='--warning'] { --halo: var(--warning); }
  [data-halo='--danger'] { --halo: var(--danger); }
  .dim { opacity: var(--opacity-dim); filter: grayscale(1); }
</style>
