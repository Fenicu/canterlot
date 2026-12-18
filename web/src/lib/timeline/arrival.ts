import { getContext, setContext } from 'svelte';
import type { TimelineEntry } from '#lib/stores/timeline.js';

/** Источник живого свидетельства: номера записей, впервые пришедших событиями при открытом разговоре. */
export interface LiveArrivalSource {
  readonly liveArrivalSerial?: number;
  liveArrivalFor?(key: string): number;
  liveTouchedFor?(key: string): boolean;
}

const KEY = Symbol('canterlot-live-arrival');

/**
 * Живое появление в открытом разговоре. Запись считается новой, только если событие
 * создало её уже после монтирования ленты и при видимой вкладке; история, снимки,
 * возврат в чат и строки из окна виртуализации входят сразу. Каждый эффект берёт
 * свидетельство один раз по своему ключу, поэтому смена состояния, пересборка и
 * повторное монтирование его не переигрывают. После каждого живого обновления лента
 * закрывает волну: невидимые тогда строки не оживают позже при раскрытии или прокрутке.
 */
export class LiveArrival {
  #baseline: number;
  #seen = new Set<string>();

  constructor(readonly source: LiveArrivalSource) {
    this.#baseline = source.liveArrivalSerial ?? 0;
  }

  /** Волна живых событий разошлась по DOM (или вкладка ушла в фон): старые свидетельства истекают. */
  freeze(): void {
    this.#baseline = Math.max(this.#baseline, this.source.liveArrivalSerial ?? 0);
    this.#seen.clear();
  }

  #freshKey(key: string): boolean {
    const serial = this.source.liveArrivalFor?.(key) ?? 0;
    return serial > this.#baseline;
  }

  freshBlock(blockId: string): boolean {
    return this.#freshKey(`block:${blockId}`);
  }

  freshInput(inputKey: string): boolean {
    return this.#freshKey(`input:${inputKey}`);
  }

  touchedBlock(blockId: string): boolean {
    return this.source.liveTouchedFor?.(`block:${blockId}`) ?? false;
  }

  touchedInput(inputKey: string): boolean {
    return this.source.liveTouchedFor?.(`input:${inputKey}`) ?? false;
  }

  take(key: string, fresh: boolean | (() => boolean)): boolean {
    if (this.#seen.has(key)) return false;
    this.#seen.add(key);
    if (typeof document !== 'undefined' && document.hidden) return false;
    return typeof fresh === 'function' ? fresh() : fresh;
  }

  claimKey(key: string, blockId?: string, fresh?: () => boolean): boolean {
    return this.take(key, fresh ?? (() => blockId === undefined || this.freshBlock(blockId)));
  }

  claimText(blockId: string): boolean {
    return this.take(`text:${blockId}`, () => this.freshBlock(blockId));
  }

  claimEnter(blockId: string): boolean {
    return this.take(`enter:${blockId}`, () => this.freshBlock(blockId));
  }

  claimGroup(key: string, entries: ReadonlyArray<TimelineEntry>): boolean {
    return this.take(`group:${key}`, () =>
      entries.some((entry) => entry.kind === 'block' && this.freshBlock(entry.block.id))
    );
  }

  claimSystemInput(inputKey: string): boolean {
    return this.take(`bubble:input:${inputKey}`, () => this.freshInput(inputKey));
  }
}

export function provideLiveArrival(source: LiveArrivalSource): LiveArrival {
  const arrival = new LiveArrival(source);
  setContext(KEY, arrival);
  return arrival;
}

/** Вне ленты (отдельный компонент в тесте) живого свидетельства нет: всё стоит сразу. */
export function liveArrival(): LiveArrival | null {
  return getContext<LiveArrival | undefined>(KEY) ?? null;
}
