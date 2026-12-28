import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import { ListStore } from "#lib/stores/list.svelte.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import SessionList from "#lib/screens/sessions/SessionList.svelte";
import { ApiError } from "#lib/api/http.js";

let live: ListStore | undefined;
const search = vi.hoisted(() => vi.fn());
const hit = {
  id: "queue", title: "Очередь", groups: [] as string[], pinned: true,
  created_at: "2026-01-01T00:00:00Z", group_pins: [],
  machine: { id: "m", name: "workstation" }, activity: { state: "idle" },
  harness: { id: "claude", provider: "claude", title: "Claude Code" }, model: "opus",
};
const book = { ...hit, id: "book", title: "Книга", groups: ["g"], pinned: false };
const pageOf = (item: typeof hit) => ({ data: { items: [item] } });

vi.mock("$app/state", () => ({ page: { params: {}, url: new URL("https://chat.test/sessions") } }));
vi.mock("$app/navigation", () => ({ beforeNavigate: vi.fn() }));
vi.mock("#lib/limits/MainLimits.svelte", () => ({ default: () => undefined }));
vi.mock("#lib/api/client.js", () => ({ listConversations: search }));
vi.mock("#lib/api/config.js", () => ({ loadConfig: async () => ({ machines: {} }), cachedConfig: () => null }));
vi.mock("#lib/pwa/register.js", () => ({ installation: () => new EventTarget() }));
vi.mock("#lib/app/browser.js", () => ({
  browserRuntime: async () => ({
    connection: { status: {} }, updates: { load() {}, observePhase() {}, unseen: [] },
    machines: { items: new Map([["m", { id: "m" }]]) },
    list: live ?? {
      status: "live", limits: [], deleted: new Set(), plan: { tasks: new Map() },
      items: new Map([[hit.id, hit], [book.id, book]]),
      groups: [{ id: "g", name: "Книги", position: 0 }],
      counts: { all: 2, pinned: 1, archived: 0, trashed: 0, groups: [{ id: "g", count: 1 }] },
    },
  }),
}));

let instance: ReturnType<typeof mount>;
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  search.mockReset().mockResolvedValue(pageOf(hit));
});
afterEach(() => {
  void unmount(instance);
  live = undefined;
  document.body.replaceChildren();
  localStorage.clear();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

function click(name: string) {
  const button = [...document.querySelectorAll("button")].find((node) =>
    (node.getAttribute("aria-label") ?? node.textContent ?? "").trim().startsWith(name),
  )!;
  button.click();
  flushSync();
}

function type(text: string) {
  const field = document.querySelector<HTMLInputElement>('[aria-label="Поиск сессий"]')!;
  field.value = text;
  field.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

const settle = () => vi.advanceTimersByTimeAsync(250);
const rows = () => [...document.querySelectorAll("[data-session]")].map((node) => node.getAttribute("data-session"));

async function open(rail: boolean) {
  instance = mount(SessionList, { target: document.body, props: { rail } });
  await tick();
  await tick();
  click("Поиск");
  type("Очередь");
  await settle();
  expect(rows()).toEqual(["queue"]);
}

it.each([false, true])("archive and group choices leave search (rail=%s)", async (rail) => {
  await open(rail);
  if (!rail) {
    click("Поиск");
    expect(rows()).toHaveLength(2);
    click("Ещё");
  }
  click("Архив");
  expect(document.body.textContent).toContain("В архиве пока пусто");
  expect(rows()).toEqual([]);
  expect(document.querySelector("[data-deep-search]")).toBeNull();

  const late = Promise.withResolvers<ReturnType<typeof pageOf>>();
  search.mockReturnValueOnce(late.promise);
  click("Поиск");
  type("Очередь");
  await settle();
  click("Все");
  click("Закрепл");
  click("Книги");
  late.resolve(pageOf(hit));
  await tick();
  expect(rows()).toEqual(["book"]);
  expect(document.querySelector('[role="search"]')).toBeNull();
});

it("hides stale actions during replacement and failure, retries only the current query", async () => {
  await open(false);
  search.mockRejectedValueOnce(new ApiError(503, "db_unavailable", "Unavailable", "hub_db", "safe_same_key", "test"));
  type("Книга");
  expect(rows()).toEqual([]);
  await settle();
  expect(document.querySelector('[role="alert"]')).not.toBeNull();
  expect(document.querySelector('button[aria-label^="Действия:"]')).toBeNull();
  search.mockResolvedValueOnce(pageOf(book));
  click("Повторить");
  await settle();
  expect(search.mock.calls.map(([params]) => params.q)).toEqual(["Очередь", "Книга", "Книга"]);
  expect(rows()).toEqual(["book"]);
  expect(document.querySelector('[role="alert"]')).toBeNull();
});

it("ignores an earlier reply even when the same query is repeated after reset", async () => {
  await open(true);
  const old = Promise.withResolvers<ReturnType<typeof pageOf>>();
  search.mockReturnValueOnce(old.promise).mockResolvedValueOnce(pageOf(book));
  type("Книга");
  await settle();
  click("Сбросить");
  expect(rows()).toHaveLength(2);
  type("Книга");
  await settle();
  old.resolve(pageOf(hit));
  await tick();
  expect(rows()).toEqual(["book"]);
});

const old = { ...book, id: "old", title: "Старый чат", activity: { state: "stopped" } };
const counts = { all: 2, pinned: 1, archived: 1, trashed: 0, groups: [{ id: "g", count: 1 }] };
function snapshot(items: typeof hit[], all = 2) {
  live!.applier.applySnapshot({
    items: items.map((item) => ({ archived: false, ...item })),
    groups: [{ id: "g", name: "Книги", position: 0 }],
    counts: { ...counts, all }, limits: [], presets: [], truncated: true,
  }, "17");
}

async function partialList() {
  live = new ListStore({
    connection: {} as ConnectionManager,
    api: {
      snapshot: vi.fn(),
      events: vi.fn(),
    },
  });
  snapshot([hit]);
  instance = mount(SessionList, { target: document.body, props: { rail: true } });
  await tick();
  await tick();
  return live;
}

function more() {
  const button = [...document.querySelectorAll("button")].find((node) =>
    node.textContent?.includes("Показать ещё"),
  );
  expect(button, "a partial tab must offer the next page without search").toBeDefined();
  button!.click();
  flushSync();
}

it("pages past overlapping snapshot rows on demand and restarts after acceptance", async () => {
  const list = await partialList();
  expect(search).not.toHaveBeenCalled();
  search.mockResolvedValueOnce({ data: { items: [hit], next_cursor: "tail" } })
    .mockResolvedValueOnce({ data: { items: [old], next_cursor: null } });
  more();
  await settle();
  expect(search.mock.calls.map(([p]) => [p.filter, p.cursor])).toEqual([["all", undefined], ["all", "tail"]]);
  expect(rows()).toEqual(["queue", "old"]);
  expect(list.items.get("old")?.activity.state).toBe("stopped");
  const accepted = { ...hit, accepted: true, archived: true };
  snapshot([accepted], 1);
  await tick();
  expect(list.deleted.size).toBe(0);
  search.mockResolvedValueOnce(pageOf(old));
  more();
  await settle();
  expect(search.mock.calls.at(-1)?.[0].cursor).toBeUndefined();
  expect(rows()).toEqual(["old"]);
});

it("uses separate group and archive pages and ignores replies from before resync", async () => {
  const list = await partialList();
  const late = Promise.withResolvers<ReturnType<typeof pageOf>>();
  search.mockReturnValueOnce(late.promise);
  click("Книги");
  more();
  expect(search.mock.calls[0]?.[0].filter).toBe("group:g");
  snapshot([hit]);
  await tick();
  search.mockResolvedValueOnce(pageOf(book));
  more();
  await settle();
  late.resolve(pageOf(old));
  await settle();
  expect(rows()).toEqual(["book"]);
  expect(list.items.has("old")).toBe(false);
  click("Архив");
  const archive = { ...old, archived: true };
  search.mockResolvedValueOnce(pageOf(archive));
  more();
  await settle();
  expect(search.mock.calls.at(-1)?.[0].filter).toBe("archived");
  expect(rows()).toEqual(["old"]);
});

it("keeps live restore trash and deletion ahead of an outstanding page", async () => {
  const list = await partialList();
  const late = Promise.withResolvers<{ data: { items: typeof hit[] } }>();
  search.mockReturnValueOnce(late.promise);
  more();
  const restored = { ...old, id: "restored", title: "Вернули", archived: false, trashed_at: null };
  const trashed = { ...book, trashed_at: "2026-01-02T00:00:00Z", archived: false };
  list.applier.applyEvents([
    { event: { kind: "conversation_updated", payload: { ...restored, counts } } },
    { event: { kind: "conversation_updated", payload: { ...trashed, counts } } },
    { event: { kind: "conversation_deleted", payload: { id: old.id, counts } } },
  ] as never);
  const stale = { ...restored, title: "Старое", trashed_at: trashed.trashed_at };
  late.resolve({ data: { items: [old, book, stale] } });
  await settle();
  expect(rows()).toEqual(["queue", "restored"]);
  expect(list.items.has(old.id)).toBe(false);
  expect(list.items.get(restored.id)?.title).toBe("Вернули");
  expect(list.items.get(book.id)?.trashed_at).toBeTruthy();
});

it("drops a stale search hit when the new snapshot shows it archived", async () => {
  await partialList();
  click("Поиск");
  type("Очередь");
  await settle();
  expect(rows()).toEqual(["queue"]);
  const accepted = { ...hit, accepted: true, archived: true };
  search.mockResolvedValueOnce({ data: { items: [] } });
  snapshot([accepted]);
  await settle();
  expect(rows()).toEqual([]);
});

it("retries the same pinned cursor and applies a newer activity event for an unloaded row", async () => {
  const list = await partialList();
  snapshot([book]);
  await tick();
  click("Закрепл");
  search.mockRejectedValueOnce(new Error("offline"));
  more();
  await settle();
  expect(document.querySelector('[role="alert"]')).not.toBeNull();
  const late = Promise.withResolvers<ReturnType<typeof pageOf>>();
  search.mockReturnValueOnce(late.promise);
  more();
  list.applier.applyEvents([{ event: { kind: "derived_changed", payload: {
    conversation_id: hit.id, activity: { state: "working" }, settings: { model: "small" },
    queue: { queued: 0 }, crunch: { enabled: false }, unread_count: 0, last_activity_at: hit.created_at,
  } } }] as never);
  late.resolve(pageOf(hit));
  await settle();
  expect(search.mock.calls.map(([p]) => [p.filter, p.compact, p.cursor])).toEqual([
    ["pinned", true, undefined], ["pinned", true, undefined],
  ]);
  expect(list.items.get(hit.id)?.activity.state).toBe("working");
  expect(rows()).toEqual([hit.id]);
});

it("limits overlap requests per tap and resumes from the saved cursor", async () => {
  await partialList();
  for (const next_cursor of ["one", "two", "three"]) {
    search.mockResolvedValueOnce({ data: { items: [hit], next_cursor } });
  }
  more();
  await settle();
  expect(search).toHaveBeenCalledTimes(3);
  search.mockResolvedValueOnce(pageOf(old));
  more();
  await settle();
  expect(search.mock.calls.at(-1)?.[0].cursor).toBe("three");
  expect(rows()).toEqual(["queue", "old"]);
});

it("does not bring restored or purged rows back from a delayed trash page", async () => {
  const list = await partialList();
  const trashed_at = hit.created_at;
  const first = { ...old, trashed_at };
  const last = { ...book, trashed_at };
  const late = Promise.withResolvers<{ data: { items: typeof hit[] } }>();
  search.mockResolvedValueOnce({ data: { items: [first], next_cursor: "trash-tail" } })
    .mockReturnValueOnce(late.promise)
    .mockResolvedValue({ data: { items: [] } });
  click("Корзина");
  await vi.dynamicImportSettled();
  await settle();
  expect(rows()).toEqual([first.id]);
  more();
  expect(search.mock.calls.at(-1)?.[0]).toMatchObject({ filter: "trashed", cursor: "trash-tail", compact: true });
  list.applier.applyEvents([
    { event: { kind: "conversation_updated", payload: { ...old, archived: false, trashed_at: null, counts } } },
    { event: { kind: "conversation_deleted", payload: { id: last.id, counts } } },
  ] as never);
  await tick();
  late.resolve({ data: { items: [first, last] } });
  await settle();
  expect(rows()).toEqual([]);
  click("Все");
  expect(rows()).toEqual([hit.id, old.id]);
});
