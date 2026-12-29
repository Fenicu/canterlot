import { describe, expect, it, vi } from "vitest";
import type { DraftStore } from "#lib/drafts/store.js";
import type { OpJournal } from "#lib/ops/journal.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import {
  ChatStore,
  type ChatApi,
  type HistoryCompaction,
  type HistoryItem,
} from "#lib/stores/chat.svelte.js";
import type { CompactionModel, TimelineEntry } from "#lib/stores/timeline.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import type { HubEvent } from "#lib/sync/wire.js";
import { FakeClock } from "../../../testing/fake-hub";

const CONV = "00000000-0000-4000-8000-0000000000aa";
const CID = "00000000-0000-4000-8000-0000000000c1";
const T0 = "2026-12-14T10:00:00.000Z";
const T1 = "2026-12-14T10:03:43.000Z";
const T0_MS = Date.parse(T0);
const T1_MS = Date.parse(T1);

function ev(
  kind: string,
  payload: unknown,
  seq: string,
  opts: { at?: string; id?: string } = {},
): HubEvent {
  const at = opts.at ?? T0;
  return {
    v: 1,
    id: `00000000-0000-4000-8000-${seq.padStart(12, "0")}`,
    correlation_id: "00000000-0000-4000-8000-0000000000ef",
    scope: `conversation:${CONV}`,
    scope_seq: seq,
    scope_seq_from: seq,
    committed_at: at,
    committed_at_from: at,
    conversation_id: CONV,
    execution_id: null,
    kind,
    payload,
  } as HubEvent;
}

function started(seq = "1", at = T0, trigger = "auto"): HubEvent {
  return ev("compaction_started", { id: CID, trigger }, seq, { at });
}

function finished(seq = "2", at = T1, ok = true, trigger = "auto"): HubEvent {
  return ev("compaction_finished", { id: CID, trigger, ok }, seq, { at });
}

function phaseEvent(phase: string, seq: string, at = T0): HubEvent {
  return ev("phase_changed", { phase, tool_name: null, summary: null }, seq, { at });
}

function compactionItem(
  opts: {
    id?: string;
    seq?: string;
    trigger?: string;
    ok?: boolean | null;
    pre_tokens?: number | null;
    created_at?: string;
    finished_at?: string | null;
  } = {},
): HistoryCompaction {
  return {
    kind: "compaction",
    id: opts.id ?? CID,
    trigger: opts.trigger ?? "auto",
    ok: opts.ok ?? null,
    pre_tokens: opts.pre_tokens ?? null,
    created_seq: opts.seq ?? "1",
    created_at: opts.created_at ?? T0,
    finished_at: opts.finished_at ?? null,
  };
}

function chatOf(
  history: ChatApi["history"] = async () => ({ items: [] }),
  clock = { now: () => T0_MS, schedule: undefined as ((fn: () => void, ms: number) => () => void) | undefined },
): ChatStore {
  const api: ChatApi = {
    conversationSnapshot: async () => ({ cursor: "0", data: {} }),
    history,
    events: async () => ({ events: [], head: "0" }),
    markRead: async () => undefined,
  };
  return new ChatStore(CONV, {
    api,
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: {
      subscribe: () => ({ release() {}, resync() {}, status: "idle", cursor: "0" }),
    } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: "", offset: 0, rev: 0, state: "streaming", total_bytes: 0 }),
      sha256Hex,
    },
    clock,
    probe: {},
  });
}

function apply(chat: ChatStore, ...events: HubEvent[]): void {
  chat.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
}

function snapshot(chat: ChatStore, items: HistoryItem[]): void {
  chat.applier.applySnapshot({ history: { items } }, "100");
}

function compactions(chat: ChatStore): CompactionModel[] {
  return chat.timeline.entries.flatMap((entry) =>
    entry.kind === "compaction" ? [entry.compaction] : [],
  );
}

function rows(chat: ChatStore): Extract<TimelineEntry, { kind: "compaction" }>[] {
  return chat.timeline.entries.filter(
    (entry): entry is Extract<TimelineEntry, { kind: "compaction" }> => entry.kind === "compaction",
  );
}

async function settle(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
}

describe("compaction store: live row", () => {
  it("opens a running row from the authoritative start event timestamp", () => {
    const chat = chatOf();
    apply(chat, started("1", T0, "manual"));
    expect(compactions(chat)).toEqual([
      {
        id: CID,
        trigger: "manual",
        preTokens: null,
        ok: null,
        createdAt: T0_MS,
        finishedAt: null,
      },
    ]);
    expect(chat.compacting).toBe(true);
  });

  it("reload mid-run keeps one row and corrects the start from history", async () => {
    const corrected = "2026-12-14T10:00:05.000Z";
    const chat = chatOf(async () => ({
      items: [compactionItem({ ok: null, created_at: corrected, finished_at: null })],
    }));
    apply(chat, started("1", T0));
    await chat.reloadTail();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: null, createdAt: Date.parse(corrected) });
  });

  it("history refresh of the same running row does not duplicate it", async () => {
    const chat = chatOf(async () => ({ items: [compactionItem({ ok: null })] }));
    snapshot(chat, [compactionItem({ ok: null })]);
    await chat.reloadTail();
    expect(rows(chat)).toHaveLength(1);
    expect(rows(chat)[0]!.seq).toBe("1");
  });
});

describe("compaction store: terminal transitions", () => {
  it("settles a known running row by exact id on finish", () => {
    const chat = chatOf();
    apply(chat, started("1", T0, "manual"), finished("2", T1, true, "manual"));
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({
      id: CID,
      trigger: "manual",
      ok: true,
      createdAt: T0_MS,
      finishedAt: T1_MS,
    });
    expect(chat.compacting).toBe(false);
  });

  it("settles a failed auto compaction from close_open semantics", () => {
    const chat = chatOf();
    apply(chat, started("1", T0, "auto"), finished("2", T1, false, "auto"));
    expect(compactions(chat)[0]).toMatchObject({ trigger: "auto", ok: false, finishedAt: T1_MS });
  });

  it("settles even when the attached history reload fails", async () => {
    const chat = chatOf(async () => {
      throw new Error("offline");
    });
    apply(chat, started("1", T0));
    apply(chat, finished("2", T1, false));
    await settle();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: false, finishedAt: T1_MS });
    expect(chat.compacting).toBe(false);
  });

  it("authoritative reload enriches a settled row with tokens and corrected times", async () => {
    const histStart = "2026-12-14T10:00:01.000Z";
    const histFinish = "2026-12-14T10:03:40.000Z";
    let release: ((page: { items: HistoryItem[] }) => void) | undefined;
    const chat = chatOf(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    apply(chat, started("1", T0));
    apply(chat, finished("2", T1, true));
    await settle();
    release?.({
      items: [
        compactionItem({
          ok: true,
          pre_tokens: 980_000,
          created_at: histStart,
          finished_at: histFinish,
          seq: "1",
        }),
      ],
    });
    await settle();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({
      ok: true,
      preTokens: 980_000,
      createdAt: Date.parse(histStart),
      finishedAt: Date.parse(histFinish),
    });
  });

  it("finish without start creates one terminal row with no invented interval", () => {
    const chat = chatOf(async () => ({ items: [] }));
    apply(chat, finished("5", T1, true, "manual"));
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({
      trigger: "manual",
      ok: true,
      createdAt: T1_MS,
      finishedAt: T1_MS,
    });
    expect(rows(chat)[0]!.seq).toBe("5");
  });

  it("settles a known running row while the tail is detached without reloading", async () => {
    const history = vi.fn(async () => ({ items: [] as HistoryItem[] }));
    const chat = chatOf(history);
    snapshot(chat, [compactionItem({ ok: null })]);
    chat.timeline.tailDetached = true;
    const before = chat.timeline.entries;
    apply(chat, finished("2", T1, false));
    await settle();
    expect(history).not.toHaveBeenCalled();
    expect(chat.timeline.tailDetached).toBe(true);
    expect(rows(chat)).toHaveLength(1);
    expect(rows(chat)[0]!.compaction).toMatchObject({ ok: false, finishedAt: T1_MS });
    expect(chat.timeline.entries.length).toBe(before.length);
  });

  it("duplicate finish and replayed start never revive or duplicate a terminal row", async () => {
    const chat = chatOf(async () => ({
      items: [compactionItem({ ok: true, created_at: T0, finished_at: T1, seq: "1" })],
    }));
    apply(chat, started("1", T0));
    apply(chat, finished("2", T1, true));
    await settle();
    await settle();
    const after = rows(chat)[0]!;
    apply(chat, finished("2", T1, false));
    apply(chat, finished("3", "2026-12-14T10:05:00.000Z", true));
    apply(chat, started("1", T0));
    expect(rows(chat)).toHaveLength(1);
    expect(rows(chat)[0]).toBe(after);
  });

  it("stale running history and late snapshots cannot revive a terminal row", async () => {
    const chat = chatOf(async () => ({
      items: [compactionItem({ ok: null, created_at: T0, finished_at: null })],
    }));
    apply(chat, started("1", T0));
    apply(chat, finished("2", T1, true));
    await settle();
    await chat.reloadTail();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: true, finishedAt: T1_MS });
  });

  it("a stale snapshot window cannot erase the remembered terminal state", () => {
    const chat = chatOf();
    apply(chat, started("1", T0));
    apply(chat, finished("2", T1, false));
    chat.applier.applySnapshot(
      {
        history: {
          items: [compactionItem({ ok: null, created_at: T0, finished_at: null })],
        },
      },
      "200",
    );
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: false, finishedAt: T1_MS });
  });

  it("history corrects the place of a finish-without-start row to the episode start", async () => {
    const chat = chatOf(async () => ({
      items: [compactionItem({ ok: true, seq: "3", created_at: T0, finished_at: T1, pre_tokens: 400 })],
    }));
    apply(chat, finished("5", T1, true));
    await settle();
    expect(rows(chat)).toHaveLength(1);
    expect(rows(chat)[0]!.seq).toBe("3");
    expect(compactions(chat)[0]).toMatchObject({ ok: true, preTokens: 400 });
  });

  it("missing or invalid timestamps stay in the model but produce no finite interval", () => {
    const chat = chatOf();
    apply(chat, ev("compaction_started", { id: CID, trigger: "auto" }, "1", { at: "" }));
    const model = compactions(chat)[0]!;
    expect(Number.isFinite(model.createdAt)).toBe(false);
    expect(model.ok).toBeNull();
  });
});

describe("compaction store: phase lifecycle and requests", () => {
  it("a manual episode already received before the POST response does not re-arm pending", async () => {
    const chat = chatOf();
    apply(chat, started("9", T0, "manual"), finished("10", T1, true, "manual"));
    await settle();
    apply(chat, ev("context_changed", { tokens: 11_000, window_tokens: 272_000 }, "11"));
    chat.noteCompactionRequested("8");
    expect(chat.compactRequested).toBe(false);
    expect(chat.compacting).toBe(false);
    expect(chat.context).toEqual({ tokens: 11_000, window: 272_000 });
    apply(chat, started("9", T0, "manual"));
    expect(chat.compacting).toBe(false);
  });

  it("older manual history and unrelated progress do not settle the next request", () => {
    const chat = chatOf();
    snapshot(chat, [compactionItem({ trigger: "manual", ok: true, seq: "8", finished_at: T1 })]);
    apply(chat, ev("context_changed", { tokens: 136_000, window_tokens: 272_000 }, "10"));
    chat.noteCompactionRequested("9");
    expect(chat.compactRequested).toBe(true);
    const id = "00000000-0000-4000-8000-0000000000c2";
    apply(chat, ev("compaction_started", { id, trigger: "manual" }, "11"));
    expect(chat.compactRequested).toBe(false);
    expect(chat.compacting).toBe(true);
  });

  it("manual request TTL and fresh phase-only status create no authoritative row or ticking state", () => {
    const clock = new FakeClock(1);
    const chat = chatOf(async () => ({ items: [] }), {
      now: () => clock.now(),
      schedule: (fn, ms) => clock.schedule(fn, ms),
    });
    chat.noteCompactionRequested();
    expect(chat.compacting).toBe(true);
    expect(rows(chat)).toEqual([]);
    clock.advance(90_000);
    expect(chat.compacting).toBe(false);
    apply(chat, phaseEvent("context_maintenance", "2"));
    expect(chat.compacting).toBe(true);
    expect(rows(chat)).toEqual([]);
    apply(chat, phaseEvent("awaiting_input", "3"));
    expect(chat.compacting).toBe(false);
  });

  it("a fresh context_maintenance after finish survives historical terminal rows and stale reloads", async () => {
    let items: HistoryItem[] = [
      compactionItem({ ok: true, pre_tokens: 980_000, seq: "1", created_at: T0, finished_at: T1 }),
    ];
    const history = vi.fn(async () => ({ items }));
    const chat = chatOf(history);
    snapshot(chat, [compactionItem({ ok: null, seq: "1" })]);
    apply(chat, finished("2", T1, true));
    await settle();
    expect(chat.compacting).toBe(false);
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: true, preTokens: 980_000 });

    apply(chat, phaseEvent("awaiting_input", "3"), phaseEvent("context_maintenance", "4"));
    expect(chat.compacting).toBe(true);

    // Поздняя устаревшая история не воскрешает строку и не гасит свежую фазу.
    items = [compactionItem({ ok: null, seq: "1", created_at: T0, finished_at: null })];
    await chat.reloadTail();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: true, preTokens: 980_000 });
    expect(chat.compacting).toBe(true);

    // Повтор старого финиша не делает новую фазу уже исполненной.
    apply(chat, finished("2", T1, false));
    expect(chat.compacting).toBe(true);
  });

  it("a prior context_maintenance not refreshed after finish leaves no ghost or stale composer; manual request still works", async () => {
    const clock = new FakeClock(1);
    let items: HistoryItem[] = [compactionItem({ ok: null, seq: "1" })];
    const chat = chatOf(async () => ({ items }), {
      now: () => clock.now(),
      schedule: (fn, ms) => clock.schedule(fn, ms),
    });
    snapshot(chat, [compactionItem({ ok: null, seq: "1" })]);
    apply(chat, phaseEvent("context_maintenance", "2"));
    expect(chat.compacting).toBe(true);
    items = [
      compactionItem({ ok: true, pre_tokens: 980_000, seq: "1", created_at: T0, finished_at: T1 }),
    ];
    apply(chat, finished("3", T1, true));
    await settle();
    expect(chat.compacting).toBe(false);
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: true, preTokens: 980_000 });

    items = [compactionItem({ ok: null, seq: "1", created_at: T0, finished_at: null })];
    await chat.reloadTail();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ ok: true, preTokens: 980_000 });
    expect(chat.compacting).toBe(false);

    chat.noteCompactionRequested();
    expect(chat.compacting).toBe(true);
    clock.advance(90_000);
    expect(chat.compacting).toBe(false);
  });

  it("a new auto compaction replaces the fresh phase fallback and failed finish with failing reload stops cleanly", async () => {
    let offline = false;
    const chat = chatOf(async () => {
      if (offline) throw new Error("offline");
      return { items: [] };
    });
    apply(chat, phaseEvent("context_maintenance", "1"));
    expect(chat.compacting).toBe(true);
    const auto = "00000000-0000-4000-8000-0000000000c9";
    apply(chat, ev("compaction_started", { id: auto, trigger: "auto" }, "2", { at: T0 }));
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ id: auto, ok: null });
    expect(chat.compacting).toBe(true);
    apply(chat, phaseEvent("generating", "3", T1));
    offline = true;
    apply(chat, ev("compaction_finished", { id: auto, trigger: "auto", ok: false }, "4", { at: T1 }));
    await settle();
    expect(rows(chat)).toHaveLength(1);
    expect(compactions(chat)[0]).toMatchObject({ id: auto, ok: false, finishedAt: T1_MS });
    expect(chat.compacting).toBe(false);
  });

  it("a finish event older than the current phase does not mark that fresh phase stale", async () => {
    const chat = chatOf(async () => ({ items: [compactionItem({ ok: true, finished_at: T1 })] }));
    apply(chat, started("1", T0));
    apply(chat, phaseEvent("context_maintenance", "3", T0));
    apply(chat, finished("2", T1, true));
    await settle();
    expect(chat.compacting).toBe(true);
  });

  it("dispose clears the pending request and all compaction rows", () => {
    const clock = new FakeClock(1);
    const chat = chatOf(async () => ({ items: [] }), {
      now: () => clock.now(),
      schedule: (fn, ms) => clock.schedule(fn, ms),
    });
    apply(chat, started("1", T0));
    chat.noteCompactionRequested();
    chat.dispose();
    expect(chat.timeline.entries).toEqual([]);
    expect(chat.compacting).toBe(false);
    clock.advance(120_000);
    expect(chat.timeline.entries).toEqual([]);
  });
});
