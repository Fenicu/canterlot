import { describe, expect, it, vi } from "vitest";
import { ApiError, NetworkError } from "#lib/api/http.js";
import type { ReserveHoldProof, ReserveHoldView } from "#lib/screens/chat/controls.js";
import { ReserveFlow } from "#lib/screens/chat/reserveFlow.svelte.js";

const CID = "00000000-0000-4000-8000-000000000001";
const PROOF: ReserveHoldProof = {
  conversation_id: CID,
  subscription: "claude",
  account: "owner",
  episode_id: "00000000-0000-4000-8000-0000000000f1",
  conversation_generation: 1,
  hold_generation: 1,
  effective_model: "opus",
  pending: false,
};

const VIEW: ReserveHoldView = {
  conversation_id: CID,
  state: "ready",
  proof: PROOF,
  details: {
    subscription: "claude",
    subscription_label: "Claude Max",
    account: "owner",
    effective_model: "opus",
    pending: false,
    reserve_remaining_pct: 5,
    reserve_used_pct: 95,
    weekly_remaining_pct: 4,
    weekly_used_permille: 960,
    weekly_resets_at: "2026-10-30T09:00:00.000Z",
    weekly_observed_at: "2026-10-29T12:00:00.000Z",
  },
};

function deferred<T>() {
  const { promise, resolve, reject } = Promise.withResolvers<T>();
  return { promise, resolve, reject };
}

function harness(overrides: Partial<{
  chatId: string;
  context: string;
  disconnected: boolean;
  load: (id: string) => Promise<ReserveHoldView>;
  prepare: (id: string) => Promise<ReserveHoldView>;
  spend: (id: string, proof: ReserveHoldProof) => Promise<{ outcome: "continued"; message?: string }>;
}> = {}) {
  const state = {
    chatId: overrides.chatId ?? CID,
    context: overrides.context ?? "ctx-a",
    disconnected: overrides.disconnected ?? false,
  };
  const load = vi.fn(overrides.load ?? (async () => VIEW));
  const prepare = vi.fn(overrides.prepare ?? (async () => VIEW));
  const spend = vi.fn(overrides.spend ?? (async () => ({ outcome: "continued" as const })));
  const flow = new ReserveFlow({
    chatId: () => state.chatId,
    context: () => state.context,
    disconnected: () => state.disconnected,
    load,
    prepare,
    spend,
  });
  return { flow, state, load, prepare, spend };
}

describe("chat/reserve flow identity", () => {
  it("opens from ready, prepares only when requested, and spends the exact proof shown", async () => {
    const d = deferred<ReserveHoldView>();
    const { flow, load, prepare, spend } = harness({ load: () => d.promise });
    const opening = flow.open();
    expect(flow.phase).toBe("loading");
    d.resolve(VIEW);
    await opening;
    expect(flow.phase).toBe("confirm");
    expect(flow.view?.proof).toEqual(PROOF);
    expect(load).toHaveBeenCalledTimes(1);
    expect(prepare).not.toHaveBeenCalled();
    expect(spend).not.toHaveBeenCalled();

    await flow.confirm();
    expect(spend).toHaveBeenCalledTimes(1);
    expect(spend.mock.calls[0]![1]).toEqual(PROOF);
    expect(flow.phase).toBe("idle");
  });

  it("prepares a legacy hold explicitly without spending, and rejects stale confirmation", async () => {
    const prepared: ReserveHoldView = { ...VIEW, state: "ready" };
    const { flow, prepare, spend } = harness({
      load: async () => ({ ...VIEW, state: "prepare_required", proof: null }),
      prepare: async () => prepared,
    });
    await flow.open();
    expect(prepare).toHaveBeenCalledTimes(1);
    expect(spend).not.toHaveBeenCalled();
    expect(flow.phase).toBe("confirm");
  });

  it("ignores a late GET after dismissal instead of opening confirmation", async () => {
    const d = deferred<ReserveHoldView>();
    const { flow, prepare, spend } = harness({ load: () => d.promise });
    const opening = flow.open();
    flow.close();
    d.resolve(VIEW);
    await opening;
    expect(flow.phase).toBe("idle");
    expect(flow.view).toBeNull();
    expect(prepare).not.toHaveBeenCalled();
    expect(spend).not.toHaveBeenCalled();
  });

  it("does not advance a pending GET after reconnect invalidation", async () => {
    const d = deferred<ReserveHoldView>();
    const { flow, state, prepare, spend } = harness({ load: () => d.promise });
    const opening = flow.open();
    state.disconnected = true;
    flow.sync();
    expect(flow.phase).toBe("stale");
    state.disconnected = false;
    d.resolve(VIEW);
    await opening;
    expect(flow.phase).toBe("stale");
    expect(flow.view).toBeNull();
    expect(prepare).not.toHaveBeenCalled();
    expect(spend).not.toHaveBeenCalled();
  });

  it("does not advance after context changes and returns to the same signature", async () => {
    const d = deferred<ReserveHoldView>();
    const { flow, state, prepare } = harness({ load: () => d.promise });
    const opening = flow.open();
    state.context = "ctx-b";
    flow.sync();
    expect(flow.phase).toBe("stale");
    state.context = "ctx-a";
    d.resolve(VIEW);
    await opening;
    expect(flow.phase).toBe("stale");
    expect(prepare).not.toHaveBeenCalled();
  });

  it("ignores a late automatic prepare after dismissal or reconnect", async () => {
    const prepareDeferred = deferred<ReserveHoldView>();
    const { flow, state } = harness({
      load: async () => ({ ...VIEW, state: "prepare_required", proof: null }),
      prepare: () => prepareDeferred.promise,
    });
    const opening = flow.open();
    await Promise.resolve();
    await Promise.resolve();
    state.disconnected = true;
    flow.sync();
    expect(flow.phase).toBe("stale");
    prepareDeferred.resolve(VIEW);
    await opening;
    expect(flow.phase).toBe("stale");
    expect(flow.view).toBeNull();
  });

  it("does not leak a pending GET or spend response across a chat switch", async () => {
    const getDeferred = deferred<ReserveHoldView>();
    const first = harness({ load: () => getDeferred.promise });
    const opening = first.flow.open();
    first.state.chatId = "00000000-0000-4000-8000-000000000002";
    first.flow.reset();
    getDeferred.resolve(VIEW);
    await opening;
    expect(first.flow.phase).toBe("idle");
    expect(first.flow.view).toBeNull();

    const spendDeferred = deferred<{ outcome: "continued"; message?: string }>();
    const second = harness({ spend: () => spendDeferred.promise });
    await second.flow.open();
    const confirming = second.flow.confirm();
    expect(second.flow.phase).toBe("spending");
    second.state.chatId = "00000000-0000-4000-8000-000000000003";
    second.flow.reset();
    spendDeferred.resolve({ outcome: "continued", message: "Готово" });
    await confirming;
    expect(second.flow.phase).toBe("idle");
    expect(second.flow.message).toBeNull();
  });

  it("invalidates an open confirmation on context change without spending", async () => {
    const { flow, state, spend } = harness();
    await flow.open();
    expect(flow.phase).toBe("confirm");
    state.context = "ctx-b";
    flow.sync();
    expect(flow.phase).toBe("stale");
    await flow.confirm();
    expect(spend).not.toHaveBeenCalled();
    expect(flow.phase).toBe("stale");
  });

  it("sends one spend for a double tap and keeps the shown proof for network-loss retry", async () => {
    const pending = deferred<{ outcome: "continued" }>();
    let calls = 0;
    const { flow, spend } = harness({
      spend: () => {
        calls += 1;
        if (calls === 1) return Promise.reject(new NetworkError("offline"));
        return pending.promise;
      },
    });
    await flow.open();
    await flow.confirm();
    expect(flow.phase).toBe("confirm");
    expect(flow.error).toContain("Связь прервалась");
    expect(flow.view?.proof).toEqual(PROOF);
    const first = flow.confirm();
    const second = flow.confirm();
    pending.resolve({ outcome: "continued" });
    await Promise.all([first, second]);
    expect(spend).toHaveBeenCalledTimes(2);
    expect(spend.mock.calls[1]![1]).toEqual(PROOF);
    expect(flow.phase).toBe("idle");
  });

  it("treats not_held as unavailable without claiming the pause is gone or spending", async () => {
    const { flow, prepare, spend } = harness({
      load: async () => ({ conversation_id: CID, state: "not_held", proof: null, details: null })
    });
    await flow.open();
    expect(flow.phase).toBe("unavailable");
    expect(flow.notice).toBe("Резерв сейчас недоступен. Проверьте лимиты и условия паузы.");
    expect(flow.message).toBeNull();
    expect(flow.view).toBeNull();
    expect(prepare).not.toHaveBeenCalled();
    expect(spend).not.toHaveBeenCalled();
    await flow.confirm();
    expect(spend).not.toHaveBeenCalled();
    flow.close();
    expect(flow.phase).toBe("idle");
    expect(flow.notice).toBeNull();
  });

  it("refreshes unavailable explicitly and closes without leaking stale notice after switch", async () => {
    const first = harness({
      load: async () => ({ conversation_id: CID, state: "not_held", proof: null, details: null })
    });
    await first.flow.open();
    expect(first.flow.phase).toBe("unavailable");
    first.load.mockResolvedValueOnce(VIEW);
    await first.flow.open();
    expect(first.flow.phase).toBe("confirm");
    expect(first.flow.notice).toBeNull();

    const pending = deferred<ReserveHoldView>();
    const late = harness({ load: () => pending.promise });
    const opening = late.flow.open();
    late.flow.close();
    pending.resolve({ conversation_id: CID, state: "not_held", proof: null, details: null });
    await opening;
    expect(late.flow.phase).toBe("idle");
    expect(late.flow.notice).toBeNull();
    expect(late.flow.message).toBeNull();
  });

  it("turns a stale server rejection into the stale panel and requires a fresh open", async () => {
    const { flow, spend } = harness({
      spend: async () => {
        throw new ApiError(409, "invalid_state", "stale", "browser", "never", "corr");
      },
    });
    await flow.open();
    await flow.confirm();
    expect(flow.phase).toBe("stale");
    expect(flow.error).toContain("Условия резерва изменились");
    expect(flow.view).toBeNull();
    await flow.open();
    expect(flow.phase).toBe("confirm");
    expect(spend).toHaveBeenCalledTimes(1);
  });
});
