import type { OpJournal } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import { ChatStore } from "#lib/stores/chat.svelte.js";
import type { HubEvent } from "#lib/sync/wire.js";

// Ходы и прерывания одной сессии событиями хаба, как их видит тёплый чат.
export const CONV = "00000000-0000-4000-8000-0000000000ab";

export function warmChat(): ChatStore {
  const chat = new ChatStore(CONV, {
    api: {
      conversationSnapshot: async () => ({ cursor: "0", data: {} }),
      history: async () => ({ items: [] }),
      events: async () => ({ events: [], head: "0" }),
      markRead: async () => undefined,
    },
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, status: "idle", cursor: "0" }) } as unknown as ConnectionManager,
    blockIO: {
      fetchContent: async () => ({ content: "", offset: 0, rev: 0, state: "streaming", total_bytes: 0 }),
      sha256Hex: async () => "",
    },
    clock: { now: () => 0 },
    probe: {},
  });
  chat.applier.applySnapshot({ history: { items: [] } } as never, "0");
  return chat;
}

let seq = 100;

function apply(chat: ChatStore, kind: string, payload: unknown): void {
  seq += 1;
  const s = String(seq);
  const event = {
    v: 1,
    id: `00000000-0000-4000-8000-${s.padStart(12, "0")}`,
    correlation_id: "00000000-0000-4000-8000-0000000000ef",
    scope: `conversation:${CONV}`,
    scope_seq: s,
    scope_seq_from: s,
    committed_at: "2026-11-25T10:00:00.000Z",
    committed_at_from: "2026-11-25T10:00:00.000Z",
    conversation_id: CONV,
    execution_id: null,
    kind,
    payload,
  } as HubEvent;
  chat.applier.applyEvents([{ event, overlap: false }]);
}

export function activity(chat: ChatStore, value: Record<string, unknown>): void {
  apply(chat, "derived_changed", { activity: value, queue: { queued: 0 } });
}

/** Ход идёт: место очереди занято вводом, модель отвечает. */
export function startTurn(chat: ChatStore, input: string): void {
  apply(chat, "queue_state_changed", { pause_reasons: [], hold_reasons: [], run_slot: { running: { input_id: input } } });
  activity(chat, { state: "working", evidence: { phase: "generating" } });
}

export function endTurn(chat: ChatStore): void {
  apply(chat, "queue_state_changed", { pause_reasons: [], hold_reasons: [], run_slot: "free" });
  activity(chat, { state: "idle", since: "2026-11-25T09:58:00.000Z" });
}

export function interruptEvent(chat: ChatStore, command: string, status: string): void {
  apply(chat, "interrupt_state_changed", { command_id: command, status });
}
