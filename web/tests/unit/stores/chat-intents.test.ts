import { afterEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import { mountAnnouncements } from "#lib/a11y/announce.js";
import PauseCards from "#lib/screens/chat/PauseCards.svelte";
import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { NetworkError } from "#lib/api/http.js";
import { intents, RETRY_WINDOW_MS } from "#lib/ops/intent.js";
import {
  bindCompactExecution,
  compactSessionContext,
  compactScope,
  cancelResumeAtReset,
  resumeAtReset,
} from "#lib/screens/chat/controls.js";
import * as timerControls from "#lib/screens/chat/controls.js";
import { pauseHoldCards, type CardAction, type QueueView } from "#lib/screens/chat/pauseCards.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import { ChatStore, type ChatApi, type SnapshotData } from "#lib/stores/chat.svelte.js";
import type { HubEvent } from "#lib/sync/wire.js";

import {
  timedGo, conversationMarker, legacyPi, paidGo, quotaHold, reasonMarker,
  NOW as MANUAL_PI_NOW,
} from "../chat/support/manual-pi.js";

const CONV = "00000000-0000-4000-8000-0000000000ab";
const E1 = "00000000-0000-4000-8000-0000000000e1";
const E2 = "00000000-0000-4000-8000-0000000000e2";

function ev(kind: string, payload: unknown, seq: string, id = CONV, execution: string | null = E1): HubEvent {
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, "0")}`,
    correlation_id: "00000000-0000-4000-8000-0000000000ef",
    scope: `conversation:${id}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: "2026-10-28T12:00:00.000Z",
    committed_at_from: "2026-10-28T12:00:00.000Z",
    conversation_id: id,
    execution_id: execution,
    kind,
    payload,
  } as HubEvent;
}

function chat(id = CONV, history: ChatApi["history"] = async () => ({ items: [] })): ChatStore {
  const api: ChatApi = {
    conversationSnapshot: async () => ({ cursor: "0", data: {} }),
    history,
    events: async () => ({ events: [], head: "0" }),
    markRead: async () => undefined,
  };
  return new ChatStore(id, {
    api,
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, resync() {}, status: "idle", cursor: "0" }) } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: "", offset: 0, rev: 0, state: "streaming", total_bytes: 0 }),
      sha256Hex,
    },
    clock: { now: () => 0 },
    probe: {},
  });
}

async function lostKey(scope: string): Promise<string> {
  let used = "";
  await intents
    .run(scope, async (key) => {
      used = key;
      throw new NetworkError("timeout");
    })
    .catch(() => undefined);
  return used;
}

async function nextKey(scope: string): Promise<string> {
  let used = "";
  await intents.run(scope, async (key) => {
    used = key;
  });
  return used;
}

describe("исход команды в потоке событий", () => {
  it("смена состояния исполнения отпускает ключ потерянного «Стоп»", async () => {
    const store = chat();
    const lost = await lostKey(`stop:${CONV}:false`);
    store.applier.applyEvents([{ event: ev("execution_state_changed", { state: "stopping" }, "2"), overlap: false }]);
    expect(await nextKey(`stop:${CONV}:false`)).not.toBe(lost);
  });

  it("начало сжатия отпускает ключ потерянного «Сжать»", async () => {
    const store = chat();
    const lost = await lostKey(compactScope(CONV, E1));
    store.applier.applyEvents([
      { event: ev("compaction_started", { id: "00000000-0000-4000-8000-0000000000c1", trigger: "manual" }, "3"), overlap: false },
    ]);
    expect(await nextKey(compactScope(CONV, E1))).not.toBe(lost);
  });

  it("does not restore the retry key when a manual event precedes the lost HTTP reply", async () => {
    const store = chat();
    const unbind = bindCompactExecution(CONV, () => E1);
    const first = Promise.withResolvers<Response>();
    const post = vi.fn<(path: string, init: RequestInit) => Promise<Response>>()
      .mockReturnValueOnce(first.promise).mockResolvedValueOnce(Response.json({}));
    vi.stubGlobal("fetch", post);
    try {
      const flight = compactSessionContext(CONV);
      await vi.waitFor(() => expect(post).toHaveBeenCalledOnce());
      store.applier.applyEvents([
        { event: ev("compaction_started", { id: "manual", trigger: "manual" }, "3"), overlap: false },
      ]);
      first.reject(new Error("lost"));
      await expect(flight).rejects.toBeInstanceOf(NetworkError);
      await compactSessionContext(CONV);
      const keys = post.mock.calls.map(([path, init]) => {
        expect(path).toBe(`/api/v1/conversations/${CONV}/compact`);
        expect(init.method).toBe("POST");
        return new Headers(init.headers).get("Idempotency-Key");
      });
      expect(keys).toEqual([expect.any(String), expect.any(String)]);
      expect(keys[1]).not.toBe(keys[0]);
    } finally {
      unbind();
      vi.unstubAllGlobals();
    }
  });

  function heldCompaction() {
    const page = Promise.withResolvers<{ items: [] }>();
    const store = chat(CONV, (_id, query) => query?.before ? page.promise : Promise.resolve({ items: [] }));
    store.timeline.before = "1";
    const send = (kind: string, execution_id: string | null, seq: string, payload: unknown) =>
      store.applier.applyEvents([{ event: ev(kind, payload, seq, CONV, execution_id), overlap: false }]);
    const running = (execution: string, generation: number, seq: string) =>
      send("execution_state_changed", execution, seq, { state: "running", generation });
    const episode = (kind: "started" | "finished", execution: string | null, seq: string, id: string, trigger = "manual") =>
      send(`compaction_${kind}`, execution, seq, { id, trigger, ...(kind === "finished" && { ok: true }) });
    running(E1, 1, "1");
    const older = store.loadOlder();
    return {
      store, episode, switchToE2: () => running(E2, 2, "4"),
      release: async () => { page.resolve({ items: [] }); await older; },
    };
  }

  for (const owner of [E1, null]) {
    it(`keeps E2 retry through a held finish from ${owner ? "E1" : "an unattributed episode"}`, async () => {
      const { store, episode, switchToE2, release } = heldCompaction();
      const unbind = bindCompactExecution(CONV, () => store.execution?.execution_id);
      const post = vi.fn<(path: string, init: RequestInit) => Promise<Response>>()
        .mockRejectedValueOnce(new Error("lost")).mockRejectedValueOnce(new Error("lost"))
        .mockResolvedValueOnce(Response.json({}));
      vi.stubGlobal("fetch", post);
      try {
        episode("finished", owner, "3", "first");
        switchToE2();
        expect(store.execution?.execution_id).toBe(E2);
        await expect(compactSessionContext(CONV)).rejects.toBeInstanceOf(NetworkError);
        await release();
        expect(store.timeline.entries).toMatchObject([{ key: "compaction:first", compaction: { ok: true } }]);
        await expect(compactSessionContext(CONV)).rejects.toBeInstanceOf(NetworkError);
        episode("finished", E2, "5", "second");
        await compactSessionContext(CONV);
        const keys = post.mock.calls.map(([, init]) => new Headers(init.headers).get("Idempotency-Key"));
        expect(keys).toEqual([expect.any(String), expect.any(String), expect.any(String)]);
        expect(keys[1]).toBe(keys[0]);
        expect(keys[2]).not.toBe(keys[1]);
      } finally {
        store.dispose();
        unbind();
        vi.unstubAllGlobals();
      }
    });
  }

  it("retires only the named execution key when the event itself arrives late", async () => {
    const { store, episode, switchToE2, release } = heldCompaction();
    switchToE2();
    const first = await lostKey(compactScope(CONV, E1));
    const second = await lostKey(compactScope(CONV, E2));
    episode("started", E1, "5", "first");
    episode("finished", E1, "6", "first");
    episode("started", null, "7", "unknown");
    episode("started", E2, "8", "automatic", "auto");
    await release();
    expect(await nextKey(compactScope(CONV, E1))).not.toBe(first);
    expect(await nextKey(compactScope(CONV, E2))).toBe(second);
    store.dispose();
  });

  it("settles E2 when its HTTP success arrives between the held event and replay", async () => {
    const { store, episode, switchToE2, release } = heldCompaction();
    try {
      switchToE2();
      episode("finished", E2, "5", "second");
      store.noteCompactionRequested("4");
      await release();
      expect(store.timeline.entries).toMatchObject([{ key: "compaction:second", compaction: { ok: true } }]);
      expect(store.compacting).toBe(false);
    } finally {
      store.dispose();
    }
  });

  it("keeps the E2 indicator through an E1 start and finish, including late delivery", async () => {
    const { store, episode, switchToE2, release } = heldCompaction();
    try {
      episode("started", E1, "2", "first");
      switchToE2();
      store.noteCompactionRequested("4");
      await release();
      expect(store.timeline.entries).toMatchObject([{ key: "compaction:first", compaction: { ok: null } }]);
      expect(store.compactRequested).toBe(true);
      episode("finished", E1, "5", "first");
      expect(store.timeline.entries).toMatchObject([{ key: "compaction:first", compaction: { ok: true } }]);
      expect(store.compactRequested).toBe(true);
      episode("finished", E2, "6", "second");
      // Уточнение первого финиша держит ленту до ответа истории.
      await vi.waitFor(() => expect(store.timeline.entries.at(-1)).toMatchObject({
        key: "compaction:second", compaction: { ok: true },
      }));
      expect(store.compactRequested).toBe(false);
    } finally {
      store.dispose();
    }
  });

  it("does not carry E1 optimism or use its delayed episode to suppress the E2 HTTP success", async () => {
    const { store, episode, switchToE2, release } = heldCompaction();
    try {
      store.noteCompactionRequested("1");
      switchToE2();
      expect(store.compacting).toBe(false);
      episode("started", E1, "5", "first");
      await release();
      expect(store.compacting).toBe(false);
      store.noteCompactionRequested("4");
      expect(store.compactRequested).toBe(true);
      episode("started", E2, "6", "second");
      expect(store.compactRequested).toBe(false);
    } finally {
      store.dispose();
    }
  });

  it("событие чужой сессии ключ не отпускает", async () => {
    const other = "00000000-0000-4000-8000-0000000000ff";
    const store = chat();
    const lost = await lostKey(`stop:${other}:false`);
    store.applier.applyEvents([{ event: ev("execution_state_changed", { state: "stopping" }, "4"), overlap: false }]);
    expect(await nextKey(`stop:${other}:false`)).toBe(lost);
  });
});

type WakeMethod = "POST" | "DELETE";
type WakeRevisions = Pick<NonNullable<SnapshotData["queue"]>,
  "auto_resume_arm_revision" | "auto_resume_cancel_revision">;

const RESET_AT = "2026-10-28T13:00:00.000Z";
const QUOTA = { provider: "claude", window: "five_hour" } as const;

function wakeConversation(suffix: number): string {
  return `00000000-0000-4000-8000-${String(suffix).padStart(12, "0")}`;
}

function wakeServer(initial: ReadonlyArray<readonly [string, number | null]>) {
  const wakes = new Map(initial);
  const outsidePauses = new Set<string>();
  const receipts = new Map<string, { id: string; method: WakeMethod; outcome: string }>();
  const calls: { id: string; method: WakeMethod; key: string }[] = [];
  let generation = 1;
  let seq = 0;
  let reply: "lose" | "offline" | Promise<void> | undefined;

  vi.useFakeTimers();
  vi.setSystemTime(0);
  vi.stubGlobal("fetch", async (path: string, init: RequestInit) => {
    const id = /^\/api\/v1\/conversations\/([^/]+)\/auto-resume$/.exec(path)?.[1];
    const method = init.method;
    const key = new Headers(init.headers).get("Idempotency-Key");
    if (!id || !wakes.has(id) || !key || (method !== "POST" && method !== "DELETE")) {
      throw new Error("Unexpected request");
    }
    calls.push({ id, method, key });
    const behavior = reply;
    reply = undefined;
    if (behavior === "offline") throw new Error("Request lost");

    let receipt = receipts.get(key);
    if (!receipt) {
      const wake = wakes.get(id);
      const outsidePause = method === "POST" && outsidePauses.delete(id);
      const outcome = method === "POST"
        ? (wake === null || outsidePause ? "armed" : "already_armed")
        : (wake === null ? "not_pending" : "cancelled");
      if (outcome === "armed" && !outsidePause) wakes.set(id, ++generation);
      if (outcome === "cancelled") wakes.set(id, null);
      receipt = { id, method, outcome };
      receipts.set(key, receipt);
    }
    if (receipt.id !== id || receipt.method !== method) throw new Error("Idempotency conflict");
    if (behavior === "lose") throw new Error("Response lost");
    await behavior;
    return Response.json(receipt.outcome);
  });

  return {
    calls,
    wakes,
    outsidePauses,
    observePartial(store: ChatStore) {
      store.applier.applyEvents([{
        event: ev("queue_resumed", { pause_reasons: store.queue.pause_reasons }, String(++seq), store.id),
        overlap: false,
      }]);
    },
    replyWith(behavior: typeof reply) {
      reply = behavior;
    },
    observe(
      store: ChatStore, action: CardAction["id"], fromSnapshot = false, unrelatedHold = false,
      revisions: WakeRevisions = {}, duplicate = false,
    ) {
      const armed = wakes.get(store.id) !== null;
      const pause = fromSnapshot
        ? { reason: "limit_reached", ...QUOTA, resets_at: RESET_AT, unmetered: true } as const
        : { provider: QUOTA.provider, reason: "limit_reached", resets_at: RESET_AT, unmetered: true, window: QUOTA.window } as const;
      const hold = fromSnapshot
        ? { reason: "quota_exhausted", ...QUOTA, wake_at: RESET_AT } as const
        : { provider: QUOTA.provider, reason: "quota_exhausted", unmetered: true, wake_at: RESET_AT, window: QUOTA.window } as const;
      const queue: QueueView = {
        queued: 0,
        pause_reasons: armed && !outsidePauses.has(store.id) ? [] : [pause],
        hold_reasons: armed ? [hold] : [],
      };
      if (duplicate) {
        queue.pause_reasons.push(...queue.pause_reasons);
        queue.hold_reasons.push(...queue.hold_reasons);
      }
      if (unrelatedHold) queue.hold_reasons.push({ reason: "storage_low" });
      if (fromSnapshot) {
        const snapshot = {
          queue: { ...queue, ...revisions, queued: [], run_slot: "free" },
        } satisfies SnapshotData;
        store.applier.applySnapshot(snapshot, String(++seq));
      } else {
        store.applier.applyEvents([{
          event: ev("queue_state_changed", { ...queue, ...revisions, run_slot: "free" }, String(++seq), store.id),
          overlap: false,
        }]);
      }
      const cards = pauseHoldCards(store.queue as QueueView, {
        provider: "claude",
        crunch: false,
        resumeText: null,
        now: 0,
        liveExecution: true,
      });
      expect(cards.flatMap((card) => card.actions.map((item) => item.id))).toContain(action);
    },
  };
}

describe("одноразовое продолжение в чате", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it.each([false, true])("отменяет новое пробуждение после потерянной отмены (потерян и POST: %s)", async (losePost) => {
    const id = wakeConversation(4801 + Number(losePost));
    const store = chat(id);
    const server = wakeServer([[id, 1]]);
    server.observe(store, "cancel_resume");
    server.replyWith("lose");
    await expect(cancelResumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    expect(server.wakes.get(id)).toBeNull();

    server.observe(store, "auto_resume", losePost);
    if (losePost) {
      server.replyWith("lose");
      await expect(resumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    } else {
      expect((await resumeAtReset(id)).data).toBe("armed");
    }
    expect(server.wakes.get(id)).toBe(2);

    server.observe(store, "cancel_resume");
    expect((await cancelResumeAtReset(id)).data).toBe("cancelled");
    expect(server.wakes.get(id)).toBeNull();
    expect(server.calls[2]!.key).not.toBe(server.calls[0]!.key);
  });

  it.each([false, true])("снова взводит пробуждение после потерянного POST (потерян и DELETE: %s)", async (loseDelete) => {
    const id = wakeConversation(4811 + Number(loseDelete));
    const store = chat(id);
    const server = wakeServer([[id, null]]);
    server.observe(store, "auto_resume");
    server.replyWith("lose");
    await expect(resumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    expect(server.wakes.get(id)).toBe(2);

    server.observe(store, "cancel_resume");
    if (loseDelete) {
      server.replyWith("lose");
      await expect(cancelResumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    } else {
      expect((await cancelResumeAtReset(id)).data).toBe("cancelled");
    }
    expect(server.wakes.get(id)).toBeNull();

    server.observe(store, "auto_resume");
    expect((await resumeAtReset(id)).data).toBe("armed");
    expect(server.wakes.get(id)).toBe(3);
    expect(server.calls[2]!.key).not.toBe(server.calls[0]!.key);
  });

  it("сохраняет ключ неизменной отмены после сетевой ошибки другого действия и в другом чате", async () => {
    const id = wakeConversation(4821);
    const other = wakeConversation(4822);
    const store = chat(id);
    const server = wakeServer([[id, 1], [other, 1]]);
    server.observe(store, "cancel_resume");
    server.replyWith("lose");
    await expect(cancelResumeAtReset(other)).rejects.toBeInstanceOf(NetworkError);
    server.replyWith("offline");
    const first = cancelResumeAtReset(id);
    const second = cancelResumeAtReset(id);
    const failures = await Promise.allSettled([first, second]);
    expect(failures).toEqual([
      { status: "rejected", reason: expect.any(NetworkError) },
      { status: "rejected", reason: expect.any(NetworkError) },
    ]);
    expect(server.calls).toHaveLength(2);

    server.replyWith("offline");
    await expect(resumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    server.observe(store, "cancel_resume");
    expect((await cancelResumeAtReset(id)).data).toBe("cancelled");
    expect(server.calls[3]!.key).toBe(server.calls[1]!.key);
    server.observe(store, "auto_resume");

    expect((await cancelResumeAtReset(other)).data).toBe("cancelled");
    expect(server.calls[4]!.key).toBe(server.calls[0]!.key);
  });

  it("передаёт явный ключ и сохраняет серверный повтор по этому ключу", async () => {
    const id = wakeConversation(4831);
    const server = wakeServer([[id, 1]]);
    const cancelKey = "00000000-0000-4000-8000-0000000000c1";
    const armKey = "00000000-0000-4000-8000-0000000000a1";
    await cancelResumeAtReset(id, cancelKey);
    await resumeAtReset(id, armKey);
    await cancelResumeAtReset(id, cancelKey);
    expect(server.calls.map(({ key }) => key)).toEqual([cancelKey, armKey, cancelKey]);
    expect(server.wakes.get(id)).toBe(2);
  });

  it.each([
    ["POST", false, 4851],
    ["POST", true, 4852],
    ["DELETE", false, 4853],
    ["DELETE", true, 4854],
  ] as const)("сохраняет ключ %s при смене формата очереди (сначала снимок: %s)", async (method, snapshotFirst, suffix) => {
    const id = wakeConversation(suffix);
    const store = chat(id);
    const arm = method === "POST";
    const request = arm ? resumeAtReset : cancelResumeAtReset;
    const action = arm ? "auto_resume" : "cancel_resume";
    const server = wakeServer([[id, arm ? null : 1]]);

    server.observe(store, action, snapshotFirst);
    server.replyWith("offline");
    await expect(request(id)).rejects.toBeInstanceOf(NetworkError);
    server.observe(store, action, !snapshotFirst, true);

    expect((await request(id)).data).toBe(arm ? "armed" : "cancelled");
    expect(server.calls[1]!.key).toBe(server.calls[0]!.key);
  });

  it.each(["POST", "DELETE"] as const)("смена состояния после пересоздания чата отделяет новый %s", async (method) => {
    const arm = method === "POST";
    const id = wakeConversation(arm ? 4861 : 4862);
    const store = chat(id);
    const request = arm ? resumeAtReset : cancelResumeAtReset;
    const opposite = arm ? cancelResumeAtReset : resumeAtReset;
    const action = arm ? "auto_resume" : "cancel_resume";
    const oppositeAction = arm ? "cancel_resume" : "auto_resume";
    const server = wakeServer([[id, arm ? null : 1]]);

    server.observe(store, action);
    server.replyWith("lose");
    await expect(request(id)).rejects.toBeInstanceOf(NetworkError);
    store.dispose();

    const reopened = chat(id);
    server.observe(reopened, oppositeAction, true);
    await opposite(id);
    server.observe(reopened, action);

    expect((await request(id)).data).toBe(arm ? "armed" : "cancelled");
    expect(server.wakes.get(id)).toBe(arm ? 3 : null);
    expect(server.calls[2]!.key).not.toBe(server.calls[0]!.key);
  });

  it.each(["POST", "DELETE"] as const)("неизменный снимок после пересоздания чата сохраняет ключ %s", async (method) => {
    const arm = method === "POST";
    const id = wakeConversation(arm ? 4863 : 4864);
    const store = chat(id);
    const request = arm ? resumeAtReset : cancelResumeAtReset;
    const action = arm ? "auto_resume" : "cancel_resume";
    const server = wakeServer([[id, arm ? null : 1]]);

    server.observe(store, action);
    server.replyWith("offline");
    await expect(request(id)).rejects.toBeInstanceOf(NetworkError);
    store.dispose();

    const reopened = chat(id);
    server.observe(reopened, action, true, true);
    expect((await request(id)).data).toBe(arm ? "armed" : "cancelled");
    expect(server.calls[1]!.key).toBe(server.calls[0]!.key);
  });

  it.each([
    ["POST", false, 4951],
    ["POST", true, 4952],
    ["DELETE", false, 4953],
    ["DELETE", true, 4954],
  ] as const)("отделяет %s после пропущенной смены причин (обновление снимком: %s)", async (method, snapshot, suffix) => {
    const id = wakeConversation(suffix);
    const store = chat(id);
    const arm = method === "POST";
    const field = arm ? "auto_resume_arm_revision" : "auto_resume_cancel_revision";
    const request = arm ? resumeAtReset : cancelResumeAtReset;
    const opposite = arm ? cancelResumeAtReset : resumeAtReset;
    const action = arm ? "auto_resume" : "cancel_resume";
    const server = wakeServer([[id, arm ? null : 1]]);

    server.observe(store, action, !snapshot, false, { [field]: "9007199254740995" });
    server.replyWith("lose");
    await expect(request(id)).rejects.toBeInstanceOf(NetworkError);
    const lost = server.calls[0]!.key;
    await opposite(id, "00000000-0000-4000-8000-000000000495");

    if (snapshot) store.dispose();
    const refreshed = snapshot ? chat(id) : store;
    server.observe(refreshed, action, snapshot, false, { [field]: "9007199254740997" });
    await request(id, lost);
    expect(server.calls[2]!.key).toBe(lost);
    expect(server.wakes.get(id)).toBe(arm ? null : 2);
    expect((await request(id)).data).toBe(arm ? "armed" : "cancelled");
    expect(server.calls[3]!.key).not.toBe(lost);
    expect(server.wakes.get(id)).toBe(arm ? 3 : null);
    refreshed.dispose();
  });

  it("повторная пауза Outside отделяет POST и сохраняет повторы DELETE", async () => {
    const id = wakeConversation(4955);
    const other = wakeConversation(4956);
    const store = chat(id);
    const otherStore = chat(other);
    const server = wakeServer([[id, 1], [other, 1]]);
    server.outsidePauses.add(id);
    server.observe(store, "auto_resume", false, false, {
      auto_resume_arm_revision: "0", auto_resume_cancel_revision: "9",
    });
    server.observe(otherStore, "cancel_resume", true, false, { auto_resume_cancel_revision: "9" });
    for (const conversation of [id, other]) {
      server.replyWith("offline");
      await expect(cancelResumeAtReset(conversation)).rejects.toBeInstanceOf(NetworkError);
    }

    server.replyWith("lose");
    await expect(resumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    expect(server.outsidePauses.has(id)).toBe(false);
    server.outsidePauses.add(id);
    server.observePartial(store);
    server.observe(store, "auto_resume", false, true, { auto_resume_cancel_revision: "9" });
    server.observe(store, "auto_resume", true, false, { auto_resume_arm_revision: "2" });

    expect((await resumeAtReset(id)).data).toBe("armed");
    expect(server.calls[3]!.key).not.toBe(server.calls[2]!.key);
    expect(server.outsidePauses.has(id)).toBe(false);
    expect(server.wakes.get(id)).toBe(1);

    for (const [index, conversation] of [id, other].entries()) {
      expect((await cancelResumeAtReset(conversation)).data).toBe("cancelled");
      expect(server.calls[4 + index]!.key).toBe(server.calls[index]!.key);
    }
    store.dispose();
    otherStore.dispose();
  });

  it("первая известная ревизия и прежние причины сохраняют ключ недоставленного POST", async () => {
    const id = wakeConversation(4957);
    const store = chat(id);
    const server = wakeServer([[id, null]]);
    server.observe(store, "auto_resume");
    server.replyWith("offline");
    await expect(resumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);

    server.observe(store, "auto_resume", true, false, {
      auto_resume_arm_revision: "0", auto_resume_cancel_revision: "0",
    });
    server.observePartial(store);
    server.observe(store, "auto_resume", false, true, { auto_resume_cancel_revision: "2" });
    server.observe(store, "auto_resume", true, true, { auto_resume_arm_revision: "0" });

    expect((await resumeAtReset(id)).data).toBe("armed");
    expect(server.calls[1]!.key).toBe(server.calls[0]!.key);
    store.dispose();
  });

  it("число одинаковых причин меняет ключ даже при прежней ревизии", async () => {
    const id = wakeConversation(4958);
    const store = chat(id);
    const server = wakeServer([[id, null]]);
    const revisions = { auto_resume_arm_revision: "0" };
    server.observe(store, "auto_resume", true, false, revisions, true);
    server.replyWith("offline");
    await expect(resumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    server.observe(store, "auto_resume", false, false, revisions);

    expect((await resumeAtReset(id)).data).toBe("armed");
    expect(server.calls[1]!.key).not.toBe(server.calls[0]!.key);
    store.dispose();
  });

  it("запоздавший DELETE не снимает повтор после смены одной ревизии", async () => {
    const id = wakeConversation(4959);
    const store = chat(id);
    const server = wakeServer([[id, 1]]);
    const reply = Promise.withResolvers<void>();
    server.observe(store, "cancel_resume", true, false, { auto_resume_cancel_revision: "1" });
    server.replyWith(reply.promise);
    const old = cancelResumeAtReset(id);
    await Promise.resolve();
    await resumeAtReset(id, "00000000-0000-4000-8000-000000000495");
    server.observe(store, "cancel_resume", false, false, { auto_resume_cancel_revision: "3" });
    server.replyWith("lose");
    const current = cancelResumeAtReset(id);
    const results = Promise.allSettled([old, current]);
    reply.resolve();
    expect((await results).map(({ status }) => status)).toEqual(["fulfilled", "rejected"]);

    expect(server.wakes.get(id)).toBeNull();
    expect((await cancelResumeAtReset(id)).data).toBe("cancelled");
    expect(server.calls[2]!.key).not.toBe(server.calls[0]!.key);
    expect(server.calls[3]!.key).toBe(server.calls[2]!.key);
    store.dispose();
  });

  it("отсчитывает окно повтора от последнего неопределённого ответа", async () => {
    const id = wakeConversation(4865);
    const store = chat(id);
    const server = wakeServer([[id, 1]]);
    server.observe(store, "cancel_resume");
    server.replyWith("offline");
    await expect(cancelResumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);

    vi.advanceTimersByTime(RETRY_WINDOW_MS / 2);
    server.replyWith("offline");
    await expect(cancelResumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    expect(server.calls[1]!.key).toBe(server.calls[0]!.key);

    vi.advanceTimersByTime(RETRY_WINDOW_MS / 2);
    server.replyWith("offline");
    await expect(cancelResumeAtReset(id)).rejects.toBeInstanceOf(NetworkError);
    expect(server.calls[2]!.key).toBe(server.calls[1]!.key);

    vi.advanceTimersByTime(RETRY_WINDOW_MS);
    expect((await cancelResumeAtReset(id)).data).toBe("cancelled");
    expect(server.calls[3]!.key).not.toBe(server.calls[2]!.key);
  });

  it("запоздавший ответ отмены не забирает ключ повтора новой отмены", async () => {
    const id = wakeConversation(4841);
    const store = chat(id);
    const server = wakeServer([[id, 1]]);
    const oldReply = Promise.withResolvers<void>();
    server.observe(store, "cancel_resume");
    server.replyWith(oldReply.promise);
    const old = cancelResumeAtReset(id);
    await Promise.resolve();
    server.observe(store, "auto_resume");
    await resumeAtReset(id);
    server.observe(store, "cancel_resume");

    server.replyWith("lose");
    const current = cancelResumeAtReset(id);
    const result = Promise.allSettled([old, current]);
    await Promise.resolve();
    oldReply.resolve();
    const [oldResult, currentResult] = await result;
    expect(oldResult?.status).toBe("fulfilled");
    expect(currentResult).toEqual({ status: "rejected", reason: expect.any(NetworkError) });
    expect(server.wakes.get(id)).toBeNull();

    expect((await cancelResumeAtReset(id)).data).toBe("cancelled");
    expect(server.calls[3]!.key).toBe(server.calls[2]!.key);
    expect(server.calls[2]!.key).not.toBe(server.calls[0]!.key);
  });

  it("запоздавший ответ взведения не забирает ключ повтора нового взведения", async () => {
    const id = wakeConversation(4871);
    const store = chat(id);
    const server = wakeServer([[id, null]]);
    const oldReply = Promise.withResolvers<void>();
    server.observe(store, "auto_resume");
    server.replyWith(oldReply.promise);
    const old = resumeAtReset(id);
    await Promise.resolve();
    store.dispose();

    const reopened = chat(id);
    server.observe(reopened, "cancel_resume", true);
    await cancelResumeAtReset(id);
    server.observe(reopened, "auto_resume");
    server.replyWith("lose");
    const current = resumeAtReset(id);
    const result = Promise.allSettled([old, current]);
    await Promise.resolve();
    oldReply.resolve();
    const [oldResult, currentResult] = await result;
    expect(oldResult?.status).toBe("fulfilled");
    expect(currentResult).toEqual({ status: "rejected", reason: expect.any(NetworkError) });
    expect(server.wakes.get(id)).toBe(3);

    expect((await resumeAtReset(id)).data).toBe("armed");
    expect(server.calls[3]!.key).toBe(server.calls[2]!.key);
    expect(server.calls[2]!.key).not.toBe(server.calls[0]!.key);
  });
});

const manualQueueState = {
  run_slot: "free",
  auto_resume_arm_revision: "7",
  auto_resume_cancel_revision: "11",
  pause_reasons: [legacyPi],
  hold_reasons: [],
} satisfies NonNullable<SnapshotData["queue"]>;

const manualQueue = { ...manualQueueState, queued: [] };

function queueEvent(store: ChatStore, kind: string, payload: unknown, seq: string) {
  store.applier.applyEvents([{ event: ev(kind, payload, seq, store.id), overlap: false }]);
}

function resetCards(store: ChatStore) {
  return pauseHoldCards(store.queue as QueueView, {
    provider: "pi", crunch: false, resumeText: null, now: MANUAL_PI_NOW, liveExecution: true,
  }).filter((card) => card.actions.some((action) => action.id === "auto_resume"));
}

describe("метки ручной паузы в очереди чата", () => {
  it("505: событие с новой меткой меняет действия без смены причин или ревизий", () => {
    const store = chat();
    const queue = { ...manualQueue, manual_pi_pauses: [] };
    store.applier.applySnapshot({ queue }, "1");
    expect(resetCards(store)).toHaveLength(1);
    queueEvent(store, "queue_state_changed", {
      ...manualQueueState, manual_pi_pauses: [conversationMarker],
    }, "2");
    expect(store.queue.pause_reasons).toEqual([legacyPi]);
    expect(resetCards(store)).toHaveLength(0);
  });

  it("505: снимок и переставленное событие привязывают метку к своей причине", () => {
    const store = chat();
    const queue = {
      ...manualQueue, pause_reasons: [paidGo, timedGo], manual_pi_pauses: [reasonMarker],
    };
    store.applier.applySnapshot({ queue }, "1");
    const timedGoTitle = pauseHoldCards({
      queued: 0, pause_reasons: [timedGo], hold_reasons: [],
    }, {
      provider: "pi", crunch: false, resumeText: null, now: MANUAL_PI_NOW, liveExecution: true,
    })[0]!.title;
    expect(resetCards(store).map((card) => card.title), "снимок").toEqual([timedGoTitle]);

    queueEvent(store, "queue_state_changed", {
      ...manualQueueState,
      pause_reasons: [timedGo, paidGo],
      manual_pi_pauses: [{ ...reasonMarker, index: 1 }],
    }, "2");
    expect(resetCards(store).map((card) => card.title), "событие").toEqual([timedGoTitle]);
  });

  it.each(["снимок", "событие"])("505: пустой список меток очищает классификацию (%s)", (projection) => {
    const store = chat();
    const marked = { ...manualQueue, manual_pi_pauses: [conversationMarker] };
    const cleared = { ...manualQueue, manual_pi_pauses: [] };
    store.applier.applySnapshot({ queue: marked }, "1");
    const before = resetCards(store).length;
    if (projection === "снимок") store.applier.applySnapshot({ queue: cleared }, "2");
    else queueEvent(store, "queue_state_changed", { ...manualQueueState, manual_pi_pauses: [] }, "2");
    expect(store.queue.manual_pi_pauses).toEqual([]);
    expect([before, resetCards(store).length]).toEqual([0, 1]);
  });

  it("505: частичное продолжение сохраняет удержание, а старый снимок не наследует индекс", () => {
    const store = chat();
    const marked = { ...manualQueue, hold_reasons: [quotaHold], manual_pi_pauses: [conversationMarker] };
    store.applier.applySnapshot({ queue: marked }, "1");
    const before = resetCards(store).length;

    queueEvent(store, "queue_resumed", { pause_reasons: [] }, "2");
    expect(store.queue.pause_reasons).toEqual([]);
    expect(store.queue.hold_reasons).toEqual([quotaHold]);
    expect(store.queue.manual_pi_pauses).toBeUndefined();
    expect(resetCards(store)).toHaveLength(0);

    const legacy = { ...manualQueue, pause_reasons: [timedGo] };
    store.applier.applySnapshot({ queue: legacy }, "3");
    expect(store.queue.manual_pi_pauses).toBeUndefined();
    expect([before, resetCards(store).length]).toEqual([0, 1]);
  });

  it("старое полное событие не переносит метку на новую причину с тем же индексом", () => {
    const store = chat();
    const queue = { ...manualQueue, manual_pi_pauses: [conversationMarker] };
    store.applier.applySnapshot({ queue }, "1");
    expect(resetCards(store)).toHaveLength(0);

    queueEvent(store, "queue_state_changed", { ...manualQueueState, pause_reasons: [timedGo] }, "2");
    expect(store.queue.manual_pi_pauses).toBeUndefined();
    expect(resetCards(store)).toHaveLength(1);
  });

  it.each([
    ["переставились", [timedGo, paidGo]],
    ["изменились", [{ ...paidGo, model: "opencode-go/other" }, timedGo]],
  ] as const)("частичное событие убирает метку, если причины %s", (_change, pause_reasons) => {
    const store = chat();
    queueEvent(store, "queue_state_changed", {
      ...manualQueueState, pause_reasons: [paidGo, timedGo], manual_pi_pauses: [reasonMarker],
    }, "1");
    queueEvent(store, "queue_resumed", { pause_reasons }, "2");
    expect(store.queue.manual_pi_pauses).toBeUndefined();
    expect(store.queue.pause_reasons).toEqual(pause_reasons);
  });

  it("частичное событие сохраняет метку при другом порядке полей той же причины", () => {
    const store = chat();
    const queue = { ...manualQueue, manual_pi_pauses: [conversationMarker] };
    store.applier.applySnapshot({ queue }, "1");
    const sameReason = { window: legacyPi.window, provider: legacyPi.provider, reason: legacyPi.reason };
    queueEvent(store, "queue_resumed", { pause_reasons: [sameReason] }, "2");
    expect(store.queue.manual_pi_pauses).toEqual([conversationMarker]);
    expect(resetCards(store)).toHaveLength(0);
  });
});

describe("кнопки карточек ручной паузы", () => {
  let target: HTMLDivElement;
  let instance: ReturnType<typeof mount> | undefined;
  let announcements: ReturnType<typeof mountAnnouncements> | undefined;
  const buttons = (text: string) => [...target.querySelectorAll("button")].filter(
    (button) => button.textContent?.trim() === text,
  );

  function render(store: ChatStore) {
    target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(PauseCards, { target, props: { chat: store, now: MANUAL_PI_NOW } });
    flushSync();
  }

  function recordRequests() {
    const fetch = vi.fn(async (_path: string, init: RequestInit) =>
      Response.json(init.method === "DELETE" ? "cancelled" : "armed"));
    vi.stubGlobal("fetch", fetch);
    return fetch;
  }

  afterEach(async () => {
    try {
      if (instance) await unmount(instance);
    } finally {
      instance = undefined;
      target?.remove();
      announcements?.destroy();
      vi.restoreAllMocks();
      vi.unstubAllGlobals();
    }
  });

  it("505: снимок Pi скрывает повтор, а отмена отправляет DELETE", async () => {
    const fetch = recordRequests();
    const store = chat();
    const queue = { ...manualQueue, hold_reasons: [quotaHold], manual_pi_pauses: [conversationMarker] };
    store.applier.applySnapshot({ queue }, "1");
    render(store);
    const armCount = buttons("Продолжить при сбросе").length;
    const cancel = buttons("Не продолжать");
    expect(cancel).toHaveLength(1);
    cancel[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledExactlyOnceWith(
      `/api/v1/conversations/${store.id}/auto-resume`, expect.objectContaining({ method: "DELETE" }),
    ));
    expect(armCount).toBe(0);
  });

  it.each([false, true])("505: повторяющиеся карточки Go дают одну кнопку POST (обратный порядок: %s)", async (reverse) => {
    const fetch = recordRequests();
    const store = chat();
    const queue = {
      ...manualQueueState,
      pause_reasons: reverse ? [timedGo, timedGo, paidGo] : [paidGo, timedGo, timedGo],
      hold_reasons: [quotaHold, quotaHold],
      manual_pi_pauses: [{ ...reasonMarker, index: reverse ? 2 : 0 }],
    };
    queueEvent(store, "queue_state_changed", queue, "1");
    render(store);
    expect(target.querySelectorAll("section.pause-card")).toHaveLength(5);
    const arm = buttons("Продолжить при сбросе");
    expect(arm).toHaveLength(1);
    arm[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledExactlyOnceWith(
      `/api/v1/conversations/${store.id}/auto-resume`, expect.objectContaining({ method: "POST" }),
    ));
  });

  it.each([
    { name: "старый Pi", pause_reasons: [legacyPi], markers: [conversationMarker], armCount: 0 },
    {
      name: "именная подписка Go", pause_reasons: [paidGo, timedGo, paidGo],
      markers: [reasonMarker, { ...reasonMarker, index: 2 }], armCount: 1,
    },
  ])("повтор очереди: сохраняет метки и кнопки после пробуждения ($name)", ({
    pause_reasons, markers, armCount,
  }) => {
    const store = chat();
    const hold_reasons: QueueView["hold_reasons"] = [{ reason: "execution_starting" }];
    queueEvent(store, "queue_state_changed", {
      ...manualQueueState, pause_reasons, hold_reasons, manual_pi_pauses: markers,
    }, "1");
    queueEvent(store, "execution_state_changed", { state: "created" }, "2");
    render(store);
    const availableArm = () => buttons("Продолжить при сбросе").map(
      (button) => button.closest("section")?.getAttribute("aria-label"),
    );
    const before = availableArm();
    expect(before).toHaveLength(armCount);
    if (armCount) expect(before[0]).toContain("go-c");

    queueEvent(store, "queue_resumed", { pause_reasons: pause_reasons.map((reason) => ({ ...reason })) }, "3");
    flushSync();
    expect(availableArm()).toEqual(before);
    expect(store.queue.manual_pi_pauses).toEqual(markers);
    expect(store.queue.hold_reasons).toEqual(hold_reasons);
  });

  it.each([
    { method: "POST", label: "Продолжить при сбросе", confirmation: "Включение таймера не подтверждено", id: 5051 },
    { method: "DELETE", label: "Не продолжать", confirmation: "Отмена таймера не подтверждена", id: 5052 },
  ])("таймер 502: $method сообщает об отсутствии подтверждения и ждёт нажатия", async ({
    method, label, confirmation, id,
  }) => {
    const fetch = recordRequests().mockResolvedValueOnce(new Response("Bad Gateway", { status: 502 }));
    const store = chat(wakeConversation(id));
    const armed = method === "DELETE";
    const queue = {
      ...manualQueue,
      pause_reasons: armed ? [] : [timedGo],
      hold_reasons: armed ? [quotaHold] : [],
      manual_pi_pauses: [],
    };
    store.applier.applySnapshot({ queue }, "1");
    render(store);

    buttons(label)[0]!.click();
    const alert = () => target.querySelector('[role="alert"]')?.textContent?.trim();
    await vi.waitFor(() => expect(alert()).toBeTruthy());
    const errorBeforeRefresh = alert();

    store.applier.applySnapshot({ queue }, "2");
    flushSync();
    const errorAfterRefresh = alert();
    const url = `/api/v1/conversations/${store.id}/auto-resume`;
    expect(fetch).toHaveBeenCalledExactlyOnceWith(url, expect.objectContaining({ method }));

    buttons(label)[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
    expect(fetch).toHaveBeenLastCalledWith(url, expect.objectContaining({ method }));
    const keys = fetch.mock.calls.map(([, request]) => new Headers(request.headers).get("Idempotency-Key"));
    expect(keys[0]).toBeTruthy();
    expect(keys[1]).toBe(keys[0]);
    expect([errorBeforeRefresh, errorAfterRefresh]).toEqual([
      `${confirmation}. Проверьте его состояние.`,
      `${confirmation}. Проверьте его состояние.`,
    ]);
  });

  it.each([
    { method: "POST", label: "Продолжить при сбросе", confirmation: "Включение", id: 5251 },
    { method: "DELETE", label: "Не продолжать", confirmation: "Отмена", id: 5252 },
  ])("525: $method показывает одно предупреждение на карточке нажатой кнопки", async ({
    method, label, confirmation, id,
  }) => {
    const fetch = recordRequests().mockResolvedValueOnce(new Response("Bad Gateway", { status: 502 }));
    const store = chat(wakeConversation(id));
    const cancel = method === "DELETE";
    const queue = {
      ...manualQueue,
      pause_reasons: [paidGo, timedGo],
      hold_reasons: cancel ? [quotaHold] : [],
      manual_pi_pauses: [reasonMarker],
    };
    store.applier.applySnapshot({ queue }, "1");
    render(store);
    const button = buttons(label)[0]!;
    const card = button.closest("section")!;
    expect(target.querySelectorAll("section button").length).toBeGreaterThan(1);
    button.click();

    await vi.waitFor(() => expect(card.querySelector('[role="alert"]')?.textContent?.trim()).toBe(
      `${confirmation} таймера не подтвержден${cancel ? "а" : "о"}. Проверьте его состояние.`,
    ));
    expect(target.querySelectorAll('[role="alert"]')).toHaveLength(1);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it("525: неподтверждённая отмена убирает обещание продолжения до смены таймера", async () => {
    const fetch = recordRequests().mockResolvedValueOnce(new Response("Bad Gateway", { status: 502 }));
    const store = chat(wakeConversation(5253));
    const queue = { ...manualQueue, pause_reasons: [], hold_reasons: [quotaHold] };
    const knownTitle = /затем продолжу автоматически/;
    const knownBody = /Вкладку можно закрыть/;
    store.applier.applySnapshot({ queue }, "1");
    render(store);
    const card = buttons("Не продолжать")[0]!.closest("section")!;
    const liveRegion = document.createElement("div");
    announcements = mountAnnouncements(liveRegion);
    expect(card.getAttribute("aria-label")).toMatch(knownTitle);
    expect(card.textContent).toMatch(knownBody);
    buttons("Не продолжать")[0]!.click();
    await vi.waitFor(() => expect(card.querySelector('[role="alert"]')).toBeTruthy());

    store.applier.applySnapshot({ queue: structuredClone(queue) }, "2");
    flushSync();
    expect(card.getAttribute("aria-label")).not.toMatch(knownTitle);
    expect(card.textContent).not.toMatch(knownTitle);
    expect(card.textContent).not.toMatch(knownBody);
    expect(card.querySelector('[role="alert"]')?.textContent?.trim()).toBe(
      "Отмена таймера не подтверждена. Проверьте его состояние.",
    );
    expect(buttons("Не продолжать")).toHaveLength(1);
    await vi.waitFor(() => expect(liveRegion.textContent).toContain(card.getAttribute("aria-label")));
    expect(liveRegion.textContent).not.toMatch(knownTitle);

    // У нового таймера может быть то же время пробуждения.
    store.applier.applySnapshot({ queue: { ...queue, auto_resume_cancel_revision: "12" } }, "3");
    flushSync();
    expect(card.querySelector('[role="alert"]')).toBeNull();
    expect(card.getAttribute("aria-label")).toMatch(knownTitle);
    expect(card.textContent).toMatch(knownBody);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it.each([
    { method: "POST", label: "Продолжить при сбросе", id: 5254 },
    { method: "DELETE", label: "Не продолжать", id: 5255 },
  ])("525: запоздалый $method не помечает новую паузу", async ({ method, label, id }) => {
    const reply = Promise.withResolvers<Response>();
    const fetch = recordRequests().mockReturnValueOnce(reply.promise);
    const timerRequest = vi.spyOn(timerControls, method === "POST" ? "resumeAtReset" : "cancelResumeAtReset");
    const store = chat(wakeConversation(id));
    const queue = {
      ...manualQueue,
      pause_reasons: method === "POST" ? [timedGo] : [],
      hold_reasons: method === "DELETE" ? [quotaHold] : [],
    };
    store.applier.applySnapshot({ queue }, "1");
    render(store);
    buttons(label)[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));

    queueEvent(store, "queue_state_changed", {
      ...queue, pause_reasons: [], hold_reasons: [],
    }, "2");
    flushSync();
    store.applier.applySnapshot({ queue }, "3");
    flushSync();
    const previousRequest = timerRequest.mock.results[0]!.value;
    reply.resolve(new Response("Bad Gateway", { status: 502 }));
    await expect(previousRequest).rejects.toBeInstanceOf(NetworkError);
    await tick();
    expect(target.querySelector('[role="alert"]')).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(1);

    buttons(label)[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
    const keys = fetch.mock.calls.map(([, request]) => new Headers(request.headers).get("Idempotency-Key"));
    expect(keys[0]).toBeTruthy();
    expect(keys[1]).toBeTruthy();
    expect(keys[1]).not.toBe(keys[0]);
  });

  it("525: запоздалый отказ отмены в старом чате не меняет карточку в новом", async () => {
    const reply = Promise.withResolvers<Response>();
    const fetch = recordRequests().mockReturnValueOnce(reply.promise);
    const queue = { ...manualQueue, pause_reasons: [], hold_reasons: [quotaHold] };
    const timerRequest = vi.spyOn(timerControls, "cancelResumeAtReset");
    const previous = chat(wakeConversation(5256));
    previous.applier.applySnapshot({ queue }, "1");
    render(previous);
    buttons("Не продолжать")[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));

    await unmount(instance!);
    target.remove();
    const next = chat(wakeConversation(5257));
    next.applier.applySnapshot({ queue }, "1");
    render(next);
    const previousRequest = timerRequest.mock.results[0]!.value;
    reply.resolve(new Response("Bad Gateway", { status: 502 }));
    await expect(previousRequest).rejects.toBeInstanceOf(NetworkError);
    await tick();
    expect(target.querySelector('[role="alert"]')).toBeNull();
    expect(target.querySelector("h2")?.textContent).toMatch(/затем продолжу автоматически/);
    expect(fetch).toHaveBeenCalledTimes(1);

    buttons("Не продолжать")[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
    expect(fetch).toHaveBeenLastCalledWith(
      `/api/v1/conversations/${next.id}/auto-resume`, expect.objectContaining({ method: "DELETE" }),
    );
  });

  it.each([
    { method: "POST", delayed: false, id: 5331 },
    { method: "POST", delayed: true, id: 5332 },
    { method: "DELETE", delayed: false, id: 5333 },
  ])("533: $method сохраняет предупреждение при смене другой ревизии (поздний ответ: $delayed)", async ({
    method, delayed, id,
  }) => {
    const arm = method === "POST";
    const label = arm ? "Продолжить при сбросе" : "Не продолжать";
    const message = arm
      ? "Включение таймера не подтверждено. Проверьте его состояние."
      : "Отмена таймера не подтверждена. Проверьте его состояние.";
    const otherRevision = arm ? "auto_resume_cancel_revision" : "auto_resume_arm_revision";
    const ownRevision = arm ? "auto_resume_arm_revision" : "auto_resume_cancel_revision";
    const firstReply = Promise.withResolvers<Response>();
    const retryReply = Promise.withResolvers<Response>();
    const fetch = recordRequests().mockReturnValueOnce(firstReply.promise).mockReturnValueOnce(retryReply.promise);
    const timerRequest = vi.spyOn(timerControls, arm ? "resumeAtReset" : "cancelResumeAtReset");
    const store = chat(wakeConversation(id));
    const queue = {
      ...manualQueue,
      pause_reasons: [paidGo, timedGo],
      hold_reasons: [quotaHold, { ...quotaHold, account: "go-d" }],
      manual_pi_pauses: [reasonMarker],
    };
    store.applier.applySnapshot({ queue }, "1");
    render(store);
    const button = buttons(label).at(-1)!;
    const card = button.closest("section")!;
    button.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));

    async function fail(reply: typeof firstReply, call: number) {
      reply.resolve(new Response("Bad Gateway", { status: 502 }));
      await expect(timerRequest.mock.results[call]!.value).rejects.toBeInstanceOf(NetworkError);
      await tick();
    }

    if (!delayed) {
      await fail(firstReply, 0);
      expect(card.querySelector('[role="alert"]')?.textContent?.trim()).toBe(message);
    }
    const refreshed = { ...queue, [otherRevision]: "12" };
    queueEvent(store, "queue_state_changed", refreshed, "2");
    flushSync();
    if (delayed) await fail(firstReply, 0);

    const warning = card.querySelector('[role="alert"]');
    expect(warning?.textContent?.trim()).toBe(message);
    expect([...target.querySelectorAll('[role="alert"]')]).toEqual([warning]);
    expect(buttons(label).at(-1)).toBe(button);
    expect(fetch).toHaveBeenCalledTimes(1);

    button.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
    const keys = fetch.mock.calls.map(([, request]) => new Headers(request.headers).get("Idempotency-Key"));
    expect(keys[0]).toBeTruthy();
    expect(keys[1]).toBe(keys[0]);
    await fail(retryReply, 1);

    queueEvent(store, "queue_state_changed", { ...refreshed, [ownRevision]: "13" }, "3");
    flushSync();
    expect(buttons(label).at(-1)).toBe(button);
    expect(target.querySelector('[role="alert"]')).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("ошибка таймера из хаба сохраняет конкретную причину", async () => {
    const fetch = recordRequests().mockResolvedValueOnce(Response.json({
      error: {
        code: "invalid_state", message: "Invalid state", scope: "conversation",
        retry: "never", correlation_id: "timer-rejected",
      },
    }, { status: 409 }));
    const store = chat(wakeConversation(5053));
    const queue = { ...manualQueue, pause_reasons: [timedGo], manual_pi_pauses: [] };
    store.applier.applySnapshot({ queue }, "1");
    render(store);
    buttons("Продолжить при сбросе")[0]!.click();

    await vi.waitFor(() => expect(target.querySelector('[role="alert"]')?.textContent?.trim()).toBe(
      "Действие недопустимо в текущем состоянии",
    ));
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it.each([
    { live: true, stoppedHold: false, label: "Продолжить очередь", path: "queue/continue" },
    { live: false, stoppedHold: false, label: "Возобновить", path: "resume" },
    { live: true, stoppedHold: true, label: "Возобновить", path: "resume" },
  ])("явное продолжение Pi вызывает $path (исполнение: $live, удержание: $stoppedHold)", async ({
    live, stoppedHold, label, path,
  }) => {
    const fetch = recordRequests();
    const store = chat();
    const hold_reasons: QueueView["hold_reasons"] = stoppedHold ? [{ reason: "no_live_execution" }] : [];
    const queue = { ...manualQueue, hold_reasons, manual_pi_pauses: [conversationMarker] };
    store.applier.applySnapshot({ queue }, "1");
    if (live) queueEvent(store, "execution_state_changed", { state: "running" }, "2");
    store.turnRecorded = true;
    render(store);

    const forward = buttons(label);
    expect(forward).toHaveLength(1);
    forward[0]!.click();
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledExactlyOnceWith(
      `/api/v1/conversations/${store.id}/${path}`, expect.objectContaining({
        method: "POST", body: path === "resume" ? JSON.stringify({ continue_queue: true }) : null,
      }),
    ));
  });
});
