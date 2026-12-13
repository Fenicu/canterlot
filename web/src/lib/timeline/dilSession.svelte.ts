import { SvelteMap, SvelteSet } from 'svelte/reactivity';
import type { DilStateDeclaration, DilTemplate } from '#lib/render/dil/types.js';
import { DIL_LIMITS } from '#lib/render/dil/types.js';

/**
 * Локальное состояние интерактивной карточки DIL одного открытого разговора.
 * Живёт в экземпляре ChatScreen (не в строке ленты): переживает виртуализацию
 * и прокрутку, но умирает вместе с экраном. Ключ записи — разговор, блок,
 * позиция и точное содержимое карточки; смена источника той же длины даёт
 * другой ключ, поэтому чужие значения молча не переносятся.
 */
export interface DilAppendRequest {
  readonly cardKey: string;
  readonly preview: string;
}

/** Привязка конкретного редактора этого разговора; регистрирует только Composer. */
export interface DilAppendBinding {
  readonly conversationId: string;
  appendSuggestion(request: DilAppendRequest): boolean;
}

/** Управления, которые карточка пробрасывает в дерево узлов. */
export interface DilControls {
  readonly interactive: boolean;
  onField(name: string, value: string): void;
  onShowPreview(template: DilTemplate): void;
}

const MAX_ENTRIES = 32;

interface DilEntry {
  readonly declared: ReadonlySet<string>;
  readonly values: SvelteMap<string, string>;
  preview: { readonly text: string; readonly values: ReadonlyMap<string, string> } | null;
  appended: boolean;
}

function sameValues(a: ReadonlyMap<string, string>, b: ReadonlyMap<string, string>): boolean {
  if (a.size !== b.size) return false;
  for (const [name, value] of a) {
    if (b.get(name) !== value) return false;
  }
  return true;
}

export class DilSession {
  readonly conversationId: string;
  /** Счётчик изменений: производные карточки перечитывают значения по нему. */
  version = $state(0);
  readonly #entries = new SvelteMap<string, DilEntry>();
  readonly #bindings: DilAppendBinding[] = [];

  constructor(conversationId: string) {
    this.conversationId = conversationId;
  }

  /** Точный ключ карточки: экземпляр беседы, блок, позиция и содержимое. */
  keyFor(blockId: string, start: number, source: string): string {
    return `${this.conversationId}\u0000${blockId}\u0000${start}\u0000${source}`;
  }

  /** Создаёт запись при первом показе; существующую только освежает в порядке LRU. */
  ensure(key: string, declarations: readonly DilStateDeclaration[]): void {
    const existing = this.#entries.get(key);
    if (existing) {
      this.#entries.delete(key);
      this.#entries.set(key, existing);
      return;
    }
    this.#entries.set(key, {
      declared: new SvelteSet(declarations.map((declaration) => declaration.name)),
      values: new SvelteMap(),
      preview: null,
      appended: false
    });
    while (this.#entries.size > MAX_ENTRIES) {
      const oldest = this.#entries.keys().next().value;
      if (oldest === undefined) break;
      this.#entries.delete(oldest);
    }
    this.version += 1;
  }

  /** Значения карточки: объявленные по умолчанию, поверх — локальные правки. */
  values(key: string, declarations: readonly DilStateDeclaration[]): ReadonlyMap<string, string> {
    void this.version;
    const entry = this.#entries.get(key);
    const merged = new SvelteMap<string, string>();
    for (const declaration of declarations) {
      merged.set(declaration.name, entry?.values.get(declaration.name) ?? declaration.initial);
    }
    return merged;
  }

  setValue(key: string, name: string, value: string): void {
    const entry = this.#entries.get(key);
    if (!entry || !entry.declared.has(name)) return;
    if (value.length > DIL_LIMITS.maxFieldChars) return;
    if (entry.values.get(name) === value) return;
    entry.values.set(name, value);
    entry.appended = false;
    this.version += 1;
  }

  /** Показывает предпросмотр: снимок значений рядом с текстом, чтобы правка его аннулировала. */
  showPreview(key: string, values: ReadonlyMap<string, string>, text: string): void {
    const entry = this.#entries.get(key);
    if (!entry) return;
    entry.preview = { text, values: new SvelteMap(values) };
    entry.appended = false;
    this.version += 1;
  }

  /** Предпросмотр действителен, только пока значения в точности те, что при снимке. */
  activePreview(key: string, values: ReadonlyMap<string, string>): string | null {
    void this.version;
    const entry = this.#entries.get(key);
    if (!entry?.preview) return null;
    return sameValues(entry.preview.values, values) ? entry.preview.text : null;
  }

  preview(key: string): string | null {
    void this.version;
    return this.#entries.get(key)?.preview?.text ?? null;
  }

  appended(key: string): boolean {
    void this.version;
    return this.#entries.get(key)?.appended ?? false;
  }

  /**
   * Явное присоединение к черновику этого разговора. Предпросмотр сверяется
   * заново, привязка обязана принадлежать тому же разговору; успех сжигает
   * снимок, поэтому повторное нажатие дубля не создаст.
   */
  append(key: string, values: ReadonlyMap<string, string>): boolean {
    const entry = this.#entries.get(key);
    const binding = this.#bindings.at(-1) ?? null;
    const text = this.activePreview(key, values);
    if (!entry || !binding || binding.conversationId !== this.conversationId || text === null) {
      return false;
    }
    if (!binding.appendSuggestion({ cardKey: key, preview: text })) return false;
    entry.preview = null;
    entry.appended = true;
    this.version += 1;
    return true;
  }

  /** Редактор этого разговора становится действующим; снятие убирает только свою запись. */
  registerBinding(binding: DilAppendBinding): () => void {
    this.#bindings.push(binding);
    return () => {
      const at = this.#bindings.indexOf(binding);
      if (at >= 0) this.#bindings.splice(at, 1);
    };
  }

  /** Закрытие разговора, выход, откат экрана: локальные значения умирают здесь. */
  clear(): void {
    this.#entries.clear();
    this.#bindings.length = 0;
    this.version += 1;
  }

  get size(): number {
    return this.#entries.size;
  }
}
