import { describe, expect, it } from "vitest";
import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import type { HubEvent } from "#lib/sync/wire.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import { ChatStore, type HistoryItem } from "#lib/stores/chat.svelte.js";
import { canUndoRewind } from "#lib/stores/rewinds.svelte.js";
import { buildRows } from "#lib/timeline/rows.js";
import { foldRewound, rewoundMark } from "#lib/timeline/rewound.js";

const CONV = "00000000-0000-4000-8000-0000000000bb";
const AT = "2026-12-04T12:00:00.000Z";
const LATER = "2026-12-04T13:00:00.000Z";
const EARLIER = "2026-12-04T11:00:00.000Z";
const REWIND = "00000000-0000-4000-8000-0000000000d1";
const OLDER_REWIND = "00000000-0000-4000-8000-0000000000d0";
const LANE = "00000000-0000-4000-8000-0000000000c1";
const uuid = (n: number): string => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;

function input(n: number, seq: string, text: string, extra: Record<string, unknown> = {}): HistoryItem {
  return {
    kind: "input",
    id: uuid(n),
    idempotency_key: `k${n}`,
    state: "accepted",
    content: [{ type: "text", text }],
    attachments: [],
    created_seq: seq,
    feed_seq: seq,
    created_at: AT,
    revision: 1,
    origin: null,
    ...extra,
  } as HistoryItem;
}

function answer(n: number, seq: string, text: string, extra: Record<string, unknown> = {}): HistoryItem {
  return {
    kind: "block",
    id: uuid(n),
    block_kind: "text",
    content: text,
    content_bytes: text.length,
    content_truncated: false,
    created_seq: seq,
    created_at: AT,
    rev: 1,
    state: "final",
    agent: "main",
    input_command_id: uuid(n + 500),
    ...extra,
  } as HistoryItem;
}

function compaction(n: number, seq: string): HistoryItem {
  return { kind: "compaction", id: uuid(n), trigger: "auto", ok: true, created_seq: seq, created_at: AT };
}

function view(extra: Record<string, unknown> = {}) {
  return {
    id: REWIND,
    input_id: uuid(3),
    cut_input_id: uuid(3),
    from_seq: "30",
    state: "pending",
    hidden_items: 7,
    excerpt_bytes: 120,
    truncated: false,
    git_summary: { commits: [], files_count: 0, partial: false },
    restore_text_bytes: 12,
    restore_attachments: [],
    ...extra,
  };
}

function marker(seq: string, extra: Record<string, unknown> = {}): HistoryItem {
  return { kind: "rewind", ...view(extra), created_seq: seq, created_at: AT } as unknown as HistoryItem;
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

function ev(kind: string, payload: unknown, seq: string, at = AT): HubEvent {
  return {
    v: 1,
    id: uuid(Number(seq) + 9000),
    correlation_id: REWIND,
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: at,
    committed_at_from: at,
    conversation_id: CONV,
    execution_id: null,
    kind,
    payload,
  } as unknown as HubEvent;
}

function apply(store: ChatStore, ...events: HubEvent[]): void {
  store.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
}

/** Две пары «вопрос — ответ» и сжатие после второй. */
const SEEDED: HistoryItem[] = [
  input(1, "10", "первый вопрос"),
  answer(2, "11", "первый ответ"),
  input(3, "30", "второй вопрос"),
  answer(4, "31", "второй ответ"),
  compaction(5, "32"),
];

function seeded(items: HistoryItem[] = SEEDED, extra: Record<string, unknown> = {}): ChatStore {
  const store = chat();
  store.applier.applySnapshot({ history: { items }, ...extra }, "100");
  return store;
}

function marks(store: ChatStore): Record<string, string | null> {
  return Object.fromEntries(
    store.timeline.entries.map((entry) => [entry.seq, rewoundMark(entry, store.rewinds)]),
  );
}

describe("откат: отметки загруженных записей", () => {
  it("session_rewound помечает всё от from_seq до строки отката и ставит саму строку", () => {
    const store = seeded();
    apply(store, ev("session_rewound", view(), "40"));
    expect(marks(store)).toEqual({ "10": null, "11": null, "30": REWIND, "31": REWIND, "32": REWIND, "40": null });
    expect(store.timeline.entries.at(-1)?.kind).toBe("rewind");
  });

  it("rewound_by из истории и из живого события принимается как есть", () => {
    const store = seeded([...SEEDED.slice(0, 2), input(3, "30", "второй вопрос", { rewound_by: REWIND }), marker("40", { state: "seeded" })]);
    expect(marks(store)["30"]).toBe(REWIND);
    apply(
      store,
      ev("block_started", { block_id: uuid(7), kind: "text", parent_block_id: null, agent: "main", model: "demo", tool_name: null, input_command_id: uuid(504), rewound_by: REWIND }, "41"),
    );
    expect(marks(store)["41"]).toBe(REWIND);
  });

  it("отмена снимает отметки и оставляет те, что накрывает прежний откат", () => {
    const older = marker("20", { id: OLDER_REWIND, from_seq: "10", state: "seeded" });
    const store = seeded([
      input(1, "10", "первый вопрос", { rewound_by: OLDER_REWIND }),
      answer(2, "11", "первый ответ", { rewound_by: OLDER_REWIND }),
      older,
      input(3, "30", "второй вопрос"),
      answer(4, "31", "второй ответ"),
    ]);
    apply(store, ev("session_rewound", view({ from_seq: "10" }), "40"));
    expect(marks(store)).toEqual({ "10": REWIND, "11": REWIND, "20": REWIND, "30": REWIND, "31": REWIND, "40": null });
    apply(store, ev("rewind_updated", { id: REWIND, state: "undone" }, "41"));
    expect(marks(store)).toEqual({ "10": OLDER_REWIND, "11": OLDER_REWIND, "20": null, "30": null, "31": null, "40": null });
  });

  it("снимок взамен окна не держит откат, отменённый вдали от чата", () => {
    const store = seeded([...SEEDED, marker("40")]);
    // Новый хвост со старым окном не стыкуется и строки отката уже не несёт.
    store.applier.applySnapshot({ history: { items: [input(7, "900", "новое")], next_before: "900" } }, "1000");
    store.applier.applySnapshot({ history: { items: [input(3, "30", "второй вопрос"), input(7, "900", "новое")] } }, "1000");
    expect(marks(store)).toEqual({ "30": null, "900": null });
  });

  it("незнакомый вид записи по-прежнему пропускается", () => {
    const store = seeded([...SEEDED, { kind: "future_kind", id: uuid(99), created_seq: "33", created_at: AT } as unknown as HistoryItem]);
    expect(store.timeline.entries.map((entry) => entry.seq)).toEqual(["10", "11", "30", "31", "32"]);
  });
});

describe("откат: свёртка ленты", () => {
  const rows = (store: ChatStore) => buildRows(store.timeline.entries, { now: Date.parse(AT) });
  const fold = (store: ChatStore, open: ReadonlySet<string> = new Set()) =>
    foldRewound(rows(store), {
      isOpen: (key) => open.has(key),
      markOf: (entry) => rewoundMark(entry, store.rewinds),
      hiddenOf: (rewind) => store.rewinds.items.get(rewind)?.hiddenItems ?? undefined,
    });

  it("свёртка берёт полный счёт хаба, а не только загруженные записи", () => {
    const store = seeded();
    apply(store, ev("session_rewound", view(), "40"));
    const folded = fold(store);
    expect(folded.rows.map((row) => row.kind)).toEqual(["day", "input", "answer", "rewound", "rewind"]);
    const header = folded.rows.find((row) => row.kind === "rewound")!;
    expect(header.fold).toEqual({ rewind: REWIND, count: 7, open: false });
  });

  it("прежний хаб без hidden_items оставляет счёт загруженных записей", () => {
    const store = seeded();
    const old: Record<string, unknown> = view();
    delete old.hidden_items;
    apply(store, ev("session_rewound", old, "40"));
    expect(fold(store).rows.find((row) => row.kind === "rewound")!.fold?.count).toBe(2);
  });

  it("раскрытая свёртка показывает строки приглушёнными, свёрнутая прячет", () => {
    const store = seeded();
    apply(store, ev("session_rewound", view(), "40"));
    const key = fold(store).rows.find((row) => row.kind === "rewound")!.key;
    const open = fold(store, new Set([key]));
    expect(open.rows.map((row) => row.kind)).toEqual(["day", "input", "answer", "rewound", "input", "answer", "compaction", "rewind"]);
    expect([...open.dimmed]).toEqual(open.rows.slice(4, 7).map((row) => row.key));
    expect(open.groupOf.get(`input:k3`)).toBe(key);
  });

  it("без отката строки не меняются", () => {
    const store = seeded();
    const folded = fold(store);
    expect(folded.rows).toEqual(rows(store));
    expect(folded.dimmed.size).toBe(0);
  });
});

describe("откат: состояния", () => {
  it("«Вернуть» есть только у pending, а сессия перезапускается до засева", () => {
    const store = seeded();
    apply(store, ev("session_rewound", view(), "40"));
    const rewind = () => store.rewinds.items.get(REWIND)!;
    expect([canUndoRewind(rewind()), store.rewinding]).toEqual([true, true]);
    apply(store, ev("rewind_updated", { id: REWIND, state: "dispatched" }, "41"));
    expect([canUndoRewind(rewind()), store.rewinding]).toEqual([false, true]);
    apply(store, ev("rewind_updated", { id: REWIND, state: "seeded", excerpt_bytes: 90, truncated: true }, "42"));
    expect([canUndoRewind(rewind()), store.rewinding]).toEqual([false, false]);
    expect([rewind().excerptBytes, rewind().truncated]).toEqual([90, true]);
    apply(store, ev("rewind_updated", { id: REWIND, state: "undone" }, "43"));
    expect([canUndoRewind(rewind()), store.rewinding]).toEqual([false, false]);
  });

  it("active_rewind из снимка не зависит от загруженной строки и следует событиям", () => {
    const store = seeded([], { detail: { active_rewind: { id: REWIND, state: "pending" } } });
    expect(store.rewinding).toBe(true);
    apply(store, ev("rewind_updated", { id: REWIND, state: "dispatched" }, "41"));
    expect(store.rewinding).toBe(true);
    apply(store, ev("rewind_updated", { id: REWIND, state: "seeded" }, "42"));
    expect(store.rewinding).toBe(false);
  });

  it("известный active_rewind=null сильнее старой загруженной строки", () => {
    const store = seeded([marker("40")], { detail: { active_rewind: null } });
    expect(store.rewinding).toBe(false);
  });

  it("откат внутри нового отката не возвращается", () => {
    const store = seeded([marker("20", { id: OLDER_REWIND, from_seq: "15", rewound_by: REWIND })]);
    expect(canUndoRewind(store.rewinds.items.get(OLDER_REWIND)!)).toBe(false);
    expect(store.rewinding).toBe(false);
  });
});

describe("откат: список задач и цель прежнего процесса", () => {
  const todos = { lane_block_id: null, revision: 1, omitted: 0, items: [{ text: "шаг", status: "in_progress" }] };
  const goal = { objective: "довести сборку", status: "active", tokens_used: 0, time_used_seconds: 0, updated_at: EARLIER };

  it("после отката не показываются, после отмены возвращаются", () => {
    const store = seeded(SEEDED, { todos: [todos], goal });
    expect([store.todos.lane(null)?.items.length, store.currentGoal?.objective]).toEqual([1, goal.objective]);
    apply(store, ev("session_rewound", view(), "40"));
    expect([store.todos.lane(null), store.currentGoal]).toEqual([undefined, null]);
    apply(store, ev("rewind_updated", { id: REWIND, state: "undone" }, "41"));
    expect([store.todos.lane(null)?.items.length, store.currentGoal?.objective]).toEqual([1, goal.objective]);
  });

  it("записанные свежей сессией показываются снова", () => {
    const store = seeded(SEEDED, { todos: [todos], goal });
    apply(
      store,
      ev("session_rewound", view(), "40"),
      ev("rewind_updated", { id: REWIND, state: "seeded" }, "41"),
      ev("todo_updated", { ...todos, revision: 2, rewound_by: null }, "42"),
      ev("goal_changed", { conversation_id: CONV, goal: { ...goal, objective: "новая цель", updated_at: LATER, rewound_by: null } }, "43"),
    );
    expect([store.todos.lane(null)?.revision, store.currentGoal?.objective]).toEqual([2, "новая цель"]);
  });

  it("отмена следующего отката не возвращает список, спрятанный прежним", () => {
    const store = seeded(SEEDED, { todos: [todos] });
    apply(
      store,
      ev("session_rewound", view({ id: OLDER_REWIND }), "40"),
      ev("rewind_updated", { id: OLDER_REWIND, state: "seeded" }, "41"),
      ev("session_rewound", view({ from_seq: "10" }), "50"),
      ev("rewind_updated", { id: REWIND, state: "undone" }, "51"),
    );
    expect(store.todos.lane(null)).toBeUndefined();
  });

  it("отмена следующего отката возвращает записанное свежей сессией после прежнего", () => {
    const store = seeded(SEEDED, { todos: [todos], goal, detail: { active_rewind: null } });
    apply(
      store,
      ev("session_rewound", view({ id: OLDER_REWIND }), "40"),
      ev("rewind_updated", { id: OLDER_REWIND, state: "seeded" }, "41"),
      ev("todo_updated", { ...todos, revision: 2, rewound_by: null }, "42"),
      ev("goal_changed", { conversation_id: CONV, goal: { ...goal, objective: "новая цель", updated_at: LATER, rewound_by: null } }, "43"),
      ev("session_rewound", view({ from_seq: "45" }), "50"),
    );
    expect([store.todos.lane(null), store.currentGoal]).toEqual([undefined, null]);
    apply(store, ev("rewind_updated", { id: REWIND, state: "undone" }, "51"));
    expect([store.todos.lane(null)?.revision, store.currentGoal?.objective]).toEqual([2, "новая цель"]);
  });

  it("отмеченное прежним откатом остаётся спрятанным после отмены следующего", () => {
    const store = seeded([...SEEDED, marker("40", { id: OLDER_REWIND, state: "seeded" })], {
      todos: [{ ...todos, rewound_by: OLDER_REWIND }],
      goal: { ...goal, rewound_by: OLDER_REWIND },
      detail: { active_rewind: null },
    });
    apply(
      store,
      ev("session_rewound", view({ from_seq: "10" }), "50"),
      ev("rewind_updated", { id: REWIND, state: "undone" }, "51"),
    );
    expect([store.todos.lane(null), store.currentGoal]).toEqual([undefined, null]);
  });

  it("снимок с незасеянным откатом прежнее не показывает", () => {
    const store = seeded([...SEEDED, marker("40")], { todos: [todos], goal });
    expect([store.todos.lane(null), store.currentGoal]).toEqual([undefined, null]);
  });

  it("снимок идущего отката не прячет список, записанный свежей сессией", () => {
    const fresh = {
      ...todos,
      lane_block_id: LANE,
      revision: 2,
      items: [{ text: "новый шаг", status: "pending" }],
      rewound_by: null,
    };
    const store = seeded([...SEEDED, marker("40", { state: "dispatched" })], {
      todos: [{ ...todos, rewound_by: REWIND }, fresh],
      detail: { active_rewind: { id: REWIND, state: "dispatched" } },
    });
    expect(store.todos.lane(null)).toBeUndefined();
    expect(store.todos.lane(LANE)?.items[0]?.text).toBe("новый шаг");
  });

  it("снимок прежнего хаба по-прежнему прячет список основной дорожки", () => {
    const store = seeded([...SEEDED, marker("40", { state: "dispatched" })], {
      todos: [todos],
      detail: { active_rewind: { id: REWIND, state: "dispatched" } },
    });
    expect(store.todos.lane(null)).toBeUndefined();
  });

  it("цель старше засеянного отката не считается текущей у прежнего хаба", () => {
    const store = seeded([...SEEDED, marker("40", { state: "seeded" })], { goal });
    expect(store.currentGoal).toBeNull();
  });

  it("отметки хаба прячут прежние задачи и цель после перезагрузки, отмена возвращает их", () => {
    const current = {
      todos: [{ ...todos, rewound_by: null }],
      goal: { ...goal, rewound_by: null },
      detail: { active_rewind: null },
    };
    const store = seeded(SEEDED, current);
    apply(store, ev("session_rewound", view(), "40"));
    expect([store.todos.lane(null), store.currentGoal]).toEqual([undefined, null]);
    apply(store, ev("rewind_updated", { id: REWIND, state: "undone" }, "41"));
    expect([store.todos.lane(null)?.items.length, store.currentGoal?.objective]).toEqual([1, goal.objective]);

    const reloaded = seeded([...SEEDED, marker("40", { state: "seeded" })], {
      todos: [{ ...todos, rewound_by: REWIND }],
      goal: { ...goal, rewound_by: REWIND },
      detail: { active_rewind: null },
    });
    expect([reloaded.todos.lane(null), reloaded.currentGoal]).toEqual([undefined, null]);
  });

  it("rewound_by=null показывает свежую цель независимо от часов", () => {
    const store = seeded([...SEEDED, marker("40", { state: "seeded" })], {
      goal: { ...goal, updated_at: EARLIER, rewound_by: null },
    });
    expect(store.currentGoal?.objective).toBe(goal.objective);
  });
});
