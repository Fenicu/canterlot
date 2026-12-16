import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import SessionList from "#lib/screens/sessions/SessionList.svelte";
import { ApiError } from "#lib/api/http.js";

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
vi.mock("#lib/api/config.js", () => ({ loadConfig: async () => ({ machines: {} }) }));
vi.mock("#lib/pwa/register.js", () => ({ installation: () => new EventTarget() }));
vi.mock("#lib/app/browser.js", () => ({
  browserRuntime: async () => ({
    connection: { status: {} }, updates: { load() {}, observePhase() {}, unseen: [] },
    machines: { items: new Map([["m", { id: "m" }]]) },
    list: {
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
