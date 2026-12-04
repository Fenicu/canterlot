import { describe, expect, it } from "vitest";
import { REASON_TEXT } from "#lib/api/errors.js";
import { executionOutcomeLabel } from "#lib/format/labels.js";
import { pauseHoldCards, runLabel, type HoldView } from "#lib/screens/chat/pauseCards.js";
import { rewindableInput, rewindingAllowed } from "#lib/screens/chat/rewind.js";
import { activityLine } from "#lib/screens/sessions/activityText.js";
import { freshInput } from "#lib/stores/inputs.js";
import { sendNowCaption, sendNow } from "#lib/timeline/QueueActions.js";
import { ApiError } from "#lib/api/http.js";

const INPUT = "00000000-0000-4000-8000-0000000000b1";
const CTX = { provider: "claude", crunch: false, resumeText: null, now: 0, liveExecution: true };

function queued(text: string) {
  const input = freshInput("k1", text, 0);
  input.id = INPUT;
  input.state = "queued";
  return input;
}

function cards(hold: HoldView, extra: Record<string, unknown> = {}) {
  return pauseHoldCards({ pause_reasons: [], hold_reasons: [hold], queued: 1 }, { ...CTX, ...extra });
}

describe("удержания отката", () => {
  it("rewind_retiring говорит, что идёт перезапуск, и действий не предлагает", () => {
    const [card] = cards({ reason: "rewind_retiring" });
    expect(card!.title).toBe("Идёт откат: останавливаю прежний процесс агента");
    expect(card!.actions).toEqual([]);
  });

  it("side_parent_busy называет все три случая и не называет агента", () => {
    const [card] = cards({ reason: "side_parent_busy" });
    const text = [card!.title, ...card!.body].join(" ");
    expect(text).toContain("закончит ход");
    expect(text).toContain("перезапустится после отката");
    expect(text).toContain("первый ответ");
    expect(text).not.toMatch(/OpenCode|Claude|Codex|\bPi\b/);
  });

  it("rewind_preface_too_large предлагает и правку, и отмену этого сообщения", () => {
    const [card] = cards({ reason: "rewind_preface_too_large", input_id: INPUT }, { inputs: [queued("длинное сообщение")] });
    expect(card!.title).toBe("Сообщение не помещается вместе с историей отката");
    expect(card!.body.join(" ")).toContain("длинное сообщение");
    expect(card!.actions).toEqual([
      { id: "edit_input", label: "Изменить", inputId: INPUT },
      { id: "cancel_input", label: "Отменить сообщение", inputId: INPUT },
    ]);
  });

  it("запуск до засева называется запуском после отката", () => {
    expect(runLabel(true, true)).toBe("Запустить после отката");
    expect(runLabel(false, true)).toBe("Запустить после отката");
    expect([runLabel(true), runLabel(false)]).toEqual(["Возобновить", "Запустить"]);
    const [stopped] = cards({ reason: "no_live_execution" }, { liveExecution: false, rewinding: true });
    expect(stopped!.actions).toEqual([{ id: "run", label: "Запустить после отката" }]);
    const [starting] = cards({ reason: "execution_starting" }, { rewinding: true });
    expect(starting!.title).toBe("Сессия перезапускается после отката");
  });
});

describe("отказы и исходы отката", () => {
  it("command_in_flight подсказывает остановить сессию", () => {
    expect(REASON_TEXT.command_in_flight).toContain("остановите сессию");
  });

  it("«Отправить сейчас» называет причину отказа при откате", async () => {
    for (const reason of ["rewind_retiring", "rewind_unseeded"] as const) {
      const outcome = await sendNow({ id: `${reason}-input` }, "conv", {
        clientSendNow: async () =>
          Promise.reject(new ApiError(409, "invalid_state", "x", "browser", "never", "c", { reason })),
      });
      expect(outcome).toEqual({ reason });
      expect(sendNowCaption(reason)).toBe(REASON_TEXT[reason]);
    }
  });

  it("у исходов rewound и rewind_undone есть подписи", () => {
    expect(executionOutcomeLabel("rewound")).toBe("Остановлено для отката");
    expect(executionOutcomeLabel("rewind_undone")).toBe("Остановлено: откат отменён");
    expect(activityLine({ state: "stopped", evidence: { outcome: "rewound" } }, { now: 0 }).text).toBe("Остановлена для отката");
    expect(activityLine({ state: "stopped", evidence: { outcome: "rewind_undone" } }, { now: 0 }).text).toBe("Остановлена: откат отменён");
  });
});

describe("действие «Откатить сюда»", () => {
  const delivered = () => {
    const input = queued("слова");
    input.state = "accepted";
    input.feedSeq = "12";
    return input;
  };

  it("есть только у доставленного и ещё не откаченного сообщения владельца", () => {
    expect(rewindableInput(delivered())).toBe(true);
    expect(rewindableInput({ ...delivered(), rewoundBy: INPUT })).toBe(false);
    expect(rewindableInput({ ...delivered(), state: "queued" })).toBe(false);
    expect(rewindableInput({ ...delivered(), origin: { kind: "alarm", chain_depth: 0 } as never })).toBe(false);
  });

  it("скрыто в боковом чате и служебном разговоре", () => {
    expect(rewindingAllowed({ side_of: null, harness: { id: "codex" } })).toBe(true);
    expect(rewindingAllowed({ side_of: INPUT, harness: { id: "codex" } })).toBe(false);
    expect(rewindingAllowed({ harness: { id: "cloud" } })).toBe(false);
  });
});
