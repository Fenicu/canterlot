import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AppliedEvent, ScopeApplier } from "#lib/sync/scope.js";

const api = vi.hoisted(() => ({
  listSchedules: vi.fn(),
  eventsRange: vi.fn(),
}));

vi.mock("#lib/api/client.js", () => api);

const { SchedulesStore } = await import("#lib/stores/schedules.svelte.js");

const schedule = (id: string) => ({ id }) as never;
const changed = [{ event: { kind: "schedule_changed", payload: {} }, overlap: false }] as unknown as AppliedEvent[];

function opened(): { store: InstanceType<typeof SchedulesStore>; applier: ScopeApplier } {
  const store = new SchedulesStore();
  let applier: ScopeApplier | undefined;
  store.open({
    subscribe: (_scope, given) => {
      applier = given;
      return { release() {} };
    },
  });
  return { store, applier: applier! };
}

function deferred<T>(): { promise: Promise<T>; resolve(value: T): void; reject(error: unknown): void } {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}

/**
 * Журнал хаба по контракту `GET /api/v1/events`: `scope` обязателен, `after` нет.
 * Без `after` хаб отдаёт только голову. Неизвестный параметр хаб отвергает.
 */
function journal(head: () => number): (query: Record<string, unknown>) => Promise<{ data: unknown }> {
  return async (query) => {
    const known = new Set(["scope", "after", "limit"]);
    if (query.scope !== "schedules" || Object.keys(query).some((key) => !known.has(key)))
      throw new Error("invalid_request");
    if (query.limit !== undefined && !(Number(query.limit) >= 1 && Number(query.limit) <= 256))
      throw new Error("invalid_request");
    if (query.after !== undefined && !/^\d+$/.test(String(query.after))) throw new Error("invalid_request");
    return { data: { events: [], head: String(head()) } };
  };
}

beforeEach(() => {
  api.listSchedules.mockReset();
  api.eventsRange.mockReset();
  api.eventsRange.mockImplementation(journal(() => 9));
});

describe("расписания: снимок области", () => {
  it("изменение между двумя запросами снимка не остаётся позади курсора", async () => {
    // Хаб: список и голова журнала; изменение случается сразу после первого запроса снимка.
    const hub = { head: 5, items: ["a"] };
    let calls = 0;
    const between = (): void => {
      calls += 1;
      if (calls === 1) queueMicrotask(() => { hub.head = 6; hub.items = ["a", "b"]; });
    };
    api.listSchedules.mockImplementation(async () => {
      const data = hub.items.map(schedule);
      between();
      return { data };
    });
    const read = journal(() => hub.head);
    api.eventsRange.mockImplementation(async (query: Record<string, unknown>) => {
      const response = await read(query);
      between();
      return response;
    });
    const { applier } = opened();
    const snapshot = await applier.loadSnapshot();
    const listed = (snapshot.data as { items: { id: string }[] }).items.map((item) => item.id);
    // Изменение уже в списке, а его событие ещё впереди курсора и придёт подпиской.
    // В обратном порядке было бы наоборот: курсор «6» и список без «b».
    expect(snapshot.cursor).toBe("5");
    expect(listed).toEqual(["a", "b"]);
  });

  it("без головы журнала снимок не удаётся, а не начинает подписку с начала журнала", async () => {
    api.listSchedules.mockResolvedValue({ data: [schedule("a")] });
    api.eventsRange.mockRejectedValue(new Error("network"));
    const { applier } = opened();
    await expect(applier.loadSnapshot()).rejects.toThrow("network");
  });

  it("голову журнала читает без курсора, как её отдаёт хаб", async () => {
    api.listSchedules.mockResolvedValue({ data: [schedule("a")] });
    const { applier } = opened();
    const snapshot = await applier.loadSnapshot();
    expect(snapshot.cursor).toBe("9");
    expect(api.eventsRange).toHaveBeenCalledWith({ scope: "schedules", limit: 1 });
  });

  it("неудачный снимок показывает ошибку, а не пустой список", async () => {
    api.eventsRange.mockRejectedValue(new Error("invalid_request"));
    const { store, applier } = opened();
    await expect(applier.loadSnapshot()).rejects.toThrow("invalid_request");
    expect(store.error).toContain("Не удалось загрузить расписания");
    api.eventsRange.mockImplementation(journal(() => 9));
    api.listSchedules.mockResolvedValue({ data: [schedule("a")] });
    const snapshot = await applier.loadSnapshot();
    applier.applySnapshot(snapshot.data, snapshot.cursor);
    expect(store.error).toBe("");
    expect(store.items.map((item) => item.id)).toEqual(["a"]);
  });
});

describe("расписания: перечитывание списка по событиям", () => {
  it("ответ более раннего чтения не затирает более свежий список", async () => {
    const first = deferred<{ data: unknown[] }>();
    const second = deferred<{ data: unknown[] }>();
    api.listSchedules.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const { store, applier } = opened();
    applier.applyEvents(changed);
    applier.applyEvents(changed);
    second.resolve({ data: [schedule("new")] });
    await second.promise;
    await Promise.resolve();
    first.resolve({ data: [schedule("old")] });
    await first.promise;
    await Promise.resolve();
    expect(store.items.map((item) => item.id)).toEqual(["new"]);
    expect(store.version).toBe(2);
  });

  it("поздний ответ чтения, начатого до снимка, снимок не затирает", async () => {
    const stale = deferred<{ data: unknown[] }>();
    api.listSchedules.mockReturnValueOnce(stale.promise).mockResolvedValueOnce({ data: [schedule("snapshot")] });
    const { store, applier } = opened();
    void store.load();
    const snapshot = await applier.loadSnapshot();
    applier.applySnapshot(snapshot.data, snapshot.cursor);
    stale.resolve({ data: [schedule("old")] });
    await stale.promise;
    await Promise.resolve();
    expect(store.items.map((item) => item.id)).toEqual(["snapshot"]);
  });

  it("неудача более раннего чтения не ставит ошибку поверх свежего списка", async () => {
    const first = deferred<{ data: unknown[] }>();
    api.listSchedules.mockReturnValueOnce(first.promise).mockResolvedValueOnce({ data: [schedule("new")] });
    const { store } = opened();
    const early = store.load();
    await store.load();
    first.reject(new Error("network"));
    await early;
    expect(store.items.map((item) => item.id)).toEqual(["new"]);
    expect(store.error).toBe("");
  });
});
