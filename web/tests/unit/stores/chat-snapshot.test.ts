import { afterEach, describe, expect, it } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import AnswerCard from "#lib/timeline/AnswerCard.svelte";
import { FeedFolds } from "#lib/timeline/folds.js";
import { blockLinks } from "#lib/timeline/rows.js";
import type { BlockPage } from "#lib/stores/blocks.js";
import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import { freshInput } from "#lib/stores/inputs.js";
import { LOCAL_SEQ } from "#lib/stores/timeline.js";
import { FakeClock } from "../../../testing/fake-hub";
import { ChatStore, type ChatApi, type HistoryItem, type HistoryPage, type SnapshotData } from "#lib/stores/chat.svelte.js";
import { ScopeSync } from "#lib/sync/scope.js";
import type { HubEvent } from "#lib/sync/wire.js";

const CONV = "00000000-0000-4000-8000-0000000000aa";

export function ev(kind: string, payload: unknown, seq = "1", execution: string | null = null): HubEvent {
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, "0")}`,
    correlation_id: "00000000-0000-4000-8000-0000000000ef",
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: "2026-10-28T12:00:00.000Z",
    committed_at_from: "2026-10-28T12:00:00.000Z",
    conversation_id: CONV,
    execution_id: execution,
    kind,
    payload,
  } as HubEvent;
}

export function chatOf(
  api: Partial<ChatApi> = {},
  resync: () => void = () => undefined,
  clock: { now(): number; schedule?: (fn: () => void, ms: number) => () => void } = { now: () => 0 },
  ops: Partial<OpJournal> = {},
): ChatStore {
  const full: ChatApi = {
    conversationSnapshot: async () => ({ cursor: "0", data: {} }),
    history: async () => ({ items: [] }),
    events: async () => ({ events: [], head: "0" }),
    markRead: async () => undefined,
    ...api,
  };
  return new ChatStore(CONV, {
    api: full,
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined, ...ops } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, resync, status: "idle", cursor: "0" }) } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: "", offset: 0, rev: 0, state: "streaming", total_bytes: 0 }),
      sha256Hex,
    },
    clock,
    probe: {},
  });
}

function snapshot(chat: ChatStore, data: SnapshotData): void {
  chat.applier.applySnapshot(data, "0");
}

function apply(chat: ChatStore, ...events: HubEvent[]): void {
  chat.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
}

const permission = (id: string) => ({
  id,
  conversation_id: CONV,
  kind: "permission",
  state: "open",
  request_payload: { command: "ls" },
});

describe("снимок тёплого чата", () => {
  it("снимок без живого исполнения снимает старое исполнение, фазу и прерывание", () => {
    const chat = chatOf();
    snapshot(chat, { detail: { execution: { execution_id: "e1", state: "running" } } });
    apply(
      chat,
      ev("phase_changed", { phase: "context_maintenance" }, "2"),
      ev("interrupt_state_changed", { status: "requested" }, "3"),
    );
    snapshot(chat, { detail: { execution: null } });
    expect(chat.execution).toBeNull();
    expect(chat.phase).toBeNull();
    expect(chat.interrupt).toBeNull();
  });

  it("сводка задач приходит снимком и событием, не добавляя строку ленты", () => {
    const chat = chatOf();
    snapshot(chat, { jobs: { waiting: 2, preparing: 1, running: 1, collecting: 0 } });
    expect(chat.jobs).toEqual({ waiting: 2, preparing: 1, running: 1, collecting: 0 });
    const before = chat.timeline.entries.length;
    apply(chat, ev("session_jobs_changed", { conversation_id: CONV, jobs: { waiting: 0, preparing: 1, running: 0, collecting: 1 } }, "2"));
    expect(chat.jobs).toEqual({ waiting: 0, preparing: 1, running: 0, collecting: 1 });
    expect(chat.timeline.entries.length).toBe(before);
    expect(chat.activity).toBeNull();
    apply(chat, ev("session_jobs_changed", { conversation_id: CONV, jobs: { waiting: 0, preparing: 0, running: 0, collecting: 0 } }, "3"));
    expect(chat.jobs).toEqual({ waiting: 0, preparing: 0, running: 0, collecting: 0 });
  });

  it("запрос, закрытый вдали от чата, уходит из открытых", () => {
    const chat = chatOf();
    snapshot(chat, { open_requests: [permission("r1"), permission("r2")] });
    expect(chat.requests.items.get("r1")!.state).toBe("open");
    snapshot(chat, { open_requests: [permission("r2")] });
    expect(chat.requests.items.get("r1")!.state).toBe("closed");
    expect(chat.requests.items.get("r2")!.state).toBe("open");
  });

  it("ответ, который владелец ещё отправляет, снимок не трогает", () => {
    const chat = chatOf();
    snapshot(chat, { open_requests: [permission("r1")] });
    chat.requests.items.get("r1")!.state = "sending";
    snapshot(chat, { open_requests: [] });
    expect(chat.requests.items.get("r1")!.state).toBe("sending");
  });

  it("события, удержанные до нового снимка, не применяются поверх него", async () => {
    let release: ((page: { items: HistoryItem[] }) => void) | undefined;
    const chat = chatOf({
      history: () => new Promise((resolve) => { release = resolve; }),
    });
    const pending = chat.reloadTail();
    apply(chat, ev("request_opened", { request_id: "r1", kind: "permission", payload: {} }, "5"));
    snapshot(chat, { open_requests: [] });
    release?.({ items: [] });
    await pending;
    expect(chat.requests.items.get("r1")).toBeUndefined();
  });

  it("два наложившихся перечитывания хвоста держат события до конца второго", async () => {
    const releases: ((page: { items: HistoryItem[] }) => void)[] = [];
    const chat = chatOf({
      history: () => new Promise((resolve) => { releases.push(resolve); }),
    });
    const first = chat.reloadTail();
    const second = chat.reloadTail();
    releases[0]!({ items: [] });
    await first;
    const id = "00000000-0000-4000-8000-00000000fffe";
    apply(chat, ev("block_started", { block_id: id, rev: 0, kind: "text", input_command_id: null, parent_block_id: null, agent: "a", model: "m", tool_name: null, summary: null, approved_by: null }, "4"));
    expect(chat.blocks.get(id)).toBeUndefined();
    releases[1]!({ items: [] });
    await second;
    expect(chat.blocks.get(id)).toBeDefined();
  });
});

describe("контекст и смена исполнения", () => {
  const exec = (id: string, generation: number, state = "running") => ({ execution: { execution_id: id, generation, state } });
  const stateChanged = (id: string, generation: number, seq: string, state = "running") =>
    ev("execution_state_changed", { state, generation, outcome: null }, seq, id);
  const contextChanged = (id: string | null, tokens: number | null, seq: string) =>
    ev("context_changed", { tokens, window_tokens: 1000 }, seq, id);
  const snap = (chat: ChatStore, id: string, generation: number, tokens: number | null) =>
    snapshot(chat, {
      detail: exec(id, generation),
      context: tokens === null ? null : { tokens, window_tokens: 1000 },
    });

  it("смена состояния того же исполнения сохраняет последний контекст", () => {
    const chat = chatOf();
    snap(chat, "e1", 1, 100);
    apply(chat, stateChanged("e1", 1, "2", "stopping"));
    expect(chat.context).toEqual({ tokens: 100, window: 1000 });
    apply(chat, contextChanged("e1", 200, "3"));
    apply(chat, stateChanged("e1", 1, "4", "running"));
    expect(chat.context).toEqual({ tokens: 200, window: 1000 });
  });

  it("новое исполнение убирает контекст прежнего, свежий замер остаётся, поздний чужой его не воскрешает", () => {
    const chat = chatOf();
    snap(chat, "e1", 1, 100);
    apply(chat, stateChanged("e2", 2, "2", "created"));
    expect(chat.context).toBeNull();
    apply(chat, contextChanged("e2", 50, "3"));
    expect(chat.context).toEqual({ tokens: 50, window: 1000 });
    // Поздний факт прежнего исполнения и его запоздавшая смена состояния.
    apply(chat, contextChanged("e1", 999, "4"));
    expect(chat.context).toEqual({ tokens: 50, window: 1000 });
    apply(chat, stateChanged("e1", 1, "5", "stopped"));
    expect(chat.context).toEqual({ tokens: 50, window: 1000 });
    expect(chat.execution?.execution_id).toBe("e2");
  });

  it("снимок нового исполнения без поля контекста убирает контекст прежнего", () => {
    const chat = chatOf();
    snap(chat, "e1", 1, 100);
    snapshot(chat, { detail: exec("e2", 2, "created") });
    expect(chat.context).toBeNull();
    apply(chat, contextChanged("e1", 999, "2"));
    expect(chat.context).toBeNull();
    apply(chat, contextChanged("e2", 40, "3"));
    expect(chat.context).toEqual({ tokens: 40, window: 1000 });
  });

  it("снимок нового исполнения с пустым контекстом убирает прежний и не даёт позднему ожить", () => {
    const chat = chatOf();
    snap(chat, "e1", 1, 100);
    snap(chat, "e2", 2, null);
    expect(chat.context).toBeNull();
    apply(chat, contextChanged("e1", 999, "2"));
    expect(chat.context).toBeNull();
  });

  it("устаревший снимок прежнего исполнения не затирает свежий контекст нового", () => {
    const chat = chatOf();
    snap(chat, "e1", 1, 100);
    apply(chat, stateChanged("e2", 2, "2", "created"), contextChanged("e2", 50, "3"));
    snap(chat, "e1", 1, 999);
    expect(chat.context).toEqual({ tokens: 50, window: 1000 });
  });

  it("загруженный остановленный разговор: контекст без живого исполнения убирает следующий запуск", () => {
    const chat = chatOf();
    // Хаб не кладёт остановленное исполнение в detail.execution, а его контекст отдаёт снимок.
    snapshot(chat, { detail: { execution: null }, context: { tokens: 100, window_tokens: 1000 } });
    expect(chat.context).toEqual({ tokens: 100, window: 1000 });
    apply(chat, stateChanged("e2", 2, "2", "created"));
    expect(chat.context).toBeNull();
    apply(chat, contextChanged("e2", 50, "3"), stateChanged("e2", 2, "4", "stopping"));
    expect(chat.context).toEqual({ tokens: 50, window: 1000 });
  });

  it("свежий замер нового исполнения до события состояния не сносится им", () => {
    const chat = chatOf();
    snapshot(chat, { detail: { execution: null }, context: { tokens: 100, window_tokens: 1000 } });
    apply(chat, contextChanged("e2", 50, "2"));
    apply(chat, stateChanged("e2", 2, "3", "running"));
    expect(chat.context).toEqual({ tokens: 50, window: 1000 });
  });

  it("снимок нового исполнения без поля контекста убирает контекст остановленного", () => {
    const chat = chatOf();
    snapshot(chat, { detail: { execution: null }, context: { tokens: 100, window_tokens: 1000 } });
    snapshot(chat, { detail: exec("e2", 2, "created") });
    expect(chat.context).toBeNull();
    apply(chat, contextChanged("e1", 999, "2"));
    expect(chat.context).toBeNull();
  });

  it("смена модели сама по себе контекст не убирает: это может быть только разрешение псевдонима", () => {
    const chat = chatOf();
    snap(chat, "e1", 1, 100);
    apply(
      chat,
      ev(
        "session_model_changed",
        { id: "m1", previous: "claude-opus-5-5", resolved: "claude-opus-5-6", direction: "unknown" },
        "2",
        "e1",
      ),
    );
    expect(chat.context).toEqual({ tokens: 100, window: 1000 });
  });
});

describe("прерывание хода и открытые запросы", () => {
  const request = (id: string, kind: string) => ({ id, conversation_id: CONV, kind, state: "open", request_payload: {} });
  const states = (chat: ChatStore): Record<string, string> =>
    Object.fromEntries([...chat.requests.items.values()].map((item) => [item.id, item.state]));

  it("запросы закрывает событие хаба, а не само прерывание", () => {
    const chat = chatOf();
    snapshot(chat, {
      open_requests: [
        request("r-perm", "permission"),
        request("r-ask", "question"),
        request("r-spawn", "spawn_approval"),
        request("r-set", "settings_change"),
        request("r-cloud", "cloud_window"),
      ],
    });
    apply(chat, ev("interrupt_state_changed", { command_id: "c1", status: "acknowledged" }, "5"));
    apply(chat, ev("interrupt_state_changed", { command_id: "c1", status: "completed" }, "6"));
    // Одобрение запуска, настройку и облачное окно хаб при прерывании не трогает: они ждут ответа.
    expect(states(chat)).toEqual({
      "r-perm": "open",
      "r-ask": "open",
      "r-spawn": "open",
      "r-set": "open",
      "r-cloud": "open",
    });

    // Запросы самого хода закрывает машина: на каждый приходит request_closed.
    apply(
      chat,
      ev("request_closed", { request_id: "r-perm", reason: "interrupted" }, "7"),
      ev("request_closed", { request_id: "r-ask", reason: "interrupted" }, "8"),
    );
    expect(states(chat)).toEqual({
      "r-perm": "closed",
      "r-ask": "closed",
      "r-spawn": "open",
      "r-set": "open",
      "r-cloud": "open",
    });
    expect(chat.requests.items.get("r-perm")!.closedReason).toBe("interrupted");
  });
});

describe("цена хода: событие новее ответа истории", () => {
  const RUN = "00000000-0000-4000-8000-0000000000b1";
  const usage = (cost: number) => [
    { model: "m", agent: "main", input_tokens: 1, output_tokens: 1, cache_read_tokens: 0, cache_write_tokens: 0, cost_micro_usd: cost, cost_source: "cli" },
  ];
  const costOf = (chat: ChatStore) => chat.runCosts.get(RUN)?.usage[0]?.cost_micro_usd;

  it("run_cost_updated во время запроса истории не затирается её старым значением", async () => {
    let release: ((page: { items: HistoryItem[]; runs?: unknown[] }) => void) | undefined;
    const chat = chatOf({
      history: () => new Promise((resolve) => { release = resolve as typeof release; }),
    });
    const pending = chat.reloadTail();
    apply(chat, ev("run_cost_updated", { run_id: RUN, usage: usage(900), limit: null, cache_hint: null }, "7"));
    release?.({ items: [], runs: [{ run_id: RUN, usage: usage(100), limit: null }] });
    await pending;
    expect(costOf(chat)).toBe(900);
  });

  it("запрос, начатый после события, его значение заменяет", async () => {
    const chat = chatOf({
      history: async () => ({ items: [], runs: [{ run_id: RUN, usage: usage(1200), limit: null }] }),
    });
    apply(chat, ev("run_cost_updated", { run_id: RUN, usage: usage(900), limit: null, cache_hint: null }, "7"));
    await chat.reloadTail();
    expect(costOf(chat)).toBe(1200);
  });

  it("старая страница не затирает событие и при подгрузке старых", async () => {
    let release: ((page: { items: HistoryItem[]; runs?: unknown[] }) => void) | undefined;
    const chat = chatOf({
      history: () => new Promise((resolve) => { release = resolve as typeof release; }),
    });
    const pending = chat.loadOlder();
    apply(chat, ev("run_cost_updated", { run_id: RUN, usage: usage(900), limit: null, cache_hint: null }, "7"));
    release?.({ items: [], runs: [{ run_id: RUN, usage: usage(100), limit: null }] });
    await pending;
    expect(costOf(chat)).toBe(900);
  });
});

function blockItem(seq: number): HistoryItem {
  return {
    kind: "block",
    id: `00000000-0000-4000-8000-${String(seq).padStart(12, "0")}`,
    block_kind: "text",
    content: `строка ${seq}`,
    content_bytes: 10,
    content_truncated: false,
    created_seq: String(seq),
    created_at: "2026-10-28T12:00:00.000Z",
    rev: 1,
    state: "final",
  };
}

/** Хаб с длинной историей: страницы по сотне, как у настоящего. */
function longHistory(total: number): ChatApi["history"] {
  const all = Array.from({ length: total }, (_, index) => blockItem(index + 1));
  return async (_id, query = {}) => {
    let list = all;
    if (query.before) list = list.filter((item) => Number(item.created_seq) < Number(query.before));
    if (query.after) list = list.filter((item) => Number(item.created_seq) > Number(query.after));
    const slice = query.after ? list.slice(0, 100) : list.slice(-100);
    const first = slice[0];
    const last = slice.at(-1);
    return {
      items: slice,
      next_before: first && Number(first.created_seq) > 1 ? first.created_seq : null,
      next_after: last && Number(last.created_seq) < total ? last.created_seq : null,
    };
  };
}

async function detach(chat: ChatStore, total: number): Promise<void> {
  const tail = await longHistory(total)(CONV, {});
  snapshot(chat, { history: tail });
  while (!chat.timeline.tailDetached) await chat.loadOlder();
}

describe("страница на границе окна", () => {
  function fullWindow() {
    const requests: Parameters<ChatApi["history"]>[1][] = [];
    const pages: PromiseWithResolvers<HistoryPage>[] = [];
    const chat = chatOf({
      history: (_id, query) => {
        requests.push(query);
        const page = Promise.withResolvers<HistoryPage>();
        pages.push(page);
        return page.promise;
      },
    });
    const items = Array.from({ length: 3000 }, (_, index) => blockItem(101 + index));
    snapshot(chat, { history: { items, next_before: "101" } });
    const id = blockItem(3101).id;
    const start = ev("block_started", {
      block_id: id, rev: 0, kind: "text", input_command_id: null, parent_block_id: null,
      agent: "a", model: "m", tool_name: null, summary: null, approved_by: null,
    }, "3101");
    const delta = ev("block_delta", { block_id: id, base_rev: 0, rev: 1, append: "строка 3101" }, "3102");
    function continuous(first: number) {
      const entries = chat.timeline.entries;
      expect(entries).toHaveLength(3000);
      expect(entries.findIndex((entry, index) => Number(entry.seq) !== first + index)).toBe(-1);
      expect(new Set(entries.map((entry) => entry.key)).size).toBe(3000);
      expect(chat.blocks.size).toBeLessThanOrEqual(3001);
    }
    return { chat, requests, pages, id, start, delta, continuous };
  }

  it("живое начало не вытесняет стык, после обрезки обе границы доступны снова", async () => {
    const { chat, pages, requests, id, start, delta, continuous } = fullWindow();
    const history = longHistory(3101);
    const older = chat.loadOlder();
    apply(chat, start, delta);
    pages[0]!.resolve(await history(CONV, requests[0]));
    await older;
    continuous(1);
    expect(chat.timeline.hasOlder).toBe(false);
    expect(chat.timeline.tailDetached).toBe(true);
    expect(chat.timeline.newerCount).toBe(1);
    expect(chat.blocks.get(id)?.text).toBe("строка 3101");
    for (const [index, first] of [101, 102, 2, 1].entries()) {
      const page = index < 2 ? chat.loadNewer() : chat.loadOlder();
      pages[index + 1]!.resolve(await history(CONV, requests[index + 1]));
      await page;
      continuous(first);
      expect(chat.timeline.hasOlder).toBe(first > 1);
      expect(chat.timeline.tailDetached).toBe(first !== 102);
    }
    expect(requests).toEqual([
      { before: "101" }, { after: "3000" }, { after: "3100" }, { before: "102" }, { before: "2" },
    ]);
    expect(chat.deltaSerial).toBe(1);
  });

  it("ошибка освобождает события один раз и повтор берёт обновлённый край", async () => {
    const { chat, pages, requests, start, delta, continuous } = fullWindow();
    const older = chat.loadOlder();
    apply(chat, start, delta);
    expect(chat.deltaSerial).toBe(0);
    pages[0]!.reject(new Error("offline"));
    await expect(older).rejects.toThrow("offline");
    continuous(102);
    expect(chat.deltaSerial).toBe(1);
    const retry = chat.loadOlder();
    expect(requests[1]).toEqual({ before: "102" });
    pages[1]!.resolve(await longHistory(3101)(CONV, requests[1]));
    await retry;
    continuous(2);
    expect(chat.deltaSerial).toBe(1);
  });

  it("снимок заменяет отложенные события, старая страница не меняет его данные", async () => {
    const { chat, pages, id, start, delta } = fullWindow();
    const older = chat.loadOlder();
    apply(chat, start, delta);
    snapshot(chat, { history: { items: [blockItem(3101)], next_before: "3101" } });
    pages[0]!.resolve({ items: [blockItem(1)] });
    await older;
    expect(chat.timeline.oldestSeq()).toBe("3101");
    expect(chat.deltaSerial).toBe(0);
    expect(chat.blocks.get(id)?.state).toBe("final");
    apply(chat, ev("request_opened", { request_id: "r", kind: "permission", payload: {} }, "3103"));
    expect(chat.requests.items.has("r")).toBe(true);
  });

  it("ошибка отменённой страницы не снимает удержание поиска", async () => {
    const { chat, pages, id, start, delta } = fullWindow();
    const older = chat.loadOlder();
    apply(chat, start);
    const search = chat.focusAt("target", "5");
    apply(chat, delta);
    pages[0]!.reject(new Error("offline"));
    await expect(older).rejects.toThrow("offline");
    expect(chat.deltaSerial).toBe(0);
    pages[1]!.resolve({ items: [blockItem(5)], next_after: "5" });
    await search;
    expect(chat.timeline.newestSeq()).toBe("5");
    expect(chat.blocks.get(id)?.text).toBe("строка 3101");
    expect(chat.deltaSerial).toBe(1);
  });

  it("встречная страница сдвинула край, повтор начинается с новой границы", async () => {
    const { chat, pages, requests, continuous } = fullWindow();
    chat.timeline.tailDetached = true;
    const history = longHistory(3101);
    const older = chat.loadOlder();
    const newer = chat.loadNewer();
    pages[1]!.resolve(await history(CONV, requests[1]));
    await newer;
    pages[0]!.resolve(await history(CONV, requests[0]));
    await older;
    continuous(102);
    const retry = chat.loadOlder();
    expect(requests[2]).toEqual({ before: "102" });
    pages[2]!.resolve(await history(CONV, requests[2]));
    await retry;
    continuous(2);
  });

  it("страница старого края не склеивается с окном, поставленным поиском", async () => {
    const { chat, pages } = fullWindow();
    const search = chat.focusAt("target", "5");
    const older = chat.loadOlder();
    pages[0]!.resolve({ items: [blockItem(5)], next_before: "5", next_after: "5" });
    await search;
    pages[1]!.resolve({ items: [blockItem(100)], next_before: "100" });
    await older;
    expect(chat.timeline.entries.map((entry) => entry.seq)).toEqual(["5"]);
    expect(chat.timeline.before).toBe("5");
    expect(chat.blocks.has(blockItem(100).id)).toBe(false);
  });
});

describe("карточки на краях полной страницы", () => {
  function withCards() {
    const history = longHistory(3049);
    const requests: Parameters<ChatApi["history"]>[1][] = [];
    let offline = false;
    const chat = chatOf({
      history: async (id, query) => {
        requests.push(query);
        if (offline) throw new Error("offline");
        return history(id, query);
      },
    });
    snapshot(chat, { history: {
      items: Array.from({ length: 3000 }, (_, i) => blockItem(50 + i)), next_before: "50",
    } });
    function card(seq: number) {
      apply(chat, ev("secret_request_changed", {
        id: `card-${seq}`, conversation_id: CONV, name: "Запрос", purpose: "Проверка",
        state: "open", revision: 1, created_at: "2026-10-28T12:00:00.000Z", updated_at: "2026-10-28T12:00:00.000Z",
      }, String(seq)));
    }
    function check(first: number, last: number, cards: number[], local = false) {
      const entries = chat.timeline.entries;
      const rows = entries.filter((entry) => entry.kind === "block");
      expect(rows).toHaveLength(last - first + 1);
      expect(rows.findIndex((entry, index) => Number(entry.seq) !== first + index)).toBe(-1);
      expect(entries.filter((entry) => entry.kind === "secret_request").map((entry) => Number(entry.seq))).toEqual(cards);
      expect(entries.filter((entry) => entry.seq === LOCAL_SEQ)).toHaveLength(local ? 1 : 0);
      expect(new Set(entries.map((entry) => entry.key)).size).toBe(entries.length);
      expect(entries).toHaveLength(3000);
      expect(chat.blocks.size).toBe(rows.length);
      expect(chat.timeline.hasOlder).toBe(first > 1);
      expect(chat.timeline.tailDetached).toBe(last < 3049);
    }
    return { chat, requests, card, check, setOffline: (value: boolean) => { offline = value; } };
  }

  function crowdedWindow(firstState = "expired") {
    const requests: Parameters<ChatApi["history"]>[1][] = [];
    const chat = chatOf({
      history: async (_id, query = {}) => {
        requests.push(query);
        const first = query.around ? 109 : query.before ? Number(query.before) - 4 : Number(query.after) + 1;
        const last = first + (query.around ? 6 : 3);
        return {
          items: Array.from({ length: last - first + 1 }, (_, i) => blockItem(first + i)),
          next_before: query.after ? null : String(first),
          next_after: query.before || last === 121 ? null : String(last),
        };
      },
    });
    // Малое окно воспроизводит давление архива без тысяч отдельных событий.
    Object.defineProperty(chat.timeline, "maxLoaded", { value: 12 });
    function card(seq: number, state = "expired") {
      apply(chat, ev("secret_request_changed", {
        id: `card-${seq}`, conversation_id: CONV, name: "Запрос", purpose: "Проверка",
        state, revision: 1, created_at: "2026-10-28T12:00:00.000Z", updated_at: "2026-10-28T12:00:00.000Z",
      }, String(seq)));
    }
    card(1, "open");
    card(2, "lost");
    card(3, firstState);
    for (let seq = 4; seq <= 10; seq++) card(seq);
    chat.timeline.upsert({ kind: "input", key: "input:local", seq: LOCAL_SEQ, input: freshInput("local", "Текст", 0) });
    function check(history: number[], cards: number[]) {
      const entries = chat.timeline.entries;
      expect(entries).toHaveLength(12);
      expect(new Set(entries.map((entry) => entry.key)).size).toBe(12);
      expect(entries.filter((entry) => entry.kind === "block").map((entry) => Number(entry.seq))).toEqual(history);
      expect(entries.filter((entry) => entry.kind === "secret_request").map((entry) => Number(entry.seq)))
        .toEqual([1, 2, ...cards]);
      expect(entries.at(-1)?.key).toBe("input:local");
      expect(chat.blocks.size).toBe(history.length);
      expect(chat.secretRequests.get("card-3")?.state).toBe(firstState);
    }
    return { chat, requests, card, check };
  }

  it("архив карточек без истории ограничен, открытые запросы и местный ввод остаются", () => {
    const { chat, card, check } = crowdedWindow();
    for (let seq = 11; seq <= 15; seq++) card(seq, "declined");
    check([], [7, 8, 9, 10, 11, 12, 13, 14, 15]);
    expect(chat.secretRequests.items.size).toBe(15);
    expect(chat.timeline.oldestSeq()).toBeNull();
    expect(chat.timeline.newestSeq()).toBeNull();
    expect(chat.timeline.hasOlder).toBe(false);
    expect(chat.timeline.tailDetached).toBe(false);
  });

  it("завершённые карточки уступают место той, которую ещё можно отозвать", async () => {
    const { chat, check } = crowdedWindow("delivered");
    await chat.focusAt(blockItem(111).id, "111");
    check([109, 110, 111, 112, 113, 114, 115], [3, 10]);
  });

  it("архив уступает место цели поиска и соседним страницам в обе стороны", async () => {
    const { chat, requests, check } = crowdedWindow();
    await chat.focusAt(blockItem(111).id, "111");
    expect(chat.timeline.entries.some((entry) => entry.seq === "111")).toBe(true);
    check([109, 110, 111, 112, 113, 114, 115], [9, 10]);
    await chat.loadOlder();
    check([105, 106, 107, 108, 109, 110, 111, 112, 113], []);
    await chat.loadNewer();
    check([109, 110, 111, 112, 113, 114, 115, 116, 117], []);
    await chat.loadNewer();
    check([113, 114, 115, 116, 117, 118, 119, 120, 121], []);
    expect(chat.timeline.tailDetached).toBe(false);
    await chat.loadOlder();
    check([109, 110, 111, 112, 113, 114, 115, 116, 117], []);
    expect(chat.timeline.tailDetached).toBe(true);
    expect(requests).toEqual([
      { around: "111", limit: 80 }, { before: "109" }, { after: "113" }, { after: "117" }, { before: "113" },
    ]);
  });

  it("карточка 3050 после обрезки не заменяет последний номер истории при повторе", async () => {
    const { chat, requests, card, check, setOffline } = withCards();
    card(3050);
    check(51, 3049, [3050]);
    await chat.loadOlder();
    expect(requests[0]).toEqual({ before: "51" });
    const last = chat.timeline.entries.findLast((entry) => entry.kind === "block")!.seq;
    setOffline(true);
    await expect(chat.loadNewer()).rejects.toThrow("offline");
    expect(requests[1]).toEqual({ after: last });
    check(1, 2999, [3050]);
    setOffline(false);
    await chat.loadNewer();
    expect(requests[2]).toEqual({ after: "2999" });
    check(51, 3049, [3050]);
  });

  it("карточки до и внутри окна и местный ввод переживают обрезку с обеих сторон", async () => {
    const { chat, requests, card, check, setOffline } = withCards();
    card(0);
    card(100);
    chat.timeline.upsert({ kind: "input", key: "input:local", seq: LOCAL_SEQ, input: freshInput("local", "Текст", 0) });
    setOffline(true);
    await expect(chat.loadOlder()).rejects.toThrow("offline");
    expect(requests[0]).toEqual({ before: "53" });
    check(53, 3049, [0, 100], true);
    setOffline(false);
    await chat.loadOlder();
    check(1, 2997, [0, 100], true);
    await chat.loadNewer();
    check(53, 3049, [0, 100], true);
    await chat.loadOlder();
    check(1, 2997, [0, 100], true);
    expect(requests.slice(1)).toEqual([{ before: "53" }, { after: "2997" }, { before: "53" }]);
  });
});

describe("лента дальше 3000 записей", () => {
  it("пока хвост оторван, очередь, активность, исполнение и ввод применяются сразу", async () => {
    const chat = chatOf({ history: longHistory(3300) });
    await detach(chat, 3300);
    apply(
      chat,
      ev("derived_changed", { activity: { state: "working" }, queue: { queued: 1 } }, "4001"),
      ev("queue_state_changed", { pause_reasons: [], hold_reasons: [], run_slot: { running: { input_id: "i1" } } }, "4002"),
      ev("execution_state_changed", { state: "running" }, "4003", "e1"),
      ev("input_queued", { input_id: "i2", input_seq: "4004", idempotency_key: "k2", state: "queued", content: [{ type: "text", text: "ещё" }] }, "4004"),
    );
    expect(chat.activity?.state).toBe("working");
    expect(chat.queue.queued).toBe(1);
    expect(chat.queue.run_slot).toEqual({ running: { input_id: "i1" } });
    expect(chat.execution?.state).toBe("running");
    expect(chat.inputs.get("k2")?.state).toBe("queued");
    expect(chat.strip().map((input) => input.key)).toEqual(["k2"]);
  });

  it("живой блок за краем окна копится в модели и считается новым, лента не меняется", async () => {
    const chat = chatOf({ history: longHistory(3300) });
    await detach(chat, 3300);
    const before = chat.timeline.entries;
    const id = "00000000-0000-4000-8000-00000000ffff";
    apply(
      chat,
      ev("block_started", { block_id: id, rev: 0, kind: "text", input_command_id: null, parent_block_id: null, agent: "a", model: "m", tool_name: null, summary: null, approved_by: null }, "4001"),
      ev("block_delta", { block_id: id, base_rev: 0, rev: 1, append: "живое" }, "4002"),
    );
    expect(chat.blocks.get(id)?.text).toBe("живое");
    expect(chat.timeline.entries).toBe(before);
    expect(chat.timeline.newerCount).toBe(1);
  });

  it("подгрузка вниз возвращает ленту к хвосту только на последней странице", async () => {
    const chat = chatOf({ history: longHistory(3300) });
    await detach(chat, 3300);
    for (let more = 0; more < 3; more += 1) await chat.loadOlder();
    let pages = 0;
    while (chat.timeline.tailDetached && pages < 100) {
      await chat.loadNewer();
      pages += 1;
    }
    expect(pages).toBeGreaterThan(1);
    expect(chat.timeline.tailDetached).toBe(false);
    expect(chat.timeline.newestSeq()).toBe("3300");
    expect(chat.timeline.entries.length).toBeLessThanOrEqual(3000);
    expect(chat.timeline.hasOlder).toBe(true);
  });

  it("кнопка к последним заменяет окно хвостом без разрыва", async () => {
    const chat = chatOf({ history: longHistory(3300) });
    await detach(chat, 3300);
    await chat.reloadTail();
    expect(chat.timeline.tailDetached).toBe(false);
    expect(chat.timeline.oldestSeq()).toBe("3201");
    expect(chat.timeline.newestSeq()).toBe("3300");
    expect(chat.timeline.hasOlder).toBe(true);
  });

  it("конец сжатия не уводит читающего старое к хвосту", async () => {
    const chat = chatOf({ history: longHistory(3300) });
    await detach(chat, 3300);
    const before = chat.timeline.entries;
    apply(chat, ev("compaction_finished", { id: "c1", ok: true }, "4001"));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(chat.timeline.tailDetached).toBe(true);
    expect(chat.timeline.entries).toBe(before);
  });

  it("снимок при оторванном окне заменяет его хвостом без разрыва", async () => {
    const chat = chatOf({ history: longHistory(3300) });
    await detach(chat, 3300);
    snapshot(chat, { history: await longHistory(3300)(CONV, {}) });
    expect(chat.timeline.tailDetached).toBe(false);
    expect(chat.timeline.oldestSeq()).toBe("3201");
    expect(chat.timeline.hasOlder).toBe(true);
  });

  it("переполненное удержание сбрасывается и просит свежий снимок", async () => {
    let release: ((page: { items: HistoryItem[] }) => void) | undefined;
    let resyncs = 0;
    const chat = chatOf({ history: () => new Promise((resolve) => { release = resolve; }) }, () => { resyncs += 1; });
    chat.open();
    const pending = chat.reloadTail();
    const id = "00000000-0000-4000-8000-00000000ffff";
    apply(chat, ev("block_started", { block_id: id, rev: 0, kind: "text", input_command_id: null, parent_block_id: null, agent: "a", model: "m", tool_name: null, summary: null, approved_by: null }, "2"));
    for (let rev = 1; rev <= 5000; rev += 1)
      apply(chat, ev("block_delta", { block_id: id, base_rev: rev - 1, rev, append: "x" }, String(rev + 2)));
    release?.({ items: [] });
    await pending;
    expect(resyncs).toBe(1);
    expect(chat.blocks.get(id)).toBeUndefined();
  });
});

describe("хвост, который не стыкуется со старым окном", () => {
  const seqs = (chat: ChatStore): number[] => chat.timeline.entries.map((entry) => Number(entry.seq));
  const holes = (list: number[]): number =>
    list.length === 0 ? 0 : list.at(-1)! - list[0]! + 1 - list.length;

  it("снимок после долгого отсутствия заменяет окно хвостом, а не оставляет дыру", async () => {
    const chat = chatOf({ history: longHistory(400) });
    snapshot(chat, { history: await longHistory(100)(CONV, {}) });
    expect(seqs(chat)).toHaveLength(100);

    // Пока подписка была отпущена, агент написал больше страницы.
    snapshot(chat, { history: await longHistory(400)(CONV, {}) });
    expect(holes(seqs(chat))).toBe(0);
    expect(chat.timeline.oldestSeq()).toBe("301");
    expect(chat.timeline.newestSeq()).toBe("400");
    expect(chat.timeline.hasOlder).toBe(true);

    // Пропущенная середина догружается обычной страницей старых.
    await chat.loadOlder();
    expect(holes(seqs(chat))).toBe(0);
    expect(seqs(chat)).toContain(250);
  });

  it("перечитанный хвост при живом окне тоже не оставляет дыру", async () => {
    const chat = chatOf({ history: longHistory(400) });
    snapshot(chat, { history: await longHistory(100)(CONV, {}) });
    await chat.reloadTail();
    expect(holes(seqs(chat))).toBe(0);
    expect(chat.timeline.oldestSeq()).toBe("301");
    expect(chat.timeline.hasOlder).toBe(true);
  });

  it("хвост, который перекрывает окно, старые записи оставляет", async () => {
    const chat = chatOf({ history: longHistory(250) });
    snapshot(chat, { history: await longHistory(200)(CONV, {}) });
    await chat.loadOlder();
    expect(seqs(chat)).toHaveLength(200);

    snapshot(chat, { history: await longHistory(250)(CONV, {}) });
    expect(holes(seqs(chat))).toBe(0);
    expect(chat.timeline.oldestSeq()).toBe("1");
    expect(chat.timeline.newestSeq()).toBe("250");

    await chat.reloadTail();
    expect(chat.timeline.oldestSeq()).toBe("1");
    expect(seqs(chat)).toHaveLength(250);
  });

  it("короткая история целиком в снимке: окно не сбрасывается", async () => {
    const chat = chatOf();
    snapshot(chat, { history: await longHistory(40)(CONV, {}) });
    const version = chat.timeline.windowVersion;
    snapshot(chat, { history: await longHistory(60)(CONV, {}) });
    expect(seqs(chat)).toHaveLength(60);
    expect(chat.timeline.windowVersion).toBe(version);
  });
});

describe("финал блока за окном снимка", () => {
  const CALL = "00000000-0000-4000-8000-0000000000c1";
  const history = (state: string): HistoryItem => ({
    kind: "block",
    id: CALL,
    block_kind: "tool_call",
    tool_name: "Task",
    content: "{}",
    content_bytes: 2,
    content_truncated: false,
    created_seq: "10",
    created_at: "2026-10-28T12:00:00.000Z",
    rev: 3,
    state,
  });
  const final = ev("block_final", { block_id: CALL, rev: 3, text: "{}", text_omitted: false, checksum: "x", summary: null }, "900");

  it("старшая страница возвращает вызову субагента его вид", async () => {
    const chat = chatOf({ history: async () => ({ items: [history("final")], next_before: null }) });
    apply(chat, final);
    await chat.loadOlder();
    const block = chat.blocks.get(CALL)!;
    expect(block.kind).toBe("tool_call");
    expect(block.toolName).toBe("Task");
    const entry = chat.timeline.entries.find((item) => item.key === `block:${CALL}`);
    expect(entry?.kind === "block" && entry.block).toBe(block);
  });

  it("лента субагента тоже берёт вид из истории", async () => {
    const chat = chatOf({
      lane: async () => ({ root: { ...history("final"), kind: undefined } as never, items: [] }),
    });
    apply(chat, final);
    const page = await chat.loadLane(CALL);
    expect(page.entries[0]!.kind === "block" && page.entries[0]!.block.kind).toBe("tool_call");
  });
});

describe("происхождение основного текста", () => {
  const TXT = "00000000-0000-4000-8000-0000000000d1";
  const started = (id: string, main?: boolean) =>
    ev(
      "block_started",
      {
        block_id: id,
        rev: 0,
        kind: "text",
        input_command_id: null,
        parent_block_id: null,
        agent: "main",
        model: "m",
        tool_name: null,
        summary: null,
        approved_by: null,
        ...(main === undefined ? {} : { main_assistant_text: main }),
      },
      "1",
    );
  const history = (id: string, main?: boolean): HistoryItem => ({
    kind: "block",
    id,
    block_kind: "text",
    content: "ответ",
    content_bytes: 10,
    content_truncated: false,
    created_seq: "2",
    created_at: "2026-10-28T12:00:00.000Z",
    rev: 1,
    state: "final",
    ...(main === undefined ? {} : { main_assistant_text: main }),
  });

  it("событие выставляет признак только из явного true", () => {
    const chat = chatOf();
    apply(chat, started(TXT, true));
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(true);
    const other = "00000000-0000-4000-8000-0000000000d2";
    apply(chat, started(other, false));
    expect(chat.blocks.get(other)!.mainAssistantText).toBe(false);
  });

  it("старое событие без поля не подтверждает текст", () => {
    const chat = chatOf();
    apply(chat, started(TXT));
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(false);
  });

  it("история выставляет признак только из явного true", async () => {
    const chat = chatOf({
      history: async () => ({ items: [history(TXT, true), history("00000000-0000-4000-8000-0000000000d3")] }),
    });
    await chat.reloadTail();
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(true);
    expect(chat.blocks.get("00000000-0000-4000-8000-0000000000d3")!.mainAssistantText).toBe(false);
  });

  it("снимок заменяет признак значением из истории", () => {
    const chat = chatOf();
    apply(chat, started(TXT, true));
    snapshot(chat, { history: { items: [history(TXT, false)], next_before: null } });
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(false);
    snapshot(chat, { history: { items: [history(TXT, true)], next_before: null } });
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(true);
  });

  it("временный блок без начала не доверяет тексту до истории", async () => {
    const chat = chatOf({ history: async () => ({ items: [history(TXT, true)] }) });
    apply(
      chat,
      ev(
        "block_final",
        { block_id: TXT, rev: 1, text: "ответ", text_omitted: false, checksum: "x", summary: null },
        "2",
      ),
    );
    expect(chat.blocks.get(TXT)!.provisional).toBe(true);
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(false);
    await chat.reloadTail();
    expect(chat.blocks.get(TXT)!.mainAssistantText).toBe(true);
  });
});

describe("revision_gap истории и диагностики хаба", () => {
  const TXT = "00000000-0000-4000-8000-0000000000d5";
  const CARD_TEXT = "<box><text>Схема</text></box>";
  const bytes = (text: string) => new TextEncoder().encode(text).length;
  const started = (id: string) =>
    ev("block_started", {
      block_id: id, rev: 0, kind: "text", input_command_id: "run-gap", parent_block_id: null,
      agent: "main", model: "m", tool_name: null, summary: null, approved_by: null, main_assistant_text: true,
    }, "1");
  const hist = (patch: Partial<HistoryItem> = {}): HistoryItem => ({
    kind: "block", id: TXT, block_kind: "text", content: CARD_TEXT,
    content_bytes: bytes(CARD_TEXT), content_truncated: false,
    created_seq: "2", created_at: "2026-10-28T12:00:00.000Z", rev: 1, state: "streaming",
    parent_block_id: null, agent: "main", model: "m", tool_name: null, summary: null,
    approved_by: null, main_assistant_text: true, input_command_id: "run-gap",
    revision_gap: true,
    ...patch,
  } as HistoryItem);
  const snap = (chat: ChatStore, item: HistoryItem) =>
    snapshot(chat, { history: { items: [item], next_before: null } });

  let view: ReturnType<typeof mount> | undefined;
  afterEach(() => {
    if (view) void unmount(view);
    view = undefined;
    document.body.textContent = "";
  });
  const mountCard = (chat: ChatStore) => {
    const block = chat.blocks.get(TXT)!;
    const target = document.createElement("div");
    document.body.appendChild(target);
    view = mount(AnswerCard, {
      target,
      props: {
        cardKey: "answer:run-gap",
        entries: [{ kind: "block", key: `block:${block.id}`, seq: "2", block }],
        folds: new FeedFolds(),
        links: blockLinks([{ kind: "block", key: `block:${block.id}`, seq: "2", block }]),
        harness: { title: "Тестовый агент" },
        conversationId: CONV,
        now: Date.parse("2026-11-29T07:43:00.000Z"),
        load: async (): Promise<BlockPage> => ({ content: "", offset: 0, next_offset: null, rev: 0, state: "final", total_bytes: 0 }),
        markable: false,
        dilEnabled: true,
      } as never,
    });
    flushSync();
    return target;
  };

  it("история потока с дырой помечает блок, и карточка не рисуется", () => {
    const chat = chatOf();
    snap(chat, hist());
    expect(chat.blocks.get(TXT)!.revisionGap).toBe(true);
    const target = mountCard(chat);
    expect(target.querySelector('[data-dil="card"]')).toBeNull();
    expect(target.querySelector("[data-dil-document]")).toBeNull();
  });

  it("подтверждённый полный финал хаба снимает дыру при том же тексте", () => {
    const chat = chatOf();
    snap(chat, hist({ state: "final" }));
    // revision_gap в строке остался (хаб его не сбрасывает), но тело полное — пропуск подтверждённо восполнен.
    expect(chat.blocks.get(TXT)!.revisionGap).toBe(false);
    const target = mountCard(chat);
    expect(target.querySelector('[data-dil="card"]')).not.toBeNull();
  });

  it("обрезанная история финал с дырой не подтверждает", () => {
    const chat = chatOf();
    snap(chat, hist({ state: "final", content_truncated: true }));
    expect(chat.blocks.get(TXT)!.revisionGap).toBe(true);
  });

  it("снимок с теми же текстом и ревизией включает и выключает карточку одной дырой", () => {
    const chat = chatOf();
    snap(chat, hist({ state: "final" }));
    const target = mountCard(chat);
    expect(target.querySelector('[data-dil="card"]')).not.toBeNull();

    // Та же строка, тот же rev и текст: подтверждённого финала больше нет.
    snap(chat, hist({ state: "streaming" }));
    flushSync();
    expect(chat.blocks.get(TXT)!.revisionGap).toBe(true);
    expect(target.querySelector('[data-dil="card"]')).toBeNull();

    snap(chat, hist({ state: "final" }));
    flushSync();
    expect(chat.blocks.get(TXT)!.revisionGap).toBe(false);
    expect(target.querySelector('[data-dil="card"]')).not.toBeNull();
  });

  it("диагностика хаба помечает дыру, не меняя состояние и учёт транспорта", () => {
    const chat = chatOf();
    apply(chat, started(TXT));
    apply(chat, ev("block_delta", { block_id: TXT, base_rev: 0, rev: 1, append: CARD_TEXT }, "2"));
    const block = chat.blocks.get(TXT)!;
    expect(block.state).toBe("streaming");
    expect(block.sawGap).toBe(false);

    apply(chat, ev("block_revision_gap", { block_id: TXT, current_rev: 1, base_rev: 4, rev: 5 }, "3"));
    expect(chat.diagnostics.length).toBeGreaterThan(0);
    expect(block.revisionGap).toBe(true);
    // Диагностика — знание о полноте, а не транспорт: состояние и локальный sawGap прежние.
    expect(block.state).toBe("streaming");
    expect(block.sawGap).toBe(false);

    // Канонический полный финал снимает дыру.
    apply(chat, ev("block_final", { block_id: TXT, rev: 5, text: CARD_TEXT, text_omitted: false, checksum: "x", summary: null }, "4"));
    expect(block.state).toBe("final");
    expect(block.revisionGap).toBe(false);
  });

  it("финал без текста дыру не снимает", () => {
    const chat = chatOf();
    apply(chat, started(TXT));
    apply(chat, ev("block_delta", { block_id: TXT, base_rev: 0, rev: 1, append: CARD_TEXT }, "2"));
    const block = chat.blocks.get(TXT)!;
    block.revisionGap = true;
    apply(chat, ev("block_final", { block_id: TXT, rev: 2, text_omitted: true, checksum: "x", summary: null }, "3"));
    expect(block.revisionGap).toBe(true);
  });
});

describe("отметка прочтения", () => {
  it("последняя отметка внутри паузы уходит, когда пауза кончится", () => {
    const reads: string[] = [];
    const clock = new FakeClock(1);
    const chat = chatOf({ markRead: async (_id, seq) => { reads.push(seq); } }, undefined, clock);
    chat.markRead("5");
    clock.advance(500);
    chat.markRead("6");
    chat.markRead("7");
    expect(reads).toEqual(["5"]);
    clock.advance(1500);
    expect(reads).toEqual(["5", "7"]);
    clock.advance(5000);
    expect(reads).toEqual(["5", "7"]);
  });

  it("отметка, не дошедшая до хаба, уходит повтором, пока её не примут", async () => {
    const reads: string[] = [];
    let offline = true;
    const clock = new FakeClock(1);
    const chat = chatOf(
      {
        markRead: async (_id, seq) => {
          reads.push(seq);
          if (offline) throw new Error("network");
        },
      },
      undefined,
      clock,
    );
    chat.open();
    chat.markRead("5");
    await Promise.resolve();
    // Лента зовёт отметку только на новой записи: тот же номер должен уйти сам.
    clock.advance(2000);
    expect(reads).toEqual(["5", "5"]);
    await Promise.resolve();
    offline = false;
    clock.advance(4000);
    expect(reads).toEqual(["5", "5", "5"]);
    await Promise.resolve();
    clock.advance(600_000);
    expect(reads).toEqual(["5", "5", "5"]);
  });

  it("после закрытия чата потерянная отметка не повторяется сама, но уходит при возврате", async () => {
    const reads: string[] = [];
    let offline = true;
    const clock = new FakeClock(1);
    const chat = chatOf(
      {
        markRead: async (_id, seq) => {
          reads.push(seq);
          if (offline) throw new Error("network");
        },
      },
      undefined,
      clock,
    );
    chat.open();
    chat.markRead("5");
    chat.close();
    await Promise.resolve();
    clock.advance(600_000);
    expect(reads).toEqual(["5"]);
    offline = false;
    chat.open();
    chat.markRead("5");
    expect(reads).toEqual(["5", "5"]);
  });
});

describe("правило автопинка", () => {
  const rule = (patch: Record<string, unknown> = {}) => ({
    session_id: CONV,
    enabled: true,
    state: "watching",
    idle_minutes: 3,
    background_minutes: 10,
    max_consecutive: 3,
    max_total: 20,
    done_markers: ["STATUS: DONE", "STATUS: BLOCKED"],
    context_warn_percent: 80,
    set_by: "agent",
    set_by_session: null,
    notify_session_id: null,
    consecutive: 0,
    total: 1,
    held: false,
    ...patch,
  });

  it("живое событие ставит правило, а снимок после переподключения его перечитывает", () => {
    const chat = chatOf();
    apply(chat, ev("nudge_changed", { ...rule(), detail: "held" }, "2"));
    expect(chat.nudge?.state).toBe("watching");

    snapshot(chat, {
      nudge: rule({ state: "pending", idle_minutes: 6 }),
      nudge_events: [
        {
          id: "00000000-0000-4000-8000-0000000000e1",
          at: "2026-11-05T12:00:00.000Z",
          attempt: 1,
          outcome: "nudged",
          signals: { no_marker: true },
        },
      ],
    });
    expect(chat.nudge?.state).toBe("pending");
    expect(chat.nudge?.idle_minutes).toBe(6);
    expect(chat.nudgeEvents).toHaveLength(1);

    apply(chat, ev("nudge_changed", { ...rule(), detail: "cleared" }, "3"));
    expect(chat.nudge).toBeNull();
    expect(chat.nudgeEvents).toHaveLength(1);
  });
});

describe("prompt suggestion", () => {
  it("comes from the snapshot, follows the event and is cleared by null", () => {
    const chat = chatOf();
    snapshot(chat, { prompt_suggestion: { text: "добавь тесты" } });
    expect(chat.promptSuggestion).toBe("добавь тесты");
    apply(chat, ev("prompt_suggestion_changed", {
      conversation_id: CONV,
      suggestion: { text: "запусти сборку", execution_id: "00000000-0000-4000-8000-0000000000e1", created_at: "2026-10-28T12:00:00.000Z" },
    }, "2"));
    expect(chat.promptSuggestion).toBe("запусти сборку");
    apply(chat, ev("prompt_suggestion_changed", { conversation_id: CONV, suggestion: null }, "3"));
    expect(chat.promptSuggestion).toBeNull();
    snapshot(chat, { prompt_suggestion: { text: "снова" } });
    snapshot(chat, {});
    expect(chat.promptSuggestion).toBeNull();
  });

  it("never reaches the shared draft", () => {
    const chat = chatOf();
    snapshot(chat, { prompt_suggestion: { text: "добавь тесты" } });
    expect(chat.draft).toBeNull();
  });
});

describe("записи незнакомого вида", () => {
  const AT = "2026-10-28T12:00:00.000Z";
  const input = (n: number): HistoryItem => ({
    kind: "input",
    id: `i${n}`,
    idempotency_key: `k${n}`,
    state: "accepted",
    content: [{ type: "text", text: `сообщение ${n}` }],
    attachments: [],
    created_seq: String(n),
    feed_seq: String(n),
    created_at: AT,
  });
  // Вид, который появится на хабе позже, чем обновится открытое приложение.
  const unknown = (fields: Record<string, unknown>): HistoryItem =>
    ({ kind: "future_kind", id: "f1", created_at: AT, ...fields }) as unknown as HistoryItem;
  const keys = (chat: ChatStore): string[] => chat.timeline.entries.map((entry) => entry.key);

  it("страница истории показывает известные записи вокруг незнакомой", () => {
    const chat = chatOf();
    snapshot(chat, { history: { items: [input(1), unknown({ created_seq: "2" }), input(3)] } });
    expect(keys(chat)).toEqual(["input:k1", "input:k3"]);
    expect([...chat.inputs.keys()]).toEqual(["k1", "k3"]);
  });

  it("незнакомая запись без номера в ленте не ломает загрузку хвоста", async () => {
    const page = { items: [input(5), unknown({}), input(6)], next_before: "5" };
    const chat = chatOf({ history: async () => page });
    snapshot(chat, { history: page });
    await chat.reloadTail();
    expect(keys(chat)).toEqual(["input:k5", "input:k6"]);
  });

  it("указатель хаба учитывает незнакомые записи, без него край берётся по известным", async () => {
    const asked: ({ before?: string; after?: string } | undefined)[] = [];
    const chat = chatOf({
      history: async (_id, query) => {
        asked.push(query);
        return { items: [] };
      },
    });
    snapshot(chat, {
      history: {
        items: [unknown({ created_seq: "4" }), input(5), input(6), unknown({ id: "f2", created_seq: "7" })],
        next_before: "4",
      },
    });
    await chat.loadOlder();
    await chat.loadNewer();
    expect(asked).toEqual([{ before: "4" }, { after: "6" }]);
  });

  it("страница старых из одних незнакомых записей не останавливает прокрутку", async () => {
    const asked: (string | undefined)[] = [];
    const chat = chatOf({
      history: async (_id, query) => {
        asked.push(query?.before);
        return query?.before === "9"
          ? { items: [unknown({ created_seq: "8" })], next_before: "8" }
          : { items: [input(7)] };
      },
    });
    snapshot(chat, { history: { items: [input(9)], next_before: "9" } });
    await chat.loadOlder();
    expect(asked).toEqual(["9", "8"]);
    expect(keys(chat)).toEqual(["input:k7", "input:k9"]);
    expect(chat.timeline.hasOlder).toBe(false);
  });

  it("страница новых из одних незнакомых записей не держит окно оторванным", async () => {
    const asked: (string | undefined)[] = [];
    const chat = chatOf({
      history: async (_id, query) => {
        if (query?.around) return { items: [input(1)], next_after: "1" };
        asked.push(query?.after);
        return query?.after === "1"
          ? { items: [unknown({ created_seq: "2" })], next_after: "2" }
          : { items: [input(3)] };
      },
    });
    await chat.focusMessage("i1", "1");
    await chat.loadNewer();
    expect(asked).toEqual(["1", "2"]);
    expect(keys(chat)).toEqual(["input:k1", "input:k3"]);
    expect(chat.timeline.tailDetached).toBe(false);
  });

  it("незнакомое живое событие не меняет ленту и не мешает следующим", () => {
    const chat = chatOf();
    snapshot(chat, { history: { items: [input(1)] } });
    apply(chat, ev("future_event", { id: "f1" }, "2"), ev("queue_paused", {}, "3"));
    expect(keys(chat)).toEqual(["input:k1"]);
    expect(chat.unknownKinds).toBe(1);
    expect(chat.queuePausedCount).toBe(1);
  });
});

describe("неизвестное состояние ввода", () => {
  it("не выдаёт его за очередь", () => {
    const chat = chatOf();
    apply(
      chat,
      ev(
        "input_queued",
        {
          input_id: "i1",
          input_seq: "1",
          idempotency_key: "k1",
          state: "queued",
          content: [{ type: "text", text: "привет" }],
        },
        "1",
      ),
      ev("input_state_changed", { input_id: "i1", state: "future_state" }, "2"),
    );
    expect(chat.inputs.get("k1")?.state).toBe("unknown");
  });
});

describe("отправленный ввод после пропущенного input_queued", () => {
  const committed = (key: string) => ({
    key,
    kind: "input",
    conversationId: CONV,
    body: { content: [{ type: "text", text: "ушло" }] },
    state: "committed",
    attempts: 1,
    createdAt: 0,
  });

  function local(chat: ChatStore, key: string): void {
    const input = freshInput(key, "ушло", 0);
    chat.inputs.set(key, input);
    chat.timeline.upsert({ kind: "input", key: `input:${key}`, seq: LOCAL_SEQ, input });
  }

  it("убирает подтверждённый ввод, которого нет ни в очереди, ни на странице", () => {
    const chat = chatOf({}, undefined, undefined, {
      ops: new Map([["k-stale", committed("k-stale")]]) as never,
    });
    local(chat, "k-stale");

    snapshot(chat, { history: { items: [] } });

    expect(chat.inputs.has("k-stale")).toBe(false);
    expect(chat.timeline.entries.some((entry) => entry.key === "input:k-stale")).toBe(false);
    // Позднее input_queued снова заводит запись.
    apply(
      chat,
      ev(
        "input_queued",
        {
          input_id: "i-stale",
          input_seq: "5",
          idempotency_key: "k-stale",
          state: "queued",
          content: [{ type: "text", text: "ушло" }],
        },
        "5",
      ),
    );
    expect(chat.inputs.get("k-stale")).toMatchObject({ id: "i-stale", state: "queued" });
  });

  it("оставляет ввод, который ещё не подтверждён или стоит в очереди", () => {
    const chat = chatOf({}, undefined, undefined, {
      ops: new Map([
        ["k-saving", { ...committed("k-saving"), state: "saving" }],
        ["k-queued", committed("k-queued")],
      ]) as never,
    });
    local(chat, "k-saving");
    local(chat, "k-queued");

    snapshot(chat, {
      history: { items: [] },
      queue: { queued: [{ id: "i-queued", idempotency_key: "k-queued", state: "queued", content: [{ type: "text", text: "в очереди" }], attachments: [], created_seq: "4", created_at: "2026-10-28T12:00:00.000Z" } as never] },
    });

    expect(chat.inputs.has("k-saving")).toBe(true);
    expect(chat.inputs.has("k-queued")).toBe(true);
  });
});

describe("замена хвоста ленты", () => {
  const call = "00000000-0000-4000-8000-00000000c001";
  const child = "00000000-0000-4000-8000-00000000c002";

  it("освобождает блоки субагента, на которые больше не ссылается окно", () => {
    const chat = chatOf();
    snapshot(chat, {
      history: {
        items: [
          {
            ...blockItem(1),
            id: call,
            block_kind: "tool_call",
            tool_name: "Agent",
            content: "",
            content_bytes: 0,
          } as HistoryItem,
          {
            ...blockItem(2),
            id: child,
            parent_block_id: call,
            content: "ответ субагента",
          } as HistoryItem,
        ],
      },
    });
    expect(chat.blocks.has(call)).toBe(true);
    expect(chat.blocks.has(child)).toBe(true);

    snapshot(chat, { history: { items: [] } });

    expect(chat.blocks.has(call)).toBe(false);
    expect(chat.blocks.has(child)).toBe(false);
  });

  it("замена тела блоком истории снимает ожидающие дельты и старую догрузку", () => {
    const chat = chatOf();
    const id = "00000000-0000-4000-8000-00000000c003";
    apply(
      chat,
      ev(
        "block_started",
        {
          block_id: id,
          rev: 0,
          kind: "text",
          input_command_id: null,
          parent_block_id: null,
          agent: "a",
          model: "m",
          tool_name: null,
          summary: null,
          approved_by: null,
        },
        "1",
      ),
      ev("block_delta", { block_id: id, base_rev: 0, rev: 1, append: "A" }, "2"),
    );
    const block = chat.blocks.get(id)!;
    // Так выглядит блок после дыры: дельта ждёт догрузки тела.
    block.pending.push({ base: 5, rev: 6, append: "B" });
    block.state = "stale";
    block.sawGap = true;
    expect(block.pending).toHaveLength(1);
    const ticket = block.ticket;

    snapshot(chat, {
      history: {
        items: [
          {
            ...blockItem(1),
            id,
            content: "тело из истории",
            rev: 6,
            state: "streaming",
          } as HistoryItem,
        ],
      },
    });

    expect(block.body).toBe("тело из истории");
    expect(block.pending).toEqual([]);
    expect(block.ticket).toBeGreaterThan(ticket);
  });
});

describe("место чтения после переподключения", () => {
  function pendingHistory(conversationSnapshot: ChatApi["conversationSnapshot"] = async () => ({ cursor: "0", data: {} })) {
    const requests: Parameters<ChatApi["history"]>[1][] = [];
    const pages: PromiseWithResolvers<HistoryPage>[] = [];
    const chat = chatOf({
      conversationSnapshot,
      history: (_id, query) => {
        requests.push(query);
        const page = Promise.withResolvers<HistoryPage>();
        pages.push(page);
        return page.promise;
      },
    });
    snapshot(chat, { history: { items: [blockItem(19), blockItem(20)], next_before: "19" } });
    return { chat, requests, pages };
  }

  function read(chat: ChatStore) {
    const anchor = { key: chat.timeline.entries[1]!.key, seq: "20", offset: -73 };
    const placed: typeof anchor[] = [];
    chat.timeline.reader = { capture: () => anchor, restore: (item) => placed.push(item) };
    return placed;
  }

  const gap = { detail: { title: "Новая тема" }, history: { items: [blockItem(500)], next_before: "500" } };

  function reconnect() {
    const response = Promise.withResolvers<{ cursor: string; data: SnapshotData }>();
    const { chat, requests, pages } = pendingHistory(() => response.promise);
    const live = { ...blockItem(500), state: "streaming", content: "a", content_bytes: 1 } as HistoryItem;
    const subscribed = Promise.withResolvers<string | undefined>();
    let subscription = "";
    const scope = new ScopeSync(`conversation:${CONV}`, chat.applier, {
      now: () => 0, rng: () => 0, schedule: () => () => undefined,
      send: (op) => {
        if (op.op === "subscribe") {
          subscription = op.id;
          subscribed.resolve(op.after);
        }
        return true;
      },
    });
    scope.onTransportOpen();
    scope.start();
    async function deliver(cursor = "500", history: HistoryPage = { ...gap.history, items: [live] }, event?: HubEvent) {
      response.resolve({ cursor, data: { ...gap, history } });
      expect(await subscribed.promise).toBe(cursor);
      expect(scope.cursor).toBe(cursor);
      if (event) {
        scope.onFrame({ op: "event", id: subscription, event });
        scope.flushNow();
        expect(scope.cursor).toBe(event.scope_seq);
      }
      expect(chat.detail?.title).toBe("Новая тема");
      scope.stop();
    }
    const delta = (rev: number) => apply(chat, ev("block_delta", {
      block_id: live.id, base_rev: rev - 1, rev, append: String(rev),
    }, String(499 + rev)));
    return { chat, requests, pages, deliver, delta, live };
  }

  const finish = ev("compaction_finished", { id: "episode", trigger: "auto", ok: true }, "21");
  const next = ev("compaction_started", { id: "next", trigger: "auto" }, "22");

  it("фоновое уточнение сжатия не отменяет восстановление места по задержанному снимку", async () => {
    const { chat, requests, pages, deliver, delta, live } = reconnect();
    const placed = read(chat);
    apply(chat, finish);
    await deliver();
    expect(requests).toEqual([{}, { around: "20", limit: 80 }]);
    delta(2);
    pages[0]!.resolve({ items: [blockItem(21)] });
    await pages[0]!.promise;
    expect(chat.deltaSerial).toBe(0);
    pages[1]!.resolve({ items: [blockItem(20)], next_after: "20" });
    await chat.restoring;
    expect(placed).toEqual([{ key: chat.timeline.entries[0]!.key, seq: "20", offset: -73 }]);
    expect(chat.blocks.has(blockItem(21).id)).toBe(false);
    expect(chat.blocks.get(live.id)?.text).toBe("a2");
  });

  it("уточнение сжатия во время поиска внутри окна не превращает его в переход вниз", async () => {
    const { chat, requests, pages, deliver, delta, live } = reconnect();
    const placed = read(chat);
    await chat.focusAt(blockItem(19).id, "19");
    const navigation = chat.navigation;
    apply(chat, finish);
    await deliver();
    expect(chat.navigation).toBe(navigation);
    expect(chat.timeline.oldestSeq()).toBe("19");
    expect(chat.timeline.tailDetached).toBe(true);
    delta(2);
    expect(chat.blocks.get(live.id)?.text).toBe("a2");
    pages[0]!.resolve({ items: [blockItem(21)] });
    await pages[0]!.promise;
    expect(chat.timeline.oldestSeq()).toBe("19");
    expect(requests).toEqual([{}]);
    expect(placed).toEqual([]);
  });

  it("после поиска отложенный финиш сжатия не меняет цель и не теряет следующий старт", async () => {
    const { chat, requests, pages } = pendingHistory();
    const search = chat.focusAt("target", "5");
    const navigation = chat.navigation;
    apply(chat, finish, next);
    pages[0]!.resolve({ items: [blockItem(5), blockItem(20)] });
    await search;
    expect(requests).toEqual([{ around: "5", limit: 80 }, {}]);
    expect(chat.navigation).toBe(navigation);
    const keys = () => chat.timeline.entries.map((entry) => entry.key);
    expect(keys()).not.toContain("compaction:next");
    // Выдача страницы и применение отложенной пачки — разные события.
    const replayed = Promise.withResolvers<void>();
    const upsert = chat.timeline.upsert.bind(chat.timeline);
    chat.timeline.upsert = (entry) => {
      upsert(entry);
      if (entry.key === "compaction:next") replayed.resolve();
    };
    pages[1]!.resolve({ items: [blockItem(20), {
      kind: "compaction", id: "episode", trigger: "auto", ok: true,
      created_seq: "21", created_at: "2026-10-28T12:00:00.000Z",
    }], next_before: "20" });
    await replayed.promise;
    expect(chat.navigation).toBe(navigation);
    expect(chat.timeline.oldestSeq()).toBe("5");
    expect(keys().slice(-2)).toEqual(["compaction:episode", "compaction:next"]);
  });

  for (const snapshotFirst of [true, false]) {
    const order = snapshotFirst ? "снимок первым" : "снимок последним";
    it(`поиск до 200 сохраняет хвост снимка и событие 202, ${order}`, async () => {
      const { chat, requests, pages, deliver } = reconnect();
      const around = { items: Array.from({ length: 25 }, (_, i) => blockItem(176 + i)), next_before: "176", next_after: null };
      const updated = { ...blockItem(200), content: "updated", rev: 2, state: "streaming", main_assistant_text: true } as HistoryItem;
      const snapshotPage = { items: [blockItem(199), updated, blockItem(201)], next_before: "199" };
      const start = ev("block_started", { block_id: blockItem(202).id, rev: 0, kind: "text" }, "202");
      const search = chat.focusAt(blockItem(195).id, "195");
      const navigation = chat.navigation;
      if (snapshotFirst) {
        await deliver("201", snapshotPage, start);
        expect(chat.blocks.has(blockItem(202).id)).toBe(false);
      }
      pages[0]!.resolve(around);
      await search;
      if (!snapshotFirst) await deliver("201", snapshotPage, start);
      expect(chat.navigation).toBe(navigation);
      expect(requests).toEqual([{ around: "195", limit: 80 }]);
      expect(chat.timeline.entries.map((entry) => Number(entry.seq))).toEqual(Array.from({ length: 27 }, (_, i) => 176 + i));
      expect(chat.blocks.get(updated.id)).toMatchObject({ text: "updated", rev: 2, mainAssistantText: true });
      expect(chat.timeline.before).toBe("176");
      expect(chat.timeline.tailDetached).toBe(false);
      expect(chat.liveArrivalSerial).toBe(1);
    });

    it(`устаревший конец поиска не приклеивается через пропуск, ${order}`, async () => {
      const { chat, requests, pages, deliver } = reconnect();
      const search = chat.focusAt(blockItem(195).id, "195");
      if (snapshotFirst) await deliver();
      pages[0]!.resolve({ items: [blockItem(195), blockItem(200)], next_before: "195", next_after: null });
      await search;
      if (!snapshotFirst) await deliver();
      expect(chat.timeline.entries.map((entry) => entry.seq)).toEqual(["195", "200"]);
      expect(chat.timeline.tailDetached).toBe(true);
      const forward = chat.loadNewer();
      expect(requests[1]).toEqual({ after: "200" });
      pages[1]!.resolve({ items: [blockItem(201)], next_after: "201" });
      await forward;
      expect(chat.timeline.newestSeq()).toBe("201");
      expect(chat.timeline.tailDetached).toBe(true);
    });

    it(`сохраняет одноразовый переход за край окна и продолжение ответа, ${order}`, async () => {
      const { chat, requests, pages, deliver, delta, live } = reconnect();
      const placed = read(chat);
      chat.requestBlockJump(blockItem(5).id, "5");
      const request = chat.takeJumpRequest()!;
      const search = chat.focusAt(request.blockId!, request.seq);
      const navigation = chat.navigation;
      if (snapshotFirst) {
        await deliver();
        delta(2);
      }
      pages[0]!.resolve({ items: [blockItem(5)], next_after: "5" });
      await search;
      if (!snapshotFirst) {
        await deliver();
        delta(2);
      }
      expect(chat.timeline.entries.map((entry) => entry.seq)).toEqual(["5"]);
      expect(chat.navigation).toBe(navigation);
      expect(chat.takeJumpRequest()).toBeNull();
      expect(requests).toEqual([{ around: "5", limit: 80 }]);
      expect(placed).toEqual([]);
      delta(3);
      expect(chat.blocks.get(live.id)?.text).toBe("a23");
      expect(chat.deltaSerial).toBe(2);
    });

    it(`не возвращает старый якорь поверх перехода вниз, ${order}`, async () => {
      const { chat, requests, pages, deliver, live, delta } = reconnect();
      const placed = read(chat);
      chat.timeline.tailDetached = true;
      const tail = chat.reloadTail();
      const navigation = chat.navigation;
      if (snapshotFirst) {
        await deliver();
        delta(2);
      }
      pages[0]!.resolve({ items: [live], next_before: "500" });
      await tail;
      if (!snapshotFirst) {
        await deliver();
        delta(2);
      }
      expect(chat.navigation).toBe(navigation);
      expect(chat.timeline.tailDetached).toBe(false);
      expect(chat.timeline.newestSeq()).toBe("500");
      expect(requests).toEqual([{}]);
      expect(placed).toEqual([]);
      expect(chat.blocks.get(live.id)?.text).toBe("a2");
      expect(chat.deltaSerial).toBe(1);
    });
  }

  it("переполнение после снимка при поиске запрашивает одно восстановление", async () => {
    const response = Promise.withResolvers<{ cursor: string; data: SnapshotData }>();
    const page = Promise.withResolvers<HistoryPage>();
    let resyncs = 0;
    const chat = chatOf({ conversationSnapshot: () => response.promise, history: () => page.promise }, () => resyncs++);
    chat.open();
    const reconnect = chat.applier.loadSnapshot();
    const search = chat.focusAt(blockItem(195).id, "195");
    response.resolve({ cursor: "201", data: { history: { items: [blockItem(200), blockItem(201)], next_before: "200" } } });
    const { data, cursor } = await reconnect;
    chat.applier.applySnapshot(data, cursor);
    for (let seq = 202; seq <= 2300; seq++)
      apply(chat, ev("block_delta", { block_id: blockItem(201).id, rev: seq - 200, append: "x" }, String(seq)));
    expect(resyncs).toBe(0);
    page.resolve({ items: [blockItem(195), blockItem(200)], next_after: null });
    await search;
    expect(chat.timeline.newestSeq()).toBe("201");
    expect(chat.deltaSerial).toBe(0);
    expect(resyncs).toBe(1);
    chat.close();
    expect(resyncs).toBe(1);
  });

  it("снимок уже вернул хвост, поздний отказ страницы не мешает доводке и событиям", async () => {
    const { chat, pages, deliver, delta, live } = reconnect();
    chat.timeline.tailDetached = true;
    const tail = chat.reloadTail();
    await deliver();
    pages[0]!.reject(new Error("offline"));
    await expect(tail).resolves.toBeUndefined();
    delta(2);
    expect(chat.blocks.get(live.id)?.text).toBe("a2");
    expect(chat.timeline.newestSeq()).toBe("500");
  });

  it("закрытие до ответа снимка отменяет переход, повторно окно не ставится", async () => {
    const { chat, pages, requests, deliver, delta, live } = reconnect();
    const search = chat.focusAt("target", "5");
    chat.close();
    await deliver();
    pages[0]!.resolve({ items: [blockItem(5)] });
    await search;
    expect(chat.timeline.newestSeq()).toBe("500");
    expect(requests).toEqual([{ around: "5", limit: 80 }]);
    delta(2);
    expect(chat.blocks.get(live.id)?.text).toBe("a2");
  });

  it("оставляет цель внутри окна при запоздалом снимке и ошибке предыдущего поиска", async () => {
    const { chat, pages, requests, deliver, delta, live } = reconnect();
    const placed = read(chat);
    const stale = chat.focusMessage("old", "5");
    await chat.focusAt(blockItem(19).id, "19");
    const navigation = chat.navigation;
    await deliver();
    pages[0]!.reject(new Error("offline"));
    await expect(stale).rejects.toThrow("offline");
    expect(chat.navigation).toBe(navigation);
    expect(chat.timeline.oldestSeq()).toBe("19");
    expect(chat.timeline.tailDetached).toBe(true);
    expect(requests).toEqual([{ around: "5", limit: 80 }]);
    expect(placed).toEqual([]);
    delta(2);
    expect(chat.blocks.get(live.id)?.text).toBe("a2");
  });

  it("не расходует ожидающую просьбу и не возобновляет переход закрытого чата", async () => {
    const { chat, pages, requests, deliver } = reconnect();
    chat.requestJump("input", "5");
    await deliver();
    const request = chat.takeJumpRequest()!;
    const search = chat.focusMessage(request.inputId, request.seq);
    chat.close();
    pages[0]!.resolve({ items: [blockItem(5)], next_after: "5" });
    await search;
    expect(requests).toEqual([{ around: "5", limit: 80 }]);
    expect(chat.timeline.newestSeq()).toBe("500");
    expect(chat.takeJumpRequest()).toBeNull();
  });

  it("оставляет хвост без дополнительного запроса у низа", () => {
    const { chat, requests } = pendingHistory();
    snapshot(chat, gap);
    expect(requests).toEqual([]);
    expect(chat.timeline.oldestSeq()).toBe("500");
  });

  it("отбрасывает старую страницу даже при сохранении окна", async () => {
    const { chat, pages, requests } = pendingHistory();
    read(chat);
    const loading = chat.loadOlder();
    snapshot(chat, { history: { items: [blockItem(20), blockItem(21)], next_before: "20" } });
    pages[0]!.resolve({ items: [blockItem(1)] });
    await loading;
    expect(requests).toEqual([{ before: "19" }]);
    expect(chat.timeline.oldestSeq()).toBe("19");
    expect(chat.blocks.has(blockItem(1).id)).toBe(false);
  });

  it("последний поиск побеждает до изменения общих блоков, даже если первый ответ запоздал", async () => {
    const { chat, pages } = pendingHistory();
    const first = chat.focusAt("a", "1");
    const second = chat.focusAt("b", "5");
    pages[1]!.resolve({ items: [blockItem(5)], next_after: "5" });
    await second;
    apply(chat, ev("request_opened", { request_id: "r1", kind: "permission", payload: {} }, "501"));
    expect(chat.requests.items.has("r1")).toBe(true);
    pages[0]!.resolve({ items: [blockItem(1)] });
    await first;
    expect(chat.timeline.oldestSeq()).toBe("5");
    expect(chat.blocks.has(blockItem(1).id)).toBe(false);
  });

  it("поиск внутри окна отменяет запрос за его пределами", async () => {
    const { chat, pages } = pendingHistory();
    const lookup = chat.focusAt("a", "1");
    await chat.focusAt(blockItem(20).id, "20");
    pages[0]!.resolve({ items: [blockItem(1)] });
    await lookup;
    expect(chat.timeline.oldestSeq()).toBe("19");
  });

  it("при разрыве держит окно до ответа и листает в обе стороны по указателям хаба", async () => {
    const { chat, requests, pages } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, gap);
    expect(chat.detail?.title).toBe("Новая тема");
    expect(chat.timeline.newestSeq()).toBe("20");
    expect(chat.timeline.tailDetached).toBe(true);
    expect(requests).toEqual([{ around: "20", limit: 80 }]);
    pages[0]!.resolve({ items: [blockItem(20)], next_before: "18", next_after: "22" });
    await chat.restoring;
    expect(placed).toEqual([{ key: chat.timeline.entries[0]!.key, seq: "20", offset: -73 }]);
    const back = chat.loadOlder();
    pages[1]!.resolve({ items: [blockItem(17)] });
    await back;
    const forward = chat.loadNewer();
    pages[2]!.resolve({ items: [blockItem(25)], next_after: "25" });
    await forward;
    expect(chat.timeline.tailDetached).toBe(true);
    const last = chat.loadNewer();
    pages[3]!.resolve({ items: [blockItem(500)] });
    await last;
    expect(requests.slice(1)).toEqual([{ before: "18" }, { after: "22" }, { after: "25" }]);
    expect(chat.timeline.entries.map((entry) => entry.seq)).toEqual(["17", "20", "25", "500"]);
    expect(chat.timeline.tailDetached).toBe(false);
    expect(chat.timeline.hasOlder).toBe(false);
  });

  it("живое продолжение хвоста не теряется при восстановлении отдельного окна", async () => {
    const { chat, pages } = pendingHistory();
    read(chat);
    const live = { ...blockItem(500), state: "streaming", content: "a", content_bytes: 1 } as HistoryItem;
    snapshot(chat, { history: { items: [live], next_before: "500" } });
    apply(chat, ev("block_delta", { block_id: live.id, base_rev: 1, rev: 2, append: "b" }, "501"));
    pages[0]!.resolve({ items: [blockItem(20)], next_after: "20" });
    await chat.restoring;
    expect(chat.blocks.get(live.id)?.text).toBe("ab");
    expect(chat.timeline.newestSeq()).toBe("20");
    apply(chat, ev("block_delta", { block_id: live.id, base_rev: 2, rev: 3, append: "c" }, "502"));
    expect(chat.blocks.get(live.id)?.text).toBe("abc");
  });

  it("откат на хвосте скрывает восстановленную запись, отмена снова её открывает", async () => {
    const { chat, pages } = pendingHistory();
    read(chat);
    snapshot(chat, gap);
    apply(chat, ev("session_rewound", {
      id: "rewind", input_id: "input", from_seq: "19", state: "pending", hidden_items: 2,
      excerpt_bytes: 0, truncated: false, restore_text_bytes: 0, restore_attachments: [],
    }, "501"));
    pages[0]!.resolve({ items: [blockItem(20)], next_after: "20" });
    await chat.restoring;
    const block = chat.blocks.get(blockItem(20).id)!;
    expect(block.rewoundBy).toBe("rewind");
    apply(chat, ev("rewind_updated", { id: "rewind", state: "undone" }, "502"));
    expect(block.rewoundBy).toBeNull();
  });

  it("пустой ответ вокруг удалённого места не оставляет старые строки", async () => {
    const { chat, pages } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, gap);
    pages[0]!.resolve({ items: [] });
    await chat.restoring;
    expect(chat.timeline.entries).toEqual([]);
    expect(chat.timeline.tailDetached).toBe(false);
    expect(placed).toEqual([]);
  });

  it("явный конец истории убирает удалённые записи до начала снимка", () => {
    const { chat, requests } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, { history: { items: [blockItem(21), blockItem(22)], next_before: null } });
    expect(chat.timeline.oldestSeq()).toBe("21");
    expect(chat.timeline.hasOlder).toBe(false);
    expect(placed).toEqual([{ key: chat.timeline.entries[0]!.key, seq: "21", offset: 0 }]);
    expect(requests).toEqual([]);
  });

  it("не обращается за старшей страницей повторно по тому же указателю", async () => {
    const { chat, requests, pages } = pendingHistory();
    const pending = chat.loadOlder();
    pages[0]!.resolve({ items: [], next_before: "19" });
    await expect(pending).rejects.toThrow("history cursor did not advance");
    expect(requests).toEqual([{ before: "19" }]);
    expect(chat.timeline.oldestSeq()).toBe("19");
  });

  it("при удалении центра берёт ближайшую запись, при равенстве старшую", async () => {
    const { chat, pages } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, gap);
    pages[0]!.resolve({ items: [blockItem(15), blockItem(18), blockItem(22)], next_after: "22" });
    await chat.restoring;
    expect(placed).toEqual([{ key: chat.timeline.entries[1]!.key, seq: "18", offset: 0 }]);
  });

  it("ошибка восстановления оставляет читаемую страницу, пустой снимок очищает её", async () => {
    const { chat, pages, requests } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, gap);
    pages[0]!.reject(new Error("offline"));
    await chat.restoring;
    expect(chat.timeline.newestSeq()).toBe("20");
    expect(chat.timeline.tailDetached).toBe(true);
    snapshot(chat, { history: { items: [] } });
    expect(chat.timeline.entries).toEqual([]);
    expect(chat.timeline.tailDetached).toBe(false);
    expect(requests).toHaveLength(1);
    expect(placed).toEqual([]);
  });

  it("повторный снимок и возврат вниз отменяют оба восстановления", async () => {
    const { chat, pages } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, gap);
    const first = chat.restoring;
    snapshot(chat, gap);
    const second = chat.restoring;
    const tail = chat.reloadTail();
    pages[2]!.resolve(gap.history);
    await tail;
    for (const page of pages.slice(0, 2)) page.resolve({ items: [blockItem(20)] });
    await Promise.all([first, second]);
    expect(placed).toEqual([]);
    expect(chat.timeline.oldestSeq()).toBe("500");
    expect(chat.timeline.tailDetached).toBe(false);
  });

  it("удаление разговора отменяет восстановление", async () => {
    const { chat, pages } = pendingHistory();
    const placed = read(chat);
    snapshot(chat, gap);
    const pending = chat.restoring;
    chat.markDeleted();
    pages[0]!.resolve({ items: [blockItem(1)] });
    await pending;
    expect(chat.blocks.has(blockItem(1).id)).toBe(false);
    expect(placed).toEqual([]);
  });
});
