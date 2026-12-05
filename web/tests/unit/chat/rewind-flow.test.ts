import { describe, expect, it } from "vitest";
import { FakeHub, FakeHubApi, seedConversation } from "../../../testing/fake-hub";
import { ChatStore, type HistoryItem } from "#lib/stores/chat.svelte.js";
import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import type { HubEvent } from "#lib/sync/wire.js";

const AT = "2026-12-04T12:00:00.000Z";

function setup() {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const id = seedConversation(api);
  const ids = [api.id(), api.id(), api.id(), api.id()];
  const input = (n: number, seq: string, text: string) =>
    ({ kind: "input", id: ids[n]!, idempotency_key: `k${n}`, state: "accepted", content: [{ type: "text", text }], attachments: [], created_seq: seq, feed_seq: seq, created_at: AT, origin: null, revision: 1 }) as unknown as HistoryItem;
  const block = (n: number, seq: string, text: string) =>
    ({ kind: "block", id: ids[n]!, block_kind: "text", content: text, content_bytes: text.length, content_truncated: false, created_seq: seq, created_at: AT, rev: 1, state: "final", agent: "main", model: "demo" }) as unknown as HistoryItem;
  api.histories.set(id, [input(0, "1", "первый вопрос"), block(1, "2", "первый ответ"), input(2, "3", "второй вопрос"), block(3, "4", "второй ответ")]);
  return { hub, api, id, ids, scope: `conversation:${id}` };
}

/** Чат читает заглушку так же, как хаб: снимок, затем события после курсора. */
async function open(fake: ReturnType<typeof setup>) {
  const { api, id, hub, scope } = fake;
  const store = new ChatStore(id, {
    api: {
      conversationSnapshot: (conversation) => api.conversationSnapshot(conversation),
      history: (conversation, query) => api.history(conversation, query),
      events: async (name, after, limit) => hub.range(name, after, limit),
      markRead: async () => undefined,
    },
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, resync() {}, status: "idle", cursor: "0" }) } as unknown as ConnectionManager,
    blockIO: { fetchContent: async () => Promise.reject(new Error("not used")), sha256Hex },
    clock: { now: () => 0 },
    probe: {},
  });
  const snapshot = await api.conversationSnapshot(id);
  store.applier.applySnapshot({ ...snapshot.data, history: await api.history(id) }, snapshot.cursor);
  let cursor = hub.head(scope);
  const pull = (): void => {
    const events: HubEvent[] = hub.log(scope).filter((event) => BigInt(event.scope_seq) > BigInt(cursor));
    cursor = hub.head(scope);
    store.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
  };
  return { store, pull };
}

const marked = (store: ChatStore) =>
  store.timeline.entries.map((entry) =>
    entry.kind === "input" ? Boolean(entry.input.rewoundBy) : entry.kind === "block" ? Boolean(entry.block.rewoundBy) : entry.kind,
  );

describe("откат на заглушке хаба", () => {
  it("предпросмотр, откат, подробности и отмена", async () => {
    const fake = setup();
    const { api, id, ids } = fake;
    const { store, pull } = await open(fake);

    const preview = api.rewindPreview(id, ids[2]!);
    expect([preview.available, preview.hidden_items, preview.restore_text]).toEqual([true, 2, "второй вопрос"]);

    const created = api.createRewind(id, { input_id: ids[2]!, expected_head_seq: preview.head_seq });
    pull();
    expect(created.hidden_items).toBe(2);
    expect((await api.conversationSnapshot(id)).data.detail).toMatchObject({ active_rewind: { id: created.id, state: "pending" } });
    expect(marked(store)).toEqual([false, false, true, true, "rewind"]);
    expect(store.rewinding).toBe(true);
    expect(api.rewindPreview(id, ids[0]!).unavailable_reason).toBe("rewind_unresolved");
    expect(api.rewindDetail(id, created.id)).toMatchObject({ restore_text: "второй вопрос", excerpt: expect.stringContaining("первый вопрос") });

    api.undoRewind(id, created.id);
    pull();
    expect(marked(store)).toEqual([false, false, false, false, "rewind"]);
    expect(store.rewinds.items.get(created.id)!.state).toBe("undone");
    expect(api.undoRewind(id, created.id).state).toBe("undone");
    expect((await api.conversationSnapshot(id)).data.detail).toMatchObject({ active_rewind: null });
  });

  it("снимок после перезагрузки отмечает задачи и цель прежнего исполнения", async () => {
    const fake = setup();
    const { api, hub, id, ids, scope } = fake;
    api.pushTodo(id, [{ text: "прежний план", status: "in_progress" }]);
    hub.append(scope, {
      kind: "goal_changed",
      conversation_id: id,
      payload: {
        conversation_id: id,
        goal: { objective: "прежняя цель", status: "active", tokens_used: 0, time_used_seconds: 0, token_budget: null, turns_used: null, updated_at: AT, rewound_by: null },
      },
    });
    const preview = api.rewindPreview(id, ids[2]!);
    const created = api.createRewind(id, { input_id: ids[2]!, expected_head_seq: preview.head_seq });
    api.advanceRewind(id, created.id, "dispatched");
    api.advanceRewind(id, created.id, "seeded");

    const snapshot = (await api.conversationSnapshot(id)).data;
    expect(snapshot.todos?.[0]?.rewound_by).toBe(created.id);
    expect(snapshot.goal?.rewound_by).toBe(created.id);
    const { store } = await open(fake);
    expect(store.todos.lane(null)).toBeUndefined();
    expect(store.currentGoal).toBeNull();
  });

  it("после отправки истории отмена отклоняется, а свежее открытие видит отметки", async () => {
    const fake = setup();
    const { api, id, ids } = fake;
    const preview = api.rewindPreview(id, ids[2]!);
    const created = api.createRewind(id, { input_id: ids[2]!, expected_head_seq: preview.head_seq });
    api.advanceRewind(id, created.id, "dispatched");
    api.advanceRewind(id, created.id, "seeded");
    expect(() => api.undoRewind(id, created.id)).toThrow(expect.objectContaining({ reason: "rewind_dispatched" }));

    const { store } = await open(fake);
    expect(marked(store)).toEqual([false, false, true, true, "rewind"]);
    expect(store.rewinds.items.get(created.id)!.state).toBe("seeded");
    expect(store.rewinding).toBe(false);
    expect((await api.conversationSnapshot(id)).data.detail).toMatchObject({ active_rewind: null });
    expect((await api.inputs(id)).items.map((item) => Boolean(item.rewound_by))).toEqual([false, true]);
  });
});
