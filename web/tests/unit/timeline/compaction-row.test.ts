import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { SvelteMap } from "svelte/reactivity";
import CompactionRow from "#lib/timeline/CompactionRow.svelte";
import Timeline from "#lib/timeline/Timeline.svelte";
import { type CompactionModel } from "#lib/stores/timeline.js";
import { ChatStore, type ChatApi } from "#lib/stores/chat.svelte.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { OpJournal } from "#lib/ops/journal.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import type { HubEvent } from "#lib/sync/wire.js";
import { RoutineReportsModel } from "#lib/routines/reports.js";
import { ticking } from "./ticking.svelte";

const CONV = "00000000-0000-4000-8000-0000000000aa";
const CID = "00000000-0000-4000-8000-0000000000c1";
const START = Date.parse("2026-12-14T10:00:00.000Z");

function historyCompaction(ok: boolean | null, trigger = "auto", finished = true) {
  return {
    kind: "compaction" as const,
    id: CID,
    trigger,
    ok,
    pre_tokens: ok === true ? 980_000 : null,
    created_seq: "1",
    created_at: new Date(START).toISOString(),
    finished_at: ok === null || !finished ? null : new Date(START + 225_000).toISOString(),
  };
}

function phaseEvent(phase: string, seq: string, at: number) {
  return ev("phase_changed", { phase, tool_name: null, summary: null }, seq, new Date(at).toISOString());
}

class Quiet {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

function model(extra: Partial<CompactionModel> = {}): CompactionModel {
  return {
    id: CID,
    trigger: "auto",
    preTokens: null,
    ok: null,
    createdAt: START,
    finishedAt: null,
    ...extra,
  };
}

function ev(
  kind: string,
  payload: unknown,
  seq: string,
  at: string,
): HubEvent {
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

function chatOf(history: ChatApi["history"] = async () => ({ items: [] })): ChatStore {
  const api: ChatApi = {
    conversationSnapshot: async () => ({ cursor: "0", data: {} }),
    history,
    events: async () => ({ events: [], head: "0" }),
    markRead: async () => undefined,
  };
  const chat = new ChatStore(CONV, {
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
    clock: { now: () => START, schedule: undefined },
    probe: {},
  });
  chat.activity = { state: "idle", since: "2026-12-14T09:59:00.000Z" };
  return chat;
}

function stubTimelineChat(chat: ChatStore): ChatStore {
  return {
    id: CONV,
    timeline: chat.timeline,
    routineReports: chat.routineReports ?? new RoutineReportsModel(),
    blocks: new SvelteMap(),
    requests: { items: new SvelteMap() },
    rewinds: chat.rewinds,
    backgroundFacts: new Map(),
    deltaMarks: [],
    deltaSerial: 0,
    jumpRequest: null,
    takeJumpRequest: () => null,
    markRead: () => undefined,
    loadOlder: async () => undefined,
    loadNewer: async () => undefined,
    reloadTail: async () => undefined,
    activity: chat.activity,
    queue: chat.queue,
    detail: null,
    settings: chat.settings,
    routineReportsReady: true,
    get compacting() {
      return chat.compacting;
    },
  } as unknown as ChatStore;
}

describe("compaction row", () => {
  let instance: ReturnType<typeof mount> | undefined;

  beforeEach(() => {
    vi.stubGlobal("ResizeObserver", Quiet);
    vi.stubGlobal("IntersectionObserver", Quiet);
    vi.stubGlobal("matchMedia", () => ({ matches: true }));
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(4000);
  });

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.textContent = "";
  });

  function render(compaction: CompactionModel, now: { readonly value: number }) {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(CompactionRow, {
      target,
      props: {
        compaction,
        get now() {
          return now.value;
        },
      },
    });
    flushSync();
    return target.querySelector<HTMLElement>(".compact")!;
  }

  it("shows the live timer per second and hours after an hour", () => {
    const now = ticking(START + 223_000);
    const line = render(model(), now);
    expect(line.dataset.running).toBe("true");
    expect(line.querySelector(".text")?.textContent).toBe("Сжимает контекст · 03:43");
    now.value = START + 224_000;
    flushSync();
    expect(line.querySelector(".text")?.textContent).toBe("Сжимает контекст · 03:44");
    now.value = START + 3_723_000;
    flushSync();
    expect(line.querySelector(".text")?.textContent).toBe("Сжимает контекст · 1:02:03");
  });

  it("keeps the successful and failed terminal lines with their durations", () => {
    const now = ticking(START + 999_000);
    let line = render(
      model({
        trigger: "manual",
        ok: true,
        preTokens: 980_000,
        finishedAt: START + 223_000,
      }),
      now,
    );
    expect(line.querySelector(".text")?.textContent).toBe(
      "Контекст сжат вручную, было 980 тыс. токенов · 03:43",
    );
    expect(line.dataset.running).toBeUndefined();

    void unmount(instance!);
    instance = undefined;
    document.body.textContent = "";

    line = render(model({ ok: false, finishedAt: START + 223_000 }), now);
    expect(line.querySelector(".text")?.textContent).toBe("Сжатие контекста не удалось · 03:43");
    expect(line.dataset.failed).toBe("true");
  });

  it("leaves a synthetic pending row untimed and hides zero-length terminal timers", () => {
    const now = ticking(START + 999_000);
    let line = render(model({ id: "live", createdAt: Number.NaN }), now);
    expect(line.querySelector(".text")?.textContent).toBe("Сжимает контекст");
    now.value = START + 1_999_000;
    flushSync();
    expect(line.querySelector(".text")?.textContent).toBe("Сжимает контекст");
    expect(line.textContent).not.toMatch(/NaN|·|:/);

    void unmount(instance!);
    instance = undefined;
    document.body.textContent = "";

    line = render(model({ ok: true, finishedAt: START }), now);
    expect(line.querySelector(".text")?.textContent).toBe("Контекст сжат автоматически");
  });

  it("advances in the timeline and stops after finish without a second row", () => {
    const chat = chatOf();
    chat.applier.applyEvents([
      {
        event: ev("compaction_started", { id: CID, trigger: "manual" }, "1", "2026-12-14T10:00:00.000Z"),
        overlap: false,
      },
    ]);
    const now = ticking(START + 223_000);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, {
      target,
      props: {
        chat: stubTimelineChat(chat),
        get now() {
          return now.value;
        },
      },
    });
    flushSync();
    const row = () => target.querySelector<HTMLElement>(`[data-key="compaction:${CID}"]`);
    expect(row()?.textContent?.trim()).toBe("Сжимает контекст · 03:43");

    now.value = START + 224_000;
    flushSync();
    expect(row()?.textContent?.trim()).toBe("Сжимает контекст · 03:44");

    chat.applier.applyEvents([
      {
        event: ev("compaction_finished", { id: CID, trigger: "manual", ok: true }, "2", "2026-12-14T10:03:45.000Z"),
        overlap: false,
      },
    ]);
    flushSync();
    expect(target.querySelectorAll(`[data-key="compaction:${CID}"]`)).toHaveLength(1);
    expect(row()?.textContent?.trim()).toBe(
      "Контекст сжат вручную · 03:45",
    );

    now.value = START + 999_000;
    flushSync();
    expect(row()?.textContent?.trim()).toBe("Контекст сжат вручную · 03:45");
    expect(row()?.textContent).not.toContain("Сжимает");
  });

  it("renders a missing compaction timestamp without NaN or a crash", () => {
    const chat = chatOf();
    chat.applier.applyEvents([
      {
        event: ev("compaction_started", { id: CID, trigger: "auto" }, "1", ""),
        overlap: false,
      },
    ]);
    const now = ticking(START);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, {
      target,
      props: {
        chat: stubTimelineChat(chat),
        get now() {
          return now.value;
        },
      },
    });
    flushSync();
    const row = target.querySelector<HTMLElement>(`[data-key="compaction:${CID}"]`);
    expect(row?.textContent?.trim()).toBe("Сжимает контекст");
    expect(target.textContent).not.toContain("NaN");
  });

  it("does not add a second pending row when a prior context_maintenance phase was not refreshed after finish", async () => {
    const chat = chatOf(async () => ({ items: [historyCompaction(true)] }));
    chat.applier.applyEvents([
      {
        event: ev("compaction_started", { id: CID, trigger: "auto" }, "1", "2026-12-14T10:00:00.000Z"),
        overlap: false,
      },
      {
        event: phaseEvent("context_maintenance", "2", START),
        overlap: false,
      },
      {
        event: ev("compaction_finished", { id: CID, trigger: "auto", ok: true }, "3", "2026-12-14T10:03:45.000Z"),
        overlap: false,
      },
    ]);
    await Promise.resolve();
    await Promise.resolve();
    expect(chat.compacting).toBe(false);
    const now = ticking(START + 300_000);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, {
      target,
      props: {
        chat: stubTimelineChat(chat),
        get now() {
          return now.value;
        },
      },
    });
    flushSync();
    expect(target.querySelectorAll('[data-kind="compaction"]')).toHaveLength(1);
    expect(target.querySelector('[data-key="compaction-live"]')).toBeNull();
    expect(target.querySelector(`[data-key="compaction:${CID}"] .text`)?.textContent).toContain(
      "Контекст сжат автоматически",
    );
  });

  it("keeps a fresh phase-only placeholder after a finished historical compaction and replaces it by the timed row", async () => {
    const chat = chatOf(async () => ({ items: [historyCompaction(true, "manual")] }));
    chat.applier.applyEvents([
      {
        event: ev("compaction_started", { id: CID, trigger: "manual" }, "1", "2026-12-14T10:00:00.000Z"),
        overlap: false,
      },
      {
        event: ev("compaction_finished", { id: CID, trigger: "manual", ok: true }, "2", "2026-12-14T10:03:45.000Z"),
        overlap: false,
      },
      {
        event: phaseEvent("awaiting_input", "3", START + 226_000),
        overlap: false,
      },
      {
        event: phaseEvent("context_maintenance", "4", START + 227_000),
        overlap: false,
      },
    ]);
    await Promise.resolve();
    await Promise.resolve();
    expect(chat.compacting).toBe(true);
    const now = ticking(START + 227_000);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, {
      target,
      props: {
        chat: stubTimelineChat(chat),
        get now() {
          return now.value;
        },
      },
    });
    flushSync();
    expect(target.querySelectorAll('[data-kind="compaction"]')).toHaveLength(2);
    expect(target.querySelector(`[data-key="compaction:${CID}"] .text`)?.textContent).toContain(
      "Контекст сжат вручную",
    );
    const placeholder = () => target.querySelector<HTMLElement>('[data-key="compaction-live"]');
    expect(placeholder()?.querySelector(".text")?.textContent).toBe("Сжимает контекст");

    const autoId = "00000000-0000-4000-8000-0000000000c2";
    chat.applier.applyEvents([
      {
        event: ev("compaction_started", { id: autoId, trigger: "auto" }, "5", "2026-12-14T10:04:00.000Z"),
        overlap: false,
      },
    ]);
    flushSync();
    expect(placeholder()).toBeNull();
    expect(target.querySelector(`[data-key="compaction:${autoId}"] .text`)?.textContent).toBe(
      "Сжимает контекст · 00:00",
    );
  });

  it("keeps the pending quiet row untimed for request and fresh phase-only status", () => {
    const chat = chatOf();
    chat.noteCompactionRequested();
    const now = ticking(START + 223_000);
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(Timeline, {
      target,
      props: {
        chat: stubTimelineChat(chat),
        get now() {
          return now.value;
        },
      },
    });
    flushSync();
    const live = () => target.querySelector<HTMLElement>('[data-key="compaction-live"]');
    expect(live()?.textContent?.trim()).toBe("Сжимает контекст");
    now.value = START + 500_000;
    flushSync();
    expect(live()?.textContent?.trim()).toBe("Сжимает контекст");
    expect(live()?.textContent).not.toMatch(/NaN|·|:/);
  });
});
