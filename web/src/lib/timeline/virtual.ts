export type RowKind = 'day' | 'input' | 'event' | 'answer' | 'notice' | 'system' | 'request' | 'compaction' | 'model_change' | 'branch' | 'report' | 'rewind' | 'rewound';

export function rowEstimate(kind: RowKind): number {
  if (kind === 'day') return 32;
  if (kind === 'input') return 96;
  if (kind === 'event') return 120;
  if (kind === 'notice' || kind === 'model_change' || kind === 'branch' || kind === 'rewound') return 48;
  if (kind === 'rewind') return 132;
  if (kind === 'system') return 132;
  return 120;
}

export class HeightIndex {
  #estimate: (kind: RowKind) => number;
  #heights: number[] = [];
  #tree: number[] = [0];

  constructor(estimate: (kind: RowKind) => number) {
    this.#estimate = estimate;
  }

  get count(): number {
    return this.#heights.length;
  }

  setCount(n: number): void {
    const next = Math.max(0, n);
    if (next === this.#heights.length) return;
    if (next < this.#heights.length) {
      this.#heights.length = next;
      this.#rebuild();
      return;
    }
    const fill = this.#estimate('answer');
    while (this.#heights.length < next) this.#heights.push(fill);
    this.#rebuild();
  }

  set(i: number, h: number): void {
    const prev = this.#heights[i];
    if (prev === undefined || prev === h) return;
    this.#heights[i] = h;
    this.#add(i + 1, h - prev);
  }

  offset(i: number): number {
    return this.#sum(Math.max(0, Math.min(i, this.#heights.length)));
  }

  total(): number {
    return this.#sum(this.#heights.length);
  }

  indexAt(y: number): number {
    const n = this.#heights.length;
    if (n === 0) return 0;
    let lo = 0;
    let hi = n;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this.offset(mid) <= y) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  }

  #rebuild(): void {
    this.#tree = [0];
    for (let i = 0; i < this.#heights.length; i++) this.#tree.push(0);
    for (let i = 0; i < this.#heights.length; i++) this.#add(i + 1, this.#heights[i] ?? 0);
  }

  #add(index: number, delta: number): void {
    for (let x = index; x < this.#tree.length; x += x & -x) this.#tree[x] = (this.#tree[x] ?? 0) + delta;
  }

  #sum(count: number): number {
    let total = 0;
    for (let x = count; x > 0; x -= x & -x) total += this.#tree[x] ?? 0;
    return total;
  }
}

export interface WindowRange {
  start: number;
  end: number;
  padTop: number;
  padBottom: number;
}

export function visibleRange(ix: HeightIndex, scrollTop: number, viewport: number, overscanPx: number): WindowRange {
  const n = ix.count;
  if (n === 0) return { start: 0, end: 0, padTop: 0, padBottom: 0 };
  const top = Math.max(0, scrollTop - overscanPx);
  const bottom = scrollTop + viewport + overscanPx;
  const start = Math.min(n - 1, ix.indexAt(top));
  let end = Math.min(n, ix.indexAt(Math.max(0, bottom)) + 1);
  if (end < start) end = start;
  return {
    start,
    end,
    padTop: ix.offset(start),
    padBottom: Math.max(0, ix.total() - ix.offset(end))
  };
}

export interface Anchor {
  key: string;
  offsetWithin: number;
}

/** Раскрытие внутри строки согласует прокрутку с окном ленты до следующего замера. */
export const OUTPUT_SCROLL = Symbol('output-scroll');
export interface OutputScroll {
  readonly host: HTMLElement | null;
  moveBy(node: HTMLElement, delta: number): void;
}

export interface ViewAnchor {
  /** Запись с читаемым текстом или ближайшая к верхнему краю окна. */
  key: string;
  /** Её строка ленты: без неё положение восстанавливается по высотам. */
  row: string;
  /** Видимый абзац или сама запись. При перемонтаже остаётся отступ от её начала. */
  node: HTMLElement;
  inset: number;
  /** Координата внутри ленты. Прокрутка её не меняет, вставка выше — меняет. */
  offset: number;
}

/**
 * Идущий хвост, который окно не показывает: последняя строка с живым блоком.
 * Пока владелец читает выше, её высота растёт, а замеров нет: без отдельного
 * замера низ ленты занижается и отъезжает при каждом приезде к нему.
 * Возвращает ключ строки, которую нужно мерить отдельно, или null.
 */
export function liveTailKey(
  rows: ReadonlyArray<{ key: string; live: boolean }>,
  start: number,
  end: number
): string | null {
  if (rows.length === 0) return null;
  const tail = rows[rows.length - 1]!;
  if (!tail.live) return null;
  const at = rows.length - 1;
  if (at >= start && at < end) return null;
  return tail.key;
}

export function viewAnchor(el: HTMLElement): ViewAnchor | null {
  const { top: edge, bottom } = el.getBoundingClientRect();
  let best: HTMLElement | null = null;
  let row: HTMLElement | null = null;
  for (const node of el.querySelectorAll<HTMLElement>('[data-key]')) {
    // Скрытый замер идущего хвоста не держит читаемую строку: он не на экране.
    if (node.closest('.tail-measure')) continue;
    if (best && !best.contains(node)) break;
    // Подпись дня стоит над старшей страницей, а не держит то, что под ней.
    if (node.dataset.key?.startsWith('day:') || node.getBoundingClientRect().bottom <= edge) continue;
    best = node;
    row ??= node;
  }
  if (!best || !row) return null;
  // Верх окна может пересекать сворачивающийся шаг. Держим видимый
  // абзац того же ответа, даже если его запись начинается ниже шага.
  for (let entry: Element | null = best; entry && row.contains(entry); entry = entry.nextElementSibling) {
    const start = entry.getBoundingClientRect().top;
    if (start >= bottom) break;
    const key = entry.getAttribute('data-key');
    if (!key) continue;
    for (const node of entry.querySelectorAll<HTMLElement>(':scope > .text.prose p')) {
      const rect = node.getBoundingClientRect();
      if (rect.top >= bottom) break;
      if (rect.bottom <= edge) continue;
      return { key, row: row.dataset.key ?? '', node, inset: rect.top - start, offset: rect.top - edge + el.scrollTop };
    }
  }
  const offset = best.getBoundingClientRect().top - edge + el.scrollTop;
  return { key: best.dataset.key ?? '', row: row.dataset.key ?? '', node: best, inset: 0, offset };
}

export function captureAnchor(ix: HeightIndex, keys: string[], scrollTop: number): Anchor | null {
  if (keys.length === 0) return null;
  let index = Math.min(keys.length - 1, Math.max(0, ix.indexAt(Math.max(0, scrollTop))));
  while (index < keys.length - 1 && keys[index]?.startsWith('day:')) index += 1;
  const key = keys[index];
  if (!key) return null;
  return { key, offsetWithin: scrollTop - ix.offset(index) };
}

export function restoreAnchor(ix: HeightIndex, keys: string[], anchor: Anchor): number {
  const index = keys.indexOf(anchor.key);
  if (index < 0) return 0;
  return ix.offset(index) + anchor.offsetWithin;
}
