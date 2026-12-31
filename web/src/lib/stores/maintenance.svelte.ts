import type { ConnectionManager } from '#lib/sync/connection.js';
import type { MaintenanceStatusView } from '#lib/maintenance/status.js';

export const MAINTENANCE_REFRESH_MS = 15_000;
export const MAINTENANCE_STALE_AFTER_MS = 45_000;

export interface MaintenanceDeps {
  connection: Pick<ConnectionManager, 'status'>;
  api: () => Promise<{ data: MaintenanceStatusView }>;
  now?: () => number;
  schedule?: (fn: () => void, ms: number) => () => void;
  intervalMs?: number;
  staleAfterMs?: number;
  visible?: () => boolean;
}

function normalizeStatus(data: unknown): MaintenanceStatusView | null {
  if (!data || typeof data !== 'object') return null;
  const value = data as Partial<MaintenanceStatusView>;
  if (typeof value.active !== 'boolean') return null;
  if (!value.active) {
    return { active: false, handoff_unknown: false, scope_changed: false, machines: [], queued_jobs: [] };
  }
  if (!Array.isArray(value.machines) || !Array.isArray(value.queued_jobs)) return null;
  return {
    active: true,
    handoff_unknown: value.handoff_unknown === true,
    scope_changed: value.scope_changed === true,
    machines: value.machines
      .filter(
        (machine): machine is MaintenanceStatusView['machines'][number] =>
          Boolean(machine) &&
          typeof machine.id === 'string' &&
          typeof machine.name === 'string' &&
          typeof machine.role === 'string'
      )
      .map((machine) => ({ id: machine.id, name: machine.name, role: machine.role })),
    queued_jobs: value.queued_jobs
      .filter(
        (job): job is MaintenanceStatusView['queued_jobs'][number] =>
          Boolean(job) &&
          typeof job.id === 'string' &&
          (job.conversation_id === null || typeof job.conversation_id === 'string')
      )
      .map((job) => ({
        id: job.id,
        conversation_id: typeof job.conversation_id === 'string' ? job.conversation_id : null
      }))
  };
}

/**
 * Одна владельческая проекция обслуживания на приложение: обновляется по общей
 * каденции, пока вкладка видна, и сразу на возврат вкладки, фокус, переподключение.
 * Последнее известное состояние остаётся при обрыве с отметкой возраста; снять его
 * может только свежий живой неактивный ответ, а ответы, завершившиеся во время
 * обрыва, состояние и время получения не меняют. Опоздавшие ответы прежнего
 * владельца игнорируются.
 */
export class MaintenanceStore {
  status = $state<MaintenanceStatusView | null>(null);
  fetchedAt = $state<number | null>(null);
  retainedStale = $state(false);
  #connection: MaintenanceDeps['connection'];
  #api: MaintenanceDeps['api'];
  #now: () => number;
  #schedule: (fn: () => void, ms: number) => () => void;
  #visibleFn: () => boolean;
  #intervalMs: number;
  #staleAfterMs: number;
  #started = false;
  #visible = true;
  #request = 0;
  #generation = 0;
  #cancelNext: (() => void) | null = null;
  #unsupported = false;
  #phase = '';
  #down = false;

  constructor(deps: MaintenanceDeps) {
    this.#connection = deps.connection;
    this.#api = deps.api;
    this.#now = deps.now ?? (() => Date.now());
    this.#schedule =
      deps.schedule ??
      ((fn, ms) => {
        const timer = setTimeout(fn, ms);
        return () => clearTimeout(timer);
      });
    this.#visibleFn =
      deps.visible ??
      (() => (typeof document === 'undefined' ? true : document.visibilityState !== 'hidden'));
    this.#intervalMs = deps.intervalMs ?? MAINTENANCE_REFRESH_MS;
    this.#staleAfterMs = deps.staleAfterMs ?? MAINTENANCE_STALE_AFTER_MS;
    this.#phase = deps.connection.status?.phase ?? '';
    this.#down = this.#phase !== 'live';
    this.#visible = this.#visibleFn();
  }

  get active(): MaintenanceStatusView | null {
    return this.status?.active === true ? this.status : null;
  }

  get machines(): MaintenanceStatusView['machines'] {
    return this.status?.machines ?? [];
  }

  now(): number {
    return this.#now();
  }

  ageMs(now = this.#now()): number | null {
    return this.fetchedAt === null ? null : Math.max(0, now - this.fetchedAt);
  }

  isStale(now = this.#now()): boolean {
    if (!this.status) return false;
    if (this.#down || this.retainedStale) return true;
    return this.fetchedAt !== null && now - this.fetchedAt > this.#staleAfterMs;
  }

  isAffectedJob(id: string): boolean {
    return this.status?.queued_jobs?.some((job) => job.id === id) ?? false;
  }

  affectedConversationCount(conversationId: string): number {
    return this.status?.queued_jobs?.filter((job) => job.conversation_id === conversationId).length ?? 0;
  }

  open(): void {
    if (this.#started) return;
    this.#started = true;
    this.#generation += 1;
    this.#visible = this.#visibleFn();
    this.#unsupported = false;
    this.#phase = this.#connection.status?.phase ?? this.#phase;
    this.#down = this.#phase !== 'live';
    if (this.#visible) void this.refresh();
  }

  close(): void {
    this.#started = false;
    this.#generation += 1;
    this.#request += 1;
    this.#cancelNext?.();
    this.#cancelNext = null;
    this.status = null;
    this.fetchedAt = null;
    this.retainedStale = false;
    this.#down = false;
    this.#unsupported = false;
  }

  setVisible(visible: boolean): void {
    this.#visible = visible;
    if (!this.#started) return;
    if (!visible) {
      this.#cancelNext?.();
      this.#cancelNext = null;
      return;
    }
    void this.refresh();
  }

  observePhase(phase: string): void {
    if (!phase) return;
    const was = this.#phase;
    this.#phase = phase;
    const down = phase !== 'live';
    this.#down = down;
    if (down) {
      if (this.status) this.retainedStale = true;
      this.#cancelNext?.();
      this.#cancelNext = null;
      return;
    }
    if (this.#started && (was !== 'live' || this.retainedStale)) {
      if (this.status) this.retainedStale = true;
      void this.refresh();
    } else if (this.#started) {
      this.#scheduleNext();
    }
  }

  async refresh(): Promise<void> {
    if (!this.#started || !this.#visible || this.#down || this.#phase !== 'live') return;
    this.#cancelNext?.();
    this.#cancelNext = null;
    const request = ++this.#request;
    const generation = this.#generation;
    try {
      const response = await this.#api();
      if (
        !this.#started ||
        generation !== this.#generation ||
        request !== this.#request ||
        this.#down ||
        this.#phase !== 'live'
      ) {
        return;
      }
      const next = normalizeStatus(response?.data);
      if (!next) {
        if (this.status) this.retainedStale = true;
        return;
      }
      // Успешный живой ответ снова разрешает общую каденцию, даже после старого 404.
      this.#unsupported = false;
      if (next.active) {
        this.status = next;
        this.fetchedAt = this.#now();
        this.retainedStale = false;
      } else {
        this.status = null;
        this.fetchedAt = null;
        this.retainedStale = false;
      }
    } catch (error) {
      if (
        !this.#started ||
        generation !== this.#generation ||
        request !== this.#request ||
        this.#down ||
        this.#phase !== 'live'
      ) {
        return;
      }
      if ((error as { status?: unknown } | null)?.status === 404) {
        this.#unsupported = true;
        this.status = null;
        this.fetchedAt = null;
        this.retainedStale = false;
        return;
      }
      if (this.status) this.retainedStale = true;
    } finally {
      if (
        this.#started &&
        generation === this.#generation &&
        request === this.#request
      ) {
        this.#scheduleNext();
      }
    }
  }

  #scheduleNext(): void {
    if (!this.#started || !this.#visible || this.#phase !== 'live' || this.#unsupported) return;
    this.#cancelNext?.();
    this.#cancelNext = this.#schedule(() => {
      this.#cancelNext = null;
      void this.refresh();
    }, this.#intervalMs);
  }
}
