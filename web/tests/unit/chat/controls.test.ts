import { afterEach, describe, expect, it, vi } from "vitest";
import type { HttpResponse } from "#lib/api/http.js";
import * as client from "#lib/api/client.js";
import {
  loadReserveHold,
  prepareReserveHold,
  spendSessionReserve,
  type ReserveHoldProof,
  type ReserveHoldView,
  type SpendOutcome,
} from "#lib/screens/chat/controls.js";

function mockResponse<T>(data: T): HttpResponse<T> {
  return {
    status: 200,
    headers: new Headers(),
    data,
  } satisfies HttpResponse<T>;
}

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

afterEach(() => {
  vi.restoreAllMocks();
});

describe("chat/controls", () => {
  it("loads_and_prepares_the_current_reserve_hold", async () => {
    const get = vi.spyOn(client, "getReserveHold").mockResolvedValueOnce(
      mockResponse(VIEW),
    );
    expect(await loadReserveHold(CID)).toEqual(VIEW);
    expect(get).toHaveBeenCalledWith(CID);
    const prepared = vi
      .spyOn(client, "prepareReserveHold")
      .mockResolvedValueOnce(mockResponse(VIEW));
    expect(await prepareReserveHold(CID)).toEqual(VIEW);
    expect(prepared).toHaveBeenCalledWith(CID, expect.any(String));
  });

  it("spend_reserve_outcomes_continued_already_continued_not_held", async () => {
    const spend = vi
      .spyOn(client, "spendReserve")
      .mockResolvedValueOnce(mockResponse<SpendOutcome>("continued"))
      .mockResolvedValueOnce(mockResponse<SpendOutcome>("already_continued"))
      .mockResolvedValueOnce(mockResponse<SpendOutcome>("not_held"));

    const resContinued = await spendSessionReserve(CID, PROOF);
    expect(resContinued.outcome).toBe("continued");
    expect(resContinued.message).toBeUndefined();

    const resAlready = await spendSessionReserve(CID, {
      ...PROOF,
      hold_generation: 2,
    });
    expect(resAlready.outcome).toBe("already_continued");
    expect(resAlready.message).toBe("Резерв уже потрачен в этой сессии");

    const resNotHeld = await spendSessionReserve(CID, {
      ...PROOF,
      episode_id: "00000000-0000-4000-8000-0000000000f2",
    });
    expect(resNotHeld.outcome).toBe("not_held");
    expect(resNotHeld.message).toBe("Пауза уже снята");
    expect(spend).toHaveBeenCalledTimes(3);
    expect(spend.mock.calls[0]![1]).toEqual(PROOF);
    expect(spend.mock.calls[0]![2]).toEqual(expect.any(String));
  });

  it("a_double_tap_with_the_same_shown_proof_sends_one_request", async () => {
    const { promise, resolve } = Promise.withResolvers<
      HttpResponse<SpendOutcome>
    >();
    const spend = vi
      .spyOn(client, "spendReserve")
      .mockReturnValueOnce(promise);
    const first = spendSessionReserve(CID, PROOF);
    const second = spendSessionReserve(CID, PROOF);
    resolve(mockResponse<SpendOutcome>("continued"));
    expect((await first).outcome).toBe("continued");
    expect((await second).outcome).toBe("continued");
    expect(spend).toHaveBeenCalledTimes(1);
    const [id, proof, key] = spend.mock.calls[0]!;
    expect(id).toBe(CID);
    expect(proof).toEqual(PROOF);
    expect(key).toEqual(expect.any(String));
  });

  it("different_proofs_use_different_idempotency_scopes", async () => {
    const spend = vi
      .spyOn(client, "spendReserve")
      .mockResolvedValue(mockResponse<SpendOutcome>("continued"));
    await spendSessionReserve(CID, PROOF);
    await spendSessionReserve(CID, { ...PROOF, hold_generation: 2 });
    expect(spend).toHaveBeenCalledTimes(2);
    expect(spend.mock.calls[0]![2]).not.toBe(spend.mock.calls[1]![2]);
  });
});
