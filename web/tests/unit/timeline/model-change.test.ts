import { afterEach, describe, expect, it } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { sha256Hex } from "#lib/stores/blocks.js";
import { ChatStore, type HistoryItem } from "#lib/stores/chat.svelte.js";
import type { HubEvent } from "#lib/sync/wire.js";
import { buildRows } from "#lib/timeline/rows.js";
import { modelChangeLine } from "#lib/format/modelResolution.js";
import ModelChangeRow from "#lib/timeline/ModelChangeRow.svelte";

const CONV = "00000000-0000-4000-8000-0000000000aa";
const CHANGE = "00000000-0000-4000-8000-0000000000d1";
const AT = "2026-12-03T12:00:00.000Z";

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
    correlation_id: CHANGE,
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

const downgrade = { id: CHANGE, previous: "claude-opus-5-5", resolved: "claude-opus-4-8", direction: "downgrade" as const };
const history = { kind: "model_change", ...downgrade, created_seq: "10", created_at: AT } as HistoryItem;

describe("строка смены модели сессии", () => {
  it("понижение названо более старой версией, остальные смены — только парой", () => {
    expect(modelChangeLine(downgrade)).toBe("Модель сессии: Opus 5.5 → Opus 4.8 (более старая версия)");
    expect(modelChangeLine({ previous: "claude-opus-5-5", resolved: "claude-opus-5-6", direction: "upgrade" })).toBe(
      "Модель сессии: Opus 5.5 → Opus 5.6",
    );
    expect(modelChangeLine({ previous: "claude-opus-5-5", resolved: "claude-sonnet-5-5", direction: "unknown" })).toBe(
      "Модель сессии: Opus 5.5 → Sonnet 5.5",
    );
  });

  it("одинаковые подписи разных имён заменяются самими именами", () => {
    expect(
      modelChangeLine({ previous: "claude-haiku-5-5-20261001", resolved: "claude-haiku-5-5-20261101", direction: "unknown" }),
    ).toBe("Модель сессии: claude-haiku-5-5-20261001 → claude-haiku-5-5-20261101");
  });

  it("приходит с историей и переживает перезагрузку одной строкой", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [history] } }, "100");
    const rows = buildRows(store.timeline.entries, { now: Date.parse(AT) });
    expect(rows.map((row) => row.kind)).toEqual(["day", "model_change"]);
  });

  it("живое событие ставит строку на место и не повторяет уже пришедшую с историей", () => {
    const store = chat();
    store.applier.applySnapshot({ history: { items: [] } }, "9");
    apply(store, ev("session_model_changed", downgrade, "10"));
    apply(store, ev("session_model_changed", downgrade, "10"));
    expect(store.timeline.entries.map((entry) => [entry.kind, entry.seq])).toEqual([["model_change", "10"]]);
    store.applier.applySnapshot({ history: { items: [history] } }, "100");
    expect(store.timeline.entries).toHaveLength(1);
  });

  it("derived_changed приносит прежнее разрешение в карточку, даже если сама модель та же", () => {
    const store = chat();
    store.applier.applySnapshot({ detail: { model: "opus", model_resolved: "claude-opus-4-8" } }, "9");
    const derived = (settings: Record<string, unknown>, seq: string) =>
      ev(
        "derived_changed",
        { activity: { state: "idle", evidence: {}, since: AT }, queue: { queued: 0 }, settings },
        seq,
      );
    const change = { previous: "claude-opus-5-5", direction: "downgrade" };
    const settings = { model: "opus", model_resolved: "claude-opus-4-8", effort: "", permission_mode: "" };
    apply(store, derived({ ...settings, model_change: change }, "10"));
    expect((store.detail as { model_change?: unknown }).model_change).toEqual(change);
    apply(store, derived(settings, "11"));
    expect((store.detail as { model_change?: unknown }).model_change).toBeNull();
  });
});

describe("ModelChangeRow", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function show(change: typeof downgrade | { id: string; previous: string; resolved: string; direction: "upgrade" }): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(ModelChangeRow, { target, props: { change: { ...change, createdAt: Date.parse(AT) } } });
    flushSync();
    return target;
  }

  it("понижение выделено, повышение — тихая строка", () => {
    const down = show(downgrade).querySelector("p")!;
    expect(down.textContent?.trim()).toBe("Модель сессии: Opus 5.5 → Opus 4.8 (более старая версия)");
    expect(down.dataset.direction).toBe("downgrade");
  });

  it("повышение не помечено значком предупреждения", () => {
    const up = show({ id: CHANGE, previous: "claude-opus-5-5", resolved: "claude-opus-5-6", direction: "upgrade" });
    expect(up.querySelector("p")!.textContent?.trim()).toBe("Модель сессии: Opus 5.5 → Opus 5.6");
    expect(up.querySelector("svg")).toBeNull();
  });
});
