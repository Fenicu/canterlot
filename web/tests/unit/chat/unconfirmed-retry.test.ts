import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import PauseCards from "#lib/screens/chat/PauseCards.svelte";
import { ChatStore, type ChatApi } from "#lib/stores/chat.svelte.js";
import { freshInput, type AttachmentRef, type InputView } from "#lib/stores/inputs.js";
import type { Op, OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import type { HubEvent } from "#lib/sync/wire.js";
import { followHistory } from "../stubs/app-navigation.js";

const CONV = "00000000-0000-4000-8000-0000000000aa";
const NOW = Date.parse("2026-10-29T12:00:00.000Z");
const EXECUTION = "00000000-0000-4000-8000-0000000000e1";

function ev(kind: string, payload: unknown, seq: string): HubEvent {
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
    execution_id: EXECUTION,
    kind,
    payload,
  } as HubEvent;
}

function fakeOps() {
  const begin = vi.fn(async (_kind: string, _body: unknown, opts: { key?: string }) => ({
    key: opts.key ?? crypto.randomUUID(),
  }) as Op);
  const run = vi.fn(async (_op: Op) => undefined);
  const ops = {
    ops: new Map(),
    settle: () => undefined,
    onOrphanRefused: () => () => undefined,
    begin,
    run,
  } as unknown as OpJournal;
  return { ops, begin, run };
}

function makeStore(ops: OpJournal = fakeOps().ops): ChatStore {
  const api: ChatApi = {
    conversationSnapshot: async () => ({ cursor: "0", data: {} }),
    history: async () => ({ items: [] }),
    events: async () => ({ events: [], head: "0" }),
    markRead: async () => undefined,
  };
  return new ChatStore(CONV, {
    api,
    ops,
    drafts: {} as DraftStore,
    connection: {
      subscribe: () => ({ release() {}, resync() {}, status: "idle", cursor: "0" }),
    } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: "", offset: 0, rev: 0, state: "streaming", total_bytes: 0 }),
      sha256Hex,
    },
    clock: { now: () => NOW },
    probe: {},
  });
}

function makeInput(
  key: string,
  id: string,
  text: string,
  options: {
    state?: InputView["state"];
    origin?: InputView["origin"];
    attachments?: AttachmentRef[];
  } = {},
): InputView {
  const input = freshInput(key, text, NOW, options.attachments ?? []);
  input.id = id;
  input.state = options.state ?? "acceptance_unconfirmed";
  input.placement = "feed";
  input.marks = { saved: true, accepted: false };
  input.origin = options.origin ?? null;
  return input;
}

function seed(store: ChatStore, ids: string[], inputs: InputView[]): void {
  for (const input of inputs) store.inputs.set(input.key, input);
  store.applier.applySnapshot({
    detail: { execution: { execution_id: EXECUTION, generation: 1, state: "running" } },
    queue: {
      pause_reasons: ids.map((input_id) => ({ reason: "unconfirmed_delivery", input_id })),
      hold_reasons: [],
      queued: [],
      run_slot: "free",
    },
  }, "1");
}

let target: HTMLDivElement;
let instance: ReturnType<typeof mount> | undefined;
let unfollowHistory: (() => void) | undefined;

function render(store: ChatStore): void {
  target = document.createElement("div");
  document.body.appendChild(target);
  instance = mount(PauseCards, { target, props: { chat: store, now: NOW } });
  flushSync();
}

function buttons(text: string): HTMLButtonElement[] {
  return [...target.querySelectorAll<HTMLButtonElement>("button")].filter(
    (button) => button.textContent?.trim() === text,
  );
}

async function settle(): Promise<void> {
  for (let i = 0; i < 8; i += 1) {
    await Promise.resolve();
    await tick();
  }
  flushSync();
}

beforeEach(() => {
  unfollowHistory = followHistory();
  HTMLDialogElement.prototype.showModal = function () {
    this.setAttribute("open", "");
  };
  HTMLDialogElement.prototype.close = function () {
    this.removeAttribute("open");
  };
  Element.prototype.getAnimations = () => [];
});

afterEach(async () => {
  if (instance) await unmount(instance);
  instance = undefined;
  target?.remove();
  unfollowHistory?.();
  unfollowHistory = undefined;
  document.body.textContent = "";
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("неподтверждённая доставка в карточках пауз", () => {
  it("offers retry only for eligible entries in a mixed collapsed list and keeps the fallback", () => {
    const store = makeStore();
    const ids = [
      "00000000-0000-4000-8000-000000000001",
      "00000000-0000-4000-8000-000000000002",
      "00000000-0000-4000-8000-000000000003",
      "00000000-0000-4000-8000-000000000004",
    ];
    seed(store, ids, [
      makeInput("k1", ids[0]!, "Первое сообщение"),
      makeInput("k2", ids[1]!, "Уже на машине", {
        state: "dispatched",
        origin: { kind: "event", chain_depth: 0 },
      }),
      makeInput("k3", ids[2]!, "Передаётся", { state: "transmitting" }),
      // ids[3] отсутствует в карте вводов: остаётся только предупреждение и заглушка.
    ]);
    render(store);

    expect(target.querySelector("h2")?.textContent).toBe("Приём 4 сообщений не подтверждён");
    expect(buttons("Продолжить очередь")).toHaveLength(1);
    const card = target.querySelector("section.pause-card")!;
    const entries = [...card.querySelectorAll("li.entry")];
    expect(entries).toHaveLength(3);
    expect(entries[0]!.textContent).toContain("Первое сообщение");
    expect(entries[1]!.textContent).toContain("Уже на машине");
    expect(entries[1]!.textContent).toContain("Сообщение хаба");
    expect(entries[2]!.textContent).toContain("Передаётся");

    const retry = buttons("Повторить");
    expect(retry).toHaveLength(1);
    expect(retry[0]!.getAttribute("aria-label")).toBe(
      "Отправить повторно как новое: сообщение 1",
    );
    expect(entries[0]!.querySelector("button")).toBe(retry[0]);
    expect(entries[1]!.querySelector("button")).toBeNull();
    expect(entries[2]!.querySelector("button")).toBeNull();

    buttons("Показать все (4)")[0]!.click();
    flushSync();
    const expanded = [...card.querySelectorAll("li.entry")];
    expect(expanded).toHaveLength(4);
    expect(expanded[3]!.textContent).toContain("Текст сообщения недоступен");
    expect(expanded[3]!.querySelector("button")).toBeNull();
    expect(buttons("Повторить")).toHaveLength(1);
    expect(buttons("Свернуть")).toHaveLength(1);

    buttons("Свернуть")[0]!.click();
    flushSync();
    expect(card.querySelectorAll("li.entry")).toHaveLength(3);
  });

  it("adds and removes retry actions on late authoritative state changes without requests", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    const store = makeStore();
    const ids = [
      "00000000-0000-4000-8000-000000000001",
      "00000000-0000-4000-8000-000000000002",
    ];
    const first = makeInput("k1", ids[0]!, "Первое");
    const second = makeInput("k2", ids[1]!, "Второе", { state: "dispatched" });
    seed(store, ids, [first, second]);
    render(store);

    expect(buttons("Повторить").map((button) => button.getAttribute("aria-label"))).toEqual([
      "Отправить повторно как новое: сообщение 1",
    ]);

    store.applier.applyEvents([{
      event: ev("input_state_changed", { input_id: ids[0], state: "dispatched" }, "2"),
      overlap: false,
    }]);
    flushSync();
    expect(buttons("Повторить")).toHaveLength(0);
    expect(target.textContent).toContain("Приём 2 сообщений не подтверждён");
    expect(target.textContent).toContain("Первое");
    expect(target.textContent).toContain("Второе");

    store.applier.applyEvents([{
      event: ev("input_state_changed", { input_id: ids[1], state: "acceptance_unconfirmed" }, "3"),
      overlap: false,
    }]);
    flushSync();
    const retry = buttons("Повторить");
    expect(retry).toHaveLength(1);
    expect(retry[0]!.getAttribute("aria-label")).toBe(
      "Отправить повторно как новое: сообщение 2",
    );
    await settle();
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("revalidates the latest input after confirmation and creates no bubble or operation", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    const fake = fakeOps();
    const store = makeStore(fake.ops);
    const inputId = "00000000-0000-4000-8000-000000000001";
    const input = makeInput("orig-key", inputId, "Неподтверждённый текст");
    seed(store, [inputId], [input]);
    render(store);

    buttons("Повторить")[0]!.click();
    flushSync();
    const dialog = document.querySelector("dialog[open]");
    expect(dialog?.textContent).toContain("Повторная отправка");
    expect(dialog?.textContent).toContain(
      "Действие может быть выполнено повторно. Отправить как новое сообщение?",
    );

    store.applier.applyEvents([{
      event: ev("input_state_changed", { input_id: inputId, state: "dispatched" }, "2"),
      overlap: false,
    }]);
    flushSync();

    const confirm = [...dialog!.querySelectorAll<HTMLButtonElement>("button")].find(
      (button) => button.textContent?.trim() === "Отправить",
    );
    confirm!.click();
    flushSync();
    await vi.waitFor(() => expect(document.querySelector("dialog[open]")).toBeNull());
    await settle();

    expect(fake.begin).not.toHaveBeenCalled();
    expect(fake.run).not.toHaveBeenCalled();
    expect(fetchSpy).not.toHaveBeenCalled();
    expect([...store.inputs.keys()]).toEqual(["orig-key"]);
    expect(buttons("Повторить")).toHaveLength(0);
    expect(target.querySelector('[role="alert"]')).toBeNull();
  });

  it("performs a genuine retry once with attachments and a fresh key after confirmation", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    const fake = fakeOps();
    const store = makeStore(fake.ops);
    const inputId = "00000000-0000-4000-8000-000000000001";
    const attachment: AttachmentRef = {
      attachment_id: "att-1",
      name: "отчёт.pdf",
      mime: "application/pdf",
      size: 10,
      sha256: "",
      image: false,
    };
    const input = makeInput("orig-key", inputId, "Текст с файлом", { attachments: [attachment] });
    seed(store, [inputId], [input]);
    render(store);

    buttons("Повторить")[0]!.click();
    flushSync();
    const dialog = document.querySelector("dialog[open]");
    expect(dialog?.textContent).toContain(
      "Действие может быть выполнено повторно. Отправить как новое сообщение?",
    );
    const confirm = [...dialog!.querySelectorAll<HTMLButtonElement>("button")].find(
      (button) => button.textContent?.trim() === "Отправить",
    );
    confirm!.click();
    flushSync();
    await vi.waitFor(() => expect(fake.begin).toHaveBeenCalledTimes(1));
    await settle();

    expect(fake.begin).toHaveBeenCalledTimes(1);
    expect(fake.run).toHaveBeenCalledTimes(1);
    const [kind, body, opts] = fake.begin.mock.calls[0]!;
    expect(kind).toBe("input");
    expect(body).toMatchObject({
      content: [{ type: "text", text: "Текст с файлом" }],
      attachment_ids: ["att-1"],
      retry_of: inputId,
    });
    expect(opts.key).toEqual(expect.any(String));
    expect(opts.key).not.toBe("orig-key");
    expect(fetchSpy).not.toHaveBeenCalled();
    expect([...store.inputs.keys()].sort()).toEqual(["orig-key", opts.key].sort());
    expect(store.inputs.get(opts.key)?.retryOf).toBe(inputId);
    expect(store.inputs.get(opts.key)?.attachments).toEqual([attachment]);
  });
});
