import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import { ChatStore, type HistoryItem } from "#lib/stores/chat.svelte.js";
import { freshInput, type InputView } from "#lib/stores/inputs.js";
import type { HubEvent } from "#lib/sync/wire.js";
import { buildRows } from "#lib/timeline/rows.js";
import { retryAsNew } from "#lib/timeline/QueueActions.js";
import BranchRow from "#lib/timeline/BranchRow.svelte";
import UserBubble from "#lib/timeline/UserBubble.svelte";
import { branchableInput, branchingAllowed } from "#lib/screens/chat/branch.js";

vi.mock("$app/paths", () => ({ resolve: (path: string) => path }));
vi.mock("#lib/ui/Sheet.svelte", () => ({ default: () => undefined }));
vi.mock("#lib/app/runtime.js", () => ({
  getRuntime: () => ({ journal: { ops: new Map(), retryNow() {} }, drafts: {} }),
}));

const CONV = "00000000-0000-4000-8000-0000000000bb";
const SOURCE = "00000000-0000-4000-8000-0000000000a1";
const SOURCE_INPUT = "00000000-0000-4000-8000-0000000000a2";
const INPUT = "00000000-0000-4000-8000-0000000000b1";
const BRANCH = "00000000-0000-4000-8000-0000000000c1";
const AT = "2026-12-04T12:00:00.000Z";
const PREFACE = "Это ветка разговора.\n\n**Владелец:**\nпервый вопрос\n\nСообщение, с которого начинается ветка:\n";
const WORDS = "Исправь порядок";
const COMMIT = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

const facts = {
  id: BRANCH,
  source_conversation_id: SOURCE,
  source_input_id: SOURCE_INPUT,
  source_title: "Разбор очереди",
  input_id: INPUT,
  base_commit: COMMIT,
  base_source: "message" as const,
};
const branchItem = { kind: "branch", ...facts, created_seq: "10", created_at: AT } as HistoryItem;

function firstInput(state: string, feed: string | null, extra: Record<string, unknown> = {}): HistoryItem {
  return {
    kind: "input",
    id: INPUT,
    idempotency_key: "branch-key",
    state,
    content: [{ type: "text", text: PREFACE }, { type: "text", text: WORDS }],
    attachments: [],
    created_seq: "11",
    feed_seq: feed,
    created_at: AT,
    revision: 1,
    origin: null,
    ...extra,
  } as HistoryItem;
}

function chat(): ChatStore {
  return new ChatStore(CONV, {
    api: {
      conversationSnapshot: async () => ({ cursor: "0", data: {} }),
      history: async () => ({ items: [] }),
      events: async () => ({ events: [], head: "0" }),
      markRead: async () => undefined,
    },
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, resync() {}, status: "idle", cursor: "0" }) } as unknown as ConnectionManager,
    blockIO: { fetchContent: async () => Promise.reject(new Error("not used")), sha256Hex },
    clock: { now: () => 0 },
    probe: {},
  });
}

function ev(kind: string, payload: unknown, seq: string): HubEvent {
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, "0")}`,
    correlation_id: BRANCH,
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: AT,
    committed_at_from: AT,
    conversation_id: CONV,
    execution_id: null,
    kind,
    payload,
  } as unknown as HubEvent;
}

function apply(store: ChatStore, ...events: HubEvent[]): void {
  store.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
}

function onlyInput(store: ChatStore): InputView {
  const [input] = [...store.inputs.values()];
  if (!input) throw new Error("no input");
  return input;
}

describe("лента сессии-ветки", () => {
  it("строка ветки стоит первой, а первый ввод разделён на историю и сообщение", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [branchItem, firstInput("accepted", "12")] } }, "100");
    const rows = buildRows(store.timeline.entries, { now: Date.parse(AT) });
    expect(rows.map((row) => row.kind)).toEqual(["day", "branch", "input"]);
    expect(onlyInput(store).text).toBe(WORDS);
    expect(onlyInput(store).preface).toBe(PREFACE);
  });

  it("страница от новых к старым делит ввод и в самой ленте", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [firstInput("accepted", "12"), branchItem] } }, "100");
    const entry = store.timeline.entries.find((item) => item.kind === "input");
    expect(entry?.kind === "input" && [entry.input.text, entry.input.preface]).toEqual([WORDS, PREFACE]);
  });

  it("строка ветки, пришедшая следующей страницей, делит уже показанный ввод", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [firstInput("accepted", "12")] } }, "100");
    const shown = store.timeline.entries.find((item) => item.kind === "input");
    apply(store, ev("session_branched", facts, "101"));
    expect(shown?.kind === "input" && [shown.input.text, shown.input.preface]).toEqual([WORDS, PREFACE]);
  });

  it("событие ветки приходит после ввода в очереди и всё равно делит его", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [] } }, "9");
    apply(
      store,
      ev("input_queued", {
        input_id: INPUT,
        idempotency_key: "branch-key",
        input_seq: "1",
        content: [{ type: "text", text: PREFACE }, { type: "text", text: WORDS }],
        origin: null,
      }, "10"),
      ev("session_branched", facts, "11"),
    );
    expect(onlyInput(store).text).toBe(WORDS);
    expect(onlyInput(store).preface).toBe(PREFACE);
    expect(store.timeline.entries.map((entry) => entry.kind)).toEqual(["branch"]);
  });

  it("правка ожидающего первого ввода оставляет историю на месте", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [branchItem] }, queued_inputs: [] }, "10");
    apply(
      store,
      ev("input_queued", {
        input_id: INPUT,
        idempotency_key: "branch-key",
        input_seq: "1",
        content: [{ type: "text", text: PREFACE }, { type: "text", text: WORDS }],
        origin: null,
      }, "11"),
      ev("input_state_changed", {
        input_id: INPUT,
        state: "queued",
        cause: "edited",
        revision: 2,
        content: [{ type: "text", text: PREFACE }, { type: "text", text: "переписано" }],
      }, "12"),
    );
    expect(onlyInput(store).text).toBe("переписано");
    expect(onlyInput(store).preface).toBe(PREFACE);
  });

  it("обычный ввод из двух блоков без ветки склеивается, как раньше", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [firstInput("accepted", "12")] } }, "100");
    expect(onlyInput(store).text).toBe(PREFACE + WORDS);
    expect(onlyInput(store).preface).toBeUndefined();
  });

  it("повторная отправка неподтверждённого первого ввода несёт и историю", async () => {
    const input = freshInput("branch-key", WORDS, 0);
    input.id = INPUT;
    input.state = "acceptance_unconfirmed";
    input.preface = PREFACE;
    const begin = vi.fn(async (_kind: string, body: unknown) => ({ key: "k2", body }));
    // Актуальный ввод уже лежит в карте чата: без него повтор не начинается.
    const inputs = new Map<string, InputView>([["branch-key", input]]);
    await retryAsNew(input, {
      ops: { begin, run: async () => undefined } as unknown as OpJournal,
      chat: { inputs, discardLocal() {} } as unknown as ChatStore,
      conversationId: CONV,
      confirm: () => true,
    });
    expect(begin.mock.calls[0]![1]).toMatchObject({
      content: [{ type: "text", text: PREFACE }, { type: "text", text: WORDS }],
      retry_of: INPUT,
    });
    const [local] = [...inputs.values()];
    expect(local!.text).toBe(WORDS);
    expect(local!.preface).toBe(PREFACE);
  });
});

describe("действие «Ветка отсюда»", () => {
  const delivered = () => {
    const input = freshInput("k1", WORDS, 0);
    input.id = INPUT;
    input.state = "accepted";
    input.feedSeq = "12";
    input.placement = "feed";
    return input;
  };

  it("есть только у доставленного сообщения владельца", () => {
    expect(branchableInput(delivered())).toBe(true);
    for (const patch of [
      { state: "queued" as const, feedSeq: null },
      { state: "saving" as const, id: null, feedSeq: null },
      { state: "rejected" as const },
      { origin: { kind: "message", chain_depth: 1 } as InputView["origin"] },
      { origin: { kind: "event", chain_depth: 0 } as InputView["origin"] },
    ]) {
      expect(branchableInput({ ...delivered(), ...patch })).toBe(false);
    }
  });

  it("не предлагается в боковом чате и служебном разговоре", () => {
    expect(branchingAllowed({ side_of: null, harness: { id: "claude_code" } })).toBe(true);
    expect(branchingAllowed({ side_of: SOURCE, harness: { id: "claude_code" } })).toBe(false);
    expect(branchingAllowed({ harness: { id: "cloud" } })).toBe(false);
    expect(branchingAllowed(null)).toBe(false);
  });
});

describe("пузырь владельца и строка ветки", () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: query.includes("reduce"),
      media: query,
      addEventListener() {},
      removeEventListener() {},
    }));
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function host(): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    return target;
  }

  function bubble(input: InputView, onBranch?: (id: string) => void): HTMLElement {
    const target = host();
    instance = mount(UserBubble, { target, props: { input, chat: { id: CONV, activity: null, queue: { run_slot: "free" } } as unknown as ChatStore, onBranch } });
    flushSync();
    return target;
  }

  function branchItem(target: HTMLElement) {
    target.querySelector<HTMLButtonElement>("[data-bubble-more]")?.click();
    flushSync();
    return [...target.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find((item) => item.textContent?.trim() === "Ветка отсюда");
  }

  function accepted(): InputView {
    const input = freshInput("k1", WORDS, 0);
    input.id = INPUT;
    input.state = "accepted";
    input.feedSeq = "12";
    input.placement = "feed";
    return input;
  }

  it("пункт меню ветки зовёт действие с номером сообщения", () => {
    const onBranch = vi.fn();
    const target = bubble(accepted(), onBranch);
    expect(target.querySelector('[aria-label="Ветка отсюда"]')).toBeNull();
    branchItem(target)!.click();
    expect(onBranch).toHaveBeenCalledWith(INPUT);
  });

  it("без обработчика и у ожидающего сообщения пункта нет", () => {
    expect(branchItem(bubble(accepted()))).toBeUndefined();
    void unmount(instance!);
    instance = undefined;
    const queued = accepted();
    queued.state = "queued";
    queued.feedSeq = null;
    expect(branchItem(bubble(queued, vi.fn()))).toBeUndefined();
  });

  it("история первого ввода свёрнута, сообщение видно как обычное", () => {
    const input = accepted();
    input.preface = PREFACE;
    const target = bubble(input);
    expect(target.textContent).toContain(WORDS);
    expect(target.textContent).not.toContain("первый вопрос");
    const toggle = [...target.querySelectorAll("button")].find((item) =>
      item.textContent?.includes("История до точки ветвления"),
    )!;
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    toggle.click();
    flushSync();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(target.textContent).toContain("первый вопрос");
  });

  const model = {
    id: BRANCH,
    sourceConversationId: SOURCE as string | null,
    sourceInputId: SOURCE_INPUT as string | null,
    sourceTitle: "Разбор очереди",
    inputId: INPUT,
    baseCommit: COMMIT as string | null,
    createdAt: Date.parse(AT),
  };

  it("строка ветки ведёт к сообщению исходной сессии и называет коммит", () => {
    const target = host();
    instance = mount(BranchRow, { target, props: { branch: model } });
    flushSync();
    expect(target.textContent?.replace(/\s+/g, " ").trim()).toBe("Ветка из сессии «Разбор очереди» · a1b2c3d");
    expect(target.querySelector("a")!.getAttribute("href")).toBe(`/c/${SOURCE}?input=${SOURCE_INPUT}`);
  });

  it("у удалённой исходной сессии ссылки нет", () => {
    const target = host();
    instance = mount(BranchRow, {
      target,
      props: { branch: { ...model, sourceConversationId: null, sourceInputId: null, sourceTitle: "", baseCommit: null } },
    });
    flushSync();
    expect(target.textContent?.trim()).toBe("Ветка удалённой сессии");
    expect(target.querySelector("a")).toBeNull();
  });
});
