// Живое состояние экрана расписаний: список и уведомление об изменениях обновлений хаба.
// Подписка на область `schedules` нужна только для того, чтобы перечитать список и историю:
// отдельного снимка у расписаний нет, поэтому курсор берём из GET /api/v1/events.
import { SvelteMap } from "svelte/reactivity";
import { ApiError, AuthRequired } from "#lib/api/http.js";
import { errorText } from "#lib/api/errors.js";
import { deleteSchedule, eventsRange, listSchedules, pauseSchedule, resumeSchedule } from "#lib/api/client.js";
import type { AppliedEvent, RangeResult, ScopeApplier } from "#lib/sync/scope.js";
import type { components } from "#lib/api/generated/openapi.js";

type Schedule = components["schemas"]["Schedule"];

type Subscription = { release(): void };
type Connection = {
  subscribe(scope: "schedules", applier: ScopeApplier): Subscription;
};

type RangeBody = {
  events?: RangeResult extends { events: infer E } ? E : never;
  head?: string;
  resync_required?: unknown;
};

function rangeOf(body: unknown, after: string): RangeResult {
  const value = body as RangeBody | null;
  if (!value || typeof value !== "object" || "resync_required" in value) return { resync: true };
  return { events: value.events ?? [], head: value.head ?? after };
}

const LOAD_FAILED = "Не удалось загрузить расписания. Повторите при восстановлении связи";

export function deletionTarget(item: Schedule): string {
  return `${item.id}:${item.revision}`;
}

export class SchedulesStore {
  items = $state<Schedule[]>([]);
  /** Растёт на каждое событие расписания: экраны истории перечитывают журнал по этому признаку. */
  version = $state(0);
  error = $state("");
  busy = $state("");
  #sub: Subscription | null = null;
  /** Номер последнего начатого чтения списка. */
  #reads = 0;
  /** Номер чтения, чей ответ сейчас показан. */
  #shown = 0;

  async change(item: Schedule, action: "toggle" | "delete", confirmed = ""): Promise<string> {
    if (this.busy) return "";
    // Снимок мог смениться между нажатием и перерисовкой кнопки.
    if (action === "delete" && (confirmed !== deletionTarget(item) ||
      !this.items.some(row => row.id === item.id && row.revision === item.revision))) return "";
    this.busy = item.id;
    const request = action === "delete" ? deleteSchedule : item.enabled ? pauseSchedule : resumeSchedule;
    try {
      const { data } = await request(item.id, { base_revision: item.revision }, crypto.randomUUID());
      this.#confirm(item, action === "delete" ? null : data);
      await this.load();
      return "";
    } catch (error) {
      if (error instanceof AuthRequired) return error.message;
      if (error instanceof ApiError) {
        if (error.code === "not_found") {
          this.#confirm(item, null);
          await this.load();
          return "Расписание не найдено";
        }
        if (error.code === "schedule_revision_conflict") await this.load();
        return errorText(error, "Хаб отклонил запрос");
      }
      return "Ответ хаба не получен. Результат неизвестен. Обновите список расписаний";
    } finally {
      this.busy = "";
    }
  }

  #confirm(item: Schedule, next: Schedule | null): void {
    const current = this.items.find(row => row.id === item.id);
    if (!current || current.revision > item.revision) return;
    // Чтение, начатое до подтверждения, не должно отменять его при сбое обновления.
    this.#shown = ++this.#reads;
    this.items = next
      ? this.items.map(row => row.id === item.id ? next : row)
      : this.items.filter(row => row.id !== item.id);
  }

  async load(): Promise<void> {
    const read = ++this.#reads;
    try {
      this.#show(read, (await listSchedules()).data);
    } catch {
      // Отказ раннего чтения не прячет список, который успело принести более позднее.
      if (read < this.#shown) return;
      this.error = LOAD_FAILED;
    }
  }

  /**
   * Каждое событие запускает своё чтение, и ответы приходят в любом порядке:
   * ответ чтения, начатого раньше показанного, список не затирает.
   */
  #show(read: number, items: Schedule[]): void {
    if (read < this.#shown) return;
    this.#shown = read;
    const previous = new SvelteMap(this.items.map(item => [item.id, item]));
    this.items = items.map(item => {
      const current = previous.get(item.id);
      return current && current.revision > item.revision ? current : item;
    });
    this.error = "";
  }

  open(connection: Connection): void {
    if (this.#sub) return;
    this.#sub = connection.subscribe("schedules", this.applier);
  }

  close(): void {
    this.#sub?.release();
    this.#sub = null;
  }

  private applier: ScopeApplier = {
    loadSnapshot: async () => {
      // Голова журнала читается раньше списка: изменение между двумя запросами попадает
      // в список, а его событие остаётся впереди курсора и перечитает список ещё раз.
      // В обратном порядке оно оказалось бы позади курсора и не в списке. Отказ запроса
      // головы роняет снимок, и область повторит его: курсор «0» повёл бы подписку
      // с начала журнала. Пока снимок не удаётся, экран показывает ошибку, а не
      // «расписаний нет».
      const started = this.#reads;
      try {
        const response = await eventsRange({ scope: "schedules", limit: 1 });
        const body = response.data as RangeBody | undefined;
        if (!body || typeof body.head !== "string" || "resync_required" in body)
          throw new Error("invalid_schedules_head");
        const read = ++this.#reads;
        const list = await listSchedules();
        return { cursor: body.head, data: { read, items: list.data } };
      } catch (error) {
        if (this.#shown <= started) this.error = LOAD_FAILED;
        throw error;
      }
    },
    applySnapshot: (data: unknown) => {
      const snapshot = data as { read: number; items: Schedule[] };
      this.#show(snapshot.read, snapshot.items ?? []);
    },
    applyEvents: (batch: AppliedEvent[]) => {
      if (!batch.some(({ event }) =>
        event.kind === "schedule_changed" || event.kind === "schedule_run_changed")) return;
      this.version++;
      void this.load();
    },
    fetchRange: async (after: string, limit: number) => {
      const response = await eventsRange({ scope: "schedules", after, limit });
      return rangeOf(response.data, after);
    }
  };
}
