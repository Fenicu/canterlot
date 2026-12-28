import { SvelteMap, SvelteSet } from "svelte/reactivity";
import type { components } from "#lib/api/generated/openapi.js";
import type {
  AppliedEvent,
  RangeResult,
  ScopeApplier,
  ScopeStatus,
} from "#lib/sync/scope.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import type { HubEvent } from "#lib/sync/wire.js";
import type { BookmarkChange } from "#lib/bookmarks/model.js";
import { accountOf, limitKey, limitPairs, type LimitWindow, type ProviderLimits, type ProviderStatus, type WindowForecast } from "./limits";
import { PlanModel, type PlanTask } from "./plan.svelte";

/**
 * Прогноз из события `limits_changed`: поле, если хаб его прислал; иначе прежний прогноз,
 * пока окно то же (тот же сброс), — до следующего снимка он верен приблизительно.
 */
function eventForecast(
  payload: { resets_at: string | null },
  previous: LimitWindow | null | undefined,
): WindowForecast | null {
  if ("forecast" in payload) return (payload as { forecast?: WindowForecast | null }).forecast ?? null;
  return previous && previous.resets_at === payload.resets_at ? (previous.forecast ?? null) : null;
}

export interface ListActivity {
  state:
    | "idle"
    | "working"
    | "waiting_for_user"
    | "stalled"
    | "quota_paused"
    | "failed"
    | "stopped";
  evidence?: unknown;
  since?: string;
}

export interface GroupPin {
  group_id: string;
  pinned_at: string;
}

export interface ListRow {
  id: string;
  title: string;
  title_source: string;
  color: string | null;
  pinned: boolean;
  archived: boolean;
  /** Сессия принята родителем: архив скрывает её до срока хранения. */
  accepted?: boolean;
  /** Сессия в корзине владельца; время окончательной уборки. */
  trashed_at?: string | null;
  groups: string[];
  group_pins: GroupPin[];
  parent_id: string | null;
  /** Родитель боковой копии: сама копия скрытый читатель, её не выбирают целью расписания. */
  side_of?: string | null;
  spawn_depth: number;
  machine: { id: string; name: string };
  harness: { id: string; title: string; provider: string };
  workdir: string;
  created_at: string;
  model: string;
  /** Конкретная модель за псевдонимом `model`; `null` — хаб её ещё не знает. */
  model_resolved?: string | null;
  effort: string;
  permission_mode: string;
  activity: ListActivity;
  /** Незавершённые задачи на месте этого разговора; `undefined` у старого хаба. */
  jobs?: components["schemas"]["SessionJobsView"];
  unread_count: number;
  queue: { queued: number; pause_reasons: unknown[]; hold_reasons: unknown[] };
  crunch: { enabled: boolean };
  last_activity_at: string | null;
  /** До этого времени сессия отложена владельцем; срок в прошлом значит «вернулась». */
  snoozed_until?: string | null;
  /** Владелец выключил пуши сессии и её делегатов. */
  notifications_muted?: boolean;
  /** Сумма ходов без ожидания владельца; у живой сессии — вместе с текущим ходом. */
  working_ms?: number;
  /** Решение маршрута, выбравшее исполнителя; `null` — запуск без маршрута. */
  routing?: unknown;
  /** Начало последнего ответа агента без разметки; `null` — ответа ещё нет. */
  preview?: string | null;
  /** Назначенная публичная подписка OpenCode Go; пусто у прежнего пути. */
  go_account?: string | null;
  /** Воркер уже подтвердил старт назначенной подписки. */
  go_confirmed?: boolean;
}

export interface GroupCount {
  id: string;
  count: number;
}

export interface Counts {
  all: number;
  pinned: number;
  archived: number;
  trashed: number;
  groups: GroupCount[];
}

export type ListFilter = "all" | "pinned" | "archived" | { group: string };

type PageFilter = ListFilter | { children: string };

function inFilter(item: ListRow, filter: PageFilter): boolean {
  if (item.trashed_at) return false;
  if (typeof filter === "object" && "children" in filter)
    return item.parent_id === filter.children && !item.side_of && item.harness.id !== "cloud";
  if (filter === "archived") return item.archived && !item.accepted;
  if (item.archived) return false;
  if (filter === "pinned") return item.pinned;
  return filter === "all" || item.groups.includes(filter.group);
}

type ReadPage = (filter: string, cursor?: string) => Promise<{
  items: ListRow[];
  next_cursor?: string | null;
}>;

export type PresetSummary = components["schemas"]["PresetSummary"];

export interface ListGroup {
  id: string;
  name: string;
  position: number;
  /** Значок из набора групп; `null` — папка. */
  icon?: string | null;
  created_at: string;
}

export interface ListSnapshot {
  counts: Counts;
  groups: ListGroup[];
  items: ListRow[];
  limits: ProviderLimits[];
  truncated: boolean;
  presets: PresetSummary[];
  /** Задачи планов оркестраторов: снимок заменяет набор целиком. */
  plan_tasks?: PlanTask[];
  /** Открытые карточки облачных окон из служебного разговора: сам разговор в списке не показан. */
  cloud_cards?: components["schemas"]["RequestView"][];
}

const ATTRIBUTES = [
  "title",
  "title_source",
  "color",
  "pinned",
  "archived",
  "accepted",
  "trashed",
  "trashed_at",
  "notifications_muted",
  "groups",
  "group_pins",
  "parent_id",
  "spawn_depth",
  "machine",
  "harness",
  "workdir",
  "created_at",
] as const;

export type LimitPair = { provider: string; account: string };
export type LimitsHistoryChange =
  | { kind: "snapshot" }
  | { kind: "invalidated"; pair: LimitPair }
  | { kind: "ready"; pair: LimitPair }
  | { kind: "providers"; accepts: (pair: { provider: string; account?: string | null }) => boolean };

export class ListStore {
  readonly items = new SvelteMap<string, ListRow>();
  /** Сессии, удалённые на глазах у этого клиента: поиск и экраны держат их копии. */
  readonly deleted = new SvelteSet<string>();
  /** Планы оркестраторов: задачи и их ревизии. */
  readonly plan = new PlanModel();
  groups = $state<ListSnapshot["groups"]>([]);
  counts = $state<Counts>({ all: 0, pinned: 0, archived: 0, trashed: 0, groups: [] });
  limits = $state<ProviderLimits[]>([]);
  /** Последний статус каждого провайдера по событиям, в том числе ещё не попавшего в полосу. */
  providerStatus: Record<string, ProviderStatus> = {};
  presets = $state<PresetSummary[]>([]);
  /** Согласие на подсказки Pi, Codex и OpenCode по харнессу: приходит из области владельца. */
  suggestionConsent = $state<Record<string, { enabled: boolean; revision: number }>>({});
  /** Открытые карточки облачных окон: у служебного разговора нет своей ленты, баннер берёт их отсюда. */
  cloudCards = $state<components["schemas"]["RequestView"][]>([]);
  /** Ревизия политики маршрутизации по событию: редактор и подписи маршрута перечитывают её. */
  routingRevision = $state<number | null>(null);
  truncated = $state(false);
  snapshotRevision = $state(0);
  #pageCursors = new SvelteMap<string, string | null>();
  #pendingPages = new SvelteSet<Map<string, HubEvent>>();
  unknownKinds = $state(0);

  #sub: { release(): void; resync(quiet?: boolean): void; readonly status: ScopeStatus } | null = null;
  #onDeleted: ((id: string) => void)[] = [];
  #onBookmark: ((change: BookmarkChange) => void)[] = [];
  #onSnippet: ((payload: { snippet: unknown; deleted: boolean }) => void)[] = [];
  #onSuggestionConsent: ((change: { harness: string; enabled: boolean; revision: number }) => void)[] = [];
  #onLimitsProviders: (() => void)[] = [];
  #onLimitsHistory = new SvelteSet<(change: LimitsHistoryChange) => void>();
  #limitsEpoch = 0;
  #limitReloadQueue = new SvelteMap<string, { provider: string; account: string }>();
  #limitReloadScheduled = false;
  #limitKeyVersions = new SvelteMap<string, number>();
  #authoritativeLimitKeys = new SvelteSet<string>();
  #removedLimitKeys = new SvelteSet<string>();
  #providerStatusVersions = new SvelteMap<string, number>();

  constructor(
    private deps: {
      api: {
        snapshot(): Promise<{ cursor: string; data: ListSnapshot }>;
        events(after: string, limit: number): Promise<RangeResult>;
      };
      connection: ConnectionManager;
      /** Перечитать авторитетную пару после инвалидации; без него старые события работают как раньше. */
      reloadLimits?: (provider: string, account: string) => Promise<ProviderLimits[]>;
    },
  ) {}

  get status(): ScopeStatus {
    return this.#sub?.status ?? "idle";
  }

  get applier(): ScopeApplier {
    return {
      loadSnapshot: async () => {
        const snap = await this.deps.api.snapshot();
        return { cursor: snap.cursor, data: snap.data };
      },
      applySnapshot: (data) => this.#applySnapshot(data as ListSnapshot),
      applyEvents: (batch) => {
        for (const item of batch) this.#apply(item.event);
      },
      fetchRange: (after, limit) => this.deps.api.events(after, limit),
    };
  }

  open(): void {
    if (!this.#sub)
      this.#sub = this.deps.connection.subscribe("conversations", this.applier);
  }

  onDeleted(fn: (id: string) => void): () => void {
    this.#onDeleted.push(fn);
    return () => {
      this.#onDeleted = this.#onDeleted.filter((item) => item !== fn);
    };
  }

  /** Закладка меняется в области списка: открытые чаты и экран избранного читают одно событие. */
  onBookmark(fn: (change: BookmarkChange) => void): () => void {
    this.#onBookmark.push(fn);
    return () => {
      this.#onBookmark = this.#onBookmark.filter((item) => item !== fn);
    };
  }

  /** Заготовки приходят в области списка, но живут в отдельном хранилище PWA. */
  onSnippet(fn: (payload: { snippet: unknown; deleted: boolean }) => void): () => void {
    this.#onSnippet.push(fn);
    return () => {
      this.#onSnippet = this.#onSnippet.filter((item) => item !== fn);
    };
  }

  /** Согласие на подсказки меняется в области владельца: открытые чаты снимают живое предложение. */
  onSuggestionConsent(
    fn: (change: { harness: string; enabled: boolean; revision: number }) => void,
  ): () => void {
    this.#onSuggestionConsent.push(fn);
    return () => {
      this.#onSuggestionConsent = this.#onSuggestionConsent.filter((item) => item !== fn);
    };
  }

  /** Каталог предложенных подписок изменился: экран источников лимитов перечитывает снимок. */
  onLimitsProvidersChanged(fn: () => void): () => void {
    this.#onLimitsProviders.push(fn);
    return () => {
      this.#onLimitsProviders = this.#onLimitsProviders.filter((item) => item !== fn);
    };
  }

  /** История зависит от авторитетных чтений, в том числе когда имя пары осталось прежним. */
  onLimitsHistoryChanged(fn: (change: LimitsHistoryChange) => void): () => void {
    this.#onLimitsHistory.add(fn);
    return () => { this.#onLimitsHistory.delete(fn); };
  }

  #notifyLimitsHistory(change: LimitsHistoryChange): void {
    for (const listener of this.#onLimitsHistory) listener(change);
  }

  #limitKeyVersion(key: string): number {
    return this.#limitKeyVersions.get(key) ?? 0;
  }

  #bumpLimitKey(key: string): void {
    this.#limitKeyVersions.set(key, this.#limitKeyVersion(key) + 1);
  }

  #queueLimitReload(provider: string, account: string): void {
    if (!this.deps.reloadLimits) return;
    this.#limitReloadQueue.set(limitKey(provider, account), { provider, account });
    if (this.#limitReloadScheduled) return;
    this.#limitReloadScheduled = true;
    void Promise.resolve().then(async () => {
      try {
        while (this.#limitReloadQueue.size) {
          const items = [...this.#limitReloadQueue.values()];
          this.#limitReloadQueue.clear();
          await Promise.all(items.map((item) => this.#reloadLimitPair(item.provider, item.account)));
        }
      } finally {
        this.#limitReloadScheduled = false;
        if (this.#limitReloadQueue.size) this.#queueLimitReload(
          this.#limitReloadQueue.values().next().value!.provider,
          this.#limitReloadQueue.values().next().value!.account,
        );
      }
    });
  }

  async #reloadLimitPair(provider: string, account: string): Promise<void> {
    const key = limitKey(provider, account);
    const epoch = this.#limitsEpoch;
    const version = this.#limitKeyVersion(key);
    const statusVersion = this.#providerStatusVersions.get(provider) ?? 0;
    let rows: ProviderLimits[] | null;
    try {
      rows = (await this.deps.reloadLimits?.(provider, account)) ?? [];
    } catch {
      rows = null;
    }
    if (epoch !== this.#limitsEpoch || version !== this.#limitKeyVersion(key)) return;
    const row = limitPairs(rows ?? []).find((item) => item.provider === provider && accountOf(item) === account);
    if (!row && (rows === null || rows.length > 0)) {
      // Ошибка или чужая пара не подтверждает прежние показания.
      this.#markLimitReload(key, "failed");
      return;
    }
    if (!row) {
      // Только пустой ответ означает, что пара больше недоступна.
      const next = this.limits.filter((item) => limitKey(item.provider, item.account) !== key);
      if (next.length !== this.limits.length) this.limits = next;
      if (provider === "opencode") this.#removedLimitKeys.add(key);
      return;
    }
    const statusChanged = statusVersion !== (this.#providerStatusVersions.get(provider) ?? 0);
    const applied = statusChanged && this.providerStatus[provider]
      ? { ...row, status: this.providerStatus[provider] }
      : row;
    const next = this.limits.slice();
    const index = next.findIndex((item) => limitKey(item.provider, item.account) === key);
    if (index >= 0) next[index] = applied;
    else next.push(applied);
    this.limits = next;
    this.#removedLimitKeys.delete(key);
    if (row.subscription) this.#authoritativeLimitKeys.add(key);
    else this.#authoritativeLimitKeys.delete(key);
    if (!statusChanged && row.status) {
      this.providerStatus = { ...this.providerStatus, [provider]: row.status };
    }
    this.#notifyLimitsHistory({ kind: "ready", pair: { provider, account } });
  }

  #markLimitReload(key: string, pairReload: "pending" | "failed"): void {
    const index = this.limits.findIndex((item) => (item.provider === "opencode" || item.subscription) && limitKey(item.provider, item.account) === key);
    const row = this.limits[index];
    if (!row) return;
    this.limits = this.limits.with(index, { ...row, pairReload });
  }

  #markDeleted(id: string): void {
    this.items.delete(id);
    this.deleted.add(id);
    this.plan.dropOrchestrator(id);
    for (const fn of this.#onDeleted) fn(id);
  }

  #resetPages(): void {
    this.snapshotRevision += 1;
    this.#pageCursors.clear();
    this.#pendingPages.clear();
  }

  close(): void {
    this.#resetPages();
    this.#sub?.release();
    this.#sub = null;
  }

  /**
   * Заново взять снимок: карточка облачного окна живёт вне событий списка.
   * `quiet` — обновление карточки, а не восстановление: бюджет повторных снимков не тратится.
   */
  refresh(quiet = false): void {
    this.#sub?.resync(quiet);
  }

  async search(q: string, filter: ListFilter = "all"): Promise<ListRow[]> {
    const needle = q.trim().toLowerCase();
    return [...this.items.values()].filter((item) =>
      inFilter(item, filter) && (!needle || item.title.toLowerCase().includes(needle)),
    );
  }

  needsPage(filter: PageFilter): boolean {
    if (!this.truncated) return false;
    if (typeof filter === "object" && "children" in filter)
      return this.#pageCursors.get(`children:${filter.children}`) !== null;
    const total = typeof filter === "string"
      ? this.counts[filter]
      : this.counts.groups.find(({ id }) => id === filter.group)?.count ?? 0;
    // Считаем и свёрнутых детей. Размер разделов зависит от раскрытия дерева.
    return [...this.items.values()].filter((item) => inFilter(item, filter)).length < total;
  }

  async loadMore(filter: PageFilter, read: ReadPage): Promise<void> {
    const children = typeof filter === "object" && "children" in filter;
    const key = typeof filter === "string" ? filter
      : children ? `children:${filter.children}` : `group:${filter.group}`;
    const revision = this.snapshotRevision;
    // У снимка есть граница событий, но нет курсора списка. Даже если все
    // 500 строк уже на экране, за три страницы дойдём до первой новой.
    for (let page = 0; page < 3 && this.needsPage(filter); page += 1) {
      const cursor = this.#pageCursors.get(key);
      const updates = new SvelteMap<string, HubEvent>();
      this.#pendingPages.add(updates);
      let result;
      try {
        result = await read(key, cursor ?? undefined);
      } finally {
        this.#pendingPages.delete(updates);
      }
      if (revision !== this.snapshotRevision || cursor !== this.#pageCursors.get(key)) return;
      let added = false;
      for (const row of result.items) {
        // События могли уже удалить, восстановить или скрыть эту сессию.
        if (this.deleted.has(row.id) || this.items.has(row.id) || !inFilter(row, filter)) continue;
        this.items.set(row.id, row);
        for (const kind of ["derived_changed", "session_jobs_changed"]) {
          const event = updates.get(`${kind}:${row.id}`);
          if (event) this.#apply(event);
        }
        added = true;
      }
      if (result.next_cursor || children) this.#pageCursors.set(key, result.next_cursor ?? null);
      else this.#pageCursors.delete(key);
      if (added || !result.next_cursor) return;
    }
  }

  #applySnapshot(data: ListSnapshot): void {
    this.#resetPages();
    // Клиент без связи узнаёт об удалении при сверке: полный снимок больше не содержит строку.
    const fresh = (data.items ?? []).map((item) => item.id);
    const vanished = data.truncated
      ? []
      : [...this.items.keys()].filter((id) => !fresh.includes(id));
    this.items.clear();
    for (const item of data.items ?? []) this.items.set(item.id, item);
    for (const id of vanished) this.#markDeleted(id);
    this.groups = data.groups ?? [];
    this.counts = data.counts ?? this.counts;
    this.limits = limitPairs(data.limits ?? []);
    this.#limitsEpoch += 1;
    this.#limitReloadQueue.clear();
    this.#authoritativeLimitKeys = new SvelteSet(this.limits.flatMap((row) => row.subscription ? [limitKey(row.provider, row.account)] : []));
    this.#removedLimitKeys.clear();
    this.providerStatus = Object.fromEntries(
      this.limits.flatMap((item) => (item.status ? [[item.provider, item.status]] : [])),
    );
    this.presets = data.presets ?? [];
    this.cloudCards = data.cloud_cards ?? [];
    this.truncated = Boolean(data.truncated);
    this.plan.replace((data.plan_tasks ?? []).filter((task) => !this.deleted.has(task.orchestrator_id)));
    this.#notifyLimitsHistory({ kind: "snapshot" });
  }

  #apply(event: HubEvent): void {
    const kind = event.kind as string;
    if (kind === "hidden") return;
    if (kind === "suggestion_consent_changed" && event.kind === "suggestion_consent_changed") {
      const change = event.payload;
      this.suggestionConsent = {
        ...this.suggestionConsent,
        [change.harness]: { enabled: change.enabled, revision: change.revision },
      };
      for (const fn of this.#onSuggestionConsent) fn(change);
      return;
    }
    if (
      kind === "conversation_created" &&
      event.kind === "conversation_created"
    ) {
      this.items.set(event.payload.id, rowFromCreated(event.payload));
      this.counts = event.payload.counts;
      return;
    }
    if (
      kind === "conversation_updated" &&
      event.kind === "conversation_updated"
    ) {
      const p = event.payload;
      const row = this.items.get(p.id);
      if (row) {
        copyAttributes(row, p);
        if ("go_account" in p) row.go_account = p.go_account;
        if ("go_confirmed" in p) row.go_confirmed = !!p.go_confirmed;
        this.items.set(row.id, { ...row });
      } else this.items.set(p.id, rowFromUpdated(p));
      this.counts = p.counts;
      return;
    }
    if (kind === "conversation_deleted" && event.kind === "conversation_deleted") {
      this.#markDeleted(event.payload.id);
      this.counts = event.payload.counts;
      return;
    }
    if (kind === "message_snippet_changed" && event.kind === "message_snippet_changed") {
      for (const fn of this.#onSnippet) fn(event.payload);
      return;
    }
    if (kind === "bookmark_changed" && event.kind === "bookmark_changed") {
      for (const fn of this.#onBookmark) fn(event.payload);
      return;
    }
    if (kind === "session_jobs_changed" && event.kind === "session_jobs_changed") {
      const row = this.items.get(event.payload.conversation_id);
      if (!row) {
        for (const updates of this.#pendingPages) updates.set(`${kind}:${event.payload.conversation_id}`, event);
        return;
      }
      row.jobs = event.payload.jobs;
      this.items.set(row.id, { ...row });
      return;
    }
    if (kind === "derived_changed" && event.kind === "derived_changed") {
      const row = this.items.get(event.payload.conversation_id);
      if (!row) {
        for (const updates of this.#pendingPages) updates.set(`${kind}:${event.payload.conversation_id}`, event);
        return;
      }
      row.activity = event.payload.activity as ListActivity;
      row.unread_count = event.payload.unread_count;
      row.queue = event.payload.queue;
      row.last_activity_at = event.payload.last_activity_at;
      row.working_ms = event.payload.working_ms;
      row.model = event.payload.settings.model;
      row.model_resolved = event.payload.settings.model_resolved ?? null;
      row.effort = event.payload.settings.effort;
      row.permission_mode = event.payload.settings.permission_mode;
      row.crunch = { enabled: event.payload.crunch.enabled };
      // Старый хаб срок «Отложить» не присылает: тогда остаётся прежнее.
      if ("snoozed_until" in event.payload) row.snoozed_until = event.payload.snoozed_until ?? null;
      // Старый хаб превью не присылает: тогда остаётся прежнее.
      if ("preview" in event.payload) row.preview = event.payload.preview ?? null;
      this.items.set(row.id, { ...row });
      return;
    }
    if (kind === "plan_task_changed" && event.kind === "plan_task_changed") {
      const task = event.payload.task;
      // Событие могло прийти позже удаления оркестратора: план удалённой сессии не возвращается.
      if (!this.deleted.has(task.orchestrator_id)) this.plan.apply(task);
      return;
    }
    if (kind === "group_changed" && event.kind === "group_changed") {
      this.groups = event.payload.groups;
      this.counts = event.payload.counts;
      return;
    }
    if (kind === "instruction_preset_changed" && event.kind === "instruction_preset_changed") {
      const preset = event.payload.preset as PresetSummary;
      // Тексты толчка живут только во вкладке «Текст толчка» и читаются запросом.
      if (preset.purpose === "nudge") return;
      const next = this.presets.filter((item) => item.id !== preset.id);
      if (!event.payload.deleted) next.push(preset);
      const rank = (item: PresetSummary): number => item.kind === "clean" ? 0 : item.kind === "owner" ? 1 : 2;
      next.sort((a, b) => rank(a) - rank(b) || a.title.localeCompare(b.title, "ru"));
      this.presets = next;
      return;
    }
    if (kind === "limits_pair_invalidated" && event.kind === "limits_pair_invalidated") {
      const { provider, account } = event.payload;
      const key = limitKey(provider, account);
      this.#bumpLimitKey(key);
      // Событию достаточно имени пары: это может быть переход со старой подписки на именованную.
      if (provider === "opencode") {
        this.#authoritativeLimitKeys.add(key);
        this.#markLimitReload(key, this.deps.reloadLimits ? "pending" : "failed");
      }
      this.#notifyLimitsHistory({ kind: "invalidated", pair: { provider, account } });
      this.#queueLimitReload(provider, account);
      return;
    }
    if (kind === "limits_changed" && event.kind === "limits_changed") {
      const payload = event.payload;
      const next = this.limits.map((item) => ({ ...item }));
      // Строка лимитов — пара (провайдер, учётная запись); событие без записи касается `owner`.
      const key = limitKey(payload.provider, payload.account);
      let provider = next.find((item) => limitKey(item.provider, item.account) === key);
      // Числовая проекция не подтверждает тип пары и статус окна.
      if (provider?.direct || this.#authoritativeLimitKeys.has(key)) return;
      if (!provider) {
        provider = {
          provider: payload.provider,
          ...(payload.account ? { account: payload.account } : {}),
          weekly_reserve_active: false,
          status: this.providerStatus[payload.provider] ?? null,
        };
        next.push(provider);
      }
      const previous =
        payload.window === "five_hour"
          ? provider.five_hour
          : payload.window === "weekly_fable"
            ? provider.weekly_fable
            : payload.window === "monthly"
              ? provider.monthly
              : provider.weekly;
      // Событие без значения сообщает, что пятичасового окна у провайдера нет.
      const window: LimitWindow | null =
        payload.used_permille === null
          ? null
          : {
              used_permille: payload.used_permille,
              resets_at: payload.resets_at,
              observed_at: payload.observed_at,
              forecast: eventForecast(payload, previous),
            };
      if (payload.window === "five_hour") {
        provider.five_hour = window;
        provider.five_hour_absent = window === null;
      } else if (payload.window === "weekly_fable") {
        provider.weekly_fable = window;
      } else if (payload.window === "monthly") {
        provider.monthly = window;
      } else if (window) provider.weekly = window;
      provider.weekly_reserve_active = payload.weekly_reserve_active;
      provider.weekly_reserve_resets_at = payload.weekly_reserve_resets_at;
      if (payload.data_confidence) provider.data_confidence = payload.data_confidence;
      // `null` снимает тариф; старый хаб поле не присылает, тогда остаётся прежний.
      if ('plan' in payload) provider.plan = payload.plan;
      // Дата конца входа меняется и без смены окна: событие лимитов приносит её всегда.
      if ('credential_expires_at' in payload) provider.credential_expires_at = payload.credential_expires_at as string | null;
      // Сбросы лимитов тоже меняются без смены окна.
      if ('credits' in payload) provider.credits = payload.credits as ProviderLimits['credits'];
      // Вход и сбросы по машинам приходят со строкой своей учётной записи.
      if (payload.machine_credentials) provider.machine_credentials = payload.machine_credentials;
      if (payload.machine_credits) provider.machine_credits = payload.machine_credits as ProviderLimits['machine_credits'];
      this.limits = next;
      return;
    }
    if (kind === "provider_status_changed" && event.kind === "provider_status_changed") {
      const { provider, status } = event.payload;
      this.#providerStatusVersions.set(provider, (this.#providerStatusVersions.get(provider) ?? 0) + 1);
      this.providerStatus = { ...this.providerStatus, [provider]: status };
      // Статус приходит и для провайдера, которого нет в полосе: он ждёт его первого окна.
      this.limits = this.limits.map((item) => (item.provider === provider ? { ...item, status } : item));
      return;
    }
    if (kind === "limits_providers_changed" && event.kind === "limits_providers_changed") {
      // Харнесс ушёл из каталога машин: лимиты его учётной записи больше не показываются.
      // Старый хаб не присылает пары и называет только провайдеров.
      const { providers, accounts } = event.payload;
      const offered = accounts ? new SvelteSet(accounts.map((pair) => limitKey(pair.provider, pair.account))) : null;
      const accepts = ({ provider, account }: { provider: string; account?: string | null }) =>
        offered ? offered.has(limitKey(provider, account)) : providers.includes(provider);
      for (const [key, pair] of this.#limitReloadQueue) {
        if (!accepts(pair)) this.#limitReloadQueue.delete(key);
      }
      if (offered) {
        const known = new SvelteSet([
          ...this.limits.map((item) => limitKey(item.provider, item.account)),
          ...this.#limitKeyVersions.keys(),
        ]);
        for (const key of known) {
          if (!offered.has(key)) this.#bumpLimitKey(key);
        }
      }
      const removed = new SvelteSet<string>();
      this.limits = this.limits.filter((item) => {
        const key = limitKey(item.provider, item.account);
        const keep = accepts(item);
        if (!keep) {
          removed.add(key);
          this.#removedLimitKeys.add(key);
          if (offered && this.deps.reloadLimits && item.provider === "opencode") this.#authoritativeLimitKeys.add(key);
        }
        return keep;
      });
      for (const key of removed) this.#bumpLimitKey(key);
      this.#notifyLimitsHistory({ kind: "providers", accepts });
      for (const listener of this.#onLimitsProviders) listener();
      if (accounts) {
        for (const pair of accounts) {
          const key = limitKey(pair.provider, pair.account);
          if (!this.#removedLimitKeys.has(key)) continue;
          this.#removedLimitKeys.delete(key);
          this.#queueLimitReload(pair.provider, pair.account);
        }
      }
      return;
    }
    if (kind === "routing_policy_changed" && event.kind === "routing_policy_changed") {
      this.routingRevision = event.payload.revision ?? (this.routingRevision ?? 0) + 1;
      return;
    }
    this.unknownKinds += 1;
  }
}

function copyAttributes(row: ListRow, payload: Record<string, unknown>): void {
  for (const key of ATTRIBUTES) {
    if (key in payload)
      (row as unknown as Record<string, unknown>)[key] = payload[key];
  }
}

function rowFromCreated(payload: {
  id: string;
  title: string;
  title_source: string;
  color: string | null;
  pinned: boolean;
  archived: boolean;
  accepted?: boolean;
  trashed?: boolean;
  trashed_at?: string | null;
  groups: string[];
  group_pins?: GroupPin[];
  parent_id?: string | null;
  spawn_depth?: number;
  machine: { id: string; name: string };
  harness: { id: string; title: string; provider: string };
  workdir: string;
  created_at: string;
  model: string;
  effort: string;
  permission_mode: string;
  activity: ListActivity;
  unread_count: number;
  queue: ListRow["queue"];
  crunch: { enabled: boolean };
  last_activity_at: string | null;
  go_account?: string | null;
  go_confirmed?: boolean;
}): ListRow {
  return {
    parent_id: null,
    spawn_depth: 0,
    group_pins: [],
    ...payload,
    activity: payload.activity,
  };
}

function rowFromUpdated(payload: {
  id: string;
  title: string;
  title_source: string;
  color: string | null;
  pinned: boolean;
  archived: boolean;
  accepted?: boolean;
  trashed?: boolean;
  trashed_at?: string | null;
  groups: string[];
  group_pins?: GroupPin[];
  machine: ListRow["machine"];
  harness: ListRow["harness"];
  workdir: string;
  created_at: string;
  parent_id?: string | null;
  spawn_depth?: number;
  go_account?: string | null;
  go_confirmed?: boolean;
}): ListRow {
  return {
    parent_id: null,
    spawn_depth: 0,
    group_pins: [],
    ...payload,
    model: "",
    effort: "",
    permission_mode: "",
    activity: { state: "idle" },
    unread_count: 0,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] },
    crunch: { enabled: false },
    last_activity_at: null,
  };
}

export type { AppliedEvent };
