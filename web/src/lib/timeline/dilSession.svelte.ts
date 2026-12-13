import { untrack } from 'svelte';
import { SvelteMap, SvelteSet } from 'svelte/reactivity';
import type { DilStateDeclaration, DilTemplate } from '#lib/render/dil/types.js';
import { DIL_LIMITS } from '#lib/render/dil/types.js';

/**
 * Локальное состояние интерактивной карточки DIL одного открытого разговора.
 * Живёт в экземпляре ChatScreen (не в строке ленты): переживает виртуализацию
 * и прокрутку, но умирает вместе с экраном. Ключ записи — разговор, блок,
 * позиция и точное содержимое карточки; замена источника в той же позиции
 * отзываемо вытесняет прежнюю запись, поэтому A→B→A не воскрешает правки.
 */
export interface DilAppendRequest {
  readonly cardKey: string;
  readonly preview: string;
  /** Непрозрачный штамп черновика в момент предпросмотра (ревизия, текст, вложения). */
  readonly token: string;
}

/**
 * Привязка конкретного редактора этого разговора; регистрирует только Composer.
 * `capture` снимает штамп адресата в момент показа предпросмотра: без него
 * (или без действующего редактора) предпросмотр остаётся только для чтения,
 * а поздняя регистрация редактора согласие задним числом не создаёт.
 */
export interface DilAppendBinding {
  readonly conversationId: string;
  capture(): string | null;
  /** Жив ли штамп прямо сейчас: превью без этого не считается пригодным к добавлению. */
  tokenCurrent?(token: string): boolean;
  /** Реактивное поколение адресата: чтение здесь подписывает карточку на изменения черновика. */
  generation?(): number;
  appendSuggestion(request: DilAppendRequest): boolean;
}

/** Управления, которые карточка пробрасывает в дерево узлов. */
export interface DilControls {
  readonly interactive: boolean;
  /** Объявленные пары «переменная → её setter»: конкретный узел редактируем,
   * только если его собственный onChange называет setter именно его переменной. */
  readonly setters: ReadonlyMap<string, string>;
  onField(name: string, value: string): void;
  onShowPreview(template: DilTemplate): void;
}

const MAX_ENTRIES = 32;

interface DilPreview {
  readonly text: string;
  /** Редактор и штамп черновика, захваченные в момент показа; null — только чтение. */
  readonly binding: DilAppendBinding | null;
  readonly token: string | null;
}

interface DilEntry {
  readonly declared: ReadonlySet<string>;
  readonly values: SvelteMap<string, string>;
  preview: DilPreview | null;
  appended: boolean;
}

/** Позиция карточки в блоке без содержимого: по ней видна смена источника. */
function slotOf(key: string): string {
  const parts = key.split('\u0000');
  return parts.slice(0, 3).join('\u0000');
}

export class DilSession {
  readonly conversationId: string;
  /** Счётчик изменений: производные карточки перечитывают значения по нему. */
  version = $state(0);
  readonly #entries = new SvelteMap<string, DilEntry>();
  /** Какая запись ключа сейчас привязана к позиции каждого блока. */
  readonly #slots = new SvelteMap<string, string>();
  readonly #bindings: DilAppendBinding[] = [];

  constructor(conversationId: string) {
    this.conversationId = conversationId;
  }

  /** Точный ключ карточки: экземпляр беседы, блок, позиция и содержимое. */
  keyFor(blockId: string, start: number, source: string): string {
    return `${this.conversationId}\u0000${blockId}\u0000${start}\u0000${source}`;
  }

  /**
   * Отмечает, какой источник сейчас занимает позицию карточки, ничего не выделяя.
   * Другой источник в той же позиции вытесняет прежнюю запись безвозвратно.
   * Вызов из эффекта показа: чтение карт здесь не подписывает эффект на сеанс.
   */
  noteSlot(key: string): void {
    untrack(() => {
      const slot = slotOf(key);
      const previous = this.#slots.get(slot);
      if (previous === key) return;
      if (previous !== undefined) {
        this.#slots.delete(slot);
        this.#entries.delete(previous);
        this.version += 1;
      }
      // Позиция без удержанной записи не запоминается: сотни просмотренных
      // статичных карточек не должны раздувать сеанс полным исходным текстом.
      if (this.#entries.has(key)) this.#slots.set(slot, key);
    });
  }

  /** Запись создаётся только при первой правке или предпросмотре, не при показе. */
  ensure(key: string, declarations: readonly DilStateDeclaration[]): DilEntry {
    return this.#allocate(key, declarations);
  }

  #allocate(key: string, declarations: readonly DilStateDeclaration[]): DilEntry {
    const slot = slotOf(key);
    const previous = this.#slots.get(slot);
    if (previous !== undefined && previous !== key) {
      this.#entries.delete(previous);
      this.version += 1;
    }
    this.#slots.set(slot, key);
    const existing = this.#entries.get(key);
    if (existing) {
      this.#entries.delete(key);
      this.#entries.set(key, existing);
      return existing;
    }
    const entry: DilEntry = {
      declared: new SvelteSet(declarations.map((declaration) => declaration.name)),
      values: new SvelteMap(),
      preview: null,
      appended: false
    };
    this.#entries.set(key, entry);
    this.#evictOverflow(key);
    this.version += 1;
    return entry;
  }

  /** Значения карточки: объявленные по умолчанию, поверх — локальные правки.
   * Запись чужого источника в этой позиции не читается даже до её отзыва. */
  values(key: string, declarations: readonly DilStateDeclaration[]): ReadonlyMap<string, string> {
    void this.version;
    const slotKey = untrack(() => this.#slots.get(slotOf(key)));
    const entry = slotKey === undefined || slotKey === key ? this.#entries.get(key) : undefined;
    const merged = new SvelteMap<string, string>();
    for (const declaration of declarations) {
      merged.set(declaration.name, entry?.values.get(declaration.name) ?? declaration.initial);
    }
    return merged;
  }

  setValue(key: string, name: string, value: string, declarations: readonly DilStateDeclaration[]): void {
    const declared = declarations.some((declaration) => declaration.name === name);
    if (!declared) return;
    if (value.length > DIL_LIMITS.maxFieldChars) return;
    const slotKey = untrack(() => this.#slots.get(slotOf(key)));
    const current = slotKey === undefined || slotKey === key ? this.#entries.get(key) : undefined;
    const entry = current ?? this.#allocate(key, declarations);
    if (!entry.declared.has(name)) return;
    if (entry.values.get(name) === value) return;
    entry.values.set(name, value);
    // Правка безвозвратно гасит предпросмотр: возврат к прежнему значению согласие не воскрешает.
    entry.preview = null;
    entry.appended = false;
    this.version += 1;
  }

  /**
   * Показывает предпросмотр и захватывает действующего редактора со штампом
   * черновика. Без редактора или без штампа текст остаётся только для чтения.
   */
  showPreview(key: string, text: string, declarations: readonly DilStateDeclaration[]): void {
    const slotKey = untrack(() => this.#slots.get(slotOf(key)));
    const current = slotKey === undefined || slotKey === key ? this.#entries.get(key) : undefined;
    const entry = current ?? this.#allocate(key, declarations);
    const binding = this.#bindings.at(-1) ?? null;
    const usable = binding !== null && binding.conversationId === this.conversationId;
    const token = usable ? binding.capture() : null;
    entry.preview = { text, binding: usable ? binding : null, token };
    entry.appended = false;
    this.version += 1;
  }

  /** Неуспешная сборка текста гасит и прежний предпросмотр: действовать можно только по новому. */
  clearPreview(key: string): void {
    const entry = this.#entries.get(key);
    if (!entry || entry.preview === null) return;
    entry.preview = null;
    this.version += 1;
  }

  /**
   * Действующий предпросмотр. `appendable` — захваченный редактор всё ещё
   * действующий и штамп черновика актуален прямо сейчас; `stale` — редактор был,
   * но адресат изменился после показа и нужно новое согласие.
   */
  activePreview(key: string): { readonly text: string; readonly appendable: boolean; readonly stale: boolean } | null {
    void this.version;
    const entry = this.#entries.get(key);
    if (!entry?.preview) return null;
    const { text, binding, token } = entry.preview;
    // Чтение поколения подписывает карточку на правки адресата: устаревание видно сразу.
    binding?.generation?.();
    const activeBinding =
      binding !== null &&
      binding.conversationId === this.conversationId &&
      this.#bindings.at(-1) === binding;
    const tokenStale = binding !== null && token !== null && activeBinding && binding.tokenCurrent?.(token) === false;
    const appendable = activeBinding && token !== null && !tokenStale;
    return { text, appendable, stale: tokenStale };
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
   * Явное присоединение к черновику. Используется только редактор, захваченный
   * в момент предпросмотра, и только пока он действующий; штамп черновика
   * перепроверяет сам редактор. Успех сжигает предпросмотр.
   */
  append(key: string): boolean {
    const entry = this.#entries.get(key);
    const preview = entry?.preview ?? null;
    if (!entry || !preview || !preview.binding || preview.token === null) return false;
    if (this.#bindings.at(-1) !== preview.binding) return false;
    if (preview.binding.conversationId !== this.conversationId) return false;
    if (preview.binding.tokenCurrent?.(preview.token) === false) return false;
    if (!preview.binding.appendSuggestion({ cardKey: key, preview: preview.text, token: preview.token })) {
      return false;
    }
    entry.preview = null;
    entry.appended = true;
    this.version += 1;
    return true;
  }

  /**
   * Редактор этого разговора становится действующим. Предпросмотры, захваченные
   * прежним редактором, при этом гаснут: согласие давалось конкретному полю ввода.
   */
  registerBinding(binding: DilAppendBinding): () => void {
    this.#bindings.push(binding);
    this.#clearPreviews((preview) => preview.binding !== binding);
    return () => {
      const at = this.#bindings.indexOf(binding);
      if (at >= 0) this.#bindings.splice(at, 1);
      this.#clearPreviews((preview) => preview.binding === binding);
    };
  }

  /**
   * Сверка с текущим разбором блока: удержанные записи, которых в разборе больше
   * нет (карточка исчезла или переехала), отзываются сразу — включая предпросмотры.
   */
  reconcileBlock(blockId: string, currentKeys: ReadonlySet<string>): void {
    untrack(() => {
      const prefix = `${this.conversationId}\u0000${blockId}\u0000`;
      let changed = false;
      for (const key of [...this.#entries.keys()]) {
        if (key.startsWith(prefix) && !currentKeys.has(key)) {
          this.#entries.delete(key);
          changed = true;
        }
      }
      for (const [slot, key] of [...this.#slots.entries()]) {
        if (key.startsWith(prefix) && !currentKeys.has(key)) {
          this.#slots.delete(slot);
          changed = true;
        }
      }
      if (changed) this.version += 1;
    });
  }

  /** Число удержанных позиций: не больше числа записей, а не просмотренных карточек. */
  get slotSize(): number {
    return this.#slots.size;
  }

  /** Откат, потеря доверия или уход блока из ленты: записи блока отзываются все. */
  revokeBlock(blockId: string): void {
    const prefix = `${this.conversationId}\u0000${blockId}\u0000`;
    let changed = false;
    for (const key of [...this.#entries.keys()]) {
      if (key.startsWith(prefix)) {
        this.#entries.delete(key);
        changed = true;
      }
    }
    for (const [slot, key] of [...this.#slots.entries()]) {
      if (slot.startsWith(prefix) || key.startsWith(prefix)) {
        this.#slots.delete(slot);
        changed = true;
      }
    }
    if (changed) this.version += 1;
  }

  /** Закрытие разговора, выход, откат экрана: локальные значения умирают здесь. */
  clear(): void {
    this.#entries.clear();
    this.#slots.clear();
    this.#bindings.length = 0;
    this.version += 1;
  }

  get size(): number {
    return this.#entries.size;
  }

  #clearPreviews(matches: (preview: DilPreview) => boolean): void {
    // Регистрация идёт из эффекта композера: чтение записей здесь не должно
    // подписывать эффект на изменения сеанса, иначе он сам себя перезапустит.
    untrack(() => {
      let changed = false;
      for (const entry of this.#entries.values()) {
        if (entry.preview !== null && matches(entry.preview)) {
          entry.preview = null;
          changed = true;
        }
      }
      if (changed) this.version += 1;
    });
  }

  #evictOverflow(keepKey: string): void {
    while (this.#entries.size > MAX_ENTRIES) {
      // Сначала вытесняются записи без правок и предпросмотра, затем — самые давние;
      // только что созданная запись не вытесняется в момент своего появления.
      let victim: string | undefined;
      let oldestEdited: string | undefined;
      for (const [key, entry] of this.#entries) {
        if (key === keepKey) continue;
        if (victim === undefined && entry.values.size === 0 && entry.preview === null) victim = key;
        if (oldestEdited === undefined) oldestEdited = key;
        if (victim !== undefined) break;
      }
      const gone = victim ?? oldestEdited;
      if (gone === undefined) break;
      this.#entries.delete(gone);
      if (this.#slots.get(slotOf(gone)) === gone) this.#slots.delete(slotOf(gone));
    }
  }
}
