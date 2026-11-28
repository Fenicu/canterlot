import { describe, expect, it } from "vitest";
import { activity, endTurn, interruptEvent, startTurn, warmChat as chatOf } from "./interrupt-turns.js";

const OLD = "00000000-0000-4000-8000-00000000c001";
const NEW = "00000000-0000-4000-8000-00000000c002";

describe("запись прерывания в хранилище чата", () => {
  it("прерывание последнего хода остаётся, пока новый ход не начался", () => {
    const chat = chatOf();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD, "sent_to_agent");
    interruptEvent(chat, OLD, "acknowledged");
    interruptEvent(chat, OLD, "completed");
    endTurn(chat);
    expect(chat.interrupt).toMatchObject({ command_id: OLD, status: "completed" });
  });

  it("новый ход убирает запись прошлого прерывания", () => {
    const chat = chatOf();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD, "completed");
    endTurn(chat);
    startTurn(chat, "i2");
    expect(chat.interrupt).toBeNull();
    endTurn(chat);
    expect(chat.interrupt).toBeNull();
  });

  it("поздний итог прерывания прошлого хода не возвращает запись", () => {
    const chat = chatOf();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD, "acknowledged");
    endTurn(chat);
    startTurn(chat, "i2");
    // Машина досылает итог старой команды в конце следующего хода.
    interruptEvent(chat, OLD, "completed");
    expect(chat.interrupt).toBeNull();
    endTurn(chat);
    interruptEvent(chat, OLD, "completed");
    expect(chat.interrupt).toBeNull();
  });

  it("прерывание нового хода снова видно", () => {
    const chat = chatOf();
    startTurn(chat, "i1");
    interruptEvent(chat, OLD, "completed");
    endTurn(chat);
    startTurn(chat, "i2");
    interruptEvent(chat, NEW, "completed");
    endTurn(chat);
    expect(chat.interrupt).toMatchObject({ command_id: NEW, status: "completed" });
  });

  it("фаза того же хода не считается новым ходом", () => {
    const chat = chatOf();
    startTurn(chat, "i1");
    activity(chat, { state: "waiting_permission" });
    interruptEvent(chat, OLD, "sent_to_agent");
    // Тот же ввод держит место: ход прежний, прерывание относится к нему.
    activity(chat, { state: "working", evidence: { phase: "generating" } });
    interruptEvent(chat, OLD, "completed");
    endTurn(chat);
    expect(chat.interrupt).toMatchObject({ command_id: OLD, status: "completed" });
  });
});
